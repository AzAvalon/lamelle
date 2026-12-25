//! An HTTP server of this machine that answers the clients' requests, and the slides read from it.
#![cfg_attr(
    target_pointer_width = "32",
    allow(dead_code, unused_imports, reason = "every test is ignored there")
)]

use std::{
    fmt::Write as _,
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::Arc,
};

use crate::{
    ReadRequest,
    api::{Engine, Location},
    core::io::MemDir,
};

/// Files by their paths from the server's root.
pub(super) type Files = Vec<(String, Vec<u8>)>;

/// `path` as a URL writes it: every byte but letters, digits and `-_.~/` encoded.
pub(super) fn encoded(path: &str) -> String {
    let mut out = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            out.push(char::from(b));
        } else {
            write!(out, "%{b:02X}").unwrap();
        }
    }
    out
}

/// A part of a URL, decoded once.
pub(super) fn decoded(target: &str) -> String {
    let mut out = Vec::new();
    let mut rest = target.as_bytes();
    while let [b, tail @ ..] = rest {
        match (b, tail) {
            (b'%', [hi, lo, tail @ ..]) => {
                let hex = [*hi, *lo];
                let hex = std::str::from_utf8(&hex).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                rest = tail;
            }
            _ => {
                out.push(*b);
                rest = tail;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

/// A request without its body.
pub(super) struct Request {
    pub(super) method: String,
    /// The path and the query as they were sent.
    pub(super) target: String,
    /// The headers in their order, with names in lower case.
    pub(super) headers: Vec<(String, String)>,
}

impl Request {
    /// The next request on `conn`.
    fn read(conn: &TcpStream) -> Option<Request> {
        let mut reader = BufReader::new(conn);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let mut parts = line.split_whitespace();
        let (method, target) = (parts.next()?.to_string(), parts.next()?.to_string());
        let mut headers = Vec::new();
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).ok()? == 0 || header == "\r\n" {
                return Some(Request {
                    method,
                    target,
                    headers,
                });
            }
            let (name, value) = header.split_once(':')?;
            headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
        }
    }

    /// The value of the header `name`, empty without it.
    pub(super) fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map_or("", |(_, v)| v)
    }

    /// The reply that gives the range asked of `bytes`, with the lines `headers`.
    pub(super) fn part_of(&self, bytes: &[u8], headers: &str) -> Vec<u8> {
        let range = self.header("range").strip_prefix("bytes=");
        let (a, z) = range.and_then(|r| r.split_once('-')).expect("a ranged GET");
        let a: usize = a.parse().unwrap();
        let z = z.parse::<usize>().unwrap().min(bytes.len() - 1);
        let headers = format!("{headers}Content-Range: bytes {a}-{z}/{}\r\n", bytes.len());
        reply("206 Partial Content", &headers, &bytes[a..=z])
    }
}

/// Answers each connection of a server of this machine with `answer`, on a thread of its own: an
/// answer that waits holds up no other. The server's address.
pub(super) fn serve(answer: impl Fn(&Request) -> Vec<u8> + Send + Sync + 'static) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let answer = Arc::clone(&answer);
            std::thread::spawn(move || {
                if let Some(r) = Request::read(&conn) {
                    let _ = conn.write_all(&answer(&r));
                }
            });
        }
    });
    addr
}

/// A reply of `status`, with the lines `headers` and `body`.
pub(super) fn reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

/// The synthetic slides of several files, put in `folder`, read as from memory: the files beside
/// a slide are found by the names it holds, and by the listing of its directory (a DICOM series,
/// opened by its directory, whose files get names a URL encodes too). `serve` puts the files
/// behind a URL of the engine and gives the URL of the key it is given.
pub(super) fn several_files_read_exactly(
    folder: &str,
    serve: impl Fn(&Engine, Files, &str) -> String,
) {
    let mut compared = 0;
    let mut by_listing = 0;
    for s in lamelle_testkit::corpus::synthetic() {
        if s.files.len() < 2 || s.open.is_empty() {
            continue;
        }
        let series = !s.files.iter().any(|(p, _)| *p == s.open);
        let mut mem = MemDir::new();
        let mut files = Files::new();
        for (p, b) in &s.files {
            let name = match p.rsplit_once('/') {
                Some((dir, name)) if series => format!("{dir}/(a), к^1~é {name}"),
                _ => p.clone(),
            };
            mem = mem.with(&name, b.clone()).unwrap();
            files.push((format!("{folder}/{name}"), b.clone()));
        }
        let engine = Engine::builder().threads(1).build().unwrap();
        let Ok(want) = engine.open(Location::Dir(Arc::new(mem), s.open.clone())) else {
            continue;
        };
        let url = serve(&engine, files, &format!("{folder}/{}", s.open));
        let got = engine
            .open(url.as_str())
            .unwrap_or_else(|e| panic!("{}: {e}", s.name));
        assert_eq!(got.levels(), want.levels(), "{}", s.name);
        let all = ReadRequest::at_level(0, 0, 0, 64, 64);
        if let Ok(want) = want.read(all) {
            assert_eq!(got.read(all).unwrap(), want, "{}", s.name);
            compared += 1;
            by_listing += usize::from(series);
        }
    }
    assert!(compared >= 3, "{compared} slides compared");
    assert!(by_listing >= 1, "no slide found its files by a listing");
}
