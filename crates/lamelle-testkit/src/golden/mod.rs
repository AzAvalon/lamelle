//! The golden corpus: the recorded answers for every synthetic and real slide, kept
//! as hashes, and the means to record it and to check another reader against it.
//!
//! A golden file is one JSON object per slide, in the directory of its build (`pure-rust/`, or
//! `wasm32/` for the browser): the slide and build, the levels, a hash of the properties and
//! their names, the associated images, the ICC profile, the data regions, the region reads of
//! [`reads`] (RGB and RGBA), and the Deep Zoom tiles of every set of [`DZ_SETS`]. Hashes are [`hash`]: `blake3:` and 32 hexadecimal digits. A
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
/// Whether the golden checks write what this build gives in place of the recorded answers
/// (`LAMELLE_GOLDEN_UPDATE=1`): after a change of decoder, the answers are recorded again, and
/// the diff is reviewed.
pub fn updating() -> bool {
    std::env::var_os("LAMELLE_GOLDEN_UPDATE").is_some_and(|v| v == "1")
}

pub use requests::{
    DZ_SETS, DZ_TILES, DzSet, LevelGeom, RANDOM_READS, RANDOM_SIDE, Read, dz_tiles, reads,
};
