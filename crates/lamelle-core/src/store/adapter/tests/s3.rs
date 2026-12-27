//! Slides on an S3 server of this machine that checks the signature of every request: a key is
//! sent byte for byte as it was given, percent-encoded once.
#![cfg_attr(
    target_pointer_width = "32",
    allow(dead_code, unused_imports, reason = "every test is ignored there")
)]

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Arc, mpsc},
};

use lamelle_testkit::{
    dicom::{Dcm, RLE},
    zarr::Zarr,
};
use object_store::aws::AmazonS3Builder;
use rstest::rstest;

use super::server::{Files, Request, decoded, encoded, reply, serve, several_files_read_exactly};
use crate::{
    Container, ReadRequest,
    api::{Engine, Location},
    core::{io::MemBlob, task::block_on},
};

const KEY_ID: &str = "EXAMPLEKEYID";
const SECRET: &str = "example/secret";

/// The first 32 bits of the fractional parts of the cube roots of the first 64 primes (FIPS
/// 180-4, section 4.2.2).
#[rustfmt::skip]
const ROUNDS: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
    0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
    0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
    0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
    0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
    0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
    0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
];

/// SHA-256 of `data` (FIPS 180-4).
fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (w, b) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *w = u32::from_be_bytes(*b);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = h;
        for (k, w) in ROUNDS.iter().zip(w) {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let choice = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7]
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(*k)
                .wrapping_add(w);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let majority = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            v.rotate_right(1);
            v[4] = v[4].wrapping_add(t1);
            v[0] = t1.wrapping_add(s0).wrapping_add(majority);
        }
        for (h, v) in h.iter_mut().zip(v) {
            *h = h.wrapping_add(v);
        }
    }
    let mut out = [0; 32];
    for (o, h) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *o = h.to_be_bytes();
    }
    out
}

/// HMAC-SHA-256 (RFC 2104) of `text`, with a key of at most 64 bytes.
fn hmac(key: &[u8], text: &str) -> [u8; 32] {
    let mut inner = [0x36; 64];
    let mut outer = [0x5c; 64];
    for (i, k) in key.iter().enumerate() {
        inner[i] ^= k;
        outer[i] ^= k;
    }
    let hash = sha256(&[&inner, text.as_bytes()].concat());
    sha256(&[&outer[..], &hash].concat())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        write!(s, "{b:02x}").unwrap();
        s
    })
}

/// The names and values of a query, decoded as S3 reads them: a `+` is a space.
fn pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (name, value) = p.split_once('=').unwrap_or((p, ""));
            (
                decoded(&name.replace('+', " ")),
                decoded(&value.replace('+', " ")),
            )
        })
        .collect()
}

/// Whether the request is signed as S3 computes it (Signature Version 4): on the path and the
/// query decoded once, then encoded again.
fn is_signed(r: &Request) -> bool {
    let Some(auth) = r
        .header("authorization")
        .strip_prefix("AWS4-HMAC-SHA256 Credential=")
    else {
        return false;
    };
    let mut fields = auth.split(", ");
    let (id, scope) = fields.next().unwrap().split_once('/').unwrap();
    let names = fields.next().unwrap().strip_prefix("SignedHeaders=");
    let signature = fields.next().unwrap().strip_prefix("Signature=");
    let names = names.unwrap();
    let (path, query) = r.target.split_once('?').unwrap_or((&r.target, ""));
    let mut query: Vec<String> = pairs(query)
        .into_iter()
        .map(|(n, v)| {
            let [n, v] = [n, v].map(|t| encoded(&t).replace('/', "%2F"));
            format!("{n}={v}")
        })
        .collect();
    query.sort();
    let headers: String = names
        .split(';')
        .map(|n| format!("{n}:{}\n", r.header(n)))
        .collect();
    let canonical = format!(
        "{}\n{}\n{}\n{headers}\n{names}\n{}",
        r.method,
        encoded(&decoded(path)),
        query.join("&"),
        r.header("x-amz-content-sha256"),
    );
    let text = format!(
        "AWS4-HMAC-SHA256\n{}\n{scope}\n{}",
        r.header("x-amz-date"),
        hex(&sha256(canonical.as_bytes()))
    );
    let key = scope
        .split('/')
        .fold(format!("AWS4{SECRET}").into_bytes(), |key, part| {
            hmac(&key, part).to_vec()
        });
    id == KEY_ID && signature == Some(&hex(&hmac(&key, &text)))
}

/// Entries of one reply to a listing, as S3 has it.
const PAGE: usize = 1000;

/// The reply of S3 to the listing `query` asks: a page of the objects under a prefix, or, with a
/// delimiter, of the objects and the directories right under it.
fn listing(files: &Files, query: &str) -> String {
    let query = pairs(query);
    let asked = |name: &str| {
        let found = query.iter().find(|(n, _)| n == name);
        found.map_or("", |(_, value)| value)
    };
    let (prefix, delimiter) = (asked("prefix"), asked("delimiter"));
    let mut entries = BTreeMap::new();
    for (key, bytes) in files {
        let Some(name) = key.strip_prefix(prefix) else {
            continue;
        };
        match name.split_once('/').filter(|_| !delimiter.is_empty()) {
            Some((dir, _)) => entries.insert(format!("{prefix}{dir}/"), None),
            None => entries.insert(key.clone(), Some(bytes.len())),
        };
    }
    let after = asked("continuation-token");
    let mut rest = entries.iter().filter(|(key, _)| key.as_str() > after);
    let mut xml = String::from("<ListBucketResult>");
    let mut last = "";
    for (key, len) in rest.by_ref().take(PAGE) {
        match len {
            Some(len) => write!(
                xml,
                "<Contents><Key>{key}</Key><Size>{len}</Size><ETag>&quot;1&quot;</ETag>\
                 <LastModified>2015-10-21T07:28:00.000Z</LastModified></Contents>"
            ),
            None => write!(
                xml,
                "<CommonPrefixes><Prefix>{key}</Prefix></CommonPrefixes>"
            ),
        }
        .unwrap();
        last = key;
    }
    if rest.next().is_some() {
        write!(xml, "<NextContinuationToken>{last}</NextContinuationToken>").unwrap();
    }
    xml.push_str("</ListBucketResult>");
    xml
}

/// Puts `files` behind the URLs `s3://slides/` of the engine: a server of ranged GETs, HEADs and
/// listings that refuses a request whose signature is wrong. The path of every request it
/// received, as it was sent.
fn s3(engine: &Engine, files: Files) -> mpsc::Receiver<String> {
    let (sent, paths) = mpsc::channel();
    let addr = serve(move |r| {
        if !is_signed(r) {
            return reply("403 Forbidden", "", b"SignatureDoesNotMatch");
        }
        let (path, query) = r.target.split_once('?').unwrap_or((&r.target, ""));
        let _ = sent.send(path.to_string());
        if query.contains("list-type=2") {
            return reply("200 OK", "", listing(&files, query).as_bytes());
        }
        let key = decoded(path);
        let Some((_, bytes)) = files.iter().find(|(p, _)| key == format!("/slides/{p}")) else {
            return reply("404 Not Found", "", b"");
        };
        let headers = "ETag: \"1\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n";
        if r.method == "HEAD" {
            // the length of the object, without its body
            let mut head = reply("200 OK", headers, bytes);
            head.truncate(head.len() - bytes.len());
            return head;
        }
        r.part_of(bytes, headers)
    });
    let client = AmazonS3Builder::new()
        .with_endpoint(format!("http://{addr}"))
        .with_allow_http(true)
        .with_bucket_name("slides")
        .with_region("eu-west-1")
        .with_access_key_id(KEY_ID)
        .with_secret_access_key(SECRET)
        .build()
        .unwrap();
    engine
        .remotes()
        .with_paged_client("s3://slides", client)
        .unwrap();
    paths
}

/// A slide opens and reads under any key, by its URL, and the listing of its directory gives a
/// name that opens it. The server receives the bytes of the key, percent-encoded once.
#[rstest]
#[case::caret_and_space("dir with space/a ^1.svs", "dir%20with%20space/a%20%5E1.svs")]
#[case::tilde_in_a_folder("env/lib1.2.c~/world.tif", "env/lib1.2.c~/world.tif")]
#[case::cyrillic("slide_(two)к_2.tiff", "slide_%28two%29%D0%BA_2.tiff")]
#[case::composed("mesur\u{e9}/1,0,6_40x.isyntax", "mesur%C3%A9/1%2C0%2C6_40x.isyntax")]
#[case::decomposed(
    "mesure\u{301}/1,0,6_40x.isyntax",
    "mesure%CC%81/1%2C0%2C6_40x.isyntax"
)]
#[case::accent_in_a_name("d/e\u{301}t\u{e9}.svs", "d/e%CC%81t%C3%A9.svs")]
#[case::percent("d/a%20b.svs", "d/a%2520b.svs")]
#[case::plus_and_mark("d/a+b?c#d.svs", "d/a%2Bb%3Fc%23d.svs")]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn a_key_is_sent_as_it_is(#[case] key: &str, #[case] path: &str) {
    let bytes = lamelle_testkit::slides::tiff_bytes(64, 64, 16);
    let engine = Engine::builder().threads(1).build().unwrap();
    let paths = s3(&engine, vec![(key.to_string(), bytes.clone())]);
    let url = format!("s3://slides/{key}");
    let slide = engine.open(url.as_str()).unwrap();
    let whole = ReadRequest::at_level(0, 0, 0, 64, 64);
    let want = engine
        .open(Location::Blob(Arc::new(MemBlob::new(bytes.clone()))))
        .unwrap();
    assert_eq!(slide.read(whole).unwrap(), want.read(whole).unwrap());
    for sent in paths.try_iter() {
        assert_eq!(sent, format!("/slides/{path}"));
    }
    let (dir, name, _) = engine.remotes().dir_of(&url).unwrap();
    let listed = block_on(dir.list("", 10)).unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].path, name);
    let len = block_on(dir.open(&listed[0].path)).unwrap().len();
    assert_eq!(len, bytes.len() as u64);
}

/// A slide of more objects than a listing reads opens by its prefix, in as few requests as one of
/// a few objects: the listing is of one level. A series of DICOM with such an image beside it is
/// still a series.
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn a_prefix_of_many_objects_opens() {
    let many = || (0..10_050).map(|n| (format!("s.zarr/0/c/9/{n}/0"), vec![0]));
    let is_listing = |path: &String| path.trim_end_matches('/') == "/slides";
    let opened = |more: Files, name: &str| {
        let mut files = Zarr::default().files();
        files.extend(more);
        let engine = Engine::builder().threads(1).build().unwrap();
        let sent = s3(&engine, files);
        let slide = engine.open(format!("s3://slides/{name}").as_str()).unwrap();
        let (lists, gets): (Vec<_>, Vec<_>) = sent.try_iter().partition(is_listing);
        (slide, lists.len(), gets.len())
    };
    let whole = ReadRequest::at_level(0, 0, 0, 100, 70);
    // by the address of its document: nothing is listed
    let (few, lists, gets) = opened(Vec::new(), "s.zarr/zarr.json");
    assert_eq!((lists, gets), (0, 3));
    // the prefix is no object, then it is a directory, then what it holds; a document each of the
    // group and the two levels
    for more in [Vec::new(), many().collect()] {
        let n = more.len();
        let (slide, lists, gets) = opened(more, "s.zarr");
        assert_eq!((lists, gets), (2, 4), "{n} more objects");
        assert_eq!(slide.read(whole).unwrap(), few.read(whole).unwrap());
    }
    // the address of a directory, as it is often written
    let (slide, lists, gets) = opened(Vec::new(), "s.zarr/");
    assert_eq!((lists, gets), (2, 4));
    assert_eq!(slide.read(whole).unwrap(), few.read(whole).unwrap());
    // more entries right in its directory than a listing reads: its document is asked for
    let beside = (0..11_050).map(|n| (format!("s.zarr/x{n}"), vec![0]));
    let (slide, ..) = opened(beside.collect(), "s.zarr");
    assert_eq!(slide.read(whole).unwrap(), few.read(whole).unwrap());
    let mut series: Files = many().collect();
    series.push(("s.zarr/z.dcm".into(), Dcm::new(RLE).bytes()));
    let (slide, ..) = opened(series, "s.zarr");
    assert_eq!(slide.info().container, Container::Dicom);
}

/// Two keys that differ only by the Unicode form of an accent are two objects.
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn accents_are_not_normalised() {
    let engine = Engine::builder().threads(1).build().unwrap();
    let (composed, decomposed) = ("mesur\u{e9}/x.svs", "mesure\u{301}/x.svs");
    let _paths = s3(
        &engine,
        vec![
            (composed.to_string(), vec![1; 10]),
            (decomposed.to_string(), vec![2; 20]),
        ],
    );
    for (key, len) in [(composed, 10), (decomposed, 20)] {
        let url = format!("s3://slides/{key}");
        let (dir, name, _) = engine.remotes().dir_of(&url).unwrap();
        assert_eq!(block_on(dir.open(&name)).unwrap().len(), len);
        let listed = block_on(dir.list("", 10)).unwrap();
        assert_eq!(listed.iter().map(|e| e.len).collect::<Vec<_>>(), [len]);
    }
}

/// The files of a slide are found under such keys too, by name and by listing.
#[test]
#[cfg_attr(
    target_pointer_width = "32",
    ignore = "GitHub's runner refuses the sockets of a 32-bit process (ENOSYS)"
)]
fn slides_of_several_files_under_any_key_read_exactly() {
    let folder = "a ^1/lib.c~/(two)к, mesur\u{e9} mesure\u{301}";
    several_files_read_exactly(folder, |engine, files, key| {
        let _ = s3(engine, files);
        format!("s3://slides/{key}")
    });
}
