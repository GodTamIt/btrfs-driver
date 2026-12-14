//! Bounded decoders for individual streams, independent of extent layout.

use std::{fmt, sync::Arc};

use zlib_rs::{Inflate, InflateFlush, Status};

use crate::{Error, Result};

/// A stream format and its built-in implementation of [`Compression`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Codec {
    /// A zlib stream with its Adler-32 trailer.
    Zlib,
    /// One Zstandard frame without an external dictionary.
    Zstd,
    /// One LZO1X segment, without the Btrfs length words.
    Lzo,
}

/// Byte counts for one complete stream, excluding sector padding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Decoded {
    /// Number of input bytes through the end of the stream.
    pub consumed: usize,
    /// Number of initialized output bytes starting at index zero.
    pub written: usize,
}

/// A replaceable compression backend for file and link reads.
///
/// Install a backend for one format with [`crate::OpenOptions::compression`].
/// The driver handles extent slicing, sector alignment, LZO segment headers
/// and disk checksums. Calls can overlap on different threads.
///
/// # Examples
///
/// Delegate to the built-in implementation while counting successful reads:
///
/// ```
/// use std::sync::atomic::{AtomicUsize, Ordering};
/// use btrfs_driver::{Codec, Compression, Decoded, Error, OpenOptions};
/// struct Count(AtomicUsize);
/// impl Compression for Count {
///     fn decompress(&self, input: &[u8], out: &mut [u8]) -> Result<Decoded, Error> {
///         let result = Codec::Zstd.decompress(input, out)?;
///         self.0.fetch_add(1, Ordering::Relaxed);
///         Ok(result)
///     }
/// }
/// let options = OpenOptions::new().compression(Codec::Zstd, Count(AtomicUsize::new(0)));
/// ```
pub trait Compression: Send + Sync {
    /// Decodes exactly one stream into `out`, without retaining either slice.
    /// Ignore trailing sector padding. Verify any stream checksum. Reject
    /// incomplete input even when the requested prefix is available. Bound
    /// workspace independently of sizes declared by the untrusted stream.
    ///
    /// # Errors
    /// Return [`Error::Corrupt`] for malformed input, a missing terminator,
    /// or output exceeding `out`. Return [`Error::Unsupported`] if the
    /// backend cannot decode the stream format.
    fn decompress(&self, input: &[u8], out: &mut [u8]) -> Result<Decoded>;
}

impl Compression for Codec {
    fn decompress(&self, input: &[u8], out: &mut [u8]) -> Result<Decoded> {
        match self {
            Self::Zlib => {
                let mut stream = Inflate::new(true, 15);
                if stream.decompress(input, out, InflateFlush::Finish) != Ok(Status::StreamEnd) {
                    return Err(Error::Corrupt);
                }
                Ok(Decoded {
                    consumed: stream.total_in() as usize,
                    written: stream.total_out() as usize,
                })
            }
            Self::Zstd => {
                let frame = zstd_frame(input, out.len())?;
                let result = zenzstd::Decompressor::new()
                    .with_max_output_size(Some(out.len()))
                    .decompress(frame, out, zenzstd::Unstoppable)
                    .map_err(|_| Error::Corrupt)?;
                if result.input_consumed() != frame.len() {
                    return Err(Error::Corrupt);
                }
                Ok(Decoded {
                    consumed: frame.len(),
                    written: result.output_written(),
                })
            }
            Self::Lzo => Ok(Decoded {
                consumed: input.len(),
                written: lzo::decompress_into(input, out).map_err(|_| Error::Corrupt)?,
            }),
        }
    }
}

/// The slice decoder accepts concatenated and skippable frames. Locate the
/// first frame before decoding so padding is never interpreted as another
/// frame. Check the window before allocating decoder state (RFC 8878 §3.1.1).
fn zstd_frame(input: &[u8], limit: usize) -> Result<&[u8]> {
    let mut rest = input
        .strip_prefix(b"\x28\xb5\x2f\xfd")
        .ok_or(Error::Corrupt)?;
    let flags = *rest.split_off_first().ok_or(Error::Corrupt)?;
    if flags & 0x08 != 0 {
        return Err(Error::Corrupt);
    }
    let single = flags & 0x20 != 0;
    if !single {
        let window = *rest.split_off_first().ok_or(Error::Corrupt)?;
        // Exponent 7 and mantissa zero describe the largest Btrfs window (128 KiB).
        if window > (7 << 3) {
            return Err(Error::Corrupt);
        }
    }
    let dict = [0, 1, 2, 4][usize::from(flags & 3)];
    let size = [usize::from(single), 2, 4, 8][usize::from(flags >> 6)];
    rest = rest.get(dict..).ok_or(Error::Corrupt)?;
    if size != 0 {
        let mut word = [0; 8];
        word[..size].copy_from_slice(rest.split_off(..size).ok_or(Error::Corrupt)?);
        let length = u64::from_le_bytes(word) + if size == 2 { 256 } else { 0 };
        if length > limit as u64 || single && length > 128 << 10 {
            return Err(Error::Corrupt);
        }
    }
    loop {
        let (&[a, b, c], tail) = rest.split_first_chunk().ok_or(Error::Corrupt)?;
        rest = tail;
        let header = u32::from_le_bytes([a, b, c, 0]);
        let bytes = match (header >> 1) & 3 {
            0 | 2 => (header >> 3) as usize,
            1 => 1, // A run-length block stores just the repeated byte.
            _ => return Err(Error::Corrupt),
        };
        rest = rest.get(bytes..).ok_or(Error::Corrupt)?;
        if header & 1 != 0 {
            break;
        }
    }
    if flags & 4 != 0 {
        rest = rest.get(4..).ok_or(Error::Corrupt)?;
    }
    Ok(&input[..input.len() - rest.len()])
}

/// Per-volume overrides. The default path needs no heap allocation.
#[derive(Clone, Default)]
pub(crate) struct Codecs([Option<Arc<dyn Compression>>; 3]);

impl fmt::Debug for Codecs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set()
            .entries(
                [Codec::Zlib, Codec::Zstd, Codec::Lzo]
                    .into_iter()
                    .filter(|&codec| self.0[codec as usize].is_some()),
            )
            .finish()
    }
}

impl Codecs {
    /// Replaces only the selected format, preserving all other overrides.
    pub(crate) fn set(&mut self, codec: Codec, backend: impl Compression + 'static) {
        self.0[codec as usize] = Some(Arc::new(backend));
    }

    /// Checks backend-reported lengths before using them as slice indices.
    pub(crate) fn decode(&self, codec: Codec, input: &[u8], out: &mut [u8]) -> Result<Decoded> {
        let result = match self.0[codec as usize].as_deref() {
            None => codec.decompress(input, out)?,
            Some(backend) if codec == Codec::Zstd => {
                let frame = zstd_frame(input, out.len())?;
                let result = backend.decompress(frame, out)?;
                if result.consumed != frame.len() {
                    return Err(Error::Corrupt);
                }
                result
            }
            Some(backend) => backend.decompress(input, out)?,
        };
        if !(1..=input.len()).contains(&result.consumed)
            || !(1..=out.len()).contains(&result.written)
        {
            return Err(Error::Corrupt);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_require_a_complete_frame_and_bounded_output() {
        for (codec, input) in [
            (Codec::Zstd, &b"\x28\xb5\x2f\xfd\x20\x05\x29\0\0hello"[..]),
            (
                Codec::Zlib,
                &b"\x78\x9c\xcb\x48\xcd\xc9\xc9\x07\0\x06\x2c\x02\x15"[..],
            ),
            (Codec::Lzo, &b"\x16hello\x11\0\0"[..]),
        ] {
            let mut out = [0; 5];
            let result = codec.decompress(input, &mut out).unwrap();
            assert_eq!(
                result,
                Decoded {
                    consumed: input.len(),
                    written: 5
                }
            );
            assert_eq!(&out, b"hello");
            for end in 0..input.len() {
                assert_eq!(
                    codec.decompress(&input[..end], &mut out),
                    Err(Error::Corrupt)
                );
            }
            assert_eq!(codec.decompress(input, &mut out[..4]), Err(Error::Corrupt));
        }
    }

    #[test]
    fn zstd_stops_before_padding_and_checks_the_window_and_checksum() {
        let frame = b"\x28\xb5\x2f\xfd\x00\x38\x29\0\0hello";
        let mut input = frame.repeat(2);
        let mut out = [0; 10];
        let decoded = Codec::Zstd.decompress(&input, &mut out).unwrap();
        assert_eq!(
            decoded,
            Decoded {
                consumed: frame.len(),
                written: 5
            }
        );
        input[5] += 1;
        assert_eq!(
            Codec::Zstd.decompress(&input, &mut out),
            Err(Error::Corrupt)
        );
        input[5] -= 1;
        input[4] |= 4;
        assert_eq!(
            Codec::Zstd.decompress(&input, &mut out),
            Err(Error::Corrupt)
        );
    }

    #[test]
    fn impossible_backend_counts_are_corruption() {
        struct Invalid;
        impl Compression for Invalid {
            fn decompress(&self, _: &[u8], _: &mut [u8]) -> Result<Decoded> {
                Ok(Decoded {
                    consumed: usize::MAX,
                    written: usize::MAX,
                })
            }
        }
        let mut codecs = Codecs::default();
        codecs.set(Codec::Zlib, Invalid);
        assert_eq!(
            codecs.decode(Codec::Zlib, b"ab", &mut [0; 8]),
            Err(Error::Corrupt)
        );
    }
}
