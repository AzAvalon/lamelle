//! How local files are read.

/// How local files are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LocalOptions {
    /// Map each file read-only, so `try_get` answers every range without a copy. On by default
    /// on 64-bit targets, where the address space is not a limit.
    ///
    /// Turn it off for files that may change while they are open: if another process truncates a
    /// mapped file, a read of the part that is gone ends the whole process (`SIGBUS` on Unix).
    /// Without the map, that read returns an error.
    pub mmap: bool,
}

#[allow(
    clippy::derivable_impls,
    reason = "false on 32-bit targets only, where the impl looks derivable"
)]
impl Default for LocalOptions {
    fn default() -> LocalOptions {
        LocalOptions {
            mmap: cfg!(target_pointer_width = "64"),
        }
    }
}

impl LocalOptions {
    /// Whether local files are mapped ([`LocalOptions::mmap`], which says when not to).
    #[must_use]
    pub fn mmap(mut self, on: bool) -> LocalOptions {
        self.mmap = on;
        self
    }
}
