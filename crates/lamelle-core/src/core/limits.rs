//! Safety limits on what a slide may declare: the sizes and counts checked before anything is
//! read or allocated for them.

use super::{
    error::{Error, InvalidRequest, Limit, Result, exceeded},
    size::ByteSize,
};

/// Safety limits on what a slide may declare, checked before the library reads or allocates for
/// it. A slide past one fails to open or to read with [`Error::LimitExceeded`], whatever it holds.
///
/// The defaults ([`Limits::DEFAULT`]) are far above every real slide. A limit may be lowered (a
/// server reading slides it does not trust), or raised for a slide past a default, up to its
/// ceiling ([`Limits::CEILING`]): none can be removed. [`Limits::check`] refuses a value of 0 or
/// above its ceiling, naming the field. A limit set low refuses real slides too: their sizes
/// are in the field docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
    /// Largest output of one read, and largest single read from a file or an object, in bytes
    /// (default 1 GiB, ceiling 4 GiB). Lengths come from the file, and on object stores the
    /// file's length from the server: within the file is not a bound there. Bounds NDPI blocks
    /// (the tiles of one read of a strip) too. Each of the other byte limits is also within
    /// this one.
    pub read_bytes: ByteSize,
    /// Most compressed bytes of one chunk, every format (default 256 MiB, ceiling 1 GiB): real
    /// tiles are KiB to a few MiB, NDPI restart segments up to tens. VMS NGR tiles and iSyntax
    /// codeblocks stay within 64 MiB as well.
    pub tile_bytes: ByteSize,
    /// Most compressed bytes of an image read whole, over all its chunks, and most decoded ones:
    /// an associated image, a DICOM frame of one (default 1 GiB, ceiling 4 GiB).
    pub image_bytes: ByteSize,
    /// Largest image a decoder writes, in pixels (default 2²⁷, 384 MiB of RGB; ceiling 2²⁹): far
    /// above any tile or associated image, and the largest NDPI JPEG without restart markers. A
    /// stream declaring more is refused before anything is allocated: a tile of a few hundred
    /// bytes must not ask for gigabytes. Uncompressed TIFF samples of 16 bits take 6 bytes a
    /// pixel of it.
    ///
    /// The chunks of one read are also bounded together, by this limit and the window asked for,
    /// never by what the file declares: a read holds at most four times this limit and four
    /// times the pixels of its window at once, and decodes at most 32 times this limit and 64
    /// times its window in all. A read that rebuilds tiles a level does not store (Aperio)
    /// decodes at most 512 times this limit, a composed Deep Zoom level 2048 times, an
    /// associated image four times this limit and four times its own pixels. These sums count
    /// the default when this limit is lower, except for rebuilt and composed levels.
    pub decode_pixels: u64,
    /// Most bytes the JPEG 2000 decoder's planes of one codestream take, 4 a sample at full
    /// resolution (default 512 MiB, 3 components of 6688 x 6688; ceiling 2 GiB). Slide tiles and
    /// frames are 240 to 2048 pixels a side (48 MiB). With the feature `avx512`, the decoder also
    /// keeps its code-blocks in memory while they fit; past this limit it decodes again without.
    pub j2k_decoder_bytes: ByteSize,
    /// Most tiles one JPEG 2000 codestream holds (default 4096, ceiling 65536, the decoder's
    /// own bound): slide frames hold one or a few dozen. A few bytes of SIZ can declare 65536
    /// tiles, each set up by the decoder.
    pub j2k_tiles: u64,
    /// The largest text, XML, byte or integer tag read (TIFF descriptions with embedded images
    /// are megabytes) and the largest DICOM ICC profile (13 MiB in GT450 slides) (default 64 MiB,
    /// ceiling 256 MiB).
    pub tag_bytes: ByteSize,
    /// TIFF directory entries kept across every directory and SubIFD of a file (default 2²⁰,
    /// ceiling 2²²). Slides have about 20 a directory and fewer than 100 directories; without a
    /// total, directories that overlap made a 1 MB file hold gigabytes of entries.
    pub tiff_entries: u64,
    /// Bytes of the lazily loaded tables of one slide kept at once (TIFF tile tables: 16 a
    /// tile), and, counted apart, of the tables its open builds, of all its files and levels
    /// together (the places of tiles, their index) (default 1 GiB, ceiling 4 GiB). A slide's
    /// levels hold a few million tiles (a 200 000-pixel level 0 of 256-pixel tiles: 600 000,
    /// 10 MB).
    pub tile_table_bytes: ByteSize,
    /// Most steps one plan holds (default 2²⁰, a 16384 x 16384 region of 16-pixel tiles;
    /// ceiling 2²²). A plan holds tens of bytes a step before reading one: a level of 1-pixel
    /// tiles made a 1 GiB region plan 357 million.
    pub planned_tiles: u64,
    /// Most rounds of table loads one read waits for, derived chunks and regions included
    /// (default 8, ceiling 32). Rounds follow the depth of a format's tables, two or three;
    /// tables that point at each other would loop. A large read is made in bands, and each has as
    /// many rounds.
    pub plan_rounds: u64,
    /// Deepest nesting of derived chunks, a derived chunk made from another (default 16,
    /// ceiling 32). Aperio rebuilds a missing tile from the next finer level, which may be
    /// missing too.
    pub derive_depth: u64,
    /// Most reads one open waits for (default 4096, ceiling 65536). An open reads a few headers
    /// and directories; a DICOM series one file each. A file whose structures point at each
    /// other must not make an open walk forever. Reads of bytes already held (a mapped file, a
    /// warm cache) are free up to 64 for each of these, then count.
    pub open_requests: u64,
}

impl Limits {
    /// The defaults.
    pub const DEFAULT: Limits = Limits {
        read_bytes: ByteSize::gib(1),
        tile_bytes: ByteSize::mib(256),
        image_bytes: ByteSize::gib(1),
        decode_pixels: 1 << 27,
        j2k_decoder_bytes: ByteSize::mib(512),
        j2k_tiles: 4096,
        tag_bytes: ByteSize::mib(64),
        tiff_entries: 1 << 20,
        tile_table_bytes: ByteSize::gib(1),
        planned_tiles: 1 << 20,
        plan_rounds: 8,
        derive_depth: 16,
        open_requests: 4096,
    };

    /// The highest value of each limit: [`Limits::check`] refuses more.
    pub const CEILING: Limits = Limits {
        read_bytes: ByteSize::gib(4),
        tile_bytes: ByteSize::gib(1),
        image_bytes: ByteSize::gib(4),
        decode_pixels: 1 << 29,
        j2k_decoder_bytes: ByteSize::gib(2),
        j2k_tiles: 65536,
        tag_bytes: ByteSize::mib(256),
        tiff_entries: 1 << 22,
        tile_table_bytes: ByteSize::gib(4),
        planned_tiles: 1 << 22,
        plan_rounds: 32,
        derive_depth: 32,
        open_requests: 65536,
    };

    /// Each field with its limit, in declaration order.
    fn fields(&self) -> [(Limit, u64); 13] {
        [
            (Limit::ReadBytes, self.read_bytes.as_bytes()),
            (Limit::TileBytes, self.tile_bytes.as_bytes()),
            (Limit::ImageBytes, self.image_bytes.as_bytes()),
            (Limit::DecodePixels, self.decode_pixels),
            (Limit::J2kDecoderBytes, self.j2k_decoder_bytes.as_bytes()),
            (Limit::J2kTiles, self.j2k_tiles),
            (Limit::TagBytes, self.tag_bytes.as_bytes()),
            (Limit::TiffEntries, self.tiff_entries),
            (Limit::TileTableBytes, self.tile_table_bytes.as_bytes()),
            (Limit::PlannedTiles, self.planned_tiles),
            (Limit::PlanRounds, self.plan_rounds),
            (Limit::DeriveDepth, self.derive_depth),
            (Limit::OpenRequests, self.open_requests),
        ]
    }

    /// Every field's value, in declaration order: what a slide's identity holds of its limits.
    pub(crate) fn values(&self) -> [u64; 13] {
        self.fields().map(|(_, v)| v)
    }

    /// The value of `limit`; `None` for [`Limit::AddressSpace`], which is not a field.
    pub(crate) fn get(&self, limit: Limit) -> Option<u64> {
        self.fields()
            .into_iter()
            .find(|&(l, _)| l == limit)
            .map(|(_, v)| v)
    }

    /// `Ok` when `value` is within `limit`, else [`Error::LimitExceeded`]: the check before an
    /// allocation or a loop sized by the file.
    #[inline]
    pub(crate) fn within(&self, limit: Limit, value: u64) -> Result<()> {
        let max = self.get(limit).unwrap_or(u64::MAX);
        if value > max {
            return Err(exceeded(limit, value, max));
        }
        Ok(())
    }

    /// The lower of the two values of each field: limits of one slide tightened by its open
    /// options, never loosened.
    pub fn tightened(&self, by: &Limits) -> Limits {
        Limits {
            read_bytes: self.read_bytes.min(by.read_bytes),
            tile_bytes: self.tile_bytes.min(by.tile_bytes),
            image_bytes: self.image_bytes.min(by.image_bytes),
            decode_pixels: self.decode_pixels.min(by.decode_pixels),
            j2k_decoder_bytes: self.j2k_decoder_bytes.min(by.j2k_decoder_bytes),
            j2k_tiles: self.j2k_tiles.min(by.j2k_tiles),
            tag_bytes: self.tag_bytes.min(by.tag_bytes),
            tiff_entries: self.tiff_entries.min(by.tiff_entries),
            tile_table_bytes: self.tile_table_bytes.min(by.tile_table_bytes),
            planned_tiles: self.planned_tiles.min(by.planned_tiles),
            plan_rounds: self.plan_rounds.min(by.plan_rounds),
            derive_depth: self.derive_depth.min(by.derive_depth),
            open_requests: self.open_requests.min(by.open_requests),
        }
    }

    /// The first limit at 0 or above its ceiling, as [`InvalidRequest::Settings`] naming it.
    pub fn check(&self) -> Result<()> {
        let ceiling = Limits::CEILING.fields();
        match self
            .fields()
            .into_iter()
            .zip(ceiling)
            .find(|&((_, v), (_, max))| v == 0 || v > max)
        {
            None => Ok(()),
            Some(((limit, v), (_, max))) => Err(Error::InvalidRequest(InvalidRequest::Settings(
                format!(
                    "limits.{} is {v}: it must be 1 to {max} (its ceiling)",
                    limit.name()
                )
                .into(),
            ))),
        }
    }
}

impl Default for Limits {
    fn default() -> Limits {
        Limits::DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_former_constants() {
        let d = Limits::default();
        assert_eq!(d, Limits::DEFAULT);
        assert_eq!(d.read_bytes, ByteSize::gib(1));
        assert_eq!(d.tile_bytes, ByteSize::mib(256));
        assert_eq!(d.image_bytes, ByteSize::gib(1));
        assert_eq!(d.decode_pixels, 1 << 27);
        assert_eq!(d.j2k_decoder_bytes, ByteSize::mib(512));
        assert_eq!(d.j2k_tiles, 4096);
        assert_eq!(d.tag_bytes, ByteSize::mib(64));
        assert_eq!(d.tiff_entries, 1 << 20);
        assert_eq!(d.tile_table_bytes, ByteSize::gib(1));
        assert_eq!(d.planned_tiles, 1 << 20);
        assert_eq!(d.plan_rounds, 8);
        assert_eq!(d.derive_depth, 16);
        assert_eq!(d.open_requests, 4096);
    }

    /// The ceilings of each limit.
    #[test]
    fn ceilings_are_the_specified_ones() {
        let c = Limits::CEILING;
        assert_eq!(
            c.fields().map(|f| f.1),
            [
                4 << 30,
                1 << 30,
                4 << 30,
                1 << 29,
                2 << 30,
                65536,
                256 << 20,
                1 << 22,
                4 << 30,
                1 << 22,
                32,
                32,
                65536
            ]
        );
    }

    #[test]
    fn the_defaults_and_the_ceilings_are_valid() {
        assert!(Limits::DEFAULT.check().is_ok());
        assert!(Limits::CEILING.check().is_ok());
        for ((_, d), (_, c)) in Limits::DEFAULT
            .fields()
            .into_iter()
            .zip(Limits::CEILING.fields())
        {
            assert!(d <= c);
        }
    }

    /// Sets each field to a raw value, byte fields as that many bytes.
    const FIELDS: [fn(&mut Limits, u64); 13] = [
        |l, v| l.read_bytes = ByteSize::bytes(v),
        |l, v| l.tile_bytes = ByteSize::bytes(v),
        |l, v| l.image_bytes = ByteSize::bytes(v),
        |l, v| l.decode_pixels = v,
        |l, v| l.j2k_decoder_bytes = ByteSize::bytes(v),
        |l, v| l.j2k_tiles = v,
        |l, v| l.tag_bytes = ByteSize::bytes(v),
        |l, v| l.tiff_entries = v,
        |l, v| l.tile_table_bytes = ByteSize::bytes(v),
        |l, v| l.planned_tiles = v,
        |l, v| l.plan_rounds = v,
        |l, v| l.derive_depth = v,
        |l, v| l.open_requests = v,
    ];

    fn message(r: Result<()>) -> String {
        match r {
            Err(Error::InvalidRequest(InvalidRequest::Settings(m))) => m.into_owned(),
            other => panic!("{other:?}"),
        }
    }

    #[rstest::rstest]
    fn one_and_the_ceiling_are_accepted(
        #[values(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12)] field: usize,
        #[values(1, 2)] value: u64,
    ) {
        let (limit, max) = Limits::CEILING.fields()[field];
        let mut l = Limits::default();
        FIELDS[field](&mut l, if value == 1 { 1 } else { max });
        assert!(l.check().is_ok(), "{limit:?} at {value}");
    }

    /// 0, one past the ceiling and `u64::MAX`, for each field: the message names it, its value
    /// and its ceiling.
    #[rstest::rstest]
    fn zero_and_past_the_ceiling_are_refused(
        #[values(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12)] field: usize,
        #[values(0, 1, 2)] bad: usize,
    ) {
        let (limit, max) = Limits::CEILING.fields()[field];
        let v = [0, max + 1, u64::MAX][bad];
        let mut l = Limits::default();
        FIELDS[field](&mut l, v);
        assert_eq!(
            message(l.check()),
            format!(
                "limits.{} is {v}: it must be 1 to {max} (its ceiling)",
                limit.name()
            )
        );
    }

    #[rstest::rstest]
    #[case::read_bytes(0, "limits.read_bytes is 0: it must be 1 to 4294967296 (its ceiling)")]
    #[case::decode_pixels(
        3,
        "limits.decode_pixels is 0: it must be 1 to 536870912 (its ceiling)"
    )]
    #[case::planned_tiles(9, "limits.planned_tiles is 0: it must be 1 to 4194304 (its ceiling)")]
    #[case::open_requests(12, "limits.open_requests is 0: it must be 1 to 65536 (its ceiling)")]
    fn messages_spell_the_ceiling(#[case] field: usize, #[case] want: &str) {
        let mut l = Limits::default();
        FIELDS[field](&mut l, 0);
        assert_eq!(message(l.check()), want);
    }

    /// With several fields out of range, the first in declaration order is named.
    #[rstest::rstest]
    #[case::first_and_last(&[0, 12], "read_bytes")]
    #[case::last_two(&[11, 12], "derive_depth")]
    #[case::all(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12], "read_bytes")]
    #[case::middle(&[5, 3], "decode_pixels")]
    fn the_first_bad_field_is_named(#[case] bad: &[usize], #[case] name: &str) {
        let mut l = Limits::default();
        for &f in bad {
            FIELDS[f](&mut l, 0);
        }
        let msg = message(l.check());
        assert!(msg.starts_with(&format!("limits.{name} is 0:")), "{msg}");
    }

    #[test]
    fn fields_are_in_declaration_order() {
        let names: Vec<&str> = Limits::DEFAULT
            .fields()
            .iter()
            .map(|f| f.0.name())
            .collect();
        assert_eq!(
            names,
            [
                "read_bytes",
                "tile_bytes",
                "image_bytes",
                "decode_pixels",
                "j2k_decoder_bytes",
                "j2k_tiles",
                "tag_bytes",
                "tiff_entries",
                "tile_table_bytes",
                "planned_tiles",
                "plan_rounds",
                "derive_depth",
                "open_requests"
            ]
        );
        for (i, f) in FIELDS.iter().enumerate() {
            let mut l = Limits::DEFAULT;
            f(&mut l, 12345);
            assert_eq!(l.fields()[i].1, 12345, "{}", names[i]);
            assert_eq!(l.get(l.fields()[i].0), Some(12345));
        }
        assert_eq!(Limits::DEFAULT.get(Limit::AddressSpace), None);
    }

    /// A value at the limit passes, one past it is refused with the limit and both values.
    #[rstest::rstest]
    fn within_is_inclusive(#[values(0, 4, 8, 11)] field: usize) {
        let l = Limits::DEFAULT;
        let (limit, max) = l.fields()[field];
        assert!(l.within(limit, 0).is_ok());
        assert!(l.within(limit, max).is_ok());
        for v in [max + 1, u64::MAX] {
            match l.within(limit, v) {
                Err(Error::LimitExceeded {
                    limit: got,
                    value,
                    max: m,
                }) => assert_eq!((got, value, m), (limit, v, max)),
                other => panic!("{other:?}"),
            }
        }
        // the address space is not a field: nothing passes it here
        assert!(l.within(Limit::AddressSpace, u64::MAX).is_ok());
    }

    /// Tightening takes the lower value of each field, so a slide's limits never pass the
    /// engine's.
    #[test]
    fn tightening_never_loosens() {
        let mut low = Limits::DEFAULT;
        low.tile_bytes = ByteSize::mib(1);
        low.open_requests = 10;
        let mut high = Limits::CEILING;
        high.plan_rounds = 2;
        let t = high.tightened(&low);
        assert_eq!(t, low.tightened(&high));
        for (((_, a), (_, b)), (_, got)) in
            high.fields().into_iter().zip(low.fields()).zip(t.fields())
        {
            assert_eq!(got, a.min(b));
        }
        assert_eq!(
            (t.tile_bytes, t.open_requests, t.plan_rounds),
            (ByteSize::mib(1), 10, 2)
        );
    }
}
