//! Versions 1 and 2 of the published Btrfs [send stream format](https://btrfs.readthedocs.io/en/latest/dev/dev-send-stream.html).
//! These are stream tags, not on-disk tree keys.

use futures_lite::io::{AsyncWrite, AsyncWriteExt};
use rscrypto::{Checksum as _, Crc32C};

use super::{Result, SendError};
use crate::Timestamp;

/// Complete stream descriptor, including the terminating NUL and version.
pub(crate) const STREAM: &[u8] = b"btrfs-stream\0\x01\x00\x00\x00";
/// Version 2 omits the length word of the final DATA field.
pub(crate) const STREAM_V2: &[u8] = b"btrfs-stream\0\x02\x00\x00\x00";
/// Payload length, command ID and CRC32C.
pub(crate) const HEADER: usize = 10;

/// Supported operations, identified by their wire numbers.
#[derive(Clone, Copy, PartialEq, Eq, zerocopy::TryFromBytes)]
#[expect(
    dead_code,
    reason = "receive-only commands are constructed by validating wire discriminants"
)]
#[repr(u16)]
pub(crate) enum Command {
    Subvolume = 1,
    Snapshot = 2,
    File = 3,
    Directory = 4,
    Node = 5,
    Fifo = 6,
    Socket = 7,
    Symlink = 8,
    Rename = 9,
    Link = 10,
    Unlink = 11,
    Rmdir = 12,
    SetXattr = 13,
    RemoveXattr = 14,
    Write = 15,
    Clone = 16,
    Truncate = 17,
    Chmod = 18,
    Chown = 19,
    Times = 20,
    End = 21,
    Fallocate = 23,
    FileAttr = 24,
    EncodedWrite = 25,
}

/// Command field IDs for the bounded TLV table.
#[derive(Clone, Copy)]
#[repr(u16)]
pub(crate) enum Attr {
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
    Created = 12,
    XattrName = 13,
    XattrData = 14,
    Path = 15,
    To = 16,
    Link = 17,
    Offset = 18,
    Data = 19,
    CloneUuid = 20,
    CloneTransid = 21,
    ClonePath = 22,
    CloneOffset = 23,
    CloneLength = 24,
    FallocateMode = 25,
    Flags = 26,
    FileLength = 27,
    UnencodedLength = 28,
    UnencodedOffset = 29,
    Compression = 30,
    Encryption = 31,
}

/// The protocol starts with a raw zero register and stores the uncomplemented
/// CRC of the header (checksum field zeroed), TLVs and any separate payload.
pub(crate) fn checksum(frame: &[u8], payload: &[u8]) -> u32 {
    let mut crc = Crc32C::with_initial(u32::MAX);
    crc.update(frame);
    crc.update(payload);
    !crc.finalize()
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
    pub(super) v2: bool,
}

impl<'a, W: AsyncWrite + Unpin + ?Sized> Stream<'a, W> {
    pub(super) async fn begin(sink: &'a mut W, v2: bool) -> Result<Self> {
        sink.write_all(if v2 { STREAM_V2 } else { STREAM }).await?;
        Ok(Self {
            sink,
            v2,
            frame: Vec::new(),
        })
    }

    pub(super) async fn command(&mut self, cmd: Command, fields: &[(Attr, &[u8])]) -> Result<()> {
        self.frame.clear();
        self.frame.extend_from_slice(&[0; HEADER]);
        let mut payload = &[][..];
        for (index, &(tag, bytes)) in fields.iter().enumerate() {
            self.frame.extend_from_slice(&(tag as u16).to_le_bytes());
            if self.v2 && matches!(tag, Attr::Data) {
                if index + 1 != fields.len() {
                    return Err(crate::Error::Corrupt.into());
                }
            } else {
                let len = u16::try_from(bytes.len()).map_err(|_| SendError::TooLarge)?;
                self.frame.extend_from_slice(&len.to_le_bytes());
            }
            if index + 1 == fields.len() && matches!(tag, Attr::Data | Attr::XattrData) {
                payload = bytes;
            } else {
                self.frame.extend_from_slice(bytes);
            }
        }
        let size = self.frame.len() + payload.len();
        if size > if self.v2 { 192 << 10 } else { 64 << 10 } {
            return Err(SendError::TooLarge);
        }
        self.frame[..4].copy_from_slice(&((size - HEADER) as u32).to_le_bytes());
        self.frame[4..6].copy_from_slice(&(cmd as u16).to_le_bytes());
        let crc = checksum(&self.frame, payload);
        self.frame[6..10].copy_from_slice(&crc.to_le_bytes());
        self.sink.write_all(&self.frame).await?;
        self.sink.write_all(payload).await?;
        Ok(())
    }

    /// Both reservation and punch commands preserve the current file size.
    pub(super) async fn fallocate(
        &mut self,
        path: &[u8],
        mode: u32,
        range: std::ops::Range<u64>,
    ) -> Result<()> {
        self.command(
            Command::Fallocate,
            &[
                (Attr::Path, path),
                (Attr::FallocateMode, &mode.to_le_bytes()),
                (Attr::Offset, &range.start.to_le_bytes()),
                (Attr::Size, &(range.end - range.start).to_le_bytes()),
            ],
        )
        .await
    }

    pub(super) async fn finish(mut self) -> Result<()> {
        self.command(Command::End, &[]).await?;
        self.sink.flush().await?;
        Ok(())
    }
}
