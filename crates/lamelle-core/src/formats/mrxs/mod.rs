//! 3DHISTECH MIRAX: `Slidedat.ini` + `Index.dat` + data files. Stored images are camera photos
//! (or pieces of them) placed at measured positions; they overlap. Geometry follows OpenSlide
//! (level sizes, positions, which tiles exist, bottom-right tile on top). Tiles are placed at the
//! nearest whole pixel and copied; a stored image is decoded once for all of its pieces.

mod ini;
mod open;
mod reader;
#[cfg(test)]
mod tests;

pub(crate) use open::Mirax;
