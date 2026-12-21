//! Slides in object stores read like local files; a slide opened again asks only whether it
//! changed; clients built from URLs keep to the request deadline and retries of their settings.

use lamelle_testkit::slides::{pixel, tiff_bytes};

use crate::{
    api::Engine,
    core::{error::Error, task::block_on},
    store::adapter::faulty::{Faulty, counted, engine_over},
};

/// A region of a slide in a store, read at (37, 61): the slide's pixels, and a missing object
/// is not found.
#[test]
fn in_memory_store_reads_like_a_file() {
    let store = Faulty::new();
    store.put("dir/grid.tif", tiff_bytes(700, 500, 64));
    let engine = engine_over("b", store, counted());
    let s = engine.open("mem://b/dir/grid.tif").unwrap();
    assert_eq!((s.levels()[0].width, s.levels()[0].height), (700, 500));
    let img = s
        .read(crate::ReadRequest::at_level(0, 37, 61, 400, 300))
        .unwrap();
    for (y, x) in [(0, 0), (299, 399), (150, 200), (12, 333)] {
        assert_eq!(
            &img.as_bytes()[(y * 400 + x) * 3..][..3],
            &pixel(37 + x as i64, 61 + y as i64),
            "({x}, {y})"
        );
    }
    match engine.open("mem://b/dir/missing.tif") {
        Err(Error::NotFound { path }) => assert!(path.ends_with("dir/missing.tif"), "{path}"),
        other => panic!("{:?}", other.map(|s| s.levels().len())),
    }
}

/// The same region read async from a cleared engine: the same bytes.
#[test]
fn in_memory_store_async_matches_blocking() {
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(1000, 800, 128));
    let engine = engine_over("b", store, counted());
    let s = engine.open("mem://b/grid.tif").unwrap();
    let want = s
        .read(crate::ReadRequest::at_level(0, 100, 100, 600, 500))
        .unwrap();
    engine.clear();
    let got = block_on(s.read_async(crate::ReadRequest::at_level(0, 100, 100, 600, 500))).unwrap();
    assert_eq!(got.as_bytes(), want.as_bytes());
}

/// A slide opened again in the same engine, unchanged in its store: one conditional request
/// (answered without a body), its headers, tables and tile bytes from the block cache. Replaced
/// by another slide: opened and read anew.
///
/// No readahead: the read's prefetch of the chunk past its tiles runs in the background and
/// ends with its slide. A slide dropped before the spawner runs it never sends it, and the read
/// of the slide opened again then fetches that chunk: one request more, or not, by timing.
#[test]
fn a_slide_opened_again_costs_one_conditional_request() {
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(2000, 1500, 64));
    let engine = engine_over("b", store.clone(), counted().readahead(false));
    let read = |engine: &Engine| {
        let s = engine.open("mem://b/grid.tif").unwrap();
        let img = s
            .read(crate::ReadRequest::at_level(0, 900, 700, 300, 200))
            .unwrap();
        (
            (s.levels()[0].width, s.levels()[0].height),
            img.as_bytes().to_vec(),
        )
    };
    let first = read(&engine);
    let (gets, conditional) = (store.all_gets(), store.conditional());
    assert_eq!(read(&engine), first);
    assert_eq!(
        store.all_gets() - gets,
        1,
        "the open's conditional request only (ranged or whole)"
    );
    assert_eq!(store.conditional() - conditional, 1);
    assert_eq!(store.not_modified(), 1);

    store.put("grid.tif", tiff_bytes(1500, 2000, 64));
    let (dims, _) = read(&engine);
    assert_eq!(dims, (1500, 2000));
    assert_eq!(store.not_modified(), 1);
}

/// A server that accepts connections and never answers fails the open within the request
/// deadline and retries of the settings, instead of the client's minutes: each request reaches
/// the server and is tried `1 + max_retries` times, each try on a connection of its own that
/// waits out the whole deadline: the first block, the HEAD the open falls back to, and the
/// listing. No retries (3 connections) and a quarter of the deadline (nine
/// tries in less than nine deadlines) fail it.
#[cfg(feature = "http")]
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn a_store_that_never_answers_fails_within_the_timeouts() {
    use std::{
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };

    use crate::store::StoreOptions;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    // accepts every connection and holds it, silent
    let seen = Arc::clone(&accepted);
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for s in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            held.push(s);
        }
    });
    let deadline = Duration::from_millis(300);
    let opts = StoreOptions::default()
        .request_timeout(deadline)
        .retries(2, Duration::from_secs(20))
        .hedge(false);
    let engine = Engine::builder().threads(1).store(opts).build().unwrap();
    let (tx, rx) = mpsc::channel();
    let url = format!("http://127.0.0.1:{port}/slide.svs");
    let e = engine.clone();
    std::thread::spawn(move || {
        let t = Instant::now();
        let r = e.open(url.as_str()).map(|_| ());
        let _ = tx.send((r, t.elapsed()));
    });
    // a deadline or a retry count ignored keeps the open going long past this
    let (r, took) = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("the open outlived its deadlines and retries");
    let Err(e) = r else {
        panic!("a server that never answers opened a slide");
    };
    assert!(
        matches!(e, Error::Storage(_)),
        "failed for another reason than the server: {e:?}"
    );
    let tries = accepted.load(Ordering::SeqCst);
    // the first block's GET, the HEAD after it and the listing that asks whether the path is
    // a directory, each tried three times: a try that timed out leaves its connection
    assert_eq!(
        tries, 9,
        "{tries} connections for three requests of three tries each: {e}"
    );
    // one after the other, each waiting out its deadline
    assert!(
        took >= 9 * deadline,
        "failed after {took:?}, before nine deadlines of {deadline:?}: {e}"
    );
    // nine attempts without an answer; the first block's GET counts its two retries (the HEAD
    // and the listing carry no count of their attempts), and failed
    let s = engine.stats().store.unwrap();
    assert_eq!(
        (s.transport_errors, s.retries, s.throttled, s.server_errors),
        (9, 2, 0, 0)
    );
    assert_eq!((s.failed, s.in_flight), (1, 0));
}

/// The HTTP answers of the clients built from URLs are counted: a GET answered 503, 503, 500
/// then 404 is tried four times (three retries), two answers throttled, one a server error;
/// it fails (the slide is not found) and counts as failed. The requests after it (404) count
/// nothing more.
#[cfg(feature = "http")]
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn http_retries_throttling_and_errors_are_counted() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        time::Duration,
    };

    use crate::store::StoreOptions;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // one answer a connection, in turn, then 404 for the rest
    std::thread::spawn(move || {
        let mut answers = [
            "503 Slow Down",
            "503 Slow Down",
            "500 Internal Server Error",
        ]
        .iter();
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && s.read(&mut byte).is_ok_and(|n| n == 1) {
                head.push(byte[0]);
            }
            let status = answers.next().copied().unwrap_or("404 Not Found");
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    let opts = StoreOptions::default()
        .retries(3, Duration::from_secs(30))
        .hedge(false);
    let engine = Engine::builder().threads(1).store(opts).build().unwrap();
    let url = format!("http://127.0.0.1:{port}/slide.svs");
    assert!(engine.open(url.as_str()).is_err(), "nothing to open");
    let s = engine.stats().store.unwrap();
    assert_eq!(
        (s.retries, s.throttled, s.server_errors, s.transport_errors),
        (3, 2, 1, 0)
    );
    assert_eq!((s.failed, s.in_flight, s.service.count()), (1, 0, 0));
}

/// A long metadata read (exact, not kept in the block cache) keeps to the request deadline as
/// any request: a server that answers the open's first block and then never answers the read
/// fails it within its deadline (no retries), instead of the client's minutes.
#[cfg(feature = "http")]
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn a_long_metadata_read_keeps_to_the_request_deadline() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::mpsc,
        time::{Duration, Instant},
    };

    use crate::{
        core::io::{Access, read},
        store::StoreOptions,
    };

    const LEN: u64 = 6 << 20;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // answers a ranged GET from byte 0 (the open's first block), holds any other one silent
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                loop {
                    while !head.ends_with(b"\r\n\r\n") {
                        if s.read(&mut b).unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(b[0]);
                    }
                    let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
                    head.clear();
                    let range = text
                        .lines()
                        .find_map(|l| l.strip_prefix("range: bytes="))
                        .and_then(|r| r.trim().split_once('-'))
                        .and_then(|(a, z)| Some((a.parse::<u64>().ok()?, z.parse::<u64>().ok()?)));
                    let Some((0, z)) = range else {
                        // silent until the client gives up
                        std::thread::sleep(Duration::from_secs(60));
                        return;
                    };
                    let z = z.min(LEN - 1);
                    let body: Vec<u8> = (0..=z).map(|i| (i % 251) as u8).collect();
                    let reply = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 0-{z}/{LEN}\r\nETag: \"v1\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\nAccept-Ranges: bytes\r\n\r\n",
                        body.len()
                    );
                    if s.write_all(reply.as_bytes()).is_err() || s.write_all(&body).is_err() {
                        return;
                    }
                }
            });
        }
    });
    let deadline = Duration::from_millis(300);
    let opts = StoreOptions::default()
        .request_timeout(deadline)
        .retries(0, Duration::from_secs(1))
        .hedge(false);
    let engine = Engine::builder().threads(1).store(opts).build().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let url = format!("http://127.0.0.1:{port}/obj.bin");
        let (dir, name, _) = engine.remotes().dir_of(&url).unwrap();
        let blob = block_on(dir.open(&name)).unwrap();
        let t = Instant::now();
        let r = block_on(read(
            blob.as_ref(),
            (1 << 20) + 5..(3 << 20) + 9,
            Access::Metadata,
        ));
        let _ = tx.send((r.map(|b| b.len()), t.elapsed()));
    });
    let (r, took) = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the read outlived its deadline");
    match r {
        Err(Error::Storage(_)) => {}
        other => panic!("{other:?}"),
    }
    assert!(
        took >= deadline,
        "failed after {took:?}, before the deadline"
    );
    assert!(took < 10 * deadline, "failed after {took:?}");
}
