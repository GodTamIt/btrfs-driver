//! Version 1 of the published Btrfs [send stream format](https://btrfs.readthedocs.io/en/latest/dev/dev-send-stream.html).
//! These are stream tags, not on-disk tree keys.

use futures_lite::io::{AsyncWrite, AsyncWriteExt};
use rscrypto::{Checksum as _, Crc32C};

use super::{Result, SendError};
use crate::Timestamp;

const STREAM: &[u8] = b"btrfs-stream\0\x01\x00\x00\x00";
const HEADER: usize = 10;

#[derive(Clone, Copy)]
#[repr(u16)]
pub(super) enum Command {
    Subvolume = 1,
    File = 3,
    Directory = 4,
    Node = 5,
    Fifo = 6,
    Socket = 7,
    Symlink = 8,
    Link = 10,
    SetXattr = 13,
    Write = 15,
    Truncate = 17,
    Chmod = 18,
    Chown = 19,
    Times = 20,
    End = 21,
}

#[derive(Clone, Copy)]
#[repr(u16)]
pub(super) enum Attr {
    Uuid = 1,
    Transid = 2,
    Inode = 3,
    Size = 4,
    Mode = 5,
    Uid = 6,
    Gid = 7,
    Device = 8,
    Changed = 9,
    Modified = 10,
    Accessed = 11,
    XattrName = 13,
    XattrData = 14,
    Path = 15,
    Link = 17,
    Offset = 18,
    Data = 19,
}

pub(super) fn time(stamp: Timestamp) -> [u8; 12] {
    let mut bytes = [0; 12];
    bytes[..8].copy_from_slice(&stamp.seconds.to_le_bytes());
    bytes[8..].copy_from_slice(&stamp.nanos.to_le_bytes());
    bytes
}

/// Reuse the command header and metadata allocation. The final data TLV can
/// borrow the verified device buffer directly, even across a short write.
pub(super) struct Stream<'a, W: ?Sized> {
    sink: &'a mut W,
    frame: Vec<u8>,
}

impl<'a, W: AsyncWrite + Unpin + ?Sized> Stream<'a, W> {
    pub(super) async fn begin(sink: &'a mut W) -> Result<Self> {
        sink.write_all(STREAM).await?;
        Ok(Self {
            sink,
            frame: Vec::new(),
        })
    }

    pub(super) async fn command(&mut self, cmd: Command, fields: &[(Attr, &[u8])]) -> Result<()> {
        self.frame.clear();
        self.frame.extend_from_slice(&[0; HEADER]);
        let mut payload = &[][..];
        for (index, &(tag, bytes)) in fields.iter().enumerate() {
            let len = u16::try_from(bytes.len()).map_err(|_| SendError::TooLarge)?;
            self.frame.extend_from_slice(&(tag as u16).to_le_bytes());
            self.frame.extend_from_slice(&len.to_le_bytes());
            if index + 1 == fields.len() && matches!(tag, Attr::Data | Attr::XattrData) {
                payload = bytes;
            } else {
                self.frame.extend_from_slice(bytes);
            }
        }
        let size = self.frame.len() + payload.len();
        if size > 65536 {
            return Err(SendError::TooLarge);
        }
        self.frame[..4].copy_from_slice(&((size - HEADER) as u32).to_le_bytes());
        self.frame[4..6].copy_from_slice(&(cmd as u16).to_le_bytes());
        // Unlike block checksums the send protocol starts with a raw zero
        // register and stores the uncomplemented CRC, including the header.
        let mut crc = Crc32C::with_initial(u32::MAX);
        crc.update(&self.frame);
        crc.update(payload);
        self.frame[6..10].copy_from_slice(&(!crc.finalize()).to_le_bytes());
        self.sink.write_all(&self.frame).await?;
        self.sink.write_all(payload).await?;
        Ok(())
    }

    pub(super) async fn finish(mut self) -> Result<()> {
        self.command(Command::End, &[]).await?;
        self.sink.flush().await?;
        Ok(())
    }
}
