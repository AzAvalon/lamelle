//! Switches a read uses while it is tuned. The stable builder does not expose them.
//!
//! Fan-out and where a read decodes default as recorded by the benchmarks. A band
//! holds 128 MiB of decoded chunks, so two chunk rows of up to 64 MiB each decode at once.
//! Dropped pixel buffers go back to their pool.

/// Where a `Caller` read decodes when it is not fanning heavy chunks out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DecodeOn {
    /// On the calling thread, unless more reads are in progress than the pool has threads:
    /// then the decodes queue on the pool, so no more of them run than there are threads.
    #[default]
    Auto,
    /// Always queue the decodes on the pool.
    Pool,
    /// Always on the calling thread, which waits for a pool slot.
    Caller,
}

/// The switches. A benchmark of one of them is the reason a field is here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    /// Fan heavy chunks out to the pool while fewer reads are in progress than it has threads.
    pub fan_out: bool,
    /// Where a read decodes when it does not fan out.
    pub decode_on: DecodeOn,
    /// Decoded bytes of one band of a read. A smaller read is one band.
    pub band_bytes: u64,
    /// Dropped pixel buffers go back to their pool.
    pub recycle: bool,
}

impl Default for Tuning {
    fn default() -> Tuning {
        Tuning {
            fan_out: true,
            decode_on: DecodeOn::Auto,
            band_bytes: 128 << 20,
            recycle: true,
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
    }
}
