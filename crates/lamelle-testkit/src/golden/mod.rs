//! The golden corpus: the recorded answers for every synthetic and real slide, kept
//! as hashes, and the means to record it and to check another reader against it.
//!
//! A golden file is one JSON object per slide and back-end set: the slide and build, the
//! levels, a hash of the properties and their names, the associated images, the ICC profile,
//! the data regions, the region reads of [`reads`] (RGB and RGBA), and the Deep Zoom tiles of
//! every set of [`DZ_SETS`]. Hashes are [`hash`]: `blake3:` and 32 hexadecimal digits. A
//! failed call records `{"error": kind, "message": text}` in place of its hash.

mod diff;
pub mod json;
mod record;
mod requests;
pub mod table;

pub use diff::{MAX_DIFFS, png_rgb, write_diffs};
pub use record::{
    Build, DzSource, Failure, Header, Mismatch, Outcome, Pixels, RECORDED_AT, Source, StreamHash,
    compare, hash, open_failed, read_file, record, replay, target_cpu, write_file,
};
pub use requests::{
    DZ_SETS, DZ_TILES, DzSet, LevelGeom, RANDOM_READS, RANDOM_SIDE, Read, dz_tiles, reads,
};
