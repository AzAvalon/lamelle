//! Switches a read uses while it is tuned. The stable builder does not expose them.
//!
//! Fan-out and where a read decodes default as recorded by the benchmarks. A band
//! holds 128 MiB of decoded chunks by default, so two chunk rows of up to 64 MiB each decode at
//! once; an engine gives the reads half its tile cache instead, between 16 MiB and that.
//! Dropped pixel buffers go back to their pool.

/// Where a `Caller` read decodes when it does not use idle cores ([`Tuning::fan_out`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DecodeOn {
    /// On the calling thread, unless more reads are in progress than the pool has threads:
    /// then the decodes queue on the pool, so no more of them run than there are threads.
    #[default]
    Auto,
    /// Always queue the decodes on the pool.
    Pool,
    /// On the calling thread, which waits for a pool slot, however many reads are in progress.
    /// Pool threads still take chunks of a read while cores are idle: [`Tuning::fan_out`] off
    /// stops that.
    Caller,
}

/// When a read decodes only the part of a chunk it paints, with the codecs that decode a part
/// with the pixels of the whole decode (JPEG tiles, JPEG 2000, JPEG XR, the restart-marker JPEG
/// blocks of NDPI and VMS). What a part does not reach is not checked: the data after its last
/// row in a JPEG, the restart intervals holding no MCU of it, the code-blocks and macroblocks
/// it does not need. A damaged chunk can then succeed as a part where its whole decode fails, and
/// a part of a JPEG tile damaged above it can hold wrong pixels. A part is never cached: a read
/// painting from a chunk the cache holds paints from it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RegionDecode {
    /// Never: every chunk is decoded whole and cached.
    Off,
    /// A chunk of at least [`LARGE_CHUNK_PIXELS`] at the read's resolution, of which the read
    /// paints a quarter or less (a codec's own `RegionWorth` may say otherwise: a restart JPEG
    /// block from 2^15 pixels, half or less), the first time a read needs it, unless the read
    /// is near the last ones of its level, or most of those were near each other (a viewer or a
    /// scan): its part is decoded. A read
    /// that needs it again decodes it whole and caches it. A small read of a large JPEG XR
    /// subblock (a CZI camera tile of 2056 x 2464) decodes the stream tiles under the window
    /// only; the 256 x 256 tiles of JPEG 2000 slides are decoded whole, as a part of one saves
    /// nothing.
    #[default]
    Large,
    /// Every chunk the cache does not hold of which the read paints a part, each time: the
    /// tests' switch, which takes every such read through the part decodes. No window is prepared ahead then.
    Always,
}

/// The size from which [`RegionDecode::Large`] decodes a part of a chunk: 1 Mpx.
pub const LARGE_CHUNK_PIXELS: u64 = 1 << 20;

/// The switches. A benchmark of one of them is the reason a field is here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    /// Decode chunks of one read on several threads while cores are idle: a heavy chunk is a job of
    /// its own, and pool threads share the light chunks of a read with its thread when they are
    /// enough work together.
    pub fan_out: bool,
    /// Where a read decodes when it does not fan out.
    pub decode_on: DecodeOn,
    /// Decoded bytes of one band of a read. A smaller read is one band.
    pub band_bytes: u64,
    /// Dropped pixel buffers go back to their pool.
    pub recycle: bool,
    /// When a read decodes a part of a chunk instead of all of it.
    pub region_decode: RegionDecode,
    /// Prepare the next windows of a scan before they are asked for, where the settings allow it.
    pub look_ahead: bool,
}

impl Default for Tuning {
    fn default() -> Tuning {
        Tuning {
            fan_out: true,
            decode_on: DecodeOn::Auto,
            band_bytes: 128 << 20,
            recycle: true,
            region_decode: RegionDecode::Large,
            look_ahead: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_todays_decode_settings() {
        let tuning = Tuning::default();
        assert!(tuning.fan_out);
        assert_eq!(tuning.decode_on, DecodeOn::Auto);
        assert_eq!(tuning.band_bytes, 128 << 20);
        assert!(tuning.recycle);
        assert_eq!(tuning.region_decode, RegionDecode::Large);
    }
}
