//! Hamamatsu VMS: a key file (`.vms`) naming a grid of baseline JPEGs with restart markers (level
//! 0), a smaller "map" JPEG (a lower level) and an optional `.opt` file of MCU-row offsets. As in
//! OpenSlide, a stored tile is one restart interval (one MCU row of `restart_interval` MCUs); the
//! levels are the JPEG grid and the map, each also decoded at 1/2, 1/4 and 1/8 in the DCT domain.
//!
//! Reads decode blocks of several segments stacked vertically (same column, consecutive MCU rows):
//! their entropy data, restart markers renumbered, is a valid JPEG one segment wide. With 1x1
//! chroma sampling every MCU decodes independently, so pixels are those of per-segment decodes;
//! other samplings decode one segment at a time (fancy upsampling would cross segment edges).
//!
//! VMU (`vmu.rs`, `ngr.rs`) shares the key file: it names two uncompressed NGR images, the
//! image and the map, read in tiles of one NGR column by 64 rows as OpenSlide reads them.

mod keyfile;
mod ngr;
mod open;
mod reader;
mod segments;
#[cfg(test)]
mod tests;
mod vmu;

pub(crate) use open::Vms;
