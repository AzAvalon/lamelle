use std::{
    pin::pin,
    task::{Context, Waker},
};

use super::*;
use crate::{
    core::{
        io::{Access, Advice, ProfileId, read},
        limits::Limits,
        task::block_on,
    },
    store::{
        Session, StoreOptions,
        backend::Remote,
        mem::{Inline, MemBackend, Rig, pattern},
        policy::Policy,
        state::Store,
    },
};

const BLOCK: u64 = 1 << 20;

#[test]
fn open_gives_the_size_of_small_large_and_empty_objects() {
    let rig = Rig::new();
    rig.mem.put("small", pattern(1000));
    rig.mem.put("large", pattern(3 << 20));
    rig.mem.put("empty", Vec::new());
    for (name, len) in [("small", 1000), ("large", 3 << 20), ("empty", 0)] {
        assert_eq!(rig.open(name).len(), len, "{name}");
    }
    // one request each, and a HEAD for the empty object, which has no first byte
    assert_eq!(
        (rig.mem.opens(), rig.mem.heads(), rig.mem.gets()),
        (3, 1, 0)
    );
    let f = rig.open("small");
    let got = block_on(read(&*f, 990..1000, Access::Metadata)).unwrap();
    assert_eq!(&got[..], &pattern(1000)[990..]);
    assert_eq!(rig.mem.gets(), 0, "the first block came with the open");
    // opened from a HEAD (no first byte), an object keeps its version: one id every open
    let (a, b) = (rig.open("empty"), rig.open("empty"));
    assert_eq!(a.id, b.id);
    assert!(a.version().is_some());
    let heads = rig.mem.heads();
    match block_on(rig.dir.open("missing")) {
        Err(e) => assert_eq!(e.kind(), ErrorKind::NotFound),
        Ok(_) => panic!("a missing object opened"),
    }
    assert_eq!(
        rig.mem.heads(),
        heads,
        "no HEAD for an object that is not there"
    );
    // the directory itself is no file
    assert!(matches!(
        block_on(rig.dir.open("")),
        Err(Error::NotFound { .. })
    ));
}

/// An object opened again, unchanged: one conditional request answered without a body,
/// and its cached blocks serve the reads; replaced: fetched again, and its new bytes are
/// read.
#[test]
fn reopening_asks_only_whether_the_object_changed() {
    let rig = Rig::new();
    rig.mem.put("f", pattern(3 << 20));
    let f = rig.open("f");
    let got = block_on(read(&*f, 100..1100, Access::Metadata)).unwrap();
    assert_eq!(&got[..], &pattern(3 << 20)[100..1100]);
    let first = f.version();
    assert!(first.is_some());
    let id = f.id;
    drop(f);
    let f = rig.open("f");
    assert_eq!((rig.mem.opens(), rig.mem.unchanged()), (2, 1));
    assert_eq!(f.version(), first, "one version, the same for every open");
    assert_eq!((f.len(), f.id), (3 << 20, id));
    let got = block_on(read(&*f, 100..1100, Access::Metadata)).unwrap();
    assert_eq!(&got[..], &pattern(3 << 20)[100..1100]);
    assert_eq!(rig.mem.gets(), 0, "the first block, still cached");
    // replaced: the new bytes
    let other: Vec<u8> = (0..3 << 20).map(|i: u32| (i % 7) as u8).collect();
    rig.mem.put("f", other.clone());
    let f = rig.open("f");
    let got = block_on(read(&*f, 100..1100, Access::Metadata)).unwrap();
    assert_eq!(&got[..], &other[100..1100]);
    assert_eq!(rig.mem.unchanged(), 1, "the new version is fetched");
    assert!(
        f.version().is_some() && f.version() != first && f.id != id,
        "a new version"
    );
    // without its first block cached, no conditional request: there is nothing to keep
    rig.store.clear();
    let opens = rig.mem.opens();
    let f = rig.open("f");
    assert_eq!((rig.mem.opens() - opens, rig.mem.unchanged()), (1, 1));
    assert!(f.try_get(0..10).is_some(), "fetched again");
}

/// An object without a version, or with a weak entity tag: a new id at every open,
/// nothing kept across opens, no condition on its requests.
#[test]
fn objects_without_a_version_are_new_at_every_open() {
    for etag in [None, Some("W/\"1\"")] {
        let rig = Rig::new();
        rig.mem.put_tagged("f", pattern(3 << 20), etag);
        let (a, b) = (rig.open("f"), rig.open("f"));
        assert!(a.version().is_none() && b.version().is_none());
        assert_ne!(a.id, b.id);
        assert_eq!((rig.mem.opens(), rig.mem.unchanged()), (2, 0));
        // replaced meanwhile: nothing tells, the read goes on
        rig.mem.put_tagged("f", vec![9u8; 3 << 20], etag);
        let got = block_on(a.get(&[(2 << 20)..(2 << 20) + 4], Access::Tiles)).unwrap();
        assert_eq!(&got[0][..], &[9u8; 4]);
    }
}

/// A store that answers more than the first block, or "unchanged" to a request that named
/// no version, is refused: nothing of its reply is kept.
#[test]
fn wrong_replies_to_an_open_are_refused() {
    let rig = Rig::new();
    rig.mem.put("f", pattern(3 << 20));
    rig.mem.answer_long_first(true);
    match block_on(rig.dir.open("f")) {
        Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Other),
        other => panic!("{:?}", other.map(|b| b.len())),
    }
    rig.mem.answer_long_first(false);
    rig.mem.answer_unchanged(true);
    match block_on(rig.dir.open("f")) {
        Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Other),
        other => panic!("{:?}", other.map(|b| b.len())),
    }
    assert_eq!(rig.store.stats().blocks, 0);
    rig.mem.answer_unchanged(false);
    assert_eq!(rig.open("f").len(), 3 << 20);
    // a short object answers all of itself: that is its first block
    rig.mem.put("s", pattern(10));
    rig.mem.answer_long_first(true);
    assert_eq!(rig.open("s").len(), 10);
}

fn paths(dir: &dyn Dir, path: &str, max: usize) -> Result<Vec<(String, u64, bool)>> {
    Ok(block_on(dir.list(path, max))?
        .into_iter()
        .map(|e| (e.path, e.len, e.is_dir))
        .collect())
}

/// A listing holds what is directly in its directory, with paths relative to the
/// directory of the store; a directory is a prefix with some object below it.
#[test]
fn listings_and_directories() {
    let rig = Rig::new();
    for name in [
        "s/d/a.dcm",
        "s/d/b.dcm",
        "s/d/sub/c.dcm",
        "s/e/sub/f.dcm",
        "s/dd.dcm",
        "t",
    ] {
        rig.mem.put(name, vec![1u8; 3]);
    }
    let dir = rig.store.dir(rig.mem.clone(), "s/");
    let file = |p: &str| (p.to_string(), 3, false);
    let sub = |p: &str| (p.to_string(), 0, true);
    assert_eq!(
        paths(&*dir, "d", 10).unwrap(),
        [file("d/a.dcm"), file("d/b.dcm"), sub("d/sub")]
    );
    assert_eq!(
        paths(&*dir, "", 10).unwrap(),
        [sub("d"), file("dd.dcm"), sub("e")]
    );
    assert!(paths(&*dir, "none", 10).unwrap().is_empty());
    for (path, is) in [("d", true), ("e", true), ("e/sub", true), ("f", false)] {
        assert_eq!(block_on(dir.is_dir(path)).unwrap(), is, "{path}");
    }
    assert!(!block_on(dir.is_dir("d/a.dcm")).unwrap());
    // the files open by the same paths
    let f = block_on(dir.open("d/sub/c.dcm")).unwrap();
    assert_eq!(f.len(), 3);
    // the whole back-end
    assert_eq!(paths(&*rig.dir, "", 10).unwrap(), [sub("s"), file("t")]);
}

/// A listing of more entries than asked is refused, and stops one entry past the most.
#[test]
fn listings_stop_past_their_limit() {
    let rig = Rig::new();
    for i in 0..5 {
        rig.mem.put(&format!("t/{i}"), vec![1u8; 2]);
    }
    assert_eq!(paths(&*rig.dir, "t", 5).unwrap().len(), 5);
    match paths(&*rig.dir, "t", 4) {
        Err(Error::Corrupt(c)) => {
            assert_eq!(c.what, CorruptKind::OutOfRange);
            assert!(c.detail.contains("more than 4 entries"), "{}", c.detail);
        }
        other => panic!("{other:?}"),
    }
    assert!(paths(&*rig.dir, "t", usize::MAX).is_ok());
}

/// Paths that leave the directory are refused before any request; keys that would name
/// something outside are left out of a listing.
#[test]
fn paths_stay_inside_the_directory() {
    let rig = Rig::new();
    rig.mem.put("s/a", vec![1u8; 3]);
    rig.mem.put("secret", vec![1u8; 3]);
    rig.mem.put("s/../secret", vec![1u8; 3]);
    rig.mem.put("s//x", vec![1u8; 3]);
    let dir = rig.store.dir(rig.mem.clone(), "s");
    for bad in [
        "../secret",
        "a/../../secret",
        "/secret",
        "a//b",
        "a\\..\\..\\secret",
        ".",
    ] {
        for r in [
            block_on(dir.open(bad)).map(|_| ()),
            block_on(dir.list(bad, 10)).map(|_| ()),
            block_on(dir.is_dir(bad)).map(|_| ()),
        ] {
            match r {
                Err(Error::Corrupt(c)) => assert_eq!(c.what, CorruptKind::PathOutside),
                other => panic!("{bad}: {other:?}"),
            }
        }
    }
    assert_eq!(rig.mem.requests(), 0);
    // a `\` is a character of a key: `a\b` is a file of its own
    assert!(matches!(
        block_on(dir.open("a\\b")),
        Err(Error::NotFound { .. })
    ));
    assert_eq!(
        paths(&*dir, "", 10).unwrap(),
        [("a".to_string(), 3, false)],
        "the keys with `..` and an empty segment are left out"
    );
}

/// A store that lists a key outside the directory asked is not believed: the listing
/// fails, and nothing of it is handed out.
#[test]
fn a_listing_with_a_key_outside_its_directory_is_refused() {
    let rig = Rig::new();
    rig.mem.put("s/a", vec![1u8; 3]);
    rig.mem.put("secret", vec![1u8; 3]);
    let dir = rig.store.dir(rig.mem.clone(), "s");
    assert_eq!(paths(&*dir, "", 10).unwrap().len(), 1);
    rig.mem.list_also(Entry {
        path: "secret".to_string(),
        len: 3,
        is_dir: false,
    });
    match paths(&*dir, "", 10) {
        Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Other),
        other => panic!("{other:?}"),
    }
    // nor does that key make an empty directory one with something below it
    match block_on(dir.is_dir("empty")) {
        Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Other),
        other => panic!("{other:?}"),
    }
    // a key that only starts like the directory is outside it too
    let rig = Rig::new();
    rig.mem.put("s/a", vec![1u8; 3]);
    rig.mem.list_also(Entry {
        path: "s2/x".to_string(),
        len: 3,
        is_dir: false,
    });
    let dir = rig.store.dir(rig.mem.clone(), "s");
    assert!(matches!(paths(&*dir, "", 10), Err(Error::Storage(_))));
}

/// The HEAD of an open (an empty object) takes a request slot of its own: while it is in
/// the air, with the only slot, the next request waits.
#[test]
fn the_head_of_an_open_takes_a_request_slot() {
    let opts = StoreOptions {
        max_requests: 1,
        ..StoreOptions::default()
    };
    let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
    rig.mem.put("f", pattern(1000));
    rig.mem.put("empty", Vec::new());
    rig.mem.hold_heads();
    let mut cx = Context::from_waker(Waker::noop());
    let (mut empty, mut other) = (pin!(rig.dir.open("empty")), pin!(rig.dir.open("f")));
    assert!(empty.as_mut().poll(&mut cx).is_pending());
    assert_eq!(
        (rig.mem.opens(), rig.mem.heads()),
        (1, 1),
        "the HEAD is in the air"
    );
    assert!(other.as_mut().poll(&mut cx).is_pending());
    assert_eq!(rig.mem.opens(), 1, "the next open waits for the slot");
    rig.mem.release();
    assert_eq!(block_on(empty).unwrap().len(), 0);
    assert_eq!(block_on(other).unwrap().len(), 1000);
    assert_eq!(rig.mem.most_flying(), 1);
}

/// Two stores share nothing: what one cached, the other fetches.
#[test]
fn two_stores_share_nothing() {
    let one = Rig::new();
    one.mem.put("f", pattern(3 << 20));
    let other = Store::new(StoreOptions::default(), Limits::default(), Arc::new(Inline));
    let two = Rig::on(one.mem.clone(), other.unwrap());
    let (a, b) = (one.open("f"), two.open("f"));
    assert_eq!(one.mem.unchanged(), 0, "the second store knows no version");
    let r = [BLOCK + 5..BLOCK + 50];
    block_on(a.get(&r, Access::Metadata)).unwrap();
    assert!(a.try_get(r[0].clone()).is_some());
    assert!(b.try_get(r[0].clone()).is_none());
    block_on(b.get(&r, Access::Metadata)).unwrap();
    assert_eq!(one.mem.gets(), 2);
    assert_eq!(
        (one.store.stats().requests, two.store.stats().requests),
        (2, 2)
    );
    one.store.clear();
    assert!(b.try_get(r[0].clone()).is_some(), "the other store's cache");
}

/// Opens, listings and HEADs take a request slot: with the only one taken they wait.
#[test]
fn opens_and_listings_take_a_request_slot() {
    let opts = StoreOptions {
        max_requests: 1,
        ..StoreOptions::default()
    };
    let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
    rig.mem.put("f", pattern(1000));
    rig.mem.put("empty", Vec::new());
    let held = rig.store.inner().limiter.try_slot(None).unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    let (mut open, mut list, mut is_dir, mut empty) = (
        pin!(rig.dir.open("f")),
        pin!(rig.dir.list("", 10)),
        pin!(rig.dir.is_dir("f")),
        pin!(rig.dir.open("empty")),
    );
    assert!(open.as_mut().poll(&mut cx).is_pending());
    assert!(list.as_mut().poll(&mut cx).is_pending());
    assert!(is_dir.as_mut().poll(&mut cx).is_pending());
    assert!(empty.as_mut().poll(&mut cx).is_pending());
    assert_eq!(rig.mem.requests(), 0);
    drop(held);
    assert_eq!(block_on(open).unwrap().len(), 1000);
    assert_eq!(block_on(list).unwrap().len(), 2);
    assert!(!block_on(is_dir).unwrap());
    assert_eq!(block_on(empty).unwrap().len(), 0);
    assert_eq!(rig.mem.most_flying(), 1, "one slot: one request at a time");
    assert_eq!(rig.mem.heads(), 1);
}

/// The directories of one back-end share its request slots.
#[test]
fn directories_of_one_backend_share_its_slots() {
    let opts = StoreOptions {
        max_requests_per_backend: 1,
        ..StoreOptions::default()
    };
    let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
    rig.mem.put("a/f", pattern(1000));
    rig.mem.put("b/f", pattern(1000));
    let (a, b) = (
        rig.store.dir(rig.mem.clone(), "a"),
        rig.store.dir(rig.mem.clone(), "b"),
    );
    rig.mem.hold();
    let mut cx = Context::from_waker(Waker::noop());
    let (mut one, mut two) = (pin!(a.open("f")), pin!(b.open("f")));
    assert!(one.as_mut().poll(&mut cx).is_pending());
    assert!(two.as_mut().poll(&mut cx).is_pending());
    assert_eq!(
        rig.mem.flying(),
        1,
        "the second waits for the back-end's slot"
    );
    // another back-end is not held back
    let other = Arc::new(MemBackend::default());
    other.put("f", pattern(10));
    assert_eq!(
        block_on(rig.store.dir(other, "").open("f")).unwrap().len(),
        10
    );
    rig.mem.release();
    assert_eq!(block_on(one).unwrap().len(), 1000);
    assert_eq!(block_on(two).unwrap().len(), 1000);
    assert_eq!(rig.mem.most_flying(), 1);
}

/// Mentioning a block again, before the format is known, does not take another of the
/// 4,096 places. A later block is still cut into the format's blocks.
#[test]
fn a_block_read_again_keeps_its_one_place() {
    let data = pattern(3 << 20);
    let rig = Rig::new();
    rig.mem.put("f", data.clone());
    let f = rig.open("f");
    let src = rig.blob(&f);
    let old = src.blocks();
    let cache = &rig.store.inner().blocks;
    for k in 1..3u64 {
        let a = (k * BLOCK) as usize;
        cache.insert(
            old.id,
            k,
            Bytes::copy_from_slice(&data[a..a + BLOCK as usize]),
        );
    }
    let repeats: Vec<_> = (0..8_000u64)
        .map(|i| {
            let b = (i % 2) * BLOCK;
            b..b + 1
        })
        .collect();
    src.note_early(old, &repeats);
    src.note_early(old, &[2 * BLOCK..2 * BLOCK + 1]);
    f.advise(Advice::Profile(ProfileId::NDPI));
    let id = src.block_id();
    let got = cache
        .peek(id, 8)
        .expect("block 2 was cut into 256 KiB blocks");
    let at = (2 * BLOCK) as usize;
    assert_eq!(&got[..], &data[at..at + (256 << 10)]);
    assert!(cache.peek(id, 11).is_some(), "the end of block 2");
    assert_eq!(rig.mem.gets(), 0);
}

/// 4,096 distinct blocks are remembered from before the format is known, and the next one
/// is not cut. The open has already recorded block 0, so block 4095 is the last place and
/// block 4096 is the one past it.
#[test]
fn blocks_read_before_the_format_is_known_stop_at_4096() {
    let rig = Rig::new();
    rig.mem.put("f", pattern(1000));
    let mut f = rig.open("f");
    {
        Arc::get_mut(&mut f).unwrap().len = 4097 * BLOCK;
    }
    let src = rig.blob(&f);
    let old = src.blocks();
    let cache = &rig.store.inner().blocks;
    cache.insert(old.id, 4095, Bytes::from(vec![7u8; BLOCK as usize]));
    cache.insert(old.id, 4096, Bytes::from(vec![8u8; BLOCK as usize]));
    let ranges: Vec<_> = (0..=4096u64).map(|k| k * BLOCK..k * BLOCK + 1).collect();
    src.note_early(old, &ranges);
    f.advise(Advice::Profile(ProfileId::NDPI));
    let id = src.block_id();
    let kept = cache
        .peek(id, 4095u64 * 4)
        .expect("block 4095 is within the 4096");
    assert!(kept.iter().all(|&b| b == 7));
    assert!(
        cache.peek(id, 4096u64 * 4).is_none(),
        "block 4096 is the one past the cap"
    );
}

/// A profile the table does not know reads as a file of unknown format.
#[test]
fn an_unknown_profile_is_the_default() {
    let rig = Rig::new();
    rig.mem.put("f", pattern(1000));
    let f = rig.open("f");
    f.advise(Advice::Profile(ProfileId(999)));
    assert_eq!(f.policy(), Policy::default());
    f.advise(Advice::Sequential);
}

/// A slide whose two objects were traced, opened again with requests held: the replay of
/// its trace starts and waits; the open is then given up (an `open_async` dropped).
fn a_replay_given_up(rig: &Rig) -> (std::sync::Weak<dyn Dir>, std::sync::Weak<Session>) {
    rig.mem.put("s/a", pattern(1000));
    rig.mem.put("s/b", pattern(1000));
    let backend = Remote::Handed(rig.mem.clone());
    let (dir, s) = rig.store.traced_dir(backend.clone(), "mem://x", "s", "s");
    block_on(dir.open("a")).unwrap();
    block_on(dir.open("b")).unwrap();
    s.finish(true);
    drop((dir, s));
    let (dir, s) = rig.store.traced_dir(backend, "mem://x", "s", "s");
    assert!(s.replayed.is_some());
    rig.mem.hold();
    {
        let mut open = pin!(dir.open("a"));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(open.as_mut().poll(&mut cx).is_pending());
    }
    (Arc::downgrade(&dir), Arc::downgrade(&s))
}

/// An open given up while it replays a slide trace frees its directory and its session.
#[test]
fn a_replay_given_up_frees_its_directory_and_session() {
    let rig = Rig::new();
    let (dir, session) = a_replay_given_up(&rig);
    rig.mem.release();
    assert!(dir.upgrade().is_none(), "the directory leaks");
    assert!(session.upgrade().is_none(), "the session leaks");
}

/// The store, its block cache with it, goes with its last owner after such an open.
#[test]
fn a_replay_given_up_frees_the_store() {
    let rig = Rig::new();
    drop(a_replay_given_up(&rig));
    let store = Arc::downgrade(rig.store.inner());
    let mem = Arc::clone(&rig.mem);
    drop(rig);
    mem.release();
    assert!(store.upgrade().is_none(), "the store leaks");
}
