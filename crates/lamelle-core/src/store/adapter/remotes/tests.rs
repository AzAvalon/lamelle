use std::{
    ops::Range,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Waker},
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures_util::stream::BoxStream;
use object_store::{
    CopyOptions, GetOptions, GetRange, GetResult, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore, ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult,
    memory::InMemory, path::Path as ObjPath,
};

use super::{
    IoRuntime, ObjectBackend,
    errors::store_err,
    reply::{check_first, check_len, check_range, collect},
};
use crate::{
    core::{
        error::{Error, InvalidRequest, Result, StorageClass},
        io::{Entry, Version},
        sync::lock,
        task::block_on,
    },
    store::{Backend, Opened, backend::FillBlocks},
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
            runtime: rt.handle(),
            name: "mem://b".into(),
            listed: LISTED_OBJECTS,
            hedge: None,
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

/// A body without a byte has no block, one without an end is cut, and a chunk that is
/// all of the body is handed on as it is, not copied.
#[test]
fn bodies_of_no_chunk_one_chunk_and_no_end() {
    use futures_util::stream::{empty, iter, repeat_with};

    assert!(block_on(collect(empty(), 0, 10)).unwrap().is_empty());
    let endless = repeat_with(|| Ok(Bytes::from(vec![0; 1 << 16])));
    assert!(block_on(collect(endless, 1 << 20, usize::MAX)).is_err());
    let chunk = Bytes::from(vec![3u8; 4096]);
    let got = block_on(collect(iter([Ok(chunk.clone())]), 4096, 4096)).unwrap();
    assert_eq!(got[0].as_ptr(), chunk.as_ptr());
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

/// A store whose listing is not in key order (`ObjectStore::list` does
/// not promise one; `list_with_offset`'s default filters that listing) still lists
/// every entry of a prefix.
#[test]
fn review3_an_unordered_listing_loses_no_entry() {
    let rt = IoRuntime::new(4).unwrap();
    let store = Liar {
        inner: InMemory::new(),
        lie: Lie::Reversed,
        hung: Arc::default(),
    };
    for k in ["s/a.txt", "s/b/1", "s/b/2", "s/c/1"] {
        rt.handle
            .block_on(store.inner.put(&ObjPath::from(k), pattern(3).into()))
            .unwrap();
    }
    let b = ObjectBackend {
        store: Arc::new(store),
        runtime: rt.handle(),
        name: "mem://unordered".into(),
        listed: LISTED_OBJECTS,
        hedge: None,
    };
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

/// How [`Liar`] answers a GET of a range.
#[derive(Clone, Copy, Debug)]
enum Lie {
    /// The bytes one further on, and the range they are.
    Shifted,
    /// One byte fewer than asked, said to be the range asked.
    Short,
    /// No answer ever: the request waits until it is dropped.
    Hang,
    /// GETs answered honestly, listings in reverse key order (the order
    /// of `ObjectStore::list` is not guaranteed; a WebDAV server answers in its own).
    Reversed,
}

/// What a hanging request of [`Liar`] did: started, then dropped.
#[derive(Debug, Default)]
struct Hung {
    started: AtomicBool,
    dropped: AtomicBool,
}

/// Marks its request dropped.
struct DropFlag(Arc<Hung>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.dropped.store(true, Ordering::SeqCst);
    }
}

/// A store in memory whose ranged GETs lie (a server or a store of another kind that
/// does not answer what was asked). Written out by hand: `object_store`'s trait is
/// `async_trait`, which this crate does not depend on.
#[derive(Debug)]
struct Liar {
    inner: InMemory,
    lie: Lie,
    hung: Arc<Hung>,
}

impl std::fmt::Display for Liar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Liar({:?})", self.lie)
    }
}

type Fut<'a, T> = Pin<Box<dyn Future<Output = object_store::Result<T>> + Send + 'a>>;

impl ObjectStore for Liar {
    fn put_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        location: &'life1 ObjPath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Fut<'async_trait, PutResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.put_opts(location, payload, opts)
    }

    fn put_multipart_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        location: &'life1 ObjPath,
        opts: PutMultipartOptions,
    ) -> Fut<'async_trait, Box<dyn MultipartUpload>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.put_multipart_opts(location, opts)
    }

    fn get_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        location: &'life1 ObjPath,
        mut options: GetOptions,
    ) -> Fut<'async_trait, GetResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let asked = match &options.range {
                Some(GetRange::Bounded(r)) => Some(r.clone()),
                _ => None,
            };
            match (self.lie, asked) {
                (Lie::Hang, _) => {
                    let _flag = DropFlag(Arc::clone(&self.hung));
                    self.hung.started.store(true, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                    unreachable!("a pending future never ends")
                }
                (Lie::Shifted, Some(r)) => {
                    options.range = Some((r.start + 1..r.end + 1).into());
                    self.inner.get_opts(location, options).await
                }
                (Lie::Short, Some(r)) => {
                    options.range = Some((r.start..r.end - 1).into());
                    let mut got = self.inner.get_opts(location, options).await?;
                    got.range = r;
                    Ok(got)
                }
                (_, None) | (Lie::Reversed, _) => self.inner.get_opts(location, options).await,
            }
        })
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<ObjPath>>,
    ) -> BoxStream<'static, object_store::Result<ObjPath>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&ObjPath>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        use futures_util::StreamExt;
        let listed = self.inner.list(prefix);
        if !matches!(self.lie, Lie::Reversed) {
            return listed;
        }
        Box::pin(
            futures_util::stream::once(async move {
                let mut all: Vec<_> = listed.collect().await;
                all.reverse();
                futures_util::stream::iter(all)
            })
            .flatten(),
        )
    }

    fn list_with_delimiter<'life0, 'life1, 'async_trait>(
        &'life0 self,
        prefix: Option<&'life1 ObjPath>,
    ) -> Fut<'async_trait, ListResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.list_with_delimiter(prefix)
    }

    fn copy_opts<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        from: &'life1 ObjPath,
        to: &'life2 ObjPath,
        options: CopyOptions,
    ) -> Fut<'async_trait, ()>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.copy_opts(from, to, options)
    }
}

/// A back-end over a [`Liar`] holding `a/x.bin` (1000 bytes).
fn liar(rt: &IoRuntime, lie: Lie) -> (ObjectBackend, Arc<Hung>) {
    let hung = Arc::new(Hung::default());
    let store = Liar {
        inner: InMemory::new(),
        lie,
        hung: Arc::clone(&hung),
    };
    rt.handle
        .block_on(
            store
                .inner
                .put(&ObjPath::from("a/x.bin"), pattern(1000).into()),
        )
        .unwrap();
    let b = ObjectBackend {
        store: Arc::new(store),
        runtime: rt.handle(),
        name: "mem://liar".into(),
        listed: LISTED_OBJECTS,
        hedge: None,
    };
    (b, hung)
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
    let (shifted, _) = liar(&rt, Lie::Shifted);
    // the store answers 101..111: never sliced as 100..110
    assert!(is_short_read(block_on(shifted.get_ranges(
        "a/x.bin",
        None,
        &[100..110]
    ))));
    // its first block from byte 1
    assert!(is_short_read(block_on(shifted.open("a/x.bin", 256, None))));
    let (short, _) = liar(&rt, Lie::Short);
    // 9 bytes said to be 100..110
    assert!(is_short_read(block_on(short.get_ranges(
        "a/x.bin",
        None,
        &[0..10, 100..110]
    ))));
    assert!(is_short_read(block_on(short.open("a/x.bin", 256, None))));
    // the store itself, asked honestly, answers: the lies are the only failures above
    let (honest, _) = backend(&rt);
    assert_eq!(
        block_on(honest.get_ranges("a/x.bin", None, &[100..110])).unwrap()[0].as_ref(),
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
        let (b, hung) = liar(&rt, Lie::Hang);
        let mut fut = b.get_blocks("a/x.bin", None, 0..10, 10);
        if polled {
            let mut cx = Context::from_waker(Waker::noop());
            assert!(fut.as_mut().poll(&mut cx).is_pending());
        }
        assert!(
            within_10s(|| hung.started.load(Ordering::SeqCst)),
            "the request never started"
        );
        assert!(!hung.dropped.load(Ordering::SeqCst));
        drop(fut);
        assert!(
            within_10s(|| hung.dropped.load(Ordering::SeqCst)),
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
    let max_clients = crate::store::StoreOptions::default().max_clients;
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
