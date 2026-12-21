use crate::config::Limits;

/// How one slide is opened. Each option left unset keeps the engine's setting; the default
/// overrides nothing.
///
/// ```
/// use lamelle::{OpenOptions, config::Limits};
///
/// let options = OpenOptions::builder().limits(Limits::default()).mmap(false).build();
/// assert_eq!(options.mmap(), Some(false));
/// assert_eq!(OpenOptions::default().limits(), None);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct OpenOptions(pub(crate) lamelle_core::OpenOptions);

#[bon::bon]
impl OpenOptions {
    /// Choose the options of one open. Both are optional.
    #[builder(derive(Clone, Debug), state_mod(vis = "pub"))]
    pub fn new(
        /// Limits of this slide: the engine's, each field lowered to the value given here. A
        /// limit is never raised past the engine's.
        limits: Option<Limits>,
        /// Map a local slide's files (`true`) or read them with `pread` (`false`), whatever
        /// the engine's local options say.
        mmap: Option<bool>,
    ) -> Self {
        let mut options = lamelle_core::OpenOptions::default();
        if let Some(limits) = limits {
            options = options.with_limits(limits);
        }
        if let Some(on) = mmap {
            options = options.with_mmap(on);
        }
        Self(options)
    }

    /// The limits given to this open; `None` keeps the engine's.
    #[must_use]
    pub fn limits(self) -> Option<Limits> {
        self.0.limits()
    }

    /// Whether this open maps local files; `None` keeps the engine's local options.
    #[must_use]
    pub fn mmap(self) -> Option<bool> {
        self.0.mmap()
    }
}
