//! Positional reads of a cache file, without waiting for the disk when asked (FFI), and
//! positional writes.

use std::fs::File;

/// The `len` bytes at `offset` (a short file is an error). With `nowait`, only if every byte is
/// in the page cache: `Ok(None)` when some are only on disk (nothing waited for them), and an
/// error where such a read cannot be made (a kernel without `preadv2`, a sandbox that refuses
/// it), which says nothing of a read that waits.
///
/// `preadv2` / `pread` write the spare capacity of a new buffer, its length set to what they
/// wrote: no zeroing of bytes about to be read (the reads of a disk-cache hit).
#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "FFI: preadv2, pread")]
pub(super) fn read_file(
    file: &File,
    len: usize,
    offset: u64,
    nowait: bool,
) -> std::io::Result<Option<Vec<u8>>> {
    use std::{
        io::{Error, ErrorKind},
        os::fd::AsRawFd,
    };
    // 64-bit file positions on every target: glibc's `off_t` is 32 bits on 32-bit targets, so
    // its `*64` calls; musl's `off_t` is always 64 bits. The writes (`write_all_at`) are 64-bit
    // too: a cached byte past 2 GiB reads back.
    #[cfg(not(target_env = "gnu"))]
    use libc::{off_t as Off, pread, preadv2};
    #[cfg(target_env = "gnu")]
    use libc::{off64_t as Off, pread64 as pread, preadv64v2 as preadv2};
    let mut buf: Vec<u8> = Vec::with_capacity(len);
    while buf.len() < len {
        // a position past `i64::MAX` is no file's: an error, never a read at a wrapped position
        let Some(Ok(at)) = offset.checked_add(buf.len() as u64).map(Off::try_from) else {
            return Err(ErrorKind::InvalidInput.into());
        };
        let left = len - buf.len();
        let spare = &mut buf.spare_capacity_mut()[..left];
        let (dst, want) = (spare.as_mut_ptr().cast::<libc::c_void>(), spare.len());
        let n = if nowait {
            let iov = libc::iovec {
                iov_base: dst,
                iov_len: want,
            };
            // SAFETY: one iovec over the spare capacity, valid for its length; the descriptor
            // is open
            unsafe { preadv2(file.as_raw_fd(), &raw const iov, 1, at, libc::RWF_NOWAIT) }
        } else {
            // SAFETY: the spare capacity is valid for `want` bytes; the descriptor is open
            unsafe { pread(file.as_raw_fd(), dst, want, at) }
        };
        match n {
            0 if nowait => return Ok(None),
            0 => return Err(ErrorKind::UnexpectedEof.into()),
            n if n > 0 => {
                // positive: the bytes the call wrote, at most `want`
                let n = n.unsigned_abs();
                // SAFETY: the call wrote the first `n` (at most `want`) bytes of the spare
                // capacity
                unsafe { buf.set_len(buf.len() + n) };
                // short: the rest is not in memory (or past the end: the blocking read tells)
                if nowait && n < want {
                    return Ok(None);
                }
            }
            _ => {
                let e = Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::EINTR) => {}
                    // not in memory, or a filesystem without RWF_NOWAIT
                    Some(libc::EAGAIN) | Some(libc::EOPNOTSUPP) | Some(libc::EINVAL) if nowait => {
                        return Ok(None);
                    }
                    _ => return Err(e),
                }
            }
        }
    }
    Ok(Some(buf))
}

/// Elsewhere every read may wait: the blocking thread reads it.
#[cfg(not(target_os = "linux"))]
pub(super) fn read_file(
    file: &File,
    len: usize,
    offset: u64,
    nowait: bool,
) -> std::io::Result<Option<Vec<u8>>> {
    if nowait {
        return Ok(None);
    }
    let mut buf = vec![0; len];
    read_exact_at(file, &mut buf, offset)?;
    Ok(Some(buf))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

/// Windows' positional read may return fewer bytes: read until `buf` is full.
#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset = offset
                    .checked_add(n as u64)
                    .ok_or(std::io::ErrorKind::InvalidInput)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes all of `buf` at `offset` (64-bit positions on every target).
#[cfg(unix)]
pub(super) fn write_all_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

/// Windows' positional write may write fewer bytes: write until `buf` is written.
#[cfg(windows)]
pub(super) fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                offset = offset
                    .checked_add(n as u64)
                    .ok_or(std::io::ErrorKind::InvalidInput)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    /// Bytes read back at their offset, blocking or not (a file just written is in the page
    /// cache, or the read without waiting says so); past the end, an error or no bytes.
    #[test]
    fn reads_at_an_offset() {
        let path = std::env::temp_dir().join(format!("lamelle-unit-pread-{}", std::process::id()));
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        File::create(&path).unwrap().write_all(&data).unwrap();
        let f = File::open(&path).unwrap();
        assert_eq!(
            read_file(&f, 100, 9_000, false).unwrap().unwrap(),
            &data[9_000..9_100]
        );
        if let Some(b) = read_file(&f, 100, 9_000, true).unwrap() {
            assert_eq!(b, &data[9_000..9_100]);
        }
        assert!(read_file(&f, 100, 9_950, false).is_err(), "short");
        assert!(matches!(read_file(&f, 100, 9_950, true), Ok(None) | Err(_)));
        assert!(
            read_file(&f, 1, u64::MAX, false).is_err(),
            "no such position"
        );
        std::fs::remove_file(&path).unwrap();
    }
}
