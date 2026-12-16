//! Exercise open, publication and release using the same device callbacks as Swift.

use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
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

// File is first so the ordinary read and write callbacks can borrow it directly.
#[repr(C)]
struct Resource {
    file: File,
    barrier: Box<dyn Fn() -> bool + Send + Sync>,
    released: mpsc::Sender<()>,
}

unsafe extern "C" fn flush(context: *mut c_void) -> bool {
    // SAFETY: The resource is retained until the last callback completes.
    let resource = unsafe { &*context.cast::<Resource>() };
    (resource.barrier)() && resource.file.sync_all().is_ok()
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
    edit: impl FnOnce(&Session),
) -> Result<Status, Status> {
    let (released, done) = mpsc::channel();
    let resource = Box::new(Resource {
        file: image.reopen().unwrap(),
        barrier: Box::new(barrier),
        released,
    });
    let size = resource.file.metadata().unwrap().len();
    let mut info = Info::default();
    // SAFETY: The callbacks own an exclusive copy until release. Resource's
    // first field has offset zero, and neither transfer retains a pointer.
    let status = unsafe {
        btrfs_fskit_open_writable(
            Box::into_raw(resource).cast(),
            read_image,
            write_image,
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
        edit(unsafe { &*info.handle });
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

#[test]
fn incompatible_modes_fail_before_device_io() {
    let image = tempfile::NamedTempFile::new().unwrap();
    assert_eq!(
        read_only(image.path(), buffered(), |_, _| unreachable!()),
        Status::InvalidOption
    );
    let ignore = Options {
        ignore_log: true,
        ..Options::default()
    };
    assert_eq!(
        writable(&image, ignore, || false, |_| unreachable!()),
        Err(Status::InvalidOption)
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
            |session| {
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
        writable(&image, selected(), || true, |_| unreachable!()),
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
        |session| {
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
fn final_sync_failure_is_reported_before_release() {
    let barriers = AtomicUsize::new(0);
    let result = writable(
        &fixture(),
        buffered(),
        move || barriers.fetch_add(1, Ordering::Relaxed) == 0,
        |session| {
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
        |session| {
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
