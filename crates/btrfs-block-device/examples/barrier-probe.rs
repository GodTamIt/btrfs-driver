//! Temporary: compares ways to make scattered image writes durable on Windows.
#![allow(unsafe_code, missing_docs)]

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    probe::run()
}

#[cfg(windows)]
mod probe {
    use std::{
        fs, io,
        os::windows::{
            fs::OpenOptionsExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        time::{Duration, Instant},
    };

    use windows::{
        Wdk::Storage::FileSystem::NtFlushBuffersFileEx,
        Win32::{
            Foundation::{ERROR_IO_PENDING, HANDLE},
            Storage::FileSystem::{
                FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED, FILE_FLAG_WRITE_THROUGH,
                FlushFileBuffers, WriteFile,
            },
            System::{
                IO::{GetOverlappedResult, IO_STATUS_BLOCK, OVERLAPPED},
                Threading::CreateEventW,
            },
        },
    };

    const LEN: u64 = 256 << 20;

    #[repr(align(65536))]
    #[derive(Clone)]
    struct Aligned([u8; 131072]);

    struct Request {
        event: OwnedHandle,
        overlapped: OVERLAPPED,
    }

    impl Request {
        fn new(offset: u64) -> Box<Self> {
            // SAFETY: The unnamed event has one owner.
            let event = unsafe {
                OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None).unwrap().0)
            };
            let mut overlapped = OVERLAPPED::default();
            overlapped.hEvent = HANDLE(event.as_raw_handle());
            overlapped.Anonymous.Anonymous.Offset = offset as u32;
            overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            Box::new(Self { event, overlapped })
        }

        /// Returns whether the kernel queued the request.
        fn submit(&mut self, file: HANDLE, bytes: &[u8]) -> bool {
            // SAFETY: The box and bytes outlive `wait`.
            match unsafe { WriteFile(file, Some(bytes), None, Some(&mut self.overlapped)) } {
                Ok(()) => false,
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => true,
                Err(e) => panic!("write: {e}"),
            }
        }

        fn wait(&self, file: HANDLE) {
            let mut count = 0;
            // SAFETY: The request was submitted on this handle.
            unsafe { GetOverlappedResult(file, &self.overlapped, &mut count, true) }.unwrap();
            assert!(count != 0);
            let _ = &self.event;
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Submit {
        Serial,
        Together,
        Threads(usize),
    }

    fn flush(file: HANDLE, data_only: bool) {
        // SAFETY: The handle is live and the status block is local.
        unsafe {
            if data_only {
                let mut status = IO_STATUS_BLOCK::default();
                let code = NtFlushBuffersFileEx(file, 4, std::ptr::null(), 0, &mut status);
                assert!(code.is_ok(), "{code:?}");
            } else {
                FlushFileBuffers(file).unwrap();
            }
        }
    }

    fn write(file: HANDLE, writes: &[(u64, &[u8])], how: Submit) -> usize {
        match how {
            Submit::Serial => writes
                .iter()
                .map(|(offset, bytes)| {
                    let mut request = Request::new(*offset);
                    let queued = request.submit(file, bytes);
                    request.wait(file);
                    usize::from(queued)
                })
                .sum(),
            Submit::Together => {
                let mut requests: Vec<_> = writes.iter().map(|(at, _)| Request::new(*at)).collect();
                let queued = requests
                    .iter_mut()
                    .zip(writes)
                    .map(|(request, (_, bytes))| usize::from(request.submit(file, bytes)))
                    .sum();
                requests.iter().for_each(|request| request.wait(file));
                queued
            }
            Submit::Threads(count) => {
                let raw = file.0 as usize;
                std::thread::scope(|scope| {
                    for lane in 0..count {
                        scope.spawn(move || {
                            let file = HANDLE(raw as *mut _);
                            for (offset, bytes) in writes.iter().skip(lane).step_by(count) {
                                let mut request = Request::new(*offset);
                                request.submit(file, bytes);
                                request.wait(file);
                            }
                        });
                    }
                });
                0
            }
        }
    }

    pub(super) fn run() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        fs::write(&path, vec![1u8; LEN as usize])?;
        fs::File::options().write(true).open(&path)?.sync_all()?;
        let data = Box::new(Aligned([7; 131072]));
        let none = 0;
        let through = FILE_FLAG_WRITE_THROUGH.0;
        let direct = FILE_FLAG_NO_BUFFERING.0;
        let cases = [
            ("cached serial, flush", none, Submit::Serial, false),
            ("cached serial, data flush", none, Submit::Serial, true),
            ("through serial, flush", through, Submit::Serial, false),
            ("through together, flush", through, Submit::Together, false),
            (
                "through together, data flush",
                through,
                Submit::Together,
                true,
            ),
            (
                "through 8 threads, flush",
                through,
                Submit::Threads(8),
                false,
            ),
            ("direct serial, flush", direct, Submit::Serial, false),
            ("direct together, flush", direct, Submit::Together, false),
            (
                "direct together, data flush",
                direct,
                Submit::Together,
                true,
            ),
        ];
        println!("PROBE medians in ms: total | blocks, barrier, superblock, barrier | queued");
        for round in 0..2 {
            for (name, flags, how, data_only) in cases {
                let file = fs::File::options()
                    .read(true)
                    .write(true)
                    .custom_flags(flags | FILE_FLAG_OVERLAPPED.0)
                    .open(&path)?;
                let handle = HANDLE(file.as_raw_handle());
                let mut samples: Vec<[Duration; 4]> = Vec::new();
                let mut queued = 0;
                for trial in 0..24u64 {
                    // One data run and fifteen tree blocks, as a small commit writes.
                    let base = (trial * 37 + round * 11) % 200;
                    let writes: Vec<(u64, &[u8])> = (0..16u64)
                        .map(|i| {
                            let at = ((base + i * 13) % 250) * (1 << 20) + (trial % 8) * 131072;
                            (at, &data.0[..if i == 0 { 131072 } else { 16384 }])
                        })
                        .collect();
                    let start = Instant::now();
                    queued += write(handle, &writes, how);
                    let blocks = start.elapsed();
                    flush(handle, data_only);
                    let barrier = start.elapsed();
                    write(handle, &[(65536, &data.0[..4096])], Submit::Serial);
                    let superblock = start.elapsed();
                    flush(handle, data_only);
                    let end = start.elapsed();
                    samples.push([
                        blocks,
                        barrier - blocks,
                        superblock - barrier,
                        end - superblock,
                    ]);
                }
                let median = |pick: &dyn Fn(&[Duration; 4]) -> Duration| {
                    let mut all: Vec<_> = samples.iter().map(pick).collect();
                    all.sort();
                    all[all.len() / 2].as_secs_f64() * 1e3
                };
                println!(
                    "PROBE {name:30} {:7.2} | {:7.2} {:7.2} {:7.2} {:7.2} | {:.1}",
                    median(&|s| s.iter().sum()),
                    median(&|s| s[0]),
                    median(&|s| s[1]),
                    median(&|s| s[2]),
                    median(&|s| s[3]),
                    queued as f64 / 24.0
                );
            }
        }
        Ok(())
    }
}
