//! Events (feature `tracing`): plain sentences with the values in the message, for an
//! application's subscriber.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use lamelle_core::MemDir;
use tracing::{
    Event, Metadata, Subscriber,
    field::{Field, Visit},
    span,
};

/// Every event of lamelle, as `LEVEL message`.
static RECORDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The message of an event.
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

/// A subscriber that keeps every event's level and message.
struct Collect;

impl Subscriber for Collect {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        if meta.target().starts_with("lamelle") {
            let mut message = Message(String::new());
            event.record(&mut message);
            RECORDS
                .lock()
                .unwrap()
                .push(format!("{} {}", meta.level(), message.0));
        }
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

/// Installs the collecting subscriber once for every test of this file.
fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::subscriber::set_global_default(Collect).unwrap();
    });
}

fn has(want: &str) -> bool {
    RECORDS.lock().unwrap().iter().any(|r| r.contains(want))
}

#[test]
fn opens_engines_and_skips_are_logged() {
    init();
    let engine = lamelle_core::Engine::builder().threads(2).build().unwrap();
    assert!(has("DEBUG engine settings: EngineBuilder { tile_cache: "));
    assert!(has("DEBUG decode pool started: 2 threads"));
    assert!(has("DEBUG chunk cache created: "));

    let s = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name == "tiff-aperio")
        .unwrap();
    let dir =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("logs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = s.write_to(&dir).unwrap();
    engine.open(&path).unwrap();
    assert!(has(&format!(
        "DEBUG {}: slide opened, aperio, ",
        path.display()
    )));
    // a directory's path is shown without a query
    let mem = Arc::new(MemDir::new());
    let _ = engine.open(lamelle_core::Location::Dir(
        mem,
        "x.svs?sig=dirsecret".into(),
    ));
    assert!(has("DEBUG x.svs: slide not opened: "));
    assert!(
        !RECORDS
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.contains("dirsecret"))
    );
    let missing = dir.join("none.svs");
    assert!(engine.open(&missing).is_err());
    assert!(has(&format!(
        "DEBUG {}: slide not opened: ",
        missing.display()
    )));

    // a DICOM series with a damaged file: the file is skipped, and said so
    let dcm = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name.contains("dicom") && s.files.len() > 1)
        .unwrap();
    let mut mem = MemDir::new();
    for (p, b) in &dcm.files {
        mem = mem.with(p, b.clone()).unwrap();
    }
    let parent = dcm.files[0].0.rsplit_once('/').map_or("", |(d, _)| d);
    let junk = if parent.is_empty() {
        "junk.dcm".to_string()
    } else {
        format!("{parent}/junk.dcm")
    };
    // a file of the series cut short: DICOM, damaged
    let bad = dcm.files[0].1[..400].to_vec();
    mem = mem.with(&junk, bad).unwrap();
    let open = mem.slide_path().unwrap();
    let _ = engine.open(lamelle_core::Location::Dir(Arc::new(mem), open));
    assert!(
        has(&format!("DEBUG DICOM: file {junk} skipped")),
        "{:#?}",
        RECORDS.lock().unwrap()
    );
}

/// A server of `bytes` at `/slide.tif` (HEAD and ranged GETs, one request a connection), 403 at
/// `/refused.tif`, 500 at `/broken.tif`, 404 elsewhere. Its address.
#[cfg(feature = "http")]
fn serve(bytes: Vec<u8>) -> std::net::SocketAddr {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let mut range = None;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
                    let (a, b) = v.trim().split_once('-').unwrap();
                    let a: usize = a.parse().unwrap();
                    let b: usize = b.parse().unwrap_or(bytes.len() - 1).min(bytes.len() - 1);
                    range = Some((a, b));
                }
            }
            let head = "ETag: \"1\"\r\nLast-Modified: Thu, 01 Jan 1970 00:00:00 GMT\r\n\
                        Accept-Ranges: bytes\r\nConnection: close\r\n";
            let reply = if path != "/slide.tif" {
                let status = match path {
                    "/refused.tif" => "403 Forbidden",
                    "/broken.tif" => "500 Internal Server Error",
                    _ => "404 Not Found",
                };
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .into_bytes()
            } else {
                let (status, body, extra) = match range {
                    Some((a, b)) => (
                        "206 Partial Content",
                        &bytes[a..=b],
                        format!("Content-Range: bytes {a}-{b}/{}\r\n", bytes.len()),
                    ),
                    None => ("200 OK", &bytes[..], String::new()),
                };
                let mut r = format!(
                    "HTTP/1.1 {status}\r\n{head}{extra}Content-Length: {}\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                if method == "GET" {
                    r.extend_from_slice(body);
                }
                r
            };
            let _ = conn.write_all(&reply);
        }
    });
    addr
}

/// The secrets of a URL reach no event: a presigned URL (its signature in the query) is refused,
/// and of a URL with a password neither the requests sent nor the open that fails show it, even
/// when the server refuses the request or fails.
#[cfg(feature = "http")]
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn the_secrets_of_a_url_never_reach_the_logger() {
    init();
    let s = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name == "tiff-aperio")
        .unwrap();
    let addr = serve(s.files[0].1.clone());
    let store =
        lamelle::config::StoreOptions::default().retries(0, std::time::Duration::from_secs(5));
    let engine = lamelle::Engine::builder()
        .threads(2)
        .store(store)
        .build()
        .unwrap();
    let base = format!("http://user:hunter2secret@{addr}");
    let slide = engine
        .open_blocking(format!("{base}/slide.tif").as_str())
        .unwrap();
    slide
        .read(
            lamelle::ReadRequest::builder()
                .location(0, 0)
                .level(0)
                .size(64, 64)
                .build(),
        )
        .unwrap();
    for name in [
        "none.tif",
        "refused.tif",
        "broken.tif",
        "slide.tif?X-Amz-Signature=deadbeefsecret",
        "slide.tif#deadbeefsecret",
    ] {
        let url = format!("{base}/{name}");
        assert!(engine.open_blocking(url.as_str()).is_err(), "{name}");
    }
    let records = RECORDS.lock().unwrap();
    assert!(
        records.iter().any(|r| r.starts_with("TRACE get ")),
        "no request record: {records:#?}"
    );
    for (name, why) in [("refused.tif", "403"), ("broken.tif", "500")] {
        assert!(
            records
                .iter()
                .any(|r| r.contains(name) && r.contains("not opened") && r.contains(why)),
            "{name}: {records:#?}"
        );
    }
    for r in records.iter() {
        assert!(
            !r.contains("hunter2secret") && !r.contains("deadbeefsecret"),
            "{r}"
        );
    }
}
