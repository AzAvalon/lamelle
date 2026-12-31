//! Slides on a real HTTP server of this machine: names a URL must encode, the files a slide has
//! beside it, and failures that keep the credentials of their URL to themselves.
#![cfg_attr(
    target_pointer_width = "32",
    allow(dead_code, unused_imports, reason = "every test is ignored there")
)]

use std::{
    error::Error as StdError,
    fmt::Write as _,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Waker},
    time::Duration,
};

use futures_util::future::join;
use object_store::{ClientOptions, RetryConfig, http::HttpBuilder};
use rstest::rstest;

use lamelle_testkit::zarr::{ZARR_DIR, Zarr};

use super::server::{Files, Request, decoded, encoded, reply, serve, several_files_read_exactly};
use crate::{
    ByteSize, ReadRequest,
    api::{Engine, Location},
    core::{
        error::{Error, ErrorKind, StorageClass},
        io::{Access, Advice, Dir, MemDir, ProfileId},
        task::block_on,
    },
    store::StoreOptions,
};

/// A WebDAV server of `files`, by their paths from its root: ranged GETs, HEADs and listings.
fn webdav(files: Files) -> SocketAddr {
    serve(move |r| dav(&files, "404 Not Found", r))
}

/// The answer of a WebDAV server of `files` to `r`: `no_file` for a path that is not a file.
fn dav(files: &Files, no_file: &str, r: &Request) -> Vec<u8> {
    let path = decoded(&r.target);
    let path = path.trim_start_matches('/');
    if r.method == "PROPFIND" {
        let mut xml = String::from("<D:multistatus xmlns:D=\"DAV:\">");
        for (p, b) in files
            .iter()
            .filter(|(p, _)| p.starts_with(&format!("{path}/")))
        {
            write!(
                xml,
                "<D:response><D:href>/{}</D:href><D:propstat><D:prop>\
                     <D:getlastmodified>Wed, 21 Oct 2015 07:28:00 GMT</D:getlastmodified>\
                     <D:getcontentlength>{}</D:getcontentlength><D:resourcetype/></D:prop>\
                     <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                encoded(p),
                b.len()
            )
            .unwrap();
        }
        xml.push_str("</D:multistatus>");
        return reply("207 Multi-Status", "", xml.as_bytes());
    }
    let Some((_, bytes)) = files.iter().find(|(p, _)| p == path) else {
        return reply(no_file, "", b"");
    };
    let tag = "ETag: \"1\"\r\nAccept-Ranges: bytes\r\n";
    if r.method == "HEAD" {
        // the length of the object, without its body
        let mut head = reply("200 OK", tag, bytes);
        head.truncate(head.len() - bytes.len());
        return head;
    }
    if bytes.is_empty() {
        // no range is within an empty file
        return reply("416 Range Not Satisfiable", tag, b"");
    }
    r.part_of(bytes, tag)
}

/// The synthetic slide `name`, its files under `d/`, and the path of the slide there.
fn slide_of_files(name: &str) -> (Files, String) {
    let mut all = lamelle_testkit::corpus::synthetic();
    let slide = all.swap_remove(all.iter().position(|s| s.name == name).unwrap());
    let files = slide.files.into_iter().map(|(p, b)| (format!("d/{p}"), b));
    (files.collect(), format!("d/{}", slide.open))
}

/// A directory opens though its server answers the GET of its path with an error of its own.
#[rstest]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn a_directory_opens_whatever_the_error_of_its_get(
    #[values(
        "403 Forbidden",
        "412 Precondition Failed",
        "429 Too Many Requests",
        "500 Internal Server Error",
        "503 Service Unavailable"
    )]
    status: &'static str,
) {
    let (files, open) = slide_of_files("dicom-series");
    let addr = serve(move |r| dav(&files, status, r));
    let (engine, _) = dir_on(addr, 0, Duration::from_secs(5));
    let slide = engine.open(format!("http://{addr}/{open}").as_str());
    assert_eq!(slide.unwrap().levels().len(), 2);
}

/// A slide of several files opened again once its server no longer answers waits for its own file
/// once: the replay of the last open asks for it, and its timeout is the open's.
#[rstest]
#[case::vmu("vmu-three-columns")]
#[case::dicom_series("dicom-series")]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn an_open_replayed_on_a_silent_store_waits_once(#[case] name: &str) {
    const RETRIES: usize = 1;
    let (files, open) = slide_of_files(name);
    let silent = Arc::<AtomicBool>::default();
    let seen = Arc::<Mutex<Vec<String>>>::default();
    let addr = {
        let (silent, seen) = (Arc::clone(&silent), Arc::clone(&seen));
        serve(move |r| {
            if silent.load(Ordering::SeqCst) {
                seen.lock()
                    .unwrap()
                    .push(format!("{} {}", r.method, r.target));
                std::thread::sleep(Duration::from_secs(60));
            }
            dav(&files, "404 Not Found", r)
        })
    };
    let (engine, _) = dir_on(addr, RETRIES, Duration::from_secs(1));
    let url = format!("http://{addr}/{open}");
    drop(engine.open(url.as_str()).unwrap());
    silent.store(true, Ordering::SeqCst);
    let e = engine.open(url.as_str()).err().unwrap();
    assert!(e.timed_out(), "{e}");
    let seen = seen.lock().unwrap();
    let own = format!("GET /{open}");
    let tries = seen.iter().filter(|r| **r == own).count();
    assert_eq!(tries, RETRIES + 1, "{seen:?}");
    assert!(seen.len() > tries, "nothing was replayed: {seen:?}");
}

/// Slides of several files in a directory whose name a URL encodes read as from memory: the
/// path of the URL is decoded once.
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn slides_under_names_a_url_encodes_read_exactly() {
    several_files_read_exactly("my slides/lame [1]~ 100%20?#é", |_, files, key| {
        format!("http://{}/{}", webdav(files), encoded(key))
    });
}

/// The keys a listing of a WebDAV server gives open the objects they name.
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn listed_names_open_their_objects() {
    let names = ["a [1].dcm", "b%20c.dcm", "d~.dcm", "slide.dcm"];
    let addr = webdav(
        names
            .iter()
            .map(|n| (format!("my dir/{n}"), n.as_bytes().to_vec()))
            .collect(),
    );
    let engine = Engine::builder().threads(1).build().unwrap();
    let url = format!("http://{addr}/my%20dir/slide.dcm");
    let (dir, name, _) = engine.remotes().dir_of(&url).unwrap();
    assert_eq!(name, "slide.dcm");
    let listed = block_on(dir.list("", 10)).unwrap();
    let paths: Vec<&str> = listed.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, names);
    for e in &listed {
        assert_eq!(block_on(dir.open(&e.path)).unwrap().len(), e.len);
    }
}

/// Everything an application can print of an error holds neither the password nor the signature.
fn assert_no_secret(e: &Error) {
    let mut shown = format!("{e} {e:?}");
    let mut cause = StdError::source(e);
    while let Some(c) = cause {
        write!(shown, " {c} {c:?}").unwrap();
        cause = c.source();
    }
    assert!(!shown.contains("hunter2"), "{shown}");
    assert!(!shown.contains("deadbeef"), "{shown}");
}

/// A request refused or failed by its server says why, and shows nothing of the credentials and
/// the query its URL holds: opens and listings, of a URL and of a caller's client.
#[rstest]
#[case::refused("403 Forbidden", "403", StorageClass::Denied)]
#[case::failed("500 Internal Server Error", "500", StorageClass::Server)]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn failed_requests_keep_their_secrets(
    #[case] status: &'static str,
    #[case] code: &str,
    #[case] class: StorageClass,
) {
    let addr = serve(move |_| reply(status, "", b""));
    let once = StoreOptions::default().retries(0, Duration::from_secs(5));
    let engine = Engine::builder().threads(1).store(once).build().unwrap();
    let base = format!("http://user:hunter2@{addr}");
    let client = HttpBuilder::new()
        .with_url(format!("{base}/?X-Amz-Signature=deadbeef"))
        .with_client_options(ClientOptions::new().with_allow_http(true))
        .with_retry(RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        })
        .build()
        .unwrap();
    let remotes = engine.remotes();
    let (by_url, _, _) = remotes.dir_of(&format!("{base}/d/x.svs")).unwrap();
    // the key itself holds a signature too, by mistake
    let key = "d/x.svs?X-Amz-Signature=deadbeef";
    let (by_client, name) = remotes.store_dir(Arc::new(client), key).unwrap();
    let dirs: [(Arc<dyn Dir>, &str); 2] = [(by_url, "x.svs"), (by_client, &name)];
    for (dir, name) in dirs {
        let failures = [
            block_on(dir.open(name)).map(|_| ()),
            block_on(dir.list("", 10)).map(|_| ()),
        ];
        for r in failures {
            let e = r.unwrap_err();
            assert_no_secret(&e);
            assert!(e.to_string().contains(code), "the cause is told: {e}");
            match &e {
                Error::Storage(s) => assert_eq!(s.class, class, "{e}"),
                _ => panic!("{e:?}"),
            }
        }
    }
    let e = engine
        .open(format!("{base}/d/x.svs").as_str())
        .err()
        .unwrap();
    assert_no_secret(&e);
}

/// The directory of `/d/x.svs` on the server at `addr`, of an engine that sends no hedge, reads
/// nothing ahead and retries a request `retries` times.
fn dir_on(addr: SocketAddr, retries: usize, timeout: Duration) -> (Engine, Arc<dyn Dir>) {
    let opts = StoreOptions::default()
        .retries(retries, Duration::from_secs(20))
        .request_timeout(timeout)
        .readahead(ByteSize::ZERO)
        .hedge(false);
    let engine = Engine::builder().threads(1).store(opts).build().unwrap();
    let url = format!("http://{addr}/d/x.svs");
    let (dir, _, _) = engine.remotes().dir_of(&url).unwrap();
    (engine, dir)
}

/// The storage error of an open.
fn failed_open(dir: &Arc<dyn Dir>) -> (StorageClass, bool, String) {
    match block_on(dir.open("x.svs")).map(|b| b.len()) {
        Err(Error::Storage(e)) => (e.class, e.retryable, format!("{e} {e:?}")),
        other => panic!("{other:?}"),
    }
}

/// A failed request tells the class of its failure by its status, and whether it may succeed
/// later: exactly the failures of the server are worth another try.
#[rstest]
#[case::bad_request("400 Bad Request", "", StorageClass::Client, false)]
#[case::expired(
    "400 Bad Request",
    "<Error><Code>ExpiredToken</Code><Message>The provided token has expired.</Message></Error>",
    StorageClass::Denied,
    false
)]
#[case::unauthorized("401 Unauthorized", "", StorageClass::Denied, false)]
#[case::forbidden("403 Forbidden", "", StorageClass::Denied, false)]
#[case::changed("412 Precondition Failed", "", StorageClass::Changed, false)]
#[case::gone("410 Gone", "", StorageClass::Client, false)]
#[case::request_timeout("408 Request Timeout", "", StorageClass::Server, true)]
#[case::too_many("429 Too Many Requests", "", StorageClass::Server, true)]
#[case::internal("500 Internal Server Error", "", StorageClass::Server, true)]
#[case::unavailable("503 Service Unavailable", "", StorageClass::Server, true)]
// a body that is not text does not hide the status
#[case::binary_body("503 Service Unavailable", "\u{0}bin", StorageClass::Server, true)]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn failures_are_classed_by_their_status(
    #[case] status: &'static str,
    #[case] body: &'static str,
    #[case] class: StorageClass,
    #[case] retryable: bool,
) {
    let addr = serve(move |_| {
        let mut body = body.as_bytes().to_vec();
        if body.starts_with(b"\0") {
            body[0] = 0xff;
        }
        reply(status, "", &body)
    });
    let (_engine, dir) = dir_on(addr, 0, Duration::from_secs(5));
    let (got, again, text) = failed_open(&dir);
    assert_eq!((got, again), (class, retryable), "{text}");
    assert!(text.contains(&status[..3]), "the status is told: {text}");
}

/// A server that does not answer in time, and one that is not there.
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn requests_without_an_answer_are_worth_another_try() {
    let slow = serve(|_| {
        std::thread::sleep(Duration::from_millis(600));
        reply("200 OK", "", b"")
    });
    let (_engine, dir) = dir_on(slow, 0, Duration::from_millis(100));
    let (class, retryable, text) = failed_open(&dir);
    assert_eq!((class, retryable), (StorageClass::Timeout, true), "{text}");

    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    let (_engine, dir) = dir_on(addr, 0, Duration::from_secs(5));
    let (class, retryable, text) = failed_open(&dir);
    assert_eq!((class, retryable), (StorageClass::Server, true), "{text}");
}

/// S3 answers a wrong signature with the request it received, session token included: the error
/// shows the code and the message of the reply, and nothing else of it.
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn the_body_of_a_refusal_is_not_shown() {
    let long = "m".repeat(5_000);
    let body = format!(
        "<Error><Code>SignatureDoesNotMatch</Code><Message>The signature differs. {long}\
         </Message><CanonicalRequest>GET\n/x\nx-amz-security-token:hunter2\n</CanonicalRequest>\
         <StringToSign>deadbeef</StringToSign></Error>"
    );
    let addr = serve(move |_| reply("403 Forbidden", "", body.as_bytes()));
    let (_engine, dir) = dir_on(addr, 0, Duration::from_secs(5));
    let e = block_on(dir.open("x.svs")).map(|b| b.len()).unwrap_err();
    assert_no_secret(&e);
    let text = e.to_string();
    for told in ["403", "SignatureDoesNotMatch", "The signature differs."] {
        assert!(text.contains(told), "{told}: {text}");
    }
    assert!(text.len() < 1_000, "{} characters", text.len());
}

/// One read sends a request at most `max_retries + 1` times, the reads that wait for the same
/// bytes included: all get its error. An open that fails does not ask again with a HEAD.
#[rstest]
#[case::tiles(Access::Tiles)]
#[case::metadata(Access::Metadata)]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn a_failing_request_is_sent_as_often_as_the_settings_say(#[case] why: Access) {
    const RETRIES: usize = 2;
    let (failing, seen) = (
        Arc::new(AtomicBool::new(false)),
        Arc::<AtomicUsize>::default(),
    );
    let addr = {
        let (failing, seen) = (Arc::clone(&failing), Arc::clone(&seen));
        let bytes = vec![7u8; 4 << 20];
        serve(move |r| {
            seen.fetch_add(1, Ordering::SeqCst);
            if failing.load(Ordering::SeqCst) {
                return reply("503 Service Unavailable", "", b"");
            }
            r.part_of(&bytes, "ETag: \"1\"\r\nAccept-Ranges: bytes\r\n")
        })
    };
    let (_engine, dir) = dir_on(addr, RETRIES, Duration::from_secs(5));
    let blob = block_on(dir.open("x.svs")).unwrap();
    failing.store(true, Ordering::SeqCst);
    seen.store(0, Ordering::SeqCst);
    let ranges = [3 << 20..(3 << 20) + 1000];
    let (one, two) = block_on(join(blob.get(&ranges, why), blob.get(&ranges, why)));
    for got in [one, two] {
        match got {
            Err(Error::Storage(e)) => {
                assert_eq!((e.class, e.retryable), (StorageClass::Server, true));
                assert!(e.to_string().contains("503"), "{e}");
            }
            other => panic!("{:?}", other.map(|v| v.len())),
        }
    }
    assert_eq!(seen.swap(0, Ordering::SeqCst), RETRIES + 1, "a read");
    // an object not opened yet
    let (class, retryable, text) = failed_open(&dir_on(addr, RETRIES, Duration::from_secs(5)).1);
    assert_eq!((class, retryable), (StorageClass::Server, true), "{text}");
    assert_eq!(seen.load(Ordering::SeqCst), RETRIES + 1, "an open");
}

/// A request that fails once its read is given up is not sent again.
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn the_failed_request_of_a_dropped_read_is_not_sent_again() {
    let (failing, dropped) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let seen = Arc::<AtomicUsize>::default();
    let wait = |done: &dyn Fn() -> bool| {
        while !done() {
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let addr = {
        let (failing, dropped) = (Arc::clone(&failing), Arc::clone(&dropped));
        let seen = Arc::clone(&seen);
        let bytes = vec![7u8; 4 << 20];
        serve(move |r| {
            if failing.load(Ordering::SeqCst) {
                seen.fetch_add(1, Ordering::SeqCst);
                wait(&|| dropped.load(Ordering::SeqCst));
                return reply("503 Service Unavailable", "", b"");
            }
            r.part_of(&bytes, "ETag: \"1\"\r\nAccept-Ranges: bytes\r\n")
        })
    };
    let (_engine, dir) = dir_on(addr, 3, Duration::from_secs(5));
    let blob = block_on(dir.open("x.svs")).unwrap();
    blob.advise(Advice::Profile(ProfileId::APERIO));
    failing.store(true, Ordering::SeqCst);
    let ranges = [3 << 20..(3 << 20) + 1000];
    {
        let mut read = blob.get(&ranges, Access::Tiles);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(read.as_mut().poll(&mut cx).is_pending());
        wait(&|| seen.load(Ordering::SeqCst) == 1);
    }
    dropped.store(true, Ordering::SeqCst);
    // the first retry comes within a tenth of a second or two
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

/// An open that fails with an answer asks once whether its path is a directory. The error is the one of
/// the open, not of the listing.
#[rstest]
#[case::unavailable("503 Service Unavailable", &["GET", "GET", "GET", "PROPFIND"])]
#[case::missing("404 Not Found", &["GET", "PROPFIND"])]
#[case::refused("403 Forbidden", &["GET", "PROPFIND"])]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn a_failed_open_lists_its_path_and_keeps_its_error(
    #[case] status: &'static str,
    #[case] requests: &[&str],
) {
    let seen = Arc::<Mutex<Vec<String>>>::default();
    let methods = Arc::clone(&seen);
    let addr = serve(move |r| {
        methods.lock().unwrap().push(r.method.clone());
        // a listing that fails for another reason than the open
        let listing = r.method == "PROPFIND";
        reply(if listing { "410 Gone" } else { status }, "", b"")
    });
    let (engine, _) = dir_on(addr, 2, Duration::from_secs(5));
    let url = format!("http://{addr}/d/x.svs");
    let e = engine.open(url.as_str()).err().unwrap();
    assert_eq!(*seen.lock().unwrap(), requests, "{e}");
    match &e {
        Error::NotFound { .. } => assert!(status.starts_with("404"), "{e}"),
        _ => assert!(e.to_string().contains(status), "{e}"),
    }
    assert!(e.to_string().contains("d/x.svs"), "{e}");
    assert!(!e.to_string().contains("zarr.json"), "{e}");
}

/// An OME-Zarr image opens from a server that has no listings, by the address of its directory, with
/// a slash at its end or not, and by that of its `zarr.json`, which asks for no listing at all. A chunk
/// that is not stored is background.
#[rstest]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn an_ome_zarr_image_opens_from_a_server_without_listings(
    #[values(
        "403 Forbidden",
        "404 Not Found",
        "405 Method Not Allowed",
        "501 Not Implemented"
    )]
    listing: &'static str,
) {
    let z = Zarr {
        fill: 9,
        is_missing: |_, x, y, _| (x, y) == (1, 1),
        ..Zarr::default()
    };
    let seen = Arc::<Mutex<Vec<String>>>::default();
    let requests = Arc::clone(&seen);
    let files: Files = z
        .files()
        .into_iter()
        .map(|(p, b)| (format!("a b/{p}"), b))
        .collect();
    let addr = serve(move |r| {
        requests
            .lock()
            .unwrap()
            .push(format!("{} {}", r.method, decoded(&r.target)));
        if r.method == "PROPFIND" {
            reply(listing, "", b"")
        } else {
            dav(&files, "404 Not Found", r)
        }
    });
    let whole = ReadRequest::at_level(0, 0, 0, 100, 70);
    let mut mem = MemDir::new();
    for (path, bytes) in z.files() {
        mem = mem.with(&path, bytes).unwrap();
    }
    let documents = ["GET /a b/s.zarr/0/zarr.json", "GET /a b/s.zarr/1/zarr.json"];
    let of_a_directory = ["GET /a b/s.zarr", "PROPFIND /a b/s.zarr"];
    for (path, first) in [
        ("a%20b/s.zarr/zarr.json", &[][..]),
        ("a%20b/s.zarr", &of_a_directory),
        ("a%20b/s.zarr/", &of_a_directory),
    ] {
        let (engine, _) = dir_on(addr, 0, Duration::from_secs(5));
        let slide = engine.open(format!("http://{addr}/{path}").as_str());
        let slide = slide.unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut asked = std::mem::take(&mut *seen.lock().unwrap());
        asked[first.len()..].sort_unstable();
        let want: Vec<&str> = first
            .iter()
            .chain(&documents)
            .chain(&["GET /a b/s.zarr/zarr.json"])
            .copied()
            .collect();
        assert_eq!(asked, want, "{path}");
        let own = engine
            .open(Location::Dir(Arc::new(mem.clone()), ZARR_DIR.into()))
            .unwrap();
        let px = slide.read(whole).unwrap();
        assert_eq!(px, own.read(whole).unwrap(), "{path}");
        assert_eq!(px.as_bytes()[(40 * 100 + 40) * 3..][..3], [9; 3]);
        assert!(
            seen.lock().unwrap().iter().all(|r| r.starts_with("GET")),
            "{path}"
        );
        seen.lock().unwrap().clear();
    }
    let (engine, _) = dir_on(addr, 0, Duration::from_secs(5));
    for path in ["a%20b/none.zarr", "a%20b/none.zarr/zarr.json"] {
        let e = engine
            .open(format!("http://{addr}/{path}").as_str())
            .err()
            .unwrap();
        assert!(matches!(e, Error::NotFound { .. }), "{path}: {e}");
        assert!(e.to_string().contains("none.zarr"), "{e}");
    }
}

/// When neither the address of a directory nor the `zarr.json` in it opens a slide, the error is the one
/// that says why. That of the file: when the directory is only "not found", when the file may open
/// later, and when it is a damaged image or one that is not supported. That of the directory otherwise,
/// as when the file is a page of the server's own.
#[rstest]
#[case::file_refused("404 Not Found", Err("403 Forbidden"), &["403", "s.zarr/zarr.json"])]
#[case::file_unavailable("404 Not Found", Err("503 Service Unavailable"), &["503", "s.zarr/zarr.json"])]
#[case::later("403 Forbidden", Err("503 Service Unavailable"), &["503", "s.zarr/zarr.json"])]
#[case::file_missing("403 Forbidden", Err("404 Not Found"), &["403", "d/s.zarr"])]
#[case::both_refused("403 Forbidden", Err("400 Bad Request"), &["403", "d/s.zarr"])]
#[case::page("403 Forbidden", Ok("<!DOCTYPE html><title>Sign in</title>"), &["403", "d/s.zarr"])]
#[case::page_after_a_mark("503 Service Unavailable", Ok("\u{feff}\r\n <html>"), &["503", "d/s.zarr"])]
#[case::page_of_a_missing_one("404 Not Found", Ok("<html></html>"), &["not a JSON document"])]
#[case::empty("403 Forbidden", Ok(""), &["not a JSON document"])]
#[case::cut("403 Forbidden", Ok("\n{\"zarr_format\":3,"), &["not a JSON document"])]
#[case::cut_later("503 Service Unavailable", Ok("{\"zarr_format\":3,"), &["not a JSON document"])]
#[case::other_json("403 Forbidden", Ok("{}"), &["neither group nor array"])]
#[case::not_supported(
    "403 Forbidden",
    Ok(r#"{"zarr_format":3,"node_type":"array"}"#),
    &["an array on its own"]
)]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn the_error_of_an_address_says_why(
    #[case] directory: &'static str,
    #[case] file: Result<&'static str, &'static str>,
    #[case] says: &[&str],
) {
    let addr = serve(move |r| {
        if r.method == "PROPFIND" {
            return reply("405 Method Not Allowed", "", b"");
        }
        match file {
            _ if !r.target.ends_with("/zarr.json") => reply(directory, "", b""),
            Ok("") => reply("200 OK", "ETag: \"1\"\r\n", b""),
            Ok(body) => r.part_of(body.as_bytes(), "ETag: \"1\"\r\nAccept-Ranges: bytes\r\n"),
            Err(status) => reply(status, "", b""),
        }
    });
    let (engine, _) = dir_on(addr, 0, Duration::from_secs(5));
    let url = format!("http://{addr}/d/s.zarr");
    let e = engine.open(url.as_str()).err().unwrap();
    for part in says {
        assert!(e.to_string().contains(part), "{part}: {e}");
    }
    if directory.starts_with(says[0]) {
        assert!(!e.to_string().contains("zarr.json"), "{e}");
    }
}

/// A level whose document is damaged says so, whatever the server answers for the directory of the
/// image.
#[rstest]
#[case::cut("{\"zarr_format\":3,")]
#[case::page("<html></html>")]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn a_damaged_level_says_so_when_its_directory_is_refused(#[case] level: &'static str) {
    let mut files: Files = Zarr::default().files();
    for (path, bytes) in &mut files {
        if path == "s.zarr/0/zarr.json" {
            *bytes = level.into();
        }
    }
    let addr = serve(move |r| {
        if r.method == "PROPFIND" {
            reply("405 Method Not Allowed", "", b"")
        } else {
            dav(&files, "403 Forbidden", r)
        }
    });
    let (engine, _) = dir_on(addr, 0, Duration::from_secs(5));
    let url = format!("http://{addr}/s.zarr");
    let e = engine.open(url.as_str()).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
    assert!(e.to_string().contains("0/zarr.json is not"), "{e}");
}

/// A missing slide whose name has the extension of a format is "not found": no `zarr.json` is asked for
/// below it, which the server could refuse for a reason of its own.
#[rstest]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn a_missing_slide_with_an_extension_is_not_found(
    #[values("x.svs", "X.SVS", "a.b/x.Mrxs", "x.dcm")] name: &str,
    #[values("400 Bad Request", "403 Forbidden", "503 Service Unavailable")] below: &'static str,
) {
    let seen = Arc::<Mutex<Vec<String>>>::default();
    let methods = Arc::clone(&seen);
    let addr = serve(move |r| {
        methods.lock().unwrap().push(r.method.clone());
        let status = if r.method == "PROPFIND" {
            "405 Method Not Allowed"
        } else if r.target.ends_with("/zarr.json") {
            below
        } else {
            "404 Not Found"
        };
        reply(status, "", b"")
    });
    let (engine, _) = dir_on(addr, 0, Duration::from_secs(5));
    let url = format!("http://{addr}/d/{name}");
    let e = engine.open(url.as_str()).err().unwrap();
    assert!(matches!(e, Error::NotFound { .. }), "{e}");
    assert_eq!(*seen.lock().unwrap(), ["GET", "PROPFIND"], "{e}");
}

/// A listing that never ends is given up at a bound: it is not held in memory whole.
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn a_listing_reply_has_a_most_length() {
    let addr = serve(|_| {
        let mut xml = b"<D:multistatus xmlns:D=\"DAV:\">".to_vec();
        xml.resize(65 << 20, b' ');
        xml.extend_from_slice(b"</D:multistatus>");
        reply("207 Multi-Status", "", &xml)
    });
    let (_engine, dir) = dir_on(addr, 0, Duration::from_secs(30));
    let e = block_on(dir.list("", 10)).unwrap_err();
    assert!(e.to_string().contains("longer than"), "{e}");
}
