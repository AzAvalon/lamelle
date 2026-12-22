//! Files the application reads for the library, synchronously: a [`ReadAt`] seen as a
//! [`Blob`].

use std::{future::ready, ops::Range, sync::Arc};

use bytes::Bytes;

use super::{Access, Blob, BoxFut, Version};
use crate::core::{
    cursor::to_usize,
    error::{Corrupt, CorruptKind, Error, Result},
};

/// A file whose bytes the application reads for the library: positional reads, from any thread
/// (each read is independent: no cursor). Wrap it in a [`ReadAtBlob`] to open it, alone or in
/// a [`MemDir`](super::MemDir).
pub trait ReadAt: Send + Sync {
    /// The file's length in bytes.
    fn len(&self) -> u64;

    /// Whether the file is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fills `buf` with the bytes at `offset`. The range is inside the file: an error (or a
    /// short read reported as `UnexpectedEof`) fails the read that asked for it.
    ///
    /// # Errors
    ///
    /// The bytes cannot be read.
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()>;
}

/// A [`ReadAt`] as a blob. Its reads run on the thread that asks for them and block it: an
/// async read of such a slide blocks its task while the reader works. It has no version, so
/// each open of it is a slide of its own.
///
/// ```
/// use std::sync::Arc;
///
/// struct Zeros;
/// impl lamelle_core::ReadAt for Zeros {
///     fn len(&self) -> u64 {
///         1024
///     }
///     fn read_exact_at(&self, buf: &mut [u8], _offset: u64) -> std::io::Result<()> {
///         buf.fill(0);
///         Ok(())
///     }
/// }
///
/// let blob = Arc::new(lamelle_core::ReadAtBlob::new(Zeros));
/// let opened = lamelle_core::Slide::open(lamelle_core::Location::Blob(blob));
/// assert!(matches!(opened, Err(lamelle_core::Error::UnknownFormat { .. })));
/// ```
#[derive(Clone)]
pub struct ReadAtBlob {
    reader: Arc<dyn ReadAt>,
}

impl std::fmt::Debug for ReadAtBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadAtBlob")
            .field("len", &self.reader.len())
            .finish()
    }
}

impl ReadAtBlob {
    /// A blob whose bytes `reader` gives.
    pub fn new(reader: impl ReadAt + 'static) -> ReadAtBlob {
        ReadAtBlob {
            reader: Arc::new(reader),
        }
    }

    /// A blob of a reader already shared.
    #[must_use]
    pub fn shared(reader: Arc<dyn ReadAt>) -> ReadAtBlob {
        ReadAtBlob { reader }
    }

    /// The bytes of `range`, read from the reader.
    fn read(&self, range: &Range<u64>) -> Result<Bytes> {
        let len = self.reader.len();
        if range.start > range.end || range.end > len {
            return Err(Error::Corrupt(Corrupt::new(
                CorruptKind::OutOfRange,
                format!(
                    "range {}..{} outside a file of {len} bytes",
                    range.start, range.end
                ),
            )));
        }
        // the range is inside the file, and the library sized it under its limits
        let n = to_usize(range.end - range.start)?;
        let mut buf = vec![0; n];
        self.reader
            .read_exact_at(&mut buf, range.start)
            .map_err(Error::Io)?;
        Ok(Bytes::from(buf))
    }
}

impl Blob for ReadAtBlob {
    fn len(&self) -> u64 {
        self.reader.len()
    }

    fn version(&self) -> Option<Version> {
        None
    }

    /// `None`: a read of the reader is a call into the application, made by `get`.
    fn try_get(&self, _range: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(ready(ranges.iter().map(|r| self.read(r)).collect()))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Poll, Waker},
    };

    use super::*;
    use crate::core::io::read;

    fn now<F: Future>(f: F) -> F::Output {
        match pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("the future waited"),
        }
    }

    /// Bytes in memory as a reader.
    struct Mem(&'static [u8]);
    impl ReadAt for Mem {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
            let src = usize::try_from(offset)
                .ok()
                .and_then(|o| self.0.get(o..)?.get(..buf.len()))
                .ok_or(std::io::ErrorKind::UnexpectedEof)?;
            buf.copy_from_slice(src);
            Ok(())
        }
    }

    #[test]
    fn readers_answer_ranges_inside_them() {
        let b = ReadAtBlob::new(Mem(b"hello world"));
        assert_eq!(b.len(), 11);
        assert_eq!(b.version(), None);
        assert_eq!(b.try_get(0..5), None);
        let got = now(b.get(&[0..5, 6..11, 3..3], Access::Tiles)).unwrap();
        assert_eq!(got, ["hello", "world", ""]);
        assert_eq!(now(read(&b, 6..11, Access::Metadata)).unwrap(), "world");
    }

    /// A range past the length the reader claims is refused before anything is allocated or
    /// read: the reader is never called.
    #[test]
    fn ranges_past_the_claimed_length_are_refused_unread() {
        struct Huge(AtomicUsize);
        impl ReadAt for Huge {
            fn len(&self) -> u64 {
                16
            }
            fn read_exact_at(&self, _: &mut [u8], _: u64) -> std::io::Result<()> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }
        let r = Arc::new(Huge(AtomicUsize::new(0)));
        let b = ReadAtBlob::shared(r.clone());
        let reversed = Range { start: 8, end: 4 };
        for range in [0..17, 16..u64::MAX, reversed] {
            match now(b.get(std::slice::from_ref(&range), Access::Tiles)) {
                Err(Error::Corrupt(c)) => assert_eq!(c.what, CorruptKind::OutOfRange),
                other => panic!("{range:?}: {other:?}"),
            }
        }
        assert_eq!(r.0.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn reader_errors_fail_the_read() {
        struct Broken;
        impl ReadAt for Broken {
            fn len(&self) -> u64 {
                8
            }
            fn read_exact_at(&self, _: &mut [u8], _: u64) -> std::io::Result<()> {
                Err(std::io::ErrorKind::UnexpectedEof.into())
            }
        }
        let b = ReadAtBlob::new(Broken);
        assert!(matches!(
            now(b.get(std::slice::from_ref(&(0..4)), Access::Tiles)),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));
    }
}
