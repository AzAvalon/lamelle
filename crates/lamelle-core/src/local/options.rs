//! How local files are read.

/// How local files are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LocalOptions {
    /// Map each file read-only, so `try_get` answers every range without a copy. On by default
    /// on 64-bit targets, where the address space is not a limit.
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
    /// Whether local files are mapped.
    #[must_use]
    pub fn mmap(mut self, on: bool) -> LocalOptions {
        self.mmap = on;
        self
    }
}
