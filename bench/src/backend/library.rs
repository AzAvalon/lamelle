//! The libraries compared, and the [`Backend`] interface each implements.

use crate::scan::{LevelInfo, Region};

/// The libraries compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Library {
    /// The library (`crates/lamelle`).
    Lamelle,
    OpenSlide,
    /// fastslide through its C API (bench feature `fastslide`): a reference beside OpenSlide,
    /// named only (`--lib fastslide`, `--libs ...,fastslide`), never in [`Library::ALL`].
    #[cfg(feature = "fastslide")]
    FastSlide,
}

impl Library {
    /// The libraries a default run compares (in the bucket, lamelle alone: OpenSlide reads
    /// local files only).
    pub const ALL: [Library; 2] = [Library::Lamelle, Library::OpenSlide];

    pub fn name(self) -> &'static str {
        match self {
            Library::Lamelle => "lamelle",
            Library::OpenSlide => "openslide",
            #[cfg(feature = "fastslide")]
            Library::FastSlide => "fastslide",
        }
    }

    pub fn from_name(name: &str) -> Option<Library> {
        [
            Library::Lamelle,
            Library::OpenSlide,
            #[cfg(feature = "fastslide")]
            Library::FastSlide,
        ]
        .into_iter()
        .find(|l| l.name() == name)
    }

    /// Loads the library if this program does not start with it (fastslide), or says why it cannot.
    pub fn load(self) -> Result<(), String> {
        #[cfg(feature = "fastslide")]
        if self == Library::FastSlide {
            return super::fastslide::load();
        }
        Ok(())
    }

    /// Version of the library loaded in this process.
    pub fn version(self) -> String {
        match self {
            // the commit the benchmark was built from (`LAMELLE_BENCH_GIT` at build time)
            Library::Lamelle => option_env!("LAMELLE_BENCH_GIT")
                .unwrap_or("this repository")
                .into(),
            Library::OpenSlide => openslide_rs::OpenSlide::version().unwrap_or_default(),
            #[cfg(feature = "fastslide")]
            Library::FastSlide => super::fastslide::version(),
        }
    }
}

/// An open slide of one library.
pub trait Backend: Send + Sync {
    fn library(&self) -> Library;
    /// Levels, finest first.
    fn levels(&self) -> Vec<LevelInfo>;
    /// Microns per level-0 pixel (x), when the slide says.
    fn mpp(&self) -> Option<f64>;
    /// Reads `r` in the library's native output; returns the bytes produced, or the library's
    /// error.
    fn try_read(&self, r: &Region) -> Result<usize, String>;
    /// Reads `r` in the library's native output (benchmarks); returns the bytes produced.
    fn read(&self, r: &Region) -> usize {
        self.try_read(r)
            .unwrap_or_else(|e| panic!("{} read: {e}", self.library().name()))
    }
    /// Reads `r` as packed RGB, areas without data in the slide's background colour; or the
    /// library's error.
    fn try_read_rgb(&self, r: &Region) -> Result<Vec<u8>, String>;
    /// [`Backend::try_read_rgb`], panicking on an error (parity tests).
    fn read_rgb(&self, r: &Region) -> Vec<u8> {
        self.try_read_rgb(r)
            .unwrap_or_else(|e| panic!("{} read: {e}", self.library().name()))
    }
    /// lamelle's slide, for benchmarks of its async API.
    fn as_lamelle(&self) -> Option<&lamelle::Slide> {
        None
    }
}
