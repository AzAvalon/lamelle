//! How the files of each format are fetched from a store: one row per profile.

use crate::core::io::ProfileId;

/// Ranges of one batch at most this far apart share a request.
pub(super) const MERGE_GAP: u64 = 32 << 10;

/// The same for iSyntax. A tile is made of many small codeblocks with others between them: random
/// tiles are faster with fewer requests, and the bytes between them cost less than that.
const ISYNTAX_MERGE_GAP: u64 = 64 << 10;

/// How a file is fetched from a store: the size of a readahead chunk, the most bytes fetched
/// ahead of a sequential request, whether reads fetch whole blocks, and their size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Policy {
    /// Size of a readahead chunk (default 512 KiB, at least 4 KiB). With block reads, the chunks
    /// are the blocks, and this is the least a sequential request prefetches.
    pub chunk_bytes: u64,
    /// Most bytes fetched ahead of a sequential request: twice its length, at least a chunk, at
    /// most this (default 2 MiB; 0: no readahead).
    pub max_ahead_bytes: u64,
    /// Reads fetch the aligned blocks (`block_bytes`) holding their bytes, kept in the block
    /// cache for the reads after them, instead of their exact ranges (default false). The tiles
    /// of a region, of the next region of a scan, and of the levels decoded from the same tiles
    /// share blocks: one request serves them all.
    pub block_reads: bool,
    /// Size of the blocks of the block cache for this file (default 1 MiB; a power of two from
    /// 4 KiB to 64 MiB, others are rounded up): the blocks of block reads and of the metadata
    /// reads of every file. Before a file's format is known, its blocks have the size of
    /// [`PolicyTable::unknown`].
    pub block_bytes: u64,
    /// With the disk tier, ranges whose bytes are on disk but not in memory are read as the
    /// blocks holding them, kept in the block cache (default false: their exact ranges). For
    /// files whose tiles are many small ranges that the next tiles read again (NDPI).
    pub disk_blocks: bool,
    /// Ranges of one batch at most this far apart share a request (default 32 KiB; iSyntax 64 KiB).
    pub merge_gap: u64,
}

impl Policy {
    /// Chunks of `chunk_bytes`, at most `max_ahead_bytes` ahead of a sequential request; exact
    /// ranges (no block reads).
    pub(super) const fn new(chunk_bytes: u64, max_ahead_bytes: u64) -> Policy {
        Policy {
            chunk_bytes,
            max_ahead_bytes,
            block_reads: false,
            block_bytes: 1 << 20,
            disk_blocks: false,
            merge_gap: MERGE_GAP,
        }
    }

    /// This policy, with reads fetching whole blocks (`block_reads`) or not.
    pub(super) const fn with_block_reads(mut self, on: bool) -> Policy {
        self.block_reads = on;
        self
    }

    /// This policy, with blocks of `bytes` (`block_bytes`).
    pub(super) const fn with_block_bytes(mut self, bytes: u64) -> Policy {
        self.block_bytes = bytes;
        self
    }

    /// This policy, reading bytes on disk as blocks or not (`disk_blocks`).
    pub(super) const fn with_disk_blocks(mut self, on: bool) -> Policy {
        self.disk_blocks = on;
        self
    }

    /// This policy, with ranges at most `bytes` apart sharing a request (`merge_gap`).
    pub(super) const fn with_merge_gap(mut self, bytes: u64) -> Policy {
        self.merge_gap = bytes;
        self
    }
}

impl Default for Policy {
    fn default() -> Policy {
        Policy::new(512 << 10, 2 << 20)
    }
}

/// The policy of every profile. Every format but iSyntax and VSI reads whole blocks: a block
/// serves the tiles of a region, its neighbours and the next region of a scan. NDPI and VMS have
/// no readahead: their blocks already hold the rows the next tiles need. Blocks are 1 MiB, but
/// 256 KiB for NDPI and MRXS.
pub(super) struct PolicyTable {
    rows: [Policy; ROWS],
}

/// The default row and the twelve formats.
const ROWS: usize = 13;

impl PolicyTable {
    /// The table without the disk tier (`disk` false), or with it. With it, files that read ahead in
    /// blocks prefetch 2 MiB at least and up to 8 MiB ahead, Philips TIFF reads blocks of 256 KiB and
    /// prefetches 4 MiB at least, and VMS reads exact ranges with chunk readahead. Blocks are
    /// `max_block_bytes` at most (0: no cap), rounded down to a power of two: blocks are powers of
    /// two, rounded up.
    pub(super) fn new(disk: bool, max_block_bytes: u64) -> PolicyTable {
        let other = Policy::default();
        let blocks = |least, ahead| Policy::new(least, ahead).with_block_reads(true);
        let (kib, mib) = (1 << 10, 1 << 20);
        let mut rows = [other; ROWS];
        let mut set = |id: ProfileId, p: Policy| rows[usize::from(id.0)] = p;
        set(ProfileId::APERIO, blocks(256 * kib, 8 * mib));
        set(
            ProfileId::NDPI,
            blocks(256 * kib, 0)
                .with_block_bytes(256 * kib)
                .with_disk_blocks(true),
        );
        set(ProfileId::BIF, blocks(2 * mib, 8 * mib));
        set(ProfileId::PHILIPS_TIFF, blocks(mib, 4 * mib));
        set(
            ProfileId::ISYNTAX,
            Policy::new(mib, 4 * mib).with_merge_gap(ISYNTAX_MERGE_GAP),
        );
        set(
            ProfileId::MRXS,
            blocks(2 * mib, 8 * mib).with_block_bytes(256 * kib),
        );
        set(ProfileId::DICOM, blocks(256 * kib, 2 * mib));
        set(ProfileId::GENERIC_TIFF, other.with_block_reads(true));
        set(ProfileId::LEICA, other.with_block_reads(true));
        set(ProfileId::VMS, blocks(256 * kib, 0));
        set(ProfileId::VSI, other);
        set(ProfileId::ZARR, other.with_block_reads(true));
        if disk {
            // Blocks read ahead that leave memory before use are read from disk instead of being
            // fetched again: small steps would only multiply requests. Files read in exact ranges
            // keep the chunks of their format: larger ones overlap the reads on their way. Files
            // that read nothing ahead (NDPI) still do not.
            for p in rows
                .iter_mut()
                .filter(|p| p.block_reads && p.max_ahead_bytes > 0)
            {
                p.chunk_bytes = p.chunk_bytes.max(2 * mib);
                p.max_ahead_bytes = p.max_ahead_bytes.max(8 * mib);
            }
            let mut set = |id: ProfileId, p: Policy| rows[usize::from(id.0)] = p;
            set(
                ProfileId::PHILIPS_TIFF,
                Policy::new(4 * mib, 8 * mib)
                    .with_block_reads(true)
                    .with_block_bytes(256 * kib),
            );
            set(ProfileId::VMS, Policy::new(2 * mib, 8 * mib));
        }
        if max_block_bytes > 0 {
            let cap = 1 << max_block_bytes.ilog2();
            for p in &mut rows {
                p.block_bytes = p.block_bytes.min(cap);
            }
        }
        PolicyTable { rows }
    }

    /// The policy of a file whose format is not known yet.
    pub(super) fn unknown(&self) -> Policy {
        self.get(ProfileId::DEFAULT)
    }

    /// The policy of profile `id`; the default one for a profile the table does not know.
    pub(super) fn get(&self, id: ProfileId) -> Policy {
        self.rows
            .get(usize::from(id.0))
            .copied()
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [(&str, ProfileId); 12] = [
        ("aperio", ProfileId::APERIO),
        ("ndpi", ProfileId::NDPI),
        ("bif", ProfileId::BIF),
        ("philips_tiff", ProfileId::PHILIPS_TIFF),
        ("isyntax", ProfileId::ISYNTAX),
        ("mrxs", ProfileId::MRXS),
        ("dicom", ProfileId::DICOM),
        ("generic_tiff", ProfileId::GENERIC_TIFF),
        ("leica", ProfileId::LEICA),
        ("vms", ProfileId::VMS),
        ("vsi", ProfileId::VSI),
        ("zarr", ProfileId::ZARR),
    ];

    /// The defaults are the values measured per format, and every other format gets the
    /// default policy.
    #[test]
    fn format_profiles() {
        let table = PolicyTable::new(false, 0);
        let (kib, mib) = (1 << 10, 1 << 20);
        let default = table.get(ProfileId::DEFAULT);
        assert_eq!(default, Policy::new(512 * kib, 2 * mib));
        assert_eq!(default.merge_gap, 32 * kib);
        let expected = [
            ("aperio", 256 * kib, 8 * mib),
            ("ndpi", 256 * kib, 0),
            ("bif", 2 * mib, 8 * mib),
            ("philips_tiff", mib, 4 * mib),
            ("isyntax", mib, 4 * mib),
            ("mrxs", 2 * mib, 8 * mib),
            ("dicom", 256 * kib, 2 * mib),
            ("generic_tiff", 512 * kib, 2 * mib),
            ("leica", 512 * kib, 2 * mib),
            ("vms", 256 * kib, 0),
            ("vsi", 512 * kib, 2 * mib),
            ("zarr", 512 * kib, 2 * mib),
        ];
        for ((name, id), (want, chunk, max)) in ALL.iter().zip(expected) {
            assert_eq!(*name, want);
            let block = if matches!(want, "mrxs" | "ndpi") {
                256 * kib
            } else {
                mib
            };
            assert_eq!(
                table.get(*id),
                Policy::new(chunk, max)
                    .with_block_reads(!matches!(want, "vsi" | "isyntax"))
                    .with_block_bytes(block)
                    .with_disk_blocks(want == "ndpi")
                    .with_merge_gap(if want == "isyntax" {
                        64 * kib
                    } else {
                        32 * kib
                    }),
                "{name}"
            );
        }
        assert_eq!(table.get(ProfileId::VSI), default);
        // a profile the table does not know reads as a file of unknown format
        assert_eq!(table.get(ProfileId(13)), default);
        assert_eq!(table.get(ProfileId(u16::MAX)), default);

        // with the disk tier: Philips TIFF with small blocks and a deep least prefetch, VMS
        // without block reads, the others read in blocks with a deeper prefetch
        let dc = PolicyTable::new(true, 0);
        let (philips, vms) = (dc.get(ProfileId::PHILIPS_TIFF), dc.get(ProfileId::VMS));
        assert!(philips.block_reads && !vms.block_reads);
        assert_eq!(
            (philips.block_bytes, philips.chunk_bytes),
            (256 * kib, 4 * mib)
        );
        assert_eq!(vms.max_ahead_bytes, 8 * mib);
        for (name, id) in ALL {
            if !matches!(name, "philips_tiff" | "vms") {
                let mut want = table.get(id);
                if want.block_reads && want.max_ahead_bytes > 0 {
                    want.chunk_bytes = 2 * mib;
                    want.max_ahead_bytes = 8 * mib;
                }
                assert_eq!(dc.get(id), want, "{name}");
            }
        }
        assert_eq!(dc.get(ProfileId::DEFAULT), default);
    }

    /// A cap on the blocks lowers every larger block, the unknown format's too, and leaves the
    /// smaller ones and the rest of each row as they are.
    #[test]
    fn blocks_are_capped() {
        let (kib, table) = (1 << 10, PolicyTable::new(false, 0));
        for disk in [false, true] {
            let (plain, capped) = (PolicyTable::new(disk, 0), PolicyTable::new(disk, 512 * kib));
            for (name, id) in std::iter::once(("default", ProfileId::DEFAULT)).chain(ALL) {
                let p = plain.get(id);
                let want = p.with_block_bytes(p.block_bytes.min(512 * kib));
                assert_eq!(capped.get(id), want, "{name}, disk {disk}");
            }
        }
        let capped = PolicyTable::new(false, 64 * kib);
        assert_eq!(capped.unknown().block_bytes, 64 * kib);
        assert_eq!(capped.get(ProfileId::APERIO).block_bytes, 64 * kib);
        assert_eq!(capped.get(ProfileId::NDPI).block_bytes, 64 * kib);
        assert_eq!(table.unknown(), table.get(ProfileId::DEFAULT));
        // a cap that is not a power of two is rounded down: a 600 KiB cap is 512 KiB blocks,
        // not 600 KiB ones rounded back up to 1 MiB
        let odd = PolicyTable::new(false, 600 * kib);
        assert_eq!(odd.get(ProfileId::APERIO).block_bytes, 512 * kib);
        assert_eq!(odd.get(ProfileId::NDPI).block_bytes, 256 * kib);
    }

    /// The ids of the profiles are the rows of the table, each its own.
    #[test]
    fn every_profile_has_its_row() {
        assert_eq!(ProfileId::DEFAULT, ProfileId(0));
        for (k, (name, id)) in ALL.iter().enumerate() {
            assert_eq!(usize::from(id.0), k + 1, "{name}");
        }
        assert_eq!(ALL.len() + 1, ROWS);
    }
}
