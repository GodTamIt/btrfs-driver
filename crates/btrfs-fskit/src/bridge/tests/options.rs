//! Exercise open, publication and release using the same device callbacks as Swift.

use std::{
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};

use super::*;

const TIMEOUT: Duration = Duration::from_secs(5);

fn fixture() -> tempfile::NamedTempFile {
    let mut source = File::open(std::env::var_os("BTRFS_FSKIT_IMAGE").unwrap()).unwrap();
    assert!(source.metadata().unwrap().is_file());
    let mut image = tempfile::NamedTempFile::new().unwrap();
    io::copy(&mut source, &mut image).unwrap();
    image
}

fn read_only(path: &Path, options: Options, check: impl FnOnce(&Session, bool)) -> Status {
    let file = File::open(path).unwrap();
    assert!(file.metadata().unwrap().is_file());
    let mut info = Info::default();
    // SAFETY: The file and policy outlive the read workers and handle.
    let status = unsafe {
        btrfs_fskit_open_with_policy(
            ptr::from_ref(&file).cast_mut().cast(),
            read_image,
            file.metadata().unwrap().len(),
            c"permissive".as_ptr(),
            &options,
            &TransferRanges::default(),
            &mut info,
        )
    };
    if status == Status::Ok {
        // SAFETY: The check ends before the sole close.
        check(unsafe { &*info.handle }, info.pending_log);
        // SAFETY: No borrowed data remains in use.
        assert_eq!(unsafe { btrfs_fskit_close(info.handle) }, Status::Ok);
    } else {
        assert!(info.handle.is_null());
    }
    status
}

#[derive(Default)]
struct Transfers {
    direct_reads: AtomicUsize,
    direct_writes: AtomicUsize,
    direct_bytes: AtomicUsize,
    damage_suffix: AtomicBool,
    delayed: AtomicUsize,
    immediate: AtomicUsize,
}

// File is first so the ordinary read and write callbacks can borrow it directly.
#[repr(C)]
struct Resource {
    file: File,
    barrier: Box<dyn Fn() -> bool + Send + Sync>,
    released: mpsc::Sender<()>,
    transfers: Arc<Transfers>,
    pending: Mutex<Vec<(u64, Vec<u8>)>>,
}

unsafe extern "C" fn read_block(
    context: *mut c_void,
    at: u64,
    out: *mut u8,
    len: usize,
    direct: bool,
) -> bool {
    // SAFETY: Resource starts with the file and out covers len writable bytes.
    if !unsafe { read_image(context, at, out, len, direct) } {
        return false;
    }
    if direct {
        // SAFETY: The test resource lives through every callback.
        let resource = unsafe { &*context.cast::<Resource>() };
        let stats = &resource.transfers;
        stats.direct_reads.fetch_add(1, Ordering::Relaxed);
        stats.direct_bytes.fetch_add(len, Ordering::Relaxed);
        if len > 4096 && stats.damage_suffix.swap(false, Ordering::Relaxed) {
            // SAFETY: The successful transfer initialized this byte in the worker buffer.
            unsafe { *out.add(4096) ^= 1 };
        }
    }
    true
}

unsafe extern "C" fn write_block(
    context: *mut c_void,
    at: u64,
    data: *const u8,
    len: usize,
    mode: WriteMode,
) -> bool {
    // SAFETY: The publication worker retains the resource and lends the input.
    let resource = unsafe { &*context.cast::<Resource>() };
    let Ok(mut pending) = resource.pending.lock() else {
        return false;
    };
    let root = SuperblockLocation::candidates(at + len as u64).any(|sb| sb.byte_offset() == at);
    if root && (mode != WriteMode::Cached || !pending.is_empty()) {
        return false;
    }
    if mode == WriteMode::Delayed {
        // SAFETY: Copy the borrowed bytes before returning to the worker.
        let bytes = unsafe { slice::from_raw_parts(data, len) };
        pending.push((at, bytes.to_vec()));
        resource.transfers.delayed.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    if mode == WriteMode::Cached {
        resource.transfers.immediate.fetch_add(1, Ordering::Relaxed);
    } else {
        resource
            .transfers
            .direct_writes
            .fetch_add(1, Ordering::Relaxed);
    }
    // SAFETY: Resource starts with the owned file, and data is still live.
    unsafe { write_image(context, at, data, len, mode) }
}

unsafe extern "C" fn flush(context: *mut c_void) -> bool {
    // SAFETY: The resource is retained until the last callback completes.
    let resource = unsafe { &*context.cast::<Resource>() };
    let Ok(mut pending) = resource.pending.lock() else {
        return false;
    };
    (resource.barrier)()
        && pending
            .drain(..)
            .all(|(at, bytes)| resource.file.write_all_at(&bytes, at).is_ok())
        && resource.file.sync_all().is_ok()
}

unsafe extern "C" fn release(context: *mut c_void) {
    // SAFETY: Writable open transfers this allocation once, including on failure.
    let resource = unsafe { Box::from_raw(context.cast::<Resource>()) };
    let _ = resource.released.send(());
}

fn writable(
    image: &tempfile::NamedTempFile,
    options: Options,
    barrier: impl Fn() -> bool + Send + Sync + 'static,
    edit: impl FnOnce(&Session, &Transfers),
) -> Result<Status, Status> {
    let (released, done) = mpsc::channel();
    let transfers = Arc::<Transfers>::default();
    let resource = Box::new(Resource {
        file: image.reopen().unwrap(),
        barrier: Box::new(barrier),
        released,
        transfers: transfers.clone(),
        pending: Mutex::default(),
    });
    let size = resource.file.metadata().unwrap().len();
    let mut info = Info::default();
    // SAFETY: The callbacks own an exclusive copy until release. Resource's
    // first field has offset zero, and neither transfer retains a pointer.
    let status = unsafe {
        btrfs_fskit_open_writable(
            Box::into_raw(resource).cast(),
            read_block,
            write_block,
            flush,
            release,
            size,
            4096,
            &options,
            &TransferRanges::default(),
            &mut info,
        )
    };
    let result = if status == Status::Ok {
        assert!(!info.pending_log);
        // SAFETY: The live session is borrowed only for this callback.
        edit(unsafe { &*info.handle }, &transfers);
        // SAFETY: Close consumes the handle once even on failed publication.
        Ok(unsafe { btrfs_fskit_close(info.handle) })
    } else {
        assert!(info.handle.is_null());
        Err(status)
    };
    done.recv_timeout(TIMEOUT).unwrap();
    result
}

fn write(session: &Session, inode: u64, offset: u64, data: &[u8]) {
    let mut count = 0;
    // SAFETY: Borrowed bytes and count are disjoint and valid through return.
    let status = unsafe {
        btrfs_fskit_write(
            session,
            inode,
            offset,
            data.as_ptr(),
            data.len(),
            &mut count,
        )
    };
    assert_eq!((status, count), (Status::Ok, data.len()));
}

fn buffered() -> Options {
    Options {
        buffered: true,
        ..Options::default()
    }
}

fn buffered_device(write: Write, flush_ok: bool) -> (Device, Arc<Transfers>) {
    let transfers = Arc::<Transfers>::default();
    let file = tempfile::tempfile().unwrap();
    file.set_len(128 << 10).unwrap();
    let resource = Box::new(Resource {
        file,
        barrier: Box::new(move || flush_ok),
        released: mpsc::channel().0,
        transfers: transfers.clone(),
        pending: Mutex::default(),
    });
    let callback = Callback {
        context: Box::into_raw(resource).cast(),
        read: read_block,
        access: Access::Writable(Writer::new(write, flush, release, true)),
        data: Arc::from([0..12288, 16384..20480]),
    };
    // SAFETY: The private file is owned by the callbacks until release.
    let device = unsafe { Device::new(callback, 128 << 10, 4096) }.unwrap();
    (device, transfers)
}

#[test]
fn speculative_reads_stop_at_cache_boundaries_and_writes_evict_overlaps() {
    let (device, calls) = buffered_device(write_block, true);
    let read = |at| block_on(device.read_bytes_at(at, 1)).unwrap();
    assert_eq!(read(0)[0], 0);
    assert_eq!(read(4096)[0], 0);
    let old = read(8192);
    assert_eq!(read(12288)[0], 0);
    assert_eq!(calls.direct_reads.load(Ordering::Relaxed), 2);
    assert_eq!(calls.direct_bytes.load(Ordering::Relaxed), 12288);
    device.write_all_at(8192, &[1; 4096]).unwrap();
    assert_eq!(read(8192)[0], 1);
    assert_eq!(calls.direct_reads.load(Ordering::Relaxed), 3);
    device.sync_all().unwrap();
    assert_eq!(read(8192)[0], 1);
    assert_eq!(calls.direct_reads.load(Ordering::Relaxed), 4);
    assert_eq!(old[0], 0);
}

#[test]
fn delayed_writes_require_a_barrier_before_an_independent_superblock() {
    let (device, calls) = buffered_device(write_block, true);
    let root = SuperblockLocation::candidates(device.len_bytes())
        .next()
        .unwrap()
        .byte_offset();
    device.write_all_at(24576, &[7; 4096]).unwrap();
    assert!(device.write_all_at(root, &[1; 4096]).is_err());
    assert!(device.write_all_at(root - 4096, &[2; 8192]).is_err());
    assert_eq!(calls.immediate.load(Ordering::Relaxed), 0);
    assert_eq!(block_on(device.read_bytes_at(root, 1)).unwrap()[0], 0);
    device.write_all_at(24576, &[9; 4096]).unwrap();
    device.sync_all().unwrap();
    device.write_all_at(root, &[3; 4096]).unwrap();
    device.sync_all().unwrap();
    assert_eq!(calls.immediate.load(Ordering::Relaxed), 1);
    assert_eq!(block_on(device.read_bytes_at(root, 1)).unwrap()[0], 3);
}

#[test]
fn failed_delayed_prefix_is_drained_or_the_device_stops() {
    unsafe extern "C" fn partial(
        context: *mut c_void,
        at: u64,
        data: *const u8,
        len: usize,
        mode: WriteMode,
    ) -> bool {
        if len >= 4096 {
            // SAFETY: The first block is part of the worker's input.
            unsafe { write_block(context, at, data, 4096, mode) };
        }
        false
    }
    for flush_ok in [true, false] {
        let (device, calls) = buffered_device(partial, flush_ok);
        assert!(device.write_all_at(24576, &[7; 8192]).is_err());
        assert_eq!(calls.delayed.load(Ordering::Relaxed), 1);
        let read = block_on(device.read_bytes_at(24576, 8192));
        if flush_ok {
            let bytes = read.unwrap();
            assert_eq!(&bytes[..4096], &[7; 4096]);
            assert_eq!(&bytes[4096..], &[0; 4096]);
        } else {
            assert_eq!(read, Err(Error::Io));
            assert!(device.write_all_at(24576, &[9; 4096]).is_err());
            assert_eq!(calls.delayed.load(Ordering::Relaxed), 1);
        }
    }
}

#[test]
fn incompatible_modes_fail_before_device_io() {
    let image = tempfile::NamedTempFile::new().unwrap();
    assert_eq!(
        read_only(image.path(), buffered(), |_, _| unreachable!()),
        Status::InvalidOption
    );
    for request in [
        Options {
            degraded: true,
            ..Options::default()
        },
        Options {
            staging_mib: 1 << 44,
            ..Options::default()
        },
    ] {
        assert_eq!(
            writable(&image, request, || false, |_, _| unreachable!()),
            Err(Status::InvalidOption)
        );
    }
    let ignore = Options {
        ignore_log: true,
        ..Options::default()
    };
    assert_eq!(
        writable(&image, ignore, || false, |_, _| unreachable!()),
        Err(Status::InvalidOption)
    );
}

#[test]
#[ignore = "requires BTRFS_FSKIT_RAID1 naming one disposable RAID1 member"]
fn degraded_single_resource_never_acquires_a_write_lease() {
    let image = std::env::var_os("BTRFS_FSKIT_RAID1").unwrap();
    let path = Path::new(&image);
    assert_eq!(
        read_only(path, Options::default(), |_, _| unreachable!()),
        Status::Unsupported
    );
    let options = Options {
        degraded: true,
        ..Options::default()
    };
    assert_eq!(
        read_only(path, options, |session, _| {
            assert!(!session.mount.is_writable());
            let view = block_on(session.mount.pin()).unwrap();
            assert_eq!(view.device_count(), 1);
            assert_eq!(view.missing_devices().len(), 1);
            assert!(block_on(view.entries(view.root())).is_ok());
        }),
        Status::Ok
    );
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn ignoring_a_log_does_not_change_the_next_mount_policy() {
    let ignore = || Options {
        ignore_log: true,
        ..Options::default()
    };
    let clean = std::env::var_os("BTRFS_FSKIT_IMAGE").unwrap();
    assert_eq!(
        read_only(Path::new(&clean), ignore(), |_, logged| assert!(!logged)),
        Status::Ok
    );
    if let Some(logged) = std::env::var_os("BTRFS_FSKIT_LOGGED") {
        let path = Path::new(&logged);
        assert_eq!(
            read_only(path, ignore(), |session, pending| {
                assert!(pending);
                assert!(!session.mount.is_writable());
            }),
            Status::Ok
        );
        assert_eq!(
            read_only(path, Options::default(), |_, _| unreachable!()),
            Status::Unsupported
        );
    }
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn selected_tree_is_used_for_reads_and_writes_and_cannot_override_a_read_only_root() {
    let image = fixture();
    let top = block_on(Mount::open_path(image.path())).unwrap();
    let id = block_on(top.create_subvolume(top.root(), b"child", 1, 2, 0o755)).unwrap();
    drop(top);
    let selected = || Options {
        subvolume: id,
        ..Options::default()
    };
    assert_eq!(
        writable(
            &image,
            selected(),
            || true,
            |session, _| {
                let mount = &session.mount;
                assert_eq!(mount.subvolume_id(), id);
                block_on(mount.create_file(mount.root(), b"inside", 1, 2, 0o600)).unwrap();
                assert!(session.lookup(mount.root(), b"inside").is_ok());
            }
        ),
        Ok(Status::Ok)
    );
    let top = block_on(Mount::open_path(image.path())).unwrap();
    assert_eq!(
        block_on(top.lookup(top.root(), b"inside")),
        Err(Error::NotFound)
    );
    block_on(top.set_subvolume_read_only(id, true)).unwrap();
    drop(top);
    assert_eq!(
        read_only(image.path(), selected(), |session, logged| {
            assert!(!logged);
            assert_eq!(session.mount.subvolume_id(), id);
            let file = session.lookup(session.mount.root(), b"inside").unwrap();
            assert_eq!(btrfs_fskit_check_write(session, file.0), Status::ReadOnly);
        }),
        Status::Ok
    );
    assert_eq!(
        writable(&image, selected(), || true, |_, _| unreachable!()),
        Err(Status::PermissionDenied)
    );
    assert_ne!(
        read_only(
            image.path(),
            Options {
                subvolume: id + 100,
                ..Options::default()
            },
            |_, _| unreachable!()
        ),
        Status::Ok
    );
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn staged_reads_and_attributes_do_not_publish_but_final_closes_do() {
    let image = fixture();
    let barriers = Arc::new(AtomicUsize::new(0));
    let count = barriers.clone();
    let result = writable(
        &image,
        buffered(),
        move || {
            count.fetch_add(1, Ordering::Relaxed);
            true
        },
        |session, transfers| {
            let root = session.mount.root().0;
            let id = hello(session, root);
            assert_eq!(btrfs_fskit_open_item(session, id, true, true), Status::Ok);
            write(session, id, 1 << 20, b"tail");
            let attrs = metadata(session, id);
            assert_eq!(attrs.size, (1 << 20) + 4);
            assert!(attrs.allocated < attrs.size);
            assert_eq!(hello(session, root), id);
            let mut data = [0xff; 8];
            let mut n = 0;
            // SAFETY: Both outputs are disjoint, exclusive and live through return.
            let status = unsafe {
                btrfs_fskit_read(
                    session,
                    id,
                    (1 << 20) - 2,
                    data.as_mut_ptr(),
                    data.len(),
                    &mut n,
                )
            };
            assert_eq!((status, n, data), (Status::Ok, 6, *b"\0\0tail\xff\xff"));
            assert_eq!(btrfs_fskit_close_item(session, id, true), Status::Ok);
            assert_eq!(barriers.load(Ordering::Relaxed), 1); // Open-time probe only.
            assert_eq!(btrfs_fskit_close_item(session, id, false), Status::Ok);
            assert!(barriers.load(Ordering::Relaxed) > 1);
            assert!(transfers.delayed.load(Ordering::Relaxed) > 0);
            let copies =
                SuperblockLocation::candidates(image.as_file().metadata().unwrap().len()).count();
            assert_eq!(transfers.immediate.load(Ordering::Relaxed), copies);
            write(session, id, 0, b"last");
        },
    );
    assert_eq!(result, Ok(Status::Ok));
    assert_eq!(
        read_only(image.path(), Options::default(), |session, _| {
            let id = InodeId(hello(session, session.mount.root().0));
            assert_eq!(
                &block_on(session.mount.read_bytes(id, 0, 4)).unwrap()[..],
                b"last"
            );
            assert_eq!(
                &block_on(session.mount.read_bytes(id, 1 << 20, 4)).unwrap()[..],
                b"tail"
            );
        }),
        Status::Ok
    );
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn read_only_sessions_reuse_direct_windows_without_trusting_prefetched_sectors() {
    let image = fixture();
    let resource = Resource {
        file: File::open(image.path()).unwrap(),
        barrier: Box::new(|| panic!("unexpected barrier")),
        released: mpsc::channel().0,
        transfers: Arc::default(),
        pending: Mutex::default(),
    };
    for damage in [false, true] {
        let mut info = Info::default();
        let transfers = &resource.transfers;
        transfers.direct_reads.store(0, Ordering::Relaxed);
        transfers.damage_suffix.store(damage, Ordering::Relaxed);
        // SAFETY: The borrowed resource stays live until synchronous close.
        let status = unsafe {
            btrfs_fskit_open_with_policy(
                ptr::from_ref(&resource).cast_mut().cast(),
                read_block,
                resource.file.metadata().unwrap().len(),
                c"permissive".as_ptr(),
                &Options::default(),
                &TransferRanges::default(),
                &mut info,
            )
        };
        assert_eq!(status, Status::Ok);
        // SAFETY: Successful open returns a live session until the sole close below.
        let session = unsafe { &*info.handle };
        let file = InodeId(hello(session, session.mount.root().0));
        let read = |page| block_on(session.mount.read_bytes(file, page * 4096u64, 4096));
        for page in 0..24u64 {
            if damage && page == 2 {
                assert_eq!(read(page), Err(Error::Corrupt));
                break;
            }
            let data = read(page).unwrap();
            assert_eq!(&data[..4], &((page * 1024) as u32).to_le_bytes());
        }
        let count = transfers.direct_reads.load(Ordering::Relaxed);
        assert_eq!(count, 2);
        assert_eq!(read(0).unwrap().len(), 4096);
        assert_eq!(transfers.direct_reads.load(Ordering::Relaxed), count);
        // SAFETY: All reads have completed and there are no more session borrows.
        assert_eq!(unsafe { btrfs_fskit_close(info.handle) }, Status::Ok);
    }
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn a_cached_sector_must_pass_its_own_checksum() {
    let result = writable(
        &fixture(),
        buffered(),
        || true,
        |session, transfers| {
            let id = hello(session, session.mount.root().0);
            write(session, id, 0, &vec![0x77; 128 << 10]);
            assert_eq!(btrfs_fskit_sync(session), Status::Ok);
            let read = |at| block_on(session.mount.read_bytes(InodeId(id), at, 4096));
            assert_eq!(&read(0).unwrap()[..], &[0x77; 4096]);
            transfers.damage_suffix.store(true, Ordering::Relaxed);
            assert_eq!(&read(4096).unwrap()[..], &[0x77; 4096]);
            assert!(!transfers.damage_suffix.load(Ordering::Relaxed));
            let calls = transfers.direct_reads.load(Ordering::Relaxed);
            assert_eq!(read(8192), Err(Error::Corrupt));
            assert_eq!(transfers.direct_reads.load(Ordering::Relaxed), calls);
        },
    );
    assert_eq!(result, Ok(Status::Ok));
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn sequential_reads_use_fewer_device_callbacks_after_sync() {
    const BLOCK: usize = 4096;
    let bytes: Vec<u8> = (0..(512 << 10)).map(|n| (n % 251) as u8).collect();
    let run = |options: Options| {
        let mut reads = 0;
        let result = writable(
            &fixture(),
            options,
            || true,
            |session, transfers| {
                let id = hello(session, session.mount.root().0);
                write(session, id, 0, &bytes);
                assert_eq!(btrfs_fskit_sync(session), Status::Ok);
                let writes = transfers.direct_writes.load(Ordering::Relaxed);
                assert!(
                    (1..4).contains(&writes),
                    "four encoder runs used {writes} direct transfers"
                );
                let before = transfers.direct_reads.load(Ordering::Relaxed);
                let start = Instant::now();
                for _ in 0..4 {
                    for (index, expected) in bytes.as_chunks::<BLOCK>().0.iter().enumerate() {
                        let mut block = [0; BLOCK];
                        let mut count = 0;
                        // SAFETY: Both outputs are exclusive and live through this call.
                        let status = unsafe {
                            btrfs_fskit_read(
                                session,
                                id,
                                (index * BLOCK) as u64,
                                block.as_mut_ptr(),
                                BLOCK,
                                &mut count,
                            )
                        };
                        assert_eq!((status, count), (Status::Ok, BLOCK));
                        assert_eq!(&block, expected);
                    }
                }
                reads = transfers.direct_reads.load(Ordering::Relaxed) - before;
                println!(
                    "FSKit callback replay: buffered={} bytes={} direct_writes={writes} direct_reads={reads} elapsed={:?}",
                    session.buffered,
                    4 * bytes.len(),
                    start.elapsed()
                );
            },
        );
        assert_eq!(result, Ok(Status::Ok));
        reads
    };
    let baseline = run(Options::default());
    let cached = run(buffered());
    assert!(cached > 0 && cached < baseline, "{cached} vs {baseline}");
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn final_sync_failure_is_reported_before_release() {
    let barriers = AtomicUsize::new(0);
    let result = writable(
        &fixture(),
        buffered(),
        move || barriers.fetch_add(1, Ordering::Relaxed) == 0,
        |session, _| {
            write(
                session,
                hello(session, session.mount.root().0),
                0,
                b"pending",
            );
        },
    );
    assert_eq!(result, Ok(Status::Io));
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn cancelled_publication_fences_reads_and_final_sync() {
    let (pause, paused) = bounded(1);
    let barriers = AtomicUsize::new(0);
    let result = writable(
        &fixture(),
        buffered(),
        move || {
            if barriers.fetch_add(1, Ordering::Relaxed) != 1 {
                return true;
            }
            let (resume, wait) = mpsc::channel();
            pause.try_send(resume).is_ok() && wait.recv_timeout(TIMEOUT).is_ok()
        },
        |session, _| {
            let inode = hello(session, session.mount.root().0);
            write(session, inode, 0, b"pending");
            let resume = block_on(futures_lite::future::or(
                async { paused.recv().await.unwrap() },
                async {
                    panic!(
                        "publication returned early: {:?}",
                        session.mount.sync().await
                    )
                },
            ));
            assert_eq!(btrfs_fskit_sync(session), Status::Io);
            assert_eq!(session.metadata(InodeId(inode)), Err(Status::Io));
            let mut data = [MaybeUninit::uninit(); 8];
            assert_eq!(
                block_on(read_file(session, InodeId(inode), 0, &mut data)),
                Err(Error::Io)
            );
            resume.send(()).unwrap();
        },
    );
    assert_eq!(result, Ok(Status::Io));
}
