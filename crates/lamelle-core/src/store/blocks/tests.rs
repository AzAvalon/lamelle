use std::sync::Arc;

use bytes::Bytes;
use quick_cache::Weighter;
use rstest::rstest;

use super::{
    cache::{Block, BlockWeight},
    *,
};

use crate::{
    core::{limits::Limits, size::ByteSize},
    store::{
        StoreOptions,
        mem::{Inline, Rig, pattern},
    },
};
const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;

/// Block sizes: a power of two from 4 KiB to 64 MiB, others rounded up.
#[rstest]
#[case::zero(0, 4 << 10)]
#[case::one(1, 4 << 10)]
#[case::the_least(4 << 10, 4 << 10)]
#[case::one_past_the_least((4 << 10) + 1, 8 << 10)]
#[case::not_a_power(3 << 20, 4 << 20)]
#[case::the_default(1 << 20, 1 << 20)]
#[case::rounded_up_to_the_most((48 << 20) + 1, 64 << 20)]
#[case::the_most(64 << 20, 64 << 20)]
#[case::past_the_most((64 << 20) + 1, 64 << 20)]
#[case::largest(u64::MAX, 64 << 20)]
fn block_sizes(#[case] bytes: u64, #[case] block: u64) {
    let p = Policy::default().with_block_bytes(bytes);
    assert_eq!(block_size(&p), block);
}

/// The key of a version's blocks holds the block size: blocks of two sizes of one version
/// never share a key, nor blocks of two versions.
#[rstest]
#[case::smallest_blocks(1, 4 << 10, 76)]
#[case::largest_blocks(0, 64 << 20, 26)]
#[case::default_blocks(3, 1 << 20, (3 << 6) | 20)]
fn block_keys(#[case] id: u64, #[case] block: u64, #[case] key: u64) {
    assert_eq!(block_key(id, block), key);
}

#[test]
fn block_keys_are_distinct_per_version_and_size() {
    let sizes: Vec<u64> = (12..=26).map(|s| 1u64 << s).collect();
    let mut keys = std::collections::HashSet::new();
    for id in 0..64u64 {
        for &b in &sizes {
            assert!(keys.insert(block_key(id, b)), "{id} {b}");
        }
    }
}

/// A block's weight in the cache: its bytes and 32 for its entry.
#[rstest]
#[case::empty(0, 32)]
#[case::one_byte(1, 33)]
#[case::a_block(1 << 20, (1 << 20) + 32)]
fn block_weights(#[case] len: usize, #[case] weight: u64) {
    let block = Block {
        bytes: Bytes::from(vec![0; len]),
        ahead: None,
    };
    assert_eq!(BlockWeight.weight(&(0, 0), &block), weight);
}

/// A whole object from its cached blocks: all there with the object's length, or none.
#[test]
fn whole_objects_from_their_blocks() {
    let cache = BlockCache::new(1 << 20);
    let id = 7;
    let block = 4096u64;
    let whole = |len: u64| cache.range(id, block, len, &(0..len));
    let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    let b = Bytes::from(data.clone());
    assert_eq!(whole(10_000), None, "nothing cached");
    cache.insert(id, 0, b.slice(0..4096));
    cache.insert(id, 2, b.slice(8192..10_000));
    assert_eq!(whole(10_000), None, "the middle block missing");
    cache.insert(id, 1, b.slice(4096..8192));
    assert_eq!(whole(10_000).as_deref(), Some(&data[..]));
    // another length than the blocks hold
    assert_eq!(whole(10_001), None);
    assert_eq!(whole(9_999), None);
    // a single block must hold the whole length
    cache.remove(id, 1);
    cache.remove(id, 2);
    assert_eq!(whole(4096).as_deref(), Some(&data[..4096]));
    assert_eq!(whole(4000), None);
    assert_eq!(whole(0).as_deref(), Some(&[][..]));
}

/// Any range of an object from its cached blocks: a slice of one block, a copy across
/// blocks, nothing when a block is missing or the range is not one of the object.
#[rstest]
#[case::inside_one(100..200, true)]
#[case::a_whole_block(4096..8192, true)]
#[case::across_two(4000..4200, true)]
#[case::across_all(1..9_999, true)]
#[case::the_end(9_990..10_000, true)]
#[case::empty(500..500, true)]
#[case::empty_at_the_end(10_000..10_000, true)]
#[case::past_the_end(9_990..10_001, false)]
#[case::inverted(Range { start: 20, end: 10 }, false)]
#[case::far(u64::MAX - 1..u64::MAX, false)]
fn ranges_from_cached_blocks(#[case] r: Range<u64>, #[case] there: bool) {
    let cache = BlockCache::new(1 << 20);
    let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    for (k, part) in data.chunks(4096).enumerate() {
        cache.insert(7, k as u64, Bytes::copy_from_slice(part));
    }
    let got = cache.range(7, 4096, 10_000, &r);
    assert_eq!(got.is_some(), there);
    if let Some(b) = got {
        assert_eq!(&b[..], &data[r.start as usize..r.end as usize]);
    }
    // another version's blocks, and a block gone
    assert_eq!(cache.range(8, 4096, 10_000, &(0..1)), None);
    cache.remove(7, 1);
    let needs_it = r.start < r.end && r.start < 8192 && r.end > 4096;
    assert_eq!(
        cache.range(7, 4096, 10_000, &r).is_some(),
        there && !needs_it
    );
}

/// The last block of an object whose length sits in the top of the `u64` range ends at
/// that length. `start + block` does not fit in a `u64` there.
#[test]
fn the_last_block_of_the_address_space_ends_at_the_object() {
    let block = 4096u64;
    let len = u64::MAX;
    let k = (len - 1) / block;
    let span = block_span(k, block, len);
    assert!(span.start.checked_add(block).is_none());
    assert_eq!(span, k * block..len);
    assert_eq!(span.end - span.start, block - 1);
    assert_eq!(block_span(5, block, 100_000), 5 * block..6 * block);
    assert_eq!(block_span(2, block, 10_000), 8192..10_000);
    assert_eq!(block_span(3, block, 10_000), 10_000..10_000);
}

/// A cached read of that last block returns its bytes. The same read used to panic while
/// adding the block size to the start.
#[test]
fn the_last_cached_block_of_a_huge_object_is_readable() {
    let cache = BlockCache::new(1 << 20);
    let block = 4096u64;
    let len = u64::MAX;
    let last = (len - 1) / block;
    let prev = last - 1;
    let tail = (len - last * block) as usize;
    cache.insert(1, prev, Bytes::from(vec![1u8; block as usize]));
    cache.insert(1, last, Bytes::from(vec![2u8; tail]));
    let whole = cache
        .range(1, block, len, &(prev * block..len))
        .expect("both blocks");
    assert_eq!(whole.len(), block as usize + tail);
    assert!(whole[..block as usize].iter().all(|&b| b == 1));
    assert!(whole[block as usize..].iter().all(|&b| b == 2));
    let end = cache
        .range(1, block, len, &(len - 10..len))
        .expect("the tail");
    assert_eq!(end, Bytes::from(vec![2u8; 10]));
}

/// A range the cache does not hold is refused before anything is allocated for it,
/// however long it is: the object's length comes from the server.
#[test]
fn a_huge_range_that_is_not_cached_allocates_nothing() {
    let cache = BlockCache::new(1 << 20);
    assert_eq!(cache.range(7, 4096, 1 << 62, &(0..1 << 62)), None);
    assert_eq!(cache.range(7, 4096, u64::MAX, &(5..u64::MAX)), None);
    // its first blocks cached, the rest not: the same
    cache.insert(7, 0, Bytes::from(vec![0u8; 4096]));
    cache.insert(7, 1, Bytes::from(vec![0u8; 4096]));
    assert_eq!(cache.range(7, 4096, 1 << 62, &(0..1 << 62)), None);
}

/// A block cut from a longer reply is a buffer of its own: the reply is not kept alive.
/// A reply that is one block is kept as it is.
#[test]
fn blocks_own_their_bytes() {
    let cache = BlockCache::new(1 << 20);
    let reply = Bytes::from(vec![7u8; 8192]);
    cache.insert_cut(1, 0, &reply, 0..4096);
    cache.insert_cut(1, 1, &reply, 4096..8192);
    cache.insert_cut(1, 2, &reply, 0..8192);
    cache.insert_cut(1, 3, &reply, 8000..9000);
    let (a, b, whole) = (
        cache.peek(1, 0).unwrap(),
        cache.peek(1, 1).unwrap(),
        cache.peek(1, 2).unwrap(),
    );
    assert_eq!((a.len(), b.len()), (4096, 4096));
    let inside = |p: &Bytes| reply.as_ptr_range().contains(&p.as_ptr());
    assert!(!inside(&a) && !inside(&b), "copies");
    assert!(inside(&whole), "the reply itself");
    assert!(cache.peek(1, 3).is_none(), "not a range of the reply");
}

/// Readahead chunks are keyed apart from blocks of the same size, from the blocks of every
/// other size, and from the flights of exact bytes (63); they take half the budget at most,
/// `CHUNK_BYTES` at most, and fill their part only.
#[test]
fn chunks_have_keys_and_a_budget_of_their_own() {
    let mut keys = std::collections::HashSet::new();
    for id in [0u64, 1, 7, 1 << 40] {
        for log in 12..=26u32 {
            let size = 1u64 << log;
            assert!(keys.insert(block_key(id, size)));
            assert!(keys.insert(chunk_key(id, size)));
            assert_ne!(chunk_key(id, size) & 63, 63);
        }
    }
    for (bytes, chunks) in [(1 << 30, CHUNK_BYTES), (8 * MIB, 4 * MIB), (1, 0), (0, 0)] {
        let c = BlockCache::new(bytes);
        assert_eq!(c.chunk_usage().1, chunks, "{bytes}");
        assert_eq!(c.usage().1, bytes, "one budget for both");
    }
    let cache = BlockCache::new(256 * KIB);
    let (block, chunk) = (block_key(3, 4096), chunk_key(3, 4096));
    for k in 0..100u64 {
        cache.insert(chunk, k, Bytes::from(vec![1u8; 4096]));
    }
    cache.insert(block, 0, Bytes::from(vec![2u8; 4096]));
    let (used, budget) = cache.chunk_usage();
    assert!(used <= budget && budget == 128 * KIB, "{used} {budget}");
    assert_eq!(cache.peek(block, 0).as_deref(), Some(&[2u8; 4096][..]));
    let held: Vec<u64> = (0..100)
        .filter(|&k| cache.peek(chunk, k).is_some())
        .collect();
    assert!(!held.is_empty() && held.len() <= 31, "{held:?}");
    let r = held[0] * 4096..held[0] * 4096 + 5;
    assert!(cache.range(chunk, 4096, 100 * 4096, &r).is_some());
    assert!(cache.range(block, 4096, 100 * 4096, &r).is_none() || held[0] == 0);
    cache.clear();
    assert_eq!(cache.usage(), (0, 256 * KIB, 0));
}

/// Blocks and readahead chunks together stay within the one budget: both parts filled
/// past it hold the budget at most, and their sizes add up to it (blocks given the whole
/// budget would hold a GiB and 128 MiB by default).
#[rstest]
#[case::small(8 * MIB)]
#[case::chunks_capped(512 * MIB)]
#[case::the_default(if usize::BITS < 64 { 128 * MIB } else { 1 << 30 })]
fn blocks_and_chunks_share_one_budget(#[case] bytes: u64) {
    let cache = BlockCache::new(bytes);
    let parts: u64 = [&cache.cache, &cache.chunks]
        .into_iter()
        .flatten()
        .map(|c| c.capacity())
        .sum();
    assert_eq!(parts, bytes, "the parts' sizes");
    // one buffer, shared: the weights count its length every time
    let block = 1 << 20;
    let b = Bytes::from(vec![0u8; block as usize]);
    let (blocks, chunks) = (block_key(1, block), chunk_key(1, block));
    for k in 0..2 * bytes / block {
        cache.insert(blocks, k, b.clone());
        cache.insert(chunks, k, b.clone());
    }
    let (used, budget, _) = cache.usage();
    assert_eq!(budget, bytes);
    assert!(used <= bytes, "{used} bytes held of {bytes}");
    assert!(
        cache.chunk_usage().0 > 0 && used > cache.chunk_usage().0,
        "both parts hold some"
    );
}

/// The budget holds: the bytes held stay within it, whatever is put in.
#[test]
fn the_budget_holds() {
    let cache = BlockCache::new(64 << 10);
    for k in 0..200u64 {
        cache.insert(1, k, Bytes::from(vec![0u8; 4096]));
        let (used, budget, _) = cache.usage();
        assert!(used <= budget + 4096 + 32, "{used} of {budget}");
    }
    let (used, budget, blocks) = cache.usage();
    assert!(used <= budget && blocks <= 16, "{used} {blocks}");
    cache.clear();
    assert_eq!(cache.usage(), (0, 64 << 10, 0));
    // no budget: no cache
    let off = BlockCache::new(0);
    off.insert(1, 0, Bytes::from_static(b"x"));
    assert!(!off.enabled() && off.peek(1, 0).is_none());
    assert_eq!(off.usage(), (0, 0, 0));
}

#[test]
fn prefetches_are_bounded_and_split() {
    // ranges claiming far more than the object, one block each counted once
    let b = uncached_blocks(&[0..1 << 62, 5..15, MIB..MIB + 3], 1 << 50, MIB, |_| false);
    assert_eq!(b.len() as u64, MAX_PREFETCH_BYTES / MIB);
    assert_eq!(b, (0..64).collect::<Vec<_>>());
    // shared blocks once, cached ones skipped, past the end ignored
    let b = uncached_blocks(
        &[10..20, 20..25, 3 * MIB..5 * MIB, 100 * MIB..100 * MIB + 1],
        10 * MIB,
        MIB,
        |k| k == 4,
    );
    assert_eq!(b, [0, 3]);
    // runs of at most 8 blocks
    let blocks: Vec<u64> = (0..20).chain(30..31).collect();
    assert_eq!(runs_of(&blocks, 8), [(0, 8), (8, 16), (16, 20), (30, 31)]);
}

#[rstest]
#[case::none(&[], 8, &[])]
#[case::one(&[5], 8, &[(5, 6)])]
#[case::split_at_the_cap(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 30], 8, &[(0, 8), (8, 16), (16, 20), (30, 31)])]
#[case::cap_of_one(&[0, 1, 2], 1, &[(0, 1), (1, 2), (2, 3)])]
#[case::cap_of_zero(&[0, 1, 2], 0, &[(0, 1), (1, 2), (2, 3)])]
#[case::holes(&[1, 3, 5], 8, &[(1, 2), (3, 4), (5, 6)])]
#[case::unbounded(&[0, 1, 2, 3], u64::MAX, &[(0, 4)])]
#[case::exactly_the_cap(&[7, 8, 9], 3, &[(7, 10)])]
#[case::last_block_of_the_space(&[u64::MAX - 2, u64::MAX - 1], 8, &[(u64::MAX - 2, u64::MAX)])]
fn block_runs(#[case] blocks: &[u64], #[case] max: u64, #[case] runs: &[(u64, u64)]) {
    assert_eq!(runs_of(blocks, max), runs);
}

/// A range of `len` bytes at `offset`, clipped where its end would pass `u64`.
fn at(offset: u64, len: u64) -> Range<u64> {
    offset..offset.saturating_add(len)
}

/// The blocks to prefetch for ranges: in order, each once, those inside the object, not
/// cached, at most 64 MiB of blocks looked at.
#[rstest]
#[case::far_more_than_the_object(&[at(0, 1 << 62), at(5, 10), at(MIB, 3)], 1 << 50, MIB, None, (0..64).collect())]
#[case::shared_cached_past_the_end(&[at(10, 10), at(20, 5), at(3 * MIB, 2 * MIB), at(100 * MIB, 1)], 10 * MIB, MIB, Some(4), vec![0, 3])]
#[case::empty_object(&[at(0, 10)], 0, MIB, None, vec![])]
#[case::empty_ranges(&[at(5, 0), at(MIB, 0)], 10 * MIB, MIB, None, vec![])]
#[case::at_the_end(&[at(10 * MIB, 5)], 10 * MIB, MIB, None, vec![])]
#[case::last_byte_to_infinity(&[at(10 * MIB - 1, u64::MAX)], 10 * MIB, MIB, None, vec![9])]
#[case::offset_and_length_overflow(&[at(u64::MAX, u64::MAX)], u64::MAX, MIB, None, vec![])]
#[case::block_larger_than_the_object(&[at(0, 1), at(99, 1)], 100, MIB, None, vec![0])]
#[case::unsorted_overlapping(&[at(5 * MIB, 1), at(0, 1), at(5 * MIB + 10, 2 * MIB)], 100 * MIB, MIB, None, vec![0, 5, 6, 7])]
#[case::block_boundary(&[at(MIB - 1, 2)], 10 * MIB, MIB, None, vec![0, 1])]
#[case::ends_on_a_boundary(&[at(0, MIB)], 10 * MIB, MIB, None, vec![0])]
#[case::largest_blocks(&[at(0, 1), at(200 * MIB, 1)], 1 << 30, 64 * MIB, None, vec![0])]
#[case::smallest_blocks(&[at(0, 4 * KIB * 20_000)], 1 << 30, 4 * KIB, None, (0..16_384).collect())]
// a range that ends before it starts holds nothing
#[case::inverted(&[Range { start: MIB, end: 10 }], 10 * MIB, MIB, None, vec![])]
fn uncached_blocks_of_ranges(
    #[case] ranges: &[Range<u64>],
    #[case] len: u64,
    #[case] block: u64,
    #[case] cached: Option<u64>,
    #[case] want: Vec<u64>,
) {
    assert_eq!(
        uncached_blocks(ranges, len, block, |k| Some(k) == cached),
        want
    );
}

/// Cached blocks count among the blocks looked at: a prefetch of every other block cached
/// fetches half of 64 MiB's worth.
#[test]
fn cached_blocks_count_towards_the_prefetch_cap() {
    let b = uncached_blocks(&[0..100 * MIB], 1 << 30, MIB, |k| k % 2 == 0);
    assert_eq!(b, (0..64).filter(|k| k % 2 == 1).collect::<Vec<u64>>());
    assert!(uncached_blocks(&[0..100 * MIB], 1 << 30, MIB, |_| true).is_empty());
}

/// The cached blocks at the ends of a range serve them; one evicted after the look for it is asked
/// for with what is left.
#[rstest]
#[case::both(None, 4_096..12_288)]
#[case::the_first_gone(Some(0), 100..12_288)]
#[case::the_last_gone(Some(3), 4_096..16_000)]
fn ends_evicted_after_the_look(#[case] gone: Option<u64>, #[case] left: Range<u64>) {
    let opts = StoreOptions::default().max_block_bytes(ByteSize::kib(4));
    let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
    let data = pattern(16_384);
    rig.mem.put("f", data.clone());
    let f = rig.open("f");
    let (at, blocks) = (f.blocks(), &rig.store.inner().blocks);
    for k in [0, 3] {
        let from = k as usize * 4_096;
        blocks.insert(at.id, k, data[from..from + 4_096].to_vec().into());
    }
    let r = 100..16_000;
    let looked = f.uncached(at, &r);
    assert_eq!(looked, 4_096..12_288);
    if let Some(k) = gone {
        blocks.remove(at.id, k);
    }
    let (head, rest, tail) = f.read_ends(at, &r, looked);
    assert_eq!(rest, left);
    let part =
        |r: Range<u64>| (!r.is_empty()).then(|| data[r.start as usize..r.end as usize].to_vec());
    assert_eq!(head.map(Vec::from), part(r.start..left.start));
    assert_eq!(tail.map(Vec::from), part(left.end..r.end));
}
