//! Options of one open.

use crate::core::limits::Limits;

/// How one slide is opened. Each option left unset keeps the engine's setting.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenOptions {
    pub(super) limits: Option<Limits>,
    pub(super) mmap: Option<bool>,
}

impl OpenOptions {
    /// Limits of this slide: the engine's, each field lowered to the value given here. A limit
    /// is never raised past the engine's.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> OpenOptions {
        self.limits = Some(limits);
        self
    }

    /// Map a local slide's files (on) or read them with `pread` (off), whatever the engine's
    /// local options say.
    #[must_use]
    pub fn with_mmap(mut self, on: bool) -> OpenOptions {
        self.mmap = Some(on);
        self
    }

    /// The limits given with [`with_limits`](Self::with_limits); `None` keeps the engine's.
    #[must_use]
    pub fn limits(self) -> Option<Limits> {
        self.limits
    }

    /// The mapping choice given with [`with_mmap`](Self::with_mmap); `None` keeps the engine's.
    #[must_use]
    pub fn mmap(self) -> Option<bool> {
        self.mmap
    }
}
