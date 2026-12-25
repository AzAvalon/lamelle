use std::{
    future::ready,
    ops::Range,
    pin::Pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Waker},
    time::{Duration, Instant},
};

use bytes::Bytes;
use object_store::{
    ListResult, ObjectMeta, ObjectStore, ObjectStoreExt,
    list::{PaginatedListOptions, PaginatedListResult, PaginatedListStore},
    memory::InMemory,
    path::Path as ObjPath,
};
use rstest::rstest;

use super::{
    IoRuntime, LATE, ObjectBackend,
    errors::store_err,
    reply::{check_first, check_len, check_range, collect},
};
use crate::{
    core::{
        error::{Error, InvalidRequest, Result, StorageClass},
        io::{Entry, Version},
        limits::Limits,
        sync::lock,
        task::block_on,
    },
    store::{
        Backend, Opened, Store, StoreOptions,
        adapter::{
            faulty::{Fault, Faulty},
            parts::FreeSlots,
        },
        backend::{FillBlocks, WHOLE},
        mem::Inline,
    },
};

/// Objects a listing reads at most, by default.
const LISTED_OBJECTS: usize = 10_000;

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 % 251) as u8).collect()
}

/// A back-end over a store in memory holding `a/x.bin` (1000 bytes) and `a/d/y.bin`.
fn backend(rt: &IoRuntime) -> (ObjectBackend, Arc<InMemory>) {
    let mem = Arc::new(InMemory::new());
    let put = |p: &str, b: Vec<u8>| {
        let m = Arc::clone(&mem);
        let p = ObjPath::from(p);
        rt.handle
            .block_on(async move { m.put(&p, b.into()).await.unwrap() });
    };
    put("a/x.bin", pattern(1000));
    put("a/d/y.bin", vec![1, 2, 3]);
    let store: Arc<dyn ObjectStore> = mem.clone();
    (
        ObjectBackend {
            store,
            pages: None,
            runtime: rt.handle(),
            name: "mem://b".into(),
            listed: LISTED_OBJECTS,
            hedge: None,
            slots: Arc::new(FreeSlots::new(Weak::new())),
            on_the_way: Arc::default(),
            late: LATE,
        },
        mem,
    )
}

/// Size and version from a HEAD; the first block, or all of a shorter object; an
/// unchanged object answers without a body when asked with its version.
#[test]
fn heads_and_opens() {
    let rt = IoRuntime::new(4).unwrap();
    let (b, _) = backend(&rt);
    let head = block_on(b.head("a/x.bin")).unwrap();
    assert_eq!(head.len, 1000);
    let v = head.version.clone().expect("a strong entity tag");
    match block_on(b.open("a/x.bin", 256, None)).unwrap() {
        Opened::Fresh { meta, first } => {
            assert_eq!(meta, head);
            assert_eq!(first.as_ref(), &pattern(1000)[..256]);
        }
        Opened::Unchanged => panic!("fresh"),
    }
    match block_on(b.open("a/x.bin", 4096, None)).unwrap() {
        Opened::Fresh { first, .. } => assert_eq!(first.len(), 1000),
        Opened::Unchanged => panic!("fresh"),
    }
    assert_eq!(
        block_on(b.open("a/x.bin", 256, Some(&v))).unwrap(),
        Opened::Unchanged
    );
    let other = Version::Object {
        etag: "\"other\"".into(),
        len: 1000,
    };
    assert!(matches!(
        block_on(b.open("a/x.bin", 256, Some(&other))).unwrap(),
        Opened::Fresh { .. }
    ));
    assert!(matches!(
        block_on(b.head("a/none")),
        Err(Error::NotFound { .. })
    ));
}

/// Ranges in the order asked; a replaced object fails with `Changed`, never mixing two
/// versions; a range past the end fails.
#[test]
fn ranges_hold_to_their_version() {
    let rt = IoRuntime::new(4).unwrap();
    let (b, mem) = backend(&rt);
    let v = block_on(b.head("a/x.bin")).unwrap().version;
    let ranges: Vec<Range<u64>> = vec![900..1000, 0..10, 500..501];
    let got = block_on(b.get_ranges("a/x.bin", v.as_ref(), &ranges)).unwrap();
    let p = pattern(1000);
    for (r, g) in ranges.iter().zip(&got) {
        assert_eq!(g.as_ref(), &p[r.start as usize..r.end as usize]);
    }
    rt.handle.block_on(async {
        mem.put(
            &ObjPath::from("a/x.bin"),
            Bytes::from(vec![0u8; 1000]).into(),
        )
        .await
        .unwrap()
    });
    match block_on(b.get_ranges("a/x.bin", v.as_ref(), &[0..10])) {
        Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Changed),
        other => panic!("{other:?}"),
    }
    assert!(block_on(b.get_ranges("a/x.bin", None, &[990..1010])).is_err());
}

/// Objects and directories directly under a prefix, sorted, at most `max`.
#[test]
fn listings() {
    let rt = IoRuntime::new(4).unwrap();
    let (b, _) = backend(&rt);
    let got = block_on(b.list("a", 10)).unwrap();
    assert_eq!(
        got,
        [
            Entry {
                path: "a/d".into(),
                len: 0,
                is_dir: true
            },
            Entry {
                path: "a/x.bin".into(),
                len: 1000,
                is_dir: false
            }
        ]
    );
    assert_eq!(block_on(b.list("a", 1)).unwrap().len(), 1);
}

/// Replies that are not what was asked are refused: another range, a body of another
/// length, a first block that does not start at 0 or stops short of what the object
/// holds.
#[test]
fn wrong_replies_are_refused() {
    assert!(check_range("x", &(10..20), &(10..20)).is_ok());
    assert!(check_range("x", &(10..20), &(11..21)).is_err());
    assert!(check_range("x", &(10..20), &(10..19)).is_err());
    assert!(check_len("x", 10, 10).is_ok());
    assert!(check_len("x", 9, 10).is_err());
    assert!(check_len("x", 11, 10).is_err());
    assert_eq!(check_first("x", &(0..256), 1000, 256).unwrap(), 256);
    // a small object: all of it
    assert_eq!(check_first("x", &(0..100), 100, 256).unwrap(), 100);
    assert!(check_first("x", &(1..257), 1000, 256).is_err());
    assert!(check_first("x", &(0..100), 1000, 256).is_err());
}

/// A body in chunks of any size fills blocks of the size asked, the last one shorter;
/// one byte more than announced fails it.
#[rstest::rstest]
fn bodies_fill_blocks(
    #[values(1, 3, 100, 999, 1000)] chunk: usize,
    #[values(1, 8, 100, 1000, usize::MAX)] block: usize,
) {
    let data = pattern(1000);
    let chunks = || {
        let parts: Vec<object_store::Result<Bytes>> = data
            .chunks(chunk)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        futures_util::stream::iter(parts)
    };
    let got = block_on(collect(chunks(), 1000, block)).unwrap();
    let want: Vec<&[u8]> = data.chunks(block).collect();
    assert_eq!(got, want);
    let e = block_on(collect(chunks(), 999, block)).unwrap_err();
    assert!(e.to_string().contains("a body longer than 999 bytes"));
}

/// A body without a byte has no block, one without an end is cut, and one of a single chunk,
/// a part of a larger buffer, is copied out of it.
#[test]
fn bodies_of_no_chunk_one_chunk_and_no_end() {
    use futures_util::stream::{empty, iter, repeat_with};

    assert!(block_on(collect(empty(), 0, 10)).unwrap().is_empty());
    let endless = repeat_with(|| Ok(Bytes::from(vec![0; 1 << 16])));
    assert!(block_on(collect(endless, 1 << 20, usize::MAX)).is_err());
    let read = Bytes::from(pattern(400 << 10));
    for block in [4096, WHOLE] {
        let got = block_on(collect(iter([Ok(read.slice(..4096))]), 4096, block)).unwrap();
        assert_eq!(got, [read.slice(..4096)]);
        assert!(!read.as_ptr_range().contains(&got[0].as_ptr()), "a copy");
        // the only owner gets the buffer itself back, with the room it has
        let kept = got.into_iter().next().unwrap();
        assert_eq!(Vec::from(kept).capacity(), 4096, "no larger than the body");
    }
}

/// A failure in the middle of a body is the body's error, not a short body.
#[test]
fn a_failed_chunk_fails_the_body() {
    let failed = object_store::Error::Generic {
        store: "test",
        source: "cut".into(),
    };
    let chunks = [Ok(Bytes::from_static(b"abc")), Err(failed)];
    let s = futures_util::stream::iter(chunks);
    let e = block_on(collect(s, 100, 10)).unwrap_err();
    assert!(e.to_string().contains("cut"), "{e}");
}

/// A store that ignores `If-Match` answers whatever it holds: a reply with another ETag than the
/// open's is `Changed`. The same tag written otherwise, or no tag, is not.
#[rstest::rstest]
#[case::same(Some("\"v1\""), false)]
#[case::weak(Some("W/\"v1\""), false)]
#[case::without_quotes(Some("v1"), false)]
#[case::none(None, false)]
#[case::empty(Some(""), false)]
#[case::another(Some("\"v2\""), true)]
#[case::another_and_weak(Some("W/\"v2\""), true)]
fn a_store_that_ignores_if_match_mixes_no_versions(
    #[case] answered: Option<&str>,
    #[case] changed: bool,
) {
    let rt = IoRuntime::new(4).unwrap();
    let store = Faulty::new();
    let b = over(&rt, &store);
    store.set_etag(Some("\"v1\""));
    let v = block_on(b.head("a/x.bin")).unwrap().version;
    assert!(v.is_some());
    store.set_etag(answered);
    match block_on(b.get_ranges("a/x.bin", v.as_ref(), &[1..11])) {
        Ok(got) => {
            assert!(!changed);
            assert_eq!(got[0], pattern(1000)[1..11]);
        }
        Err(Error::Storage(e)) => {
            assert!(changed, "{e}");
            assert_eq!(e.class, StorageClass::Changed);
        }
        Err(e) => panic!("{e}"),
    }
}

/// A store's errors: a missing object is `NotFound`, any other failure `Storage`, a
/// failed precondition `Changed`, all with the location redacted.
#[rstest::rstest]
#[case::not_found("missing", "https://u:secret@h/x.svs?sig=1", "https://h/x.svs")]
#[case::other("other", "https://u:secret@h/x.svs?sig=1", "https://h/x.svs")]
#[case::changed("changed", "https://u:secret@h/x.svs?sig=1", "https://h/x.svs")]
#[case::plain_path("other", "s/x.svs", "s/x.svs")]
fn store_errors_name_a_redacted_location(
    #[case] what: &str,
    #[case] location: &str,
    #[case] shown: &str,
) {
    let e = match what {
        "missing" => object_store::Error::NotFound {
            path: location.into(),
            source: "gone".into(),
        },
        // object_store names the key it was asked for, not the URL
        "changed" => object_store::Error::Precondition {
            path: "x.svs".into(),
            source: "412".into(),
        },
        _ => object_store::Error::Generic {
            store: "test",
            source: "boom".into(),
        },
    };
    match (store_err(location)(e), what) {
        (Error::NotFound { path }, "missing") => assert_eq!(path, shown),
        (Error::Storage(e), "other" | "changed") => {
            assert_eq!(e.location, shown);
            let class = if what == "changed" {
                StorageClass::Changed
            } else {
                StorageClass::Other
            };
            assert_eq!(e.class, class);
            assert!(!format!("{e}").contains("secret"), "{e}");
            // the store's own message is kept as the error's source
            let source = e.source.as_ref().map(ToString::to_string);
            let want = if what == "changed" { "412" } else { "boom" };
            assert!(
                source.as_deref().is_some_and(|s| s.contains(want)),
                "{source:?}"
            );
        }
        (e, _) => panic!("{e:?}"),
    }
}

/// A listing stops after `max` entries; a subdirectory of many objects is one entry
/// (a DICOM study with one series), and files beside and after it
/// are listed too.
#[test]
fn listings_count_entries_not_objects() {
    let rt = IoRuntime::new(4).unwrap();
    let (b, mem) = backend(&rt);
    let mut keys: Vec<String> = (0..200)
        .map(|i| format!("study/series/{i:04}.dcm"))
        .collect();
    keys.extend((0..300).map(|i| format!("flat/{i:04}")));
    keys.extend(
        [
            "study/a.txt",
            "study/series0",
            "study/series-x/1",
            "study/z/1",
            "study/z/2",
        ]
        .map(String::from),
    );
    for k in keys {
        let m = Arc::clone(&mem);
        let p = ObjPath::from(k);
        rt.handle
            .block_on(async move { m.put(&p, Bytes::from_static(b"x").into()).await.unwrap() });
    }
    let names = |prefix: &str, max| -> Vec<(String, bool)> {
        block_on(b.list(prefix, max))
            .unwrap()
            .into_iter()
            .map(|e| (e.path, e.is_dir))
            .collect()
    };
    assert_eq!(block_on(b.list("a", 1)).unwrap().len(), 1);
    let all = [
        ("study/a.txt", false),
        ("study/series", true),
        ("study/series-x", true),
        ("study/series0", false),
        ("study/z", true),
    ]
    .map(|(p, d)| (p.to_string(), d));
    assert_eq!(names("study", 10), all);
    // `max` entries of the listing, which ones depending on the store's order
    for max in [1, 2, 3] {
        let got = names("study", max);
        assert_eq!(got.len(), max);
        assert!(got.iter().all(|e| all.contains(e)), "{got:?}");
    }
    assert_eq!(names("study/series", 2).len(), 2);
    let flat = names("flat", 5);
    assert_eq!(flat.len(), 5);
    assert_eq!(flat[4].0, "flat/0004");
}

/// A listing stops once it holds `max` entries: a prefix of more objects
/// than a listing may read (in as many subdirectories) lists its first entries, and a
/// listing that would read them all is refused.
#[test]
fn a_listing_stops_after_its_entries() {
    let rt = IoRuntime::new(4).unwrap();
    let (b, mem) = backend(&rt);
    let m = Arc::clone(&mem);
    rt.handle.block_on(async move {
        for i in 0..LISTED_OBJECTS + 50 {
            let p = ObjPath::from(format!("many/d{i:05}/x"));
            m.put(&p, Bytes::from_static(b"x").into()).await.unwrap();
        }
    });
    let got = block_on(b.list("many", 2)).unwrap();
    assert_eq!(got.len(), 2);
    assert!(got.iter().all(|e| e.is_dir), "{got:?}");
    let e = block_on(b.list("many", LISTED_OBJECTS + 10)).unwrap_err();
    assert!(e.to_string().contains("more than 10000 objects"), "{e}");
}

/// A service that lists one level: the pages it gives, one after the other, the last one without
/// end when `endless`.
struct Pages {
    pages: Vec<Vec<String>>,
    endless: bool,
    asked: AtomicUsize,
}

impl PaginatedListStore for Pages {
    fn list_paginated<'life0, 'life1, 'async_trait>(
        &'life0 self,
        prefix: Option<&'life1 str>,
        opts: PaginatedListOptions,
    ) -> Pin<
        Box<dyn Future<Output = object_store::Result<PaginatedListResult>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        assert_eq!(prefix, Some("study/"));
        assert_eq!(opts.delimiter.as_deref(), Some("/"));
        let n = opts.page_token.map_or(0, |t| t.parse().unwrap());
        assert_eq!(self.asked.fetch_add(1, Ordering::SeqCst), n);
        let names = &self.pages[n.min(self.pages.len() - 1)];
        let (dirs, files): (Vec<_>, Vec<_>) = names.iter().partition(|name| name.ends_with('/'));
        let object = |name: &String| ObjectMeta {
            location: ObjPath::from(name.as_str()),
            last_modified: Default::default(),
            size: 7,
            e_tag: None,
            version: None,
        };
        let result = ListResult {
            common_prefixes: dirs.iter().map(|d| ObjPath::from(d.as_str())).collect(),
            objects: files.into_iter().map(object).collect(),
            extensions: Default::default(),
        };
        let page_token = (self.endless || n + 1 < self.pages.len()).then(|| (n + 1).to_string());
        Box::pin(ready(Ok(PaginatedListResult { result, page_token })))
    }
}

/// A service that lists one level is asked for that: a directory is one entry, however many objects
/// it holds, page after page. The object some tools write for the directory itself is not one.
#[test]
fn one_level_is_listed_page_by_page() {
    let rt = IoRuntime::new(2).unwrap();
    let paged = |pages: Vec<Vec<String>>, endless| {
        let pages = Arc::new(Pages {
            pages,
            endless,
            asked: AtomicUsize::new(0),
        });
        let mut b = backend(&rt).0;
        b.pages = Some(pages.clone());
        (b, pages)
    };
    let names = |of: &[&str]| -> Vec<String> { of.iter().map(|&n| n.into()).collect() };
    let entry = |path: &str, len: u64| Entry {
        path: path.into(),
        len,
        is_dir: len == 0,
    };

    let two = vec![
        names(&["study/z/", "study/", "study/b.dcm"]),
        names(&["study/a/", "study/c.dcm"]),
    ];
    let (b, asked) = paged(two.clone(), false);
    let all = [
        entry("study/a", 0),
        entry("study/b.dcm", 7),
        entry("study/c.dcm", 7),
        entry("study/z", 0),
    ];
    assert_eq!(block_on(b.list("study", 10)).unwrap(), all);
    assert_eq!(asked.asked.load(Ordering::SeqCst), 2);
    // enough entries: the next page is not asked for
    let (b, asked) = paged(two, false);
    assert_eq!(block_on(b.list("study", 1)).unwrap().len(), 1);
    assert_eq!(asked.asked.load(Ordering::SeqCst), 1);

    // a service that ignores the delimiter: the objects of a directory are one entry, on any page
    let deep = vec![
        names(&["study/a/1", "study/a/b/2", "study/b.dcm"]),
        names(&["study/a/3", "study/c.dcm", "study/z/"]),
    ];
    let (b, _) = paged(deep, false);
    assert_eq!(block_on(b.list("study", 10)).unwrap(), all);

    // more than a listing reads, and pages of nothing without end
    let thousand = |page| (0..1000).map(|i| format!("study/{page}-{i}")).collect();
    let (b, asked) = paged((0..20).map(thousand).collect(), false);
    let e = block_on(b.list("study", usize::MAX)).unwrap_err();
    assert!(e.to_string().contains("more than 10000 objects"), "{e}");
    assert_eq!(asked.asked.load(Ordering::SeqCst), 11);
    // the page that goes past the limit gives as many entries as were asked for: still too many,
    // unless no more than the limit were asked for
    let (b, _) = paged((0..20).map(thousand).collect(), false);
    let e = block_on(b.list("study", LISTED_OBJECTS + 1)).unwrap_err();
    assert!(e.to_string().contains("more than 10000 objects"), "{e}");
    let (b, _) = paged((0..20).map(thousand).collect(), false);
    let first = block_on(b.list("study", LISTED_OBJECTS)).unwrap();
    assert_eq!(first.len(), LISTED_OBJECTS);
    // a page past a lower limit, and one entry asked for: it is given
    let sixty = (0..60).map(|i| format!("study/{i}")).collect();
    let (mut b, _) = paged(vec![sixty], false);
    b.listed = 50;
    assert_eq!(block_on(b.list("study", 1)).unwrap().len(), 1);
    let (mut b, asked) = paged(vec![Vec::new()], true);
    b.listed = 50;
    let e = block_on(b.list("study", 10)).unwrap_err();
    assert!(e.to_string().contains("more than 50 objects"), "{e}");
    assert_eq!(asked.asked.load(Ordering::SeqCst), 51);
}

/// A prefix whose one entry is a subdirectory of more objects than a
/// listing reads is one entry. `is_dir` asks for one entry (`has_below`) and
/// stops at the first object.
#[test]
fn one_large_subdirectory_is_one_entry() {
    let rt = IoRuntime::new(4).unwrap();
    let (b, mem) = backend(&rt);
    let m = Arc::clone(&mem);
    rt.handle.block_on(async move {
        for i in 0..LISTED_OBJECTS + 1 {
            let p = ObjPath::from(format!("one/series/{i:05}.dcm"));
            m.put(&p, Bytes::from_static(b"x").into()).await.unwrap();
        }
    });
    let got = block_on(b.list("one", 1));
    assert!(
        matches!(&got, Ok(v) if v.len() == 1 && v[0].is_dir),
        "{got:?}"
    );
}

/// A listing that is not in key order (`ObjectStore::list` does not promise one) still gives every
/// entry of a prefix.
#[test]
fn an_unordered_listing_loses_no_entry() {
    let rt = IoRuntime::new(4).unwrap();
    let store = Faulty::new();
    store.list_reversed();
    for k in ["s/a.txt", "s/b/1", "s/b/2", "s/c/1"] {
        Faulty::put(&store, k, pattern(3));
    }
    let b = over(&rt, &store);
    let got: Vec<(String, bool)> = block_on(b.list("s", 10))
        .unwrap()
        .into_iter()
        .map(|e| (e.path, e.is_dir))
        .collect();
    assert_eq!(
        got,
        [("s/a.txt", false), ("s/b", true), ("s/c", true)].map(|(p, d)| (p.to_string(), d))
    );
}

/// After its runtime is gone (the engine dropped), a request fails; it does not hang.
#[test]
fn requests_after_the_runtime_fail() {
    let rt = IoRuntime::new(4).unwrap();
    let (b, _) = backend(&rt);
    drop(rt);
    assert!(matches!(
        block_on(b.head("a/x.bin")),
        Err(Error::Storage(_))
    ));
}

/// A back-end over `store`, which holds `a/x.bin` (1000 bytes) then.
fn over(rt: &IoRuntime, store: &Arc<Faulty>) -> ObjectBackend {
    Faulty::put(store, "a/x.bin", pattern(1000));
    ObjectBackend {
        store: store.clone(),
        pages: None,
        runtime: rt.handle(),
        name: "mem://faulty".into(),
        listed: LISTED_OBJECTS,
        hedge: None,
        slots: Arc::new(FreeSlots::new(Weak::new())),
        on_the_way: Arc::default(),
        late: LATE,
    }
}

fn is_short_read<T: std::fmt::Debug>(r: Result<T>) -> bool {
    match r {
        Err(Error::Storage(e)) => e.class == StorageClass::ShortRead,
        other => panic!("a wrong reply was taken: {other:?}"),
    }
}

/// The adapter's own calls of the checks:
/// a range GET answered with another range, or with a short body said to be the range,
/// and a first block answered from another offset, are refused, not handed on.
#[test]
fn a_store_that_lies_is_refused() {
    let rt = IoRuntime::new(4).unwrap();
    let store = Faulty::new();
    let b = over(&rt, &store);
    store.sticky(Some(Fault::Shift(1)));
    // the store answers 101..111: never sliced as 100..110
    assert!(is_short_read(block_on(b.get_ranges(
        "a/x.bin",
        None,
        &[100..110]
    ))));
    // its first block from byte 1
    assert!(is_short_read(block_on(b.open("a/x.bin", 256, None))));
    store.sticky(Some(Fault::Short(1)));
    // 9 bytes said to be 100..110
    assert!(is_short_read(block_on(b.get_ranges(
        "a/x.bin",
        None,
        &[0..10, 100..110]
    ))));
    assert!(is_short_read(block_on(b.open("a/x.bin", 256, None))));
    // the store itself, asked honestly, answers: the lies are the only failures above
    store.disarm();
    assert_eq!(
        block_on(b.get_ranges("a/x.bin", None, &[100..110])).unwrap()[0].as_ref(),
        &pattern(1000)[100..110]
    );
}

/// Waits up to 10 s for `done`, polled.
fn within_10s(done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// A request whose caller drops its future ends. Its task on the runtime is
/// aborted, so the store's request it runs is dropped, whether the future was polled or
/// not.
#[test]
fn a_dropped_request_ends_its_task() {
    let rt = IoRuntime::new(4).unwrap();
    for polled in [false, true] {
        let store = Faulty::new();
        let b = over(&rt, &store);
        store.sticky(Some(Fault::Hang));
        let mut fut = b.get_blocks("a/x.bin", None, 0..10, 10, None);
        if polled {
            let mut cx = Context::from_waker(Waker::noop());
            assert!(fut.as_mut().poll(&mut cx).is_pending());
        }
        assert!(
            within_10s(|| store.hanging() == 1),
            "the request never started"
        );
        assert!(store.flying() == 1);
        drop(fut);
        assert!(
            within_10s(|| store.flying() == 0),
            "polled {polled}: the request's task runs on after its future was dropped"
        );
    }
}

/// An engine whose remotes the tests below look into.
fn engine() -> crate::api::Engine {
    crate::api::Engine::builder().threads(1).build().unwrap()
}

/// A slide's key is read as it is written, whatever its characters, by a URL and by a
/// caller's client: neither encoded nor cut. A listing gives keys of the same form,
/// which open the objects they name.
#[rstest::rstest]
#[case::brackets_and_space("slide [1].svs")]
#[case::tilde("lab~a/slide.svs")]
#[case::percent("my%20slides/a%20b.svs")]
#[case::query("a/x.svs?versionId=1")]
#[case::hash("a#1/x#2.svs")]
#[case::accents("été/lame*{1}.svs")]
fn keys_are_read_as_they_are(#[case] key: &str) {
    let rt = IoRuntime::new(1).unwrap();
    let mem: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    // the key itself: `ObjPath::from` would encode it
    let at = ObjPath::parse(key).unwrap();
    assert_eq!(at.as_ref(), key);
    rt.handle
        .block_on(mem.put(&at, pattern(100).into()))
        .unwrap();
    let engine = engine();
    let remotes = engine.remotes();
    remotes.with_client("mem://b", Arc::clone(&mem)).unwrap();
    let (by_url, url_name, _) = remotes.dir_of(&format!("mem://b/{key}")).unwrap();
    let (by_client, client_name) = remotes.store_dir(mem, key).unwrap();
    for (dir, name) in [(by_url, url_name), (by_client, client_name)] {
        assert!(key.ends_with(&name), "{name}");
        assert_eq!(block_on(dir.open(&name)).unwrap().len(), 100);
        let listed = block_on(dir.list("", 10)).unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(
            (listed[0].path.as_str(), listed[0].len),
            (name.as_str(), 100)
        );
        assert_eq!(block_on(dir.open(&listed[0].path)).unwrap().len(), 100);
    }
}

/// A key the clients cannot name is refused: read without its empty part, it would be
/// another object's.
#[rstest::rstest]
#[case::empty_part("a//b.svs")]
#[case::dot("a/./b.svs")]
#[case::dot_dot("a/../b.svs")]
#[case::control_character("a/b\n.svs")]
fn keys_no_object_has_are_refused(#[case] key: &str) {
    let engine = engine();
    let remotes = engine.remotes();
    let mem: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    remotes.with_client("mem://b", Arc::clone(&mem)).unwrap();
    let refused = |e: Option<Error>| {
        let location = matches!(
            e,
            Some(Error::InvalidRequest(InvalidRequest::Location { .. }))
        );
        assert!(location, "{key:?}: {e:?}");
    };
    refused(remotes.dir_of(&format!("mem://b/{key}")).err());
    refused(remotes.dir_of(&format!("mem://b//{key}")).err());
    refused(remotes.store_dir(mem, key).err());
}

/// A file a slide names with such a key does not exist: it is not a wrong request of
/// the caller's.
#[test]
fn companions_no_object_can_be_are_not_found() {
    let rt = IoRuntime::new(1).unwrap();
    let (b, _) = backend(&rt);
    for key in ["a//x.bin", "a/x.bin\n", "/a/x.bin"] {
        let missing = |e: Option<Error>| {
            assert!(matches!(e, Some(Error::NotFound { .. })), "{key:?}: {e:?}");
        };
        missing(block_on(b.head(key)).err());
        missing(block_on(b.open(key, 10, None)).err());
        missing(block_on(b.get_ranges(key, None, &[0..1])).err());
        assert_eq!(block_on(b.list(key, 10)).unwrap(), []);
    }
}

/// An HTTP(S) URL with a query or a fragment is refused, its secrets left out of the
/// message, before the I/O runtime starts; so is one whose path is no key.
#[cfg(feature = "http")]
#[rstest::rstest]
#[case::query("https://u:hunter2@h/x.svs?X-Amz-Signature=hunter2", "https://h/x.svs")]
#[case::query_without_path("https://h?sig=hunter2", "https://h")]
#[case::fragment("http://h/x.svs#hunter2", "http://h/x.svs")]
#[case::hash_in_password("https://u:hunter2#hunter2@h/x.svs", "https://h/x.svs")]
#[case::empty_part("https://h/a//x.svs", "https://h/a//x.svs")]
#[case::empty_first_part("https://h//x.svs", "https://h//x.svs")]
#[case::encoded_slash("https://h/a%2Fx.svs", "https://h/a%2Fx.svs")]
#[case::encoded_dots("https://h/%2e%2e/x.svs", "https://h/%2e%2e/x.svs")]
fn http_urls_that_name_no_object_are_refused(#[case] url: &str, #[case] shown: &str) {
    let engine = engine();
    let remotes = engine.remotes();
    let e = remotes.dir_of(url).err().expect("refused");
    assert!(
        matches!(&e, Error::InvalidRequest(InvalidRequest::Location { location, .. })
            if location == shown),
        "{e:?}"
    );
    assert!(!format!("{e} {e:?}").contains("hunter2"), "{e:?}");
    assert!(lock(&remotes.live).is_none(), "the I/O runtime started");
}

/// A URL no client reads is refused before the I/O runtime starts: an
/// unknown scheme.
#[test]
fn an_unknown_scheme_starts_no_runtime() {
    let engine = engine();
    let remotes = engine.remotes();
    for url in [
        "ftp://h/slide.tif",
        "S4://b/slide.tif",
        "x-y://b/k/slide.tif",
    ] {
        assert!(
            matches!(
                remotes.dir_of(url),
                Err(Error::InvalidRequest(InvalidRequest::Location { .. }))
            ),
            "{url}"
        );
    }
    assert!(lock(&remotes.live).is_none(), "the I/O runtime started");
}

/// A URL of a known scheme whose feature this build leaves out is refused
/// as such, before the I/O runtime starts. Runs in the builds that leave one out.
#[cfg(not(all(feature = "s3", feature = "gcs", feature = "azure", feature = "http")))]
#[test]
fn a_scheme_whose_feature_is_off_starts_no_runtime() {
    let engine = engine();
    let remotes = engine.remotes();
    let off = [
        ("s3://b/slide.tif", "s3", cfg!(feature = "s3")),
        ("gs://b/slide.tif", "gcs", cfg!(feature = "gcs")),
        ("az://b/slide.tif", "azure", cfg!(feature = "azure")),
        ("https://h/slide.tif", "http", cfg!(feature = "http")),
    ];
    for (url, feature, _) in off.iter().filter(|(_, _, on)| !on) {
        match remotes.dir_of(url) {
            Err(Error::FeatureDisabled(f)) => assert_eq!(f, *feature),
            Err(e) => panic!("{url}: {e}"),
            Ok(_) => panic!("{url}: opened"),
        }
        assert!(
            lock(&remotes.live).is_none(),
            "{url}: the I/O runtime started"
        );
    }
}

/// Past 256 clients, the clients no slide holds are dropped; one a
/// directory still holds stays.
#[cfg(feature = "http")]
#[test]
fn idle_clients_are_dropped_past_256() {
    let max_clients = StoreOptions::default().max_clients;
    let engine = engine();
    let remotes = engine.remotes();
    let (held, _, _) = remotes.dir_of("http://host-0.invalid/slide.tif").unwrap();
    for i in 1..=max_clients + 44 {
        let (dir, name, _) = remotes
            .dir_of(&format!("http://host-{i}.invalid/d/slide.tif"))
            .unwrap();
        assert_eq!(name, "slide.tif");
        drop(dir);
    }
    let live = lock(&remotes.live).clone().expect("the store is live");
    let clients = lock(&live.clients);
    assert!(
        clients.len() <= max_clients,
        "{} clients kept, {max_clients} at most",
        clients.len()
    );
    assert!(
        clients.contains_key("http://host-0.invalid"),
        "the client a directory holds was dropped"
    );
    assert!(clients.contains_key(&format!("http://host-{}.invalid", max_clients + 44)));
    drop(clients);
    drop(held);
}

/// A back-end over a store of 9 MiB at `long`, with four request slots: three for parts, one that
/// stays free. The store is given too: its slots are taken while it lives.
fn long(rt: &IoRuntime) -> (ObjectBackend, Arc<Faulty>, Store, Vec<u8>) {
    let faulty = Faulty::new();
    let data = pattern(9 << 20);
    Faulty::put(&faulty, "long", data.clone());
    let opts = StoreOptions::default().max_requests(4);
    let store = Store::new(opts, Limits::default(), Arc::new(Inline)).unwrap();
    let backend = ObjectBackend {
        store: faulty.clone(),
        pages: None,
        runtime: rt.handle(),
        name: "mem://b".into(),
        listed: LISTED_OBJECTS,
        hedge: None,
        slots: Arc::new(FreeSlots::new(store.downgrade())),
        on_the_way: Arc::default(),
        late: LATE,
    };
    (backend, faulty, store, data)
}

/// The 8 MiB from byte 1000 of `long`: exact, in blocks of `block` bytes, sent as four parts.
fn assert_in_parts(b: &ObjectBackend, faulty: &Faulty, data: &[u8], block: usize) {
    let before = faulty.gets();
    let range = 1000..(8 << 20) + 1000;
    let got = block_on(b.get_blocks("long", None, range, block, None)).unwrap();
    let want: Vec<&[u8]> = data[1000..(8 << 20) + 1000].chunks(block).collect();
    assert!(got.iter().map(|b| &b[..]).eq(want), "blocks of {block}");
    assert_eq!(faulty.gets() - before, 4);
}

/// A long GET is sent as parts at once, whose replies make the range: in one buffer, or in the
/// blocks asked.
#[rstest]
fn a_long_get_is_sent_in_parts(#[values(WHOLE, 1 << 20, 3 << 20)] block: usize) {
    let rt = IoRuntime::new(2).unwrap();
    let (b, faulty, store, data) = long(&rt);
    faulty.sticky(Some(Fault::Slow(Duration::from_millis(50))));
    let range = 1000..(8 << 20) + 1000;
    let got = block_on(b.get_blocks("long", None, range, block, None)).unwrap();
    let want: Vec<&[u8]> = data[1000..(8 << 20) + 1000].chunks(block).collect();
    assert!(got.iter().map(|b| &b[..]).eq(want));
    let parts = if block == 3 << 20 { 2 } else { 4 };
    assert_eq!((faulty.gets(), faulty.most_flying()), (parts, parts));
    assert_eq!(store.stats().requests, parts - 1, "the caller counts one");
}

/// A part whose reply fails, or is not what was asked, fails the GET; its slots are free
/// after it, and nothing counts as on its way.
#[rstest]
#[case::error(Fault::Fail)]
#[case::short(Fault::Short(1))]
#[case::long(Fault::Long(1))]
#[case::other_range(Fault::Shift(1))]
fn a_failed_part_fails_the_get(#[case] fault: Fault, #[values(WHOLE, 1 << 20)] block: usize) {
    let rt = IoRuntime::new(2).unwrap();
    let (b, faulty, _store, data) = long(&rt);
    faulty.arm(Fault::Slow(Duration::ZERO), 2);
    faulty.arm(fault, 1);
    let range = 1000..(8 << 20) + 1000;
    assert!(block_on(b.get_blocks("long", None, range, block, None)).is_err());
    faulty.disarm();
    assert_in_parts(&b, &faulty, &data, block);
}

/// The request slots of `store` that are free now.
fn free_slots(store: &Store) -> usize {
    let limiter = &store.downgrade().upgrade().unwrap().limiter;
    std::iter::from_fn(|| limiter.try_slot(None))
        .collect::<Vec<_>>()
        .len()
}

/// The parts of a long GET hold their slots, all but a quarter, and count its bytes as on their
/// way until they end. Given up, it stops them all and gives both back.
#[test]
fn a_long_get_given_up_stops_its_parts() {
    let rt = IoRuntime::new(2).unwrap();
    let (b, faulty, store, data) = long(&rt);
    faulty.sticky(Some(Fault::Hang));
    let get = b.get_blocks("long", None, 1000..(8 << 20) + 1000, WHOLE, None);
    let t = Instant::now();
    while faulty.hanging() < 4 {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "the parts are not sent"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!((free_slots(&store), b.on_the_way.bytes()), (1, 8 << 20));
    drop(get);
    while faulty.flying() > 0 || (free_slots(&store), b.on_the_way.bytes()) != (4, 0) {
        assert!(t.elapsed() < Duration::from_secs(20), "the parts go on");
        std::thread::sleep(Duration::from_millis(1));
    }
    faulty.disarm();
    assert_in_parts(&b, &faulty, &data, WHOLE);
}

/// The first client that needs TLS starts the random generator of its library, a plain HTTP one
/// does not.
#[cfg(feature = "http")]
#[test]
fn a_tls_client_starts_the_random_generator() {
    let engine = engine();
    let remotes = engine.remotes();
    for (url, started) in [
        ("http://host.invalid/slide.tif", false),
        ("https://host.invalid/slide.tif", true),
    ] {
        remotes.dir_of(url).unwrap();
        let live = remotes.live().unwrap();
        assert_eq!(
            live.generator_started.load(Ordering::Relaxed),
            started,
            "{url}"
        );
    }
}
