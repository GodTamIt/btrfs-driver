//! A private local channel between a mounted filesystem and its administrator.
//!
//! Each mount listens on one [`Endpoint`], named after its mount point. A
//! client sends one bounded message per connection and receives one reply.
//! This crate moves opaque bytes. The caller defines their meaning.
//!
//! Only the user who started the mount and the host's administrator can
//! connect. Unix hosts use a socket in a directory that others can't search.
//! Windows uses a named pipe that others can't write to.
//!
//! # Examples
//!
//! ```no_run
//! # fn main() -> std::io::Result<()> {
//! use btrfs_control::Endpoint;
//!
//! let endpoint = Endpoint::for_mount("/mnt")?;
//! let server = endpoint.listen(|request| request)?;
//! assert_eq!(endpoint.call(b"echo")?, b"echo");
//! drop(server);
//! assert!(endpoint.call(b"echo").is_err());
//! # Ok(())
//! # }
//! ```

use std::{
    io::{self, Read, Write},
    path::Path,
    time::Duration,
};

use sha2::{Digest, Sha256};

#[cfg(unix)]
#[path = "unix.rs"]
mod host;
#[cfg(windows)]
#[path = "windows.rs"]
mod host;

/// Largest request or reply in bytes, excluding its length prefix.
pub const MAX_MESSAGE: usize = 4 << 20;

/// A stalled client must not keep the next one waiting.
const PATIENCE: Duration = Duration::from_secs(5);

/// The address of one mount's channel. Creating it touches no socket or pipe.
#[derive(Clone, Debug)]
pub struct Endpoint(host::Address);

/// Serves requests until dropped. Dropping waits for the current request, so
/// no request can start or finish afterwards.
#[derive(Debug)]
pub struct Server {
    _host: host::Server,
}

impl Endpoint {
    /// Locates the channel of the filesystem mounted at `path`. Pass the mount
    /// point itself, not a file below it.
    ///
    /// # Errors
    /// Fails if the path can't be resolved. Unix hosts also need a private
    /// runtime directory: `XDG_RUNTIME_DIR`, or `/run` for the superuser.
    pub fn for_mount(path: impl AsRef<Path>) -> io::Result<Self> {
        host::Address::for_mount(path.as_ref()).map(Self)
    }

    /// Like [`Self::for_mount`], with an explicit private runtime directory.
    /// Both ends must name the same one.
    ///
    /// # Errors
    /// Fails if the mount point can't be resolved.
    #[cfg(unix)]
    pub fn within(runtime: impl AsRef<Path>, path: impl AsRef<Path>) -> io::Result<Self> {
        host::Address::within(runtime.as_ref(), path.as_ref()).map(Self)
    }

    /// Starts serving in the background, one request at a time. The handler
    /// receives a complete request and returns the reply.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::AddrInUse`] if another process serves this
    /// mount point. Fails if the runtime directory belongs to another user or
    /// others can enter it.
    pub fn listen(
        &self,
        handler: impl FnMut(Vec<u8>) -> Vec<u8> + Send + 'static,
    ) -> io::Result<Server> {
        Ok(Server {
            _host: self.0.listen(Box::new(handler))?,
        })
    }

    /// Sends one request and waits for the reply, however long it takes.
    ///
    /// # Errors
    /// Fails if nothing serves this mount point, access is denied, or either
    /// message exceeds [`MAX_MESSAGE`]. If the connection breaks after the
    /// request was sent, the operation may have completed.
    pub fn call(&self, request: &[u8]) -> io::Result<Vec<u8>> {
        let mut stream = self.0.connect()?;
        stream.write_all(&frame(request)?)?;
        stream.flush()?;
        read_frame(&mut stream)
    }
}

type Handler = Box<dyn FnMut(Vec<u8>) -> Vec<u8> + Send>;

/// Prefix a message with its length as four little-endian bytes.
fn frame(message: &[u8]) -> io::Result<Vec<u8>> {
    if message.len() > MAX_MESSAGE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = (message.len() as u32).to_le_bytes().to_vec();
    bytes.extend_from_slice(message);
    Ok(bytes)
}

/// Check the peer's length before allocating.
fn message_len(prefix: [u8; 4]) -> io::Result<usize> {
    usize::try_from(u32::from_le_bytes(prefix))
        .ok()
        .filter(|&len| len <= MAX_MESSAGE)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn read_frame(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut prefix = [0; 4];
    stream.read_exact(&mut prefix)?;
    let mut message = vec![0; message_len(prefix)?];
    stream.read_exact(&mut message)?;
    Ok(message)
}

/// A stable name that doesn't reveal the path. Keep it short, because some
/// hosts limit the full path of a socket to about 100 bytes.
fn name(mount: &[u8]) -> String {
    let digest = Sha256::digest(mount);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}
