//! A Unix socket inside a directory that only its owner can enter.

use std::{
    env, fs, io,
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use super::{Handler, PATIENCE, frame, name, read_frame};

#[derive(Clone, Debug)]
pub(super) struct Address {
    dir: PathBuf,
    socket: PathBuf,
}

impl Address {
    pub(super) fn for_mount(path: &Path) -> io::Result<Self> {
        let base = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| "/run".into());
        Self::within(&base, path)
    }

    pub(super) fn within(base: &Path, mount: &Path) -> io::Result<Self> {
        let mount = mount.canonicalize()?;
        let dir = base.join("btrfs-driver");
        let socket = dir.join(format!("{}.sock", name(mount.as_os_str().as_bytes())));
        Ok(Self { dir, socket })
    }

    /// The directory is the access check, because some hosts ignore a
    /// socket's own mode. Never adopt one that another user prepared.
    fn prepare(&self) -> io::Result<()> {
        match fs::DirBuilder::new().mode(0o700).create(&self.dir) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        // A new file proves which user this process creates files as.
        let probe = self.socket.with_extension("probe");
        let _ = fs::remove_file(&probe);
        let owner = fs::File::create_new(&probe)?.metadata()?.uid();
        fs::remove_file(&probe)?;
        let meta = self.dir.symlink_metadata()?;
        if !meta.is_dir() || meta.uid() != owner || meta.permissions().mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    pub(super) fn listen(&self, mut handler: Handler) -> io::Result<Server> {
        self.prepare()?;
        let listener = match UnixListener::bind(&self.socket) {
            // A crash leaves the socket behind. Replace it only if nothing answers.
            Err(error)
                if error.kind() == io::ErrorKind::AddrInUse
                    && self
                        .connect()
                        .is_err_and(|error| error.kind() == io::ErrorKind::ConnectionRefused) =>
            {
                fs::remove_file(&self.socket)?;
                UnixListener::bind(&self.socket)?
            }
            result => result?,
        };
        fs::set_permissions(&self.socket, fs::Permissions::from_mode(0o600))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::Builder::new()
            .name("btrfs-control".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    // One broken client must not end the service.
                    let _ = stream.and_then(|stream| answer(stream, &mut handler));
                }
            })?;
        Ok(Server {
            address: self.clone(),
            stop,
            thread: Some(thread),
        })
    }

    pub(super) fn connect(&self) -> io::Result<UnixStream> {
        UnixStream::connect(&self.socket)
    }
}

fn answer(mut stream: UnixStream, handler: &mut Handler) -> io::Result<()> {
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.set_write_timeout(Some(PATIENCE))?;
    let request = read_frame(&mut stream)?;
    stream.write_all(&frame(&handler(request))?)
}

#[derive(Debug)]
pub(super) struct Server {
    address: Address,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wake a blocked accept. If this fails the listener has already ended.
        let woken = self.address.connect().is_ok();
        let _ = fs::remove_file(&self.address.socket);
        if let Some(thread) = self.thread.take()
            && (woken || thread.is_finished())
        {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Endpoint, MAX_MESSAGE};

    fn endpoint(base: &Path) -> Endpoint {
        Endpoint::within(base, base).unwrap()
    }

    #[test]
    fn requests_are_served_in_order_until_the_server_drops() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        assert!(endpoint.call(b"early").is_err());
        let mut count = 0u8;
        let server = endpoint
            .listen(move |mut request| {
                count += 1;
                request.push(count);
                request
            })
            .unwrap();
        // Neither a silent nor a malformed client may affect the next one.
        drop(endpoint.0.connect().unwrap());
        let mut hostile = endpoint.0.connect().unwrap();
        hostile.write_all(&u32::MAX.to_le_bytes()).unwrap();
        drop(hostile);
        assert_eq!(endpoint.call(b"a").unwrap(), b"a\x01");
        assert_eq!(endpoint.call(b"").unwrap(), b"\x02");
        std::thread::scope(|scope| {
            for client in 0..8 {
                let endpoint = &endpoint;
                scope.spawn(move || assert_eq!(endpoint.call(&[client]).unwrap()[0], client));
            }
        });
        assert_eq!(
            endpoint.call(&vec![0; MAX_MESSAGE + 1]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        drop(server);
        assert!(endpoint.call(b"late").is_err());
        assert!(!endpoint.0.socket.exists());
    }

    #[test]
    fn a_live_server_is_kept_and_a_dead_socket_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        let server = endpoint.listen(|_| b"first".to_vec()).unwrap();
        let second = endpoint.listen(|_| b"second".to_vec());
        assert_eq!(second.unwrap_err().kind(), io::ErrorKind::AddrInUse);
        assert_eq!(endpoint.call(b"").unwrap(), b"first");
        drop(server);
        // Dropping only the listener leaves its socket, as a crash would.
        drop(UnixListener::bind(&endpoint.0.socket).unwrap());
        assert!(endpoint.0.socket.exists());
        let _server = endpoint.listen(|_| b"second".to_vec()).unwrap();
        assert_eq!(endpoint.call(b"").unwrap(), b"second");
    }

    #[test]
    fn a_directory_open_to_others_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        fs::create_dir(&endpoint.0.dir).unwrap();
        for mode in [0o755, 0o710, 0o701] {
            fs::set_permissions(&endpoint.0.dir, fs::Permissions::from_mode(mode)).unwrap();
            let result = endpoint.listen(|request| request);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            assert!(!endpoint.0.socket.exists());
        }
        fs::set_permissions(&endpoint.0.dir, fs::Permissions::from_mode(0o700)).unwrap();
        endpoint.listen(|request| request).unwrap();
    }
}
