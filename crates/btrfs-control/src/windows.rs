//! A named pipe. Its default access list lets the creator and administrators
//! write. Other users can at most read, so they can never send a request.

use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, absolute},
    sync::mpsc,
    thread::{self, JoinHandle},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    sync::oneshot,
    time::{Duration, sleep, timeout},
};

use super::{Handler, PATIENCE, frame, message_len, name};

/// `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`: a process that claimed
/// the name first can learn who connected, but can't act as that user.
const IDENTIFY_ONLY: u32 = 0x0011_0000;

/// All instances of the pipe have a client.
const ERROR_PIPE_BUSY: i32 = 231;

#[derive(Clone, Debug)]
pub(super) struct Address(String);

impl Address {
    pub(super) fn for_mount(path: &Path) -> io::Result<Self> {
        // The mount point can be a drive that doesn't exist yet. Windows
        // compares its spelling without case or a trailing separator.
        let path = absolute(path)?;
        let text = path.to_string_lossy().to_lowercase();
        let text = Path::new(text.trim_end_matches(['\\', '/']));
        let wide: Vec<u8> = text
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect();
        Ok(Self(format!(r"\\.\pipe\btrfs-driver-{}", name(&wide))))
    }

    pub(super) fn listen(&self, mut handler: Handler) -> io::Result<Server> {
        let address = self.0.clone();
        let (stop, mut stopped) = oneshot::channel();
        let (ready, started) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("btrfs-control".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                let runtime = match runtime {
                    Ok(runtime) => runtime,
                    Err(error) => return drop(ready.send(Err(error))),
                };
                runtime.block_on(async {
                    let create = |first| {
                        ServerOptions::new()
                            .first_pipe_instance(first)
                            .create(&address)
                    };
                    let mut pipe = match create(true) {
                        Ok(pipe) => pipe,
                        Err(error) => {
                            // The first-instance check reports a denied open.
                            let error = match error.kind() {
                                io::ErrorKind::PermissionDenied => io::ErrorKind::AddrInUse.into(),
                                _ => error,
                            };
                            return drop(ready.send(Err(error)));
                        }
                    };
                    drop(ready.send(Ok(())));
                    loop {
                        let connected = tokio::select! {
                            _ = &mut stopped => break,
                            result = pipe.connect() => result.is_ok(),
                        };
                        // Keep one instance alive at all times, or another
                        // process could claim the name between requests.
                        let Ok(next) = create(false) else { break };
                        let client = std::mem::replace(&mut pipe, next);
                        if connected {
                            let _ = answer(client, &mut handler).await;
                        } else {
                            // The client left first. Don't spin if that repeats.
                            sleep(Duration::from_millis(10)).await;
                        }
                    }
                });
            })?;
        started.recv().map_err(|_| io::ErrorKind::BrokenPipe)??;
        Ok(Server {
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// Every instance is taken while other clients wait or while the server
    /// replaces the last one. Wait for a turn, as a socket's queue would.
    pub(super) fn connect(&self) -> io::Result<File> {
        loop {
            let result = OpenOptions::new()
                .read(true)
                .write(true)
                .security_qos_flags(IDENTIFY_ONLY)
                .open(&self.0);
            match result {
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    thread::sleep(Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }
}

async fn answer(mut pipe: NamedPipeServer, handler: &mut Handler) -> io::Result<()> {
    let request = timeout(PATIENCE, async {
        let mut prefix = [0; 4];
        pipe.read_exact(&mut prefix).await?;
        let mut request = vec![0; message_len(prefix)?];
        pipe.read_exact(&mut request).await?;
        Ok::<_, io::Error>(request)
    })
    .await??;
    let reply = frame(&handler(request))?;
    timeout(PATIENCE, async {
        pipe.write_all(&reply).await?;
        // Closing the pipe discards bytes that the client hasn't read.
        pipe.flush().await?;
        let _ = pipe.read(&mut [0]).await;
        Ok(())
    })
    .await?
}

#[derive(Debug)]
pub(super) struct Server {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Endpoint;

    #[test]
    fn requests_are_served_until_the_server_drops() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::for_mount(dir.path().join("Mount")).unwrap();
        let same = Endpoint::for_mount(dir.path().join(r"mount\")).unwrap();
        assert!(endpoint.call(b"early").is_err());
        let server = endpoint
            .listen(|mut request| {
                request.reverse();
                request
            })
            .unwrap();
        assert!(same.listen(|request| request).is_err());
        drop(endpoint.0.connect().unwrap());
        assert_eq!(same.call(b"abc").unwrap(), b"cba");
        let large = vec![7; 1 << 20];
        assert_eq!(endpoint.call(&large).unwrap(), large);
        std::thread::scope(|scope| {
            for client in 0..8 {
                let endpoint = &endpoint;
                scope.spawn(move || assert_eq!(endpoint.call(&[client]).unwrap(), [client]));
            }
        });
        drop(server);
        assert!(endpoint.call(b"late").is_err());
    }
}
