//! Philips iSyntax headers written here: the XML up to its 0x04 byte, the base64 block header
//! table, codeblocks after it. What the header parser refuses (and how), the geometry at its
//! limits, codeblocks pointing past the file or holding garbage: clean errors, never a panic,
//! and the tiles without codeblocks still read as background. Each file is also checked against
//! the golden tables.

use crate::formats::stored::{Stored, StoredError};
use std::{path::PathBuf, sync::Arc};

use base64::Engine as _;
use lamelle_testkit::slides::TempDir;
use rstest::rstest;

use super::{
    tests::Fetched,
    testutil::{X, enc, seektable, short_table, tiny},
};
use crate::{
    api::{Engine, Location, Slide},
    core::{
        error::{Error, ErrorKind},
        io::{Blob, MemBlob},
    },
};

/// A codeblock entry of the block header table: (x, y, colour, scale, coefficient), offset in
/// the file, size.
#[derive(Clone, Copy)]
struct Entry {
    c: [u32; 5],
    offset: u64,
    size: u64,
}

/// The parts of a header a test changes.
#[derive(Clone)]
struct Hdr {
    /// Dimension ranges of the general header: x, y, colour, level (start, step, end).
    ranges: Vec<String>,
    image_type: &'static str,
    /// Template codeblock range end (codeblock size - 1).
    bsize_end: i64,
    compression: &'static str,
    /// The block header table: base64 text, or entries.
    table: Option<String>,
    entries: Vec<Entry>,
    /// Bytes after the 0x04 byte.
    data: Vec<u8>,
}

/// One level of 256 x 256 (262 grid pixels: a padding of 3 each side), its codeblocks (H of
/// the three colours, LL of the three) at offsets 0.. of `data`, 64 bytes each.
fn hdr() -> Hdr {
    let mut entries = Vec::new();
    for coef in [1, 0] {
        for color in 0..3 {
            // scale 0: H codeblocks at first_valid_coef(0) = 1, LL one further
            let at = 1 + (1 - coef);
            entries.push(Entry {
                c: [at, at, color, 0, coef],
                offset: 0,
                size: 64,
            });
        }
    }
    Hdr {
        ranges: vec![
            "0 1 261".into(),
            "0 1 261".into(),
            "0 1 2".into(),
            "0 1 0".into(),
        ],
        image_type: "WSI",
        bsize_end: 127,
        compression: "16",
        table: None,
        entries,
        data: Vec::new(),
    }
}

impl Hdr {
    fn table_b64(&self) -> String {
        if let Some(t) = &self.table {
            return t.clone();
        }
        let mut raw = Vec::new();
        raw.extend_from_slice(&(80 * self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            let mut b = vec![0u8; 80];
            // the table's kind (72: entries with offsets and sizes) is read at byte 8
            b[4..8].copy_from_slice(&72u32.to_le_bytes());
            for (k, v) in e.c.iter().enumerate() {
                b[16 + 4 * k..20 + 4 * k].copy_from_slice(&v.to_le_bytes());
            }
            b[44..52].copy_from_slice(&e.offset.to_le_bytes());
            b[60..68].copy_from_slice(&e.size.to_le_bytes());
            raw.extend_from_slice(&b);
        }
        // the 8 bytes past the last entry read for the kind
        raw.extend_from_slice(&[0; 16]);
        base64::engine::general_purpose::STANDARD.encode(raw)
    }

    fn xml(&self) -> String {
        let ranges: String = self
            .ranges
            .iter()
            .map(|r| {
                format!(
                    "<DataObject ObjectType=\"UFSImageDimensionRange\"><Attribute \
                     Name=\"UFS_IMAGE_DIMENSION_RANGE\">{r}</Attribute></DataObject>"
                )
            })
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\r\n\
             <DataObject ObjectType=\"DPUfsImport\">\
             <Attribute Name=\"PIM_DP_UFS_INTERFACE_VERSION\">5.0</Attribute>\
             <Attribute Name=\"PIM_DP_SCANNED_IMAGES\"><Array>\
             <DataObject ObjectType=\"DPScannedImage\">\
             <Attribute Name=\"PIM_DP_IMAGE_TYPE\">{}</Attribute>\
             <Attribute Name=\"UFS_IMAGE_GENERAL_HEADERS\"><Array>\
             <DataObject ObjectType=\"UFSImageGeneralHeader\">\
             <Attribute Name=\"UFS_IMAGE_DIMENSION_RANGES\"><Array>{ranges}</Array></Attribute>\
             </DataObject></Array></Attribute>\
             <Attribute Name=\"UFS_IMAGE_BLOCK_HEADER_TEMPLATES\"><Array>\
             <DataObject ObjectType=\"UFSImageBlockHeaderTemplate\">\
             <Attribute Name=\"UFS_IMAGE_DIMENSION_RANGES\"><Array>\
             <DataObject><Attribute Name=\"UFS_IMAGE_DIMENSION_RANGE\">0 1 {}</Attribute>\
             </DataObject></Array></Attribute>\
             <Attribute Name=\"UFS_IMAGE_BLOCK_COMPRESSION_METHOD\">{}</Attribute>\
             </DataObject></Array></Attribute>\
             <Attribute Name=\"UFS_IMAGE_BLOCK_HEADER_TABLE\">{}</Attribute>\
             </DataObject></Array></Attribute></DataObject>",
            self.image_type,
            self.bsize_end,
            self.compression,
            self.table_b64()
        )
    }

    fn bytes(&self) -> Vec<u8> {
        let mut f = self.xml().into_bytes();
        f.extend_from_slice(b"\r\n\x04");
        f.extend_from_slice(&self.data);
        f
    }
}

/// A test file, in a directory of its own, removed when dropped.
fn write(name: &str, bytes: &[u8]) -> (PathBuf, TempDir) {
    let dir = TempDir::new(&format!("isyntax-edges-{name}"));
    let p = dir.0.join("s.isyntax");
    std::fs::write(&p, bytes).unwrap();
    (p, dir)
}

/// `bytes` opened by an engine of its own (each test wants its reads cold).
fn open(bytes: &[u8]) -> crate::core::error::Result<Slide> {
    let blob: Arc<dyn Blob> = Arc::new(MemBlob::new(bytes.to_vec()));
    let engine = Engine::builder().threads(2).build().unwrap();
    engine.open(Location::Blob(blob))
}

/// `bytes` opened as recorded (its file kept while the directory lives).
fn golden(name: &str, bytes: &[u8]) -> (Result<Stored, StoredError>, TempDir) {
    let (path, dir) = write(name, bytes);
    golden_summary!("isyntax", path);
    (golden!("isyntax", path), dir)
}

/// The open of `bytes` fails, with the recorded message.
fn open_err(name: &str, bytes: &[u8]) -> Error {
    let e = match open(bytes) {
        Ok(_) => panic!("{name} opened"),
        Err(e) => e,
    };
    match golden(name, bytes).0 {
        Ok(_) => panic!("{name}: the recorded open succeeded"),
        Err(gold) => assert_eq!(e.to_string(), gold.to_string(), "{name}"),
    }
    e
}

/// Headers the parser refuses, each with what is wrong.
#[rstest]
#[case::no_wsi_image(Hdr { image_type: "MACROIMAGE", ..hdr() }, "no WSI image")]
#[case::three_ranges(Hdr { ranges: hdr().ranges[..3].to_vec(), ..hdr() }, "general header ranges")]
#[case::short_range(Hdr { ranges: vec!["0 1".into(); 4], ..hdr() }, "general header ranges")]
#[case::zero_levels(Hdr { ranges: [&hdr().ranges[..3], &["0 1 -1".to_string()]].concat(), ..hdr() }, "0 levels")]
#[case::seventeen_levels(Hdr { ranges: [&hdr().ranges[..3], &["0 1 16".to_string()]].concat(), ..hdr() }, "17 levels")]
#[case::levels_overflow(Hdr { ranges: [&hdr().ranges[..3], &[format!("{} 1 {}", i64::MIN, i64::MAX)]].concat(), ..hdr() }, "levels")]
#[case::width_past_2_31(Hdr { ranges: vec![format!("0 1 {}", 1i64 << 31), "0 1 261".into(), "0 1 2".into(), "0 1 0".into()], ..hdr() }, "image of")]
#[case::offset_past_2_31(Hdr { ranges: vec![format!("{} 1 {}", -(1i64 << 40), -(1i64 << 40) + 261), "0 1 261".into(), "0 1 2".into(), "0 1 0".into()], ..hdr() }, "image of")]
#[case::too_many_blocks(Hdr { ranges: vec![format!("0 1 {}", (1i64 << 31) - 1), format!("0 1 {}", (1i64 << 31) - 1), "0 1 2".into(), "0 1 0".into()], ..hdr() }, "level-0 blocks")]
#[case::short_table(Hdr { table: Some("AAAA".into()), ..hdr() }, "short block header table")]
#[case::garbage_table(Hdr { table: Some("!!!! ???? ....".into()), ..hdr() }, "short block header table")]
#[case::bad_base64(Hdr { table: Some("A===BBBBCCCCDDDD".into()), ..hdr() }, "base64")]
#[case::codeblock_over_4_gib(Hdr { entries: vec![Entry { c: [1, 1, 0, 0, 1], offset: 0, size: 1 << 32 }], ..hdr() }, "codeblock of 4294967296 bytes")]
#[case::no_codeblock_on_the_grid(Hdr { entries: vec![Entry { c: [1 << 30, 1, 0, 0, 1], offset: 0, size: 8 }, Entry { c: [1, 1, 7, 0, 1], offset: 0, size: 8 }, Entry { c: [1, 1, 0, 9, 1], offset: 0, size: 8 }], ..hdr() }, "no codeblocks")]
fn refused_headers(#[case] h: Hdr, #[case] what: &str) {
    let e = open_err("refused", &h.bytes());
    assert!(matches!(e, Error::Corrupt(_)), "{e}");
    assert!(e.to_string().contains(what), "{e}");
}

/// A block header table whose size is not a whole number of entries (80 bytes each here) is
/// refused as damaged, whatever the bytes after it.
#[rstest]
#[case::one_byte_more(1)]
#[case::one_byte_less(-1)]
#[case::half_an_entry(-40)]
fn block_header_tables_of_part_entries_are_refused(#[case] delta: i64) {
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut raw = b64.decode(hdr().table_b64()).unwrap();
    let size = u32::from_le_bytes(raw[..4].try_into().unwrap());
    let size = u32::try_from(i64::from(size) + delta).unwrap();
    raw[..4].copy_from_slice(&size.to_le_bytes());
    let h = Hdr {
        table: Some(b64.encode(&raw)),
        ..hdr()
    };
    let e = match open(&h.bytes()) {
        Ok(_) => panic!("opened"),
        Err(e) => e,
    };
    assert!(matches!(e, Error::Corrupt(_)), "{e}");
    assert!(
        e.to_string().contains(&format!(
            "block header table of {size} bytes, entries of 80"
        )),
        "{e}"
    );
}

#[rstest]
#[case::codeblock_size_64(Hdr { bsize_end: 63, ..hdr() }, "codeblock size 64")]
#[case::compression_17(Hdr { compression: "17", ..hdr() }, "compression")]
fn unsupported_headers(#[case] h: Hdr, #[case] what: &str) {
    let e = match open(&h.bytes()) {
        Ok(_) => panic!("opened"),
        Err(e) => e,
    };
    assert!(matches!(e, Error::Unsupported { .. }), "{e}");
    assert!(e.to_string().contains(what), "{e}");
    let gold = golden("unsupported", &h.bytes()).0.err().unwrap();
    assert!(gold.is("Unsupported"), "{gold}");
    assert!(gold.to_string().contains(what), "{gold}");
}

/// Header bytes that are not a header: no 0x04 byte, not UTF-8, not XML, nested too deep.
#[rstest]
#[case::no_end(|b: &mut Vec<u8>| { b.pop(); }, "no end of header")]
#[case::not_utf8(|b: &mut Vec<u8>| { let at = b.len() - 20; b[at] = 0xff; }, "not UTF-8")]
#[case::not_xml(|b: &mut Vec<u8>| { let at = b.len() - 6; b[at] = b'<'; }, "iSyntax XML")]
#[case::nesting_bomb(|b: &mut Vec<u8>| {
    let at = b.len() - 3;
    let bomb = format!("{}{}", "<a>".repeat(5000), "</a>".repeat(5000));
    b.splice(at - "</DataObject>".len()..at - "</DataObject>".len(), bomb.bytes());
}, "nested deeper")]
fn header_bytes_refused(#[case] patch: fn(&mut Vec<u8>), #[case] what: &str) {
    let mut b = hdr().xml().into_bytes();
    b.extend_from_slice(b"\r\n\x04");
    patch(&mut b);
    let e = open_err("bytes", &b);
    assert!(matches!(e, Error::Corrupt(_)), "{e}");
    assert!(e.to_string().contains(what), "{e}");
}

/// The tile's codeblocks past the end of the file, or holding garbage: reading the tile fails
/// cleanly, every time, from several threads; regions without tiles are background; the
/// level's size is the header's. The recorded answer is the same decode
/// error; past the end it names the file's length, this crate the range.
#[rstest]
#[case::past_the_end(1 << 40, Vec::new(), "range 1099511627776..1099511627840 outside blob 0 of 2120 bytes")]
#[case::zeros(0, vec![0; 64 * 6], "Hulsken decode error: Hulsken: bad Huffman table")]
#[case::noise(0, (0..64 * 6u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect(), "Hulsken decode error: Hulsken: bad serialized length")]
#[case::ones(0, vec![0xff; 64 * 6], "Hulsken decode error: Hulsken: bad serialized length")]
fn bad_codeblocks_fail_cleanly(#[case] base: u64, #[case] data: Vec<u8>, #[case] what: &str) {
    let mut h = hdr();
    for (i, e) in h.entries.iter_mut().enumerate() {
        e.offset = base + 64 * i as u64;
    }
    // codeblock offsets are absolute: past the header
    let header_len = h.bytes().len() as u64;
    if base == 0 {
        for e in h.entries.iter_mut() {
            e.offset += header_len;
        }
        // the base64 text changes with the offsets: same length, so the header length holds
        assert_eq!(h.bytes().len() as u64, header_len);
    }
    h.data = data;
    let bytes = h.bytes();
    let s = open(&bytes).unwrap();
    let l = s.levels()[0];
    assert_eq!((l.width, l.height), (256, 256));
    assert_eq!(s.properties()["openslide.vendor"], "philips");
    let read = |s: &Slide| {
        let e = s
            .read(crate::ReadRequest::at_level(0, 0, 0, 64, 64))
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
        assert!(e.to_string().ends_with(what), "{e}");
    };
    for _ in 0..2 {
        read(&s);
    }
    std::thread::scope(|sc| {
        for _ in 0..4 {
            sc.spawn(|| read(&s));
        }
    });
    // outside the level: background
    let img = s
        .read(crate::ReadRequest::at_level(0, 300, 300, 8, 8))
        .unwrap();
    assert!(img.into_bytes().iter().all(|&v| v == 255));
    // as recorded: the same failure
    let (gold, _dir) = golden("codeblocks", &bytes);
    let gold = gold.unwrap();
    let e = gold.read_region(0, 0, 0, 64, 64).unwrap_err().to_string();
    if base == 0 {
        assert!(e.ends_with(what), "{e}");
    } else {
        assert!(e.ends_with("past the end (2120 bytes)"), "{e}");
    }
}

/// A header whose padding is larger than its image (10 grid pixels, 4 levels: a padding of 45
/// each side): levels of one pixel, that read cleanly.
#[test]
fn padding_larger_than_the_image() {
    let h = Hdr {
        ranges: vec![
            "0 1 9".into(),
            "0 1 9".into(),
            "0 1 2".into(),
            "0 1 3".into(),
        ],
        ..hdr()
    };
    let s = open(&h.bytes()).unwrap();
    let levels: Vec<_> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(levels, [(1, 1); 4]);
    // level 0's codeblock (offset 0: the header's own bytes) does not decode; the levels
    // without codeblocks are background
    let e = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 4, 4))
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        "Hulsken decode error: Hulsken: bad serialized length"
    );
    for i in 1..4 {
        let img = s.read(crate::ReadRequest::at_level(i, 0, 0, 4, 4)).unwrap();
        assert!(img.into_bytes().iter().all(|&v| v == 255), "level {i}");
    }
    let (gold, _dir) = golden("padding", &h.bytes());
    let gold = gold.unwrap();
    let gold_levels: Vec<_> = gold.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(gold_levels, levels);
}

// --- damaged iSyntax files ---

/// A document of 10,000 nested elements under `root` (robustness.rs `deep_xml`).
fn deep_xml(root: &str) -> String {
    let name = root.split(' ').next().unwrap();
    format!(
        "<?xml version=\"1.0\"?><{root}>{}{}</{name}>",
        "<a>".repeat(10_000),
        "</a>".repeat(10_000)
    )
}

/// The header, up to its 0x04, is refused before it is parsed when it nests too deep, instead
/// of overflowing the stack.
#[test]
fn deep_xml_refused() {
    let mut b = deep_xml("DataObject ObjectType=\"DPUfsImport\"").into_bytes();
    b.push(4);
    let e = open_err("deep", &b);
    assert!(e.to_string().contains("nested deeper"), "{e}");
}

/// An iSyntax header of `ranges` (x, y, colour, scale: start, step, end) and one block template
/// of 128-pixel blocks.
fn isyntax_header(ranges: [&str; 4]) -> Vec<u8> {
    let dims = |rs: &[&str]| -> String {
        rs.iter()
            .map(|r| {
                format!(
                    "<DataObject ObjectType=\"UFSImageDimensionRange\">\
                     <Attribute Name=\"UFS_IMAGE_DIMENSION_RANGE\">{r}</Attribute></DataObject>"
                )
            })
            .collect()
    };
    let xml = format!(
        "<?xml version=\"1.0\"?><DataObject ObjectType=\"DPUfsImport\">\
         <Attribute Name=\"PIM_DP_SCANNED_IMAGES\"><Array><DataObject ObjectType=\"DPScannedImage\">\
         <Attribute Name=\"PIM_DP_IMAGE_TYPE\">WSI</Attribute>\
         <Attribute Name=\"UFS_IMAGE_GENERAL_HEADERS\"><Array><DataObject ObjectType=\"UFSImageGeneralHeader\">\
         <Attribute Name=\"UFS_IMAGE_DIMENSION_RANGES\"><Array>{}</Array></Attribute>\
         </DataObject></Array></Attribute>\
         <Attribute Name=\"UFS_IMAGE_BLOCK_HEADER_TEMPLATES\"><Array><DataObject ObjectType=\"UFSImageBlockHeaderTemplate\">\
         <Attribute Name=\"UFS_IMAGE_DIMENSION_RANGES\"><Array>{}</Array></Attribute>\
         <Attribute Name=\"UFS_IMAGE_BLOCK_COMPRESSION_METHOD\">16</Attribute>\
         </DataObject></Array></Attribute>\
         </DataObject></Array></Attribute></DataObject>",
        dims(&ranges),
        dims(&["0 1 127"]),
    );
    let mut b = xml.into_bytes();
    b.push(4);
    b
}

/// iSyntax geometry from the header (any 64-bit values) is checked before anything is computed
/// or allocated from it: no overflow, no presence map of trillions of blocks.
#[test]
fn isyntax_geometry_is_bounded() {
    let err = |ranges| open_err("geometry", &isyntax_header(ranges)).to_string();
    let (c, s) = ("0 1 2", "0 1 8");
    for (x, want) in [
        // a range end that overflows, an offset far off, a side of 2^40
        ("0 1 9223372036854775807", "image of"),
        ("-9223372036854775807 1 0", "image of"),
        ("0 1 1099511627775", "image of"),
        // within the side limit, but 2^31 x 2^31 pixels of 128-pixel blocks
        ("0 1 2147483647", "level-0 blocks"),
    ] {
        let e = err([x, x, c, s]);
        assert!(e.contains(want), "{x}: {e}");
    }
    // a valid geometry with no block: refused for that
    assert!(err(["0 1 4095", "0 1 4095", c, s]).contains("no block header table"));
}

// --- every parser path cut, at the integer limits, failing, over its budget ---

/// A one-level v1 file whose codeblocks are found through the seektable after the header (the
/// block table's short form): tile (0, 0) has the H and LL codeblocks of the three colours, 8
/// bytes each (zeros once decoded), after the seektable.
fn seektable_file() -> Vec<u8> {
    let mut entries = Vec::new();
    for c in 0..3 {
        entries.extend([[1, 1, c, 0, 1], [2, 2, c, 0, 0]]);
    }
    let x = |data| X {
        table: enc(&short_table(&entries)),
        data,
        ..super::testutil::x()
    };
    // block ids over a 2 x 2 grid: 4 H then 4 LL a colour; entries of 40 bytes after 8
    let start = x(Vec::new()).bytes().len() as u64 + 8 + 24 * 40;
    let mut st = vec![(0, 0); 24];
    for (i, id) in [0, 4, 8, 12, 16, 20].into_iter().enumerate() {
        st[id] = (start + 8 * i as u64, 8);
    }
    let mut data = seektable(&st);
    data.extend([0x5a; 6 * 8]);
    x(data).bytes()
}

/// The reads of a file both crates opened: a region of each level, the whole of a small level,
/// each associated image. `None`: the read failed.
fn reads_slide(s: &Slide) -> Vec<Option<Vec<u8>>> {
    let mut out = Vec::new();
    for (i, l) in s.levels().iter().enumerate() {
        for r in [(250, 100, 40, 40), (0, 0, l.width as u32, l.height as u32)] {
            if r.2 * r.3 > 1 << 20 {
                continue;
            }
            out.push(
                s.read(crate::ReadRequest::at_level(i, r.0, r.1, r.2, r.3))
                    .ok()
                    .map(|img| img.into_bytes().to_vec()),
            );
        }
    }
    for a in s.associated().to_vec() {
        out.push(
            s.read_associated(&a.name)
                .ok()
                .map(|i| i.into_bytes().to_vec()),
        );
    }
    out
}

fn reads_recorded(s: &Stored) -> Vec<Option<Vec<u8>>> {
    let mut out = Vec::new();
    for (i, l) in s.levels().iter().enumerate() {
        for r in [(250, 100, 40, 40), (0, 0, l.width as u32, l.height as u32)] {
            if r.2 * r.3 > 1 << 20 {
                continue;
            }
            out.push(
                s.read_region(i, r.0, r.1, r.2, r.3)
                    .ok()
                    .map(|img| img.data),
            );
        }
    }
    let mut names: Vec<String> = s.associated_images().to_vec();
    names.sort();
    let mut by_name: Vec<(String, Option<Vec<u8>>)> = names
        .into_iter()
        .map(|n| {
            let r = s.read_associated_image(&n).ok().map(|i| i.data);
            (n, r)
        })
        .collect();
    by_name.sort_by(|a, b| a.0.cmp(&b.0));
    out.extend(by_name.into_iter().map(|(_, r)| r));
    out
}

/// `bytes` cut at every length: the open and each read succeed or fail as recorded,
/// with the same pixels; no panic, no hang. Returns how many cuts opened.
fn cut_everywhere(name: &str, bytes: &[u8]) -> usize {
    let mut rec = golden_summary_many!("isyntax", name);
    let ledger = golden_many!("isyntax", name);
    let mut opened = 0;
    // under AddressSanitizer, every 16th cut: every byte is minutes there
    let step = if cfg!(lamelle_asan) { 16 } else { 1 };
    for n in (0..=bytes.len()).step_by(step) {
        let cut = &bytes[..n];
        let got = open(cut);
        let (path, _dir) = write(&format!("{name}-cut"), cut);
        rec.add(&n.to_string(), &path);
        let gold = Stored::open(&ledger, &path, Some(&n.to_string()));
        assert_eq!(
            got.is_ok(),
            gold.is_ok(),
            "{name} cut at {n}: {:?} against {:?}",
            got.as_ref().err().map(|e| e.to_string()),
            gold.as_ref().err().map(|e| e.to_string())
        );
        if let (Ok(got), Ok(gold)) = (got, gold) {
            opened += 1;
            let mut names: Vec<String> = got.associated().iter().map(|a| a.name.clone()).collect();
            names.sort();
            let mut gold_names = gold.associated_images().to_vec();
            gold_names.sort();
            assert_eq!(names, gold_names, "{name} cut at {n}");
            let (a, b) = (reads_slide(&got), reads_recorded(&gold));
            // this crate lists associated images in the order of the header; compare sets
            assert_eq!(a.len(), b.len(), "{name} cut at {n}");
            let k = a.len() - names.len();
            assert_eq!(a[..k], b[..k], "{name} cut at {n}: levels");
            let mut ra: Vec<_> = got
                .associated()
                .iter()
                .map(|x| x.name.clone())
                .zip(a[k..].iter().cloned())
                .collect();
            ra.sort_by(|x, y| x.0.cmp(&y.0));
            let ra: Vec<_> = ra.into_iter().map(|x| x.1).collect();
            assert_eq!(ra, b[k..], "{name} cut at {n}: associated images");
        }
    }
    // the recorded summary holds every cut
    if step == 1 {
        rec.finish();
    }
    opened
}

/// A v1 file with a full block table, a label and a macro ([`tiny`]), cut at every byte: in
/// the XML, at its 0x04, in the label's text, in the codeblocks.
#[test]
fn a_full_table_file_cut_anywhere() {
    let bytes = tiny().bytes();
    let opened = cut_everywhere("tiny", &bytes);
    // from the 0x04 on every cut opens: the codeblocks are read, not opened
    assert!(opened >= 1, "{opened}");
}

/// A v1 file whose codeblocks are found through its seektable, cut at every byte: in the XML,
/// in the seektable's tag, in its entries, in the codeblocks.
#[test]
fn a_seektable_file_cut_anywhere() {
    let bytes = seektable_file();
    let s = open(&bytes).unwrap();
    assert!(
        s.read(crate::ReadRequest::at_level(0, 0, 0, 200, 200))
            .unwrap()
            .into_bytes()
            .iter()
            .all(|&v| v == 0),
        "zeros: black"
    );
    let opened = cut_everywhere("seektable", &bytes);
    assert!(opened >= 1, "{opened}");
}

/// Codeblock offsets and sizes at the integer limits, and a codeblock pointing into the header
/// itself: the open or the read fails with an error, as recorded; never a panic or
/// an allocation of the declared size.
#[rstest]
#[case::offset_u64_max(u64::MAX, 64)]
#[case::offset_near_u64_max(u64::MAX - 8, 64)]
#[case::offset_u32_max(u64::from(u32::MAX), 64)]
#[case::size_u32_max(0, u64::from(u32::MAX))]
#[case::size_64_mib_and_one(0, (64 << 20) + 1)]
#[case::size_zero(0, 0)]
#[case::in_the_header(0, 64)]
#[case::the_whole_header(0, 2000)]
fn codeblocks_at_the_limits(#[case] offset: u64, #[case] size: u64) {
    let mut h = hdr();
    for e in h.entries.iter_mut() {
        e.offset = offset;
        e.size = size;
    }
    let bytes = h.bytes();
    let (gold, _dir) = golden("limits", &bytes);
    let got = open(&bytes);
    assert_eq!(
        got.is_ok(),
        gold.is_ok(),
        "{:?}",
        got.as_ref().err().map(|e| e.to_string())
    );
    let (Ok(got), Ok(gold)) = (got, gold) else {
        return;
    };
    let a = got.read(crate::ReadRequest::at_level(0, 0, 0, 64, 64));
    let b = gold.read_region(0, 0, 0, 64, 64);
    match (a, b) {
        (Ok(a), Ok(b)) => assert!(a.into_bytes() == b.data[..]),
        (Err(a), Err(_)) => assert_eq!(a.kind(), ErrorKind::BadInput, "{a}"),
        (a, b) => panic!(
            "read {:?}, golden {:?}",
            a.map(drop).map_err(|e| e.to_string()),
            b.map(drop).map_err(|e| e.to_string())
        ),
    }
}

/// Seektable entries at the integer limits (offset past the file, size over the codeblock
/// limit or zero) and a seektable pointing at the header: the open or the read fails as
/// recorded.
#[rstest]
#[case::offset_u64_max(u64::MAX, 8)]
#[case::offset_near_u64_max(u64::MAX - 4, 8)]
#[case::size_u32_max(0, u64::from(u32::MAX))]
#[case::size_u64_max(0, u64::MAX)]
#[case::size_zero(0, 0)]
#[case::in_the_header(0, 64)]
fn seektable_entries_at_the_limits(#[case] offset: u64, #[case] size: u64) {
    let bytes = seektable_file();
    let at = bytes
        .windows(4)
        .position(|w| w == [0x1d, 0x30, 0x15, 0x20])
        .unwrap();
    let mut b = bytes.clone();
    // every entry of the tile's codeblocks (ids 0, 4, 8, 12, 16, 20)
    for id in [0, 4, 8, 12, 16, 20] {
        let e = at + 8 + 40 * id;
        b[e + 16..e + 24].copy_from_slice(&offset.to_le_bytes());
        b[e + 32..e + 40].copy_from_slice(&size.to_le_bytes());
    }
    let (gold, _dir) = golden("seektable-limits", &b);
    let got = open(&b);
    match (&got, &gold) {
        (Err(a), Err(o)) => assert_eq!(a.to_string(), o.to_string()),
        (Ok(_), Ok(_)) => {}
        _ => panic!(
            "read {:?}, golden {:?}",
            got.as_ref().err().map(|e| e.to_string()),
            gold.as_ref().err().map(|e| e.to_string())
        ),
    }
    let (Ok(got), Ok(gold)) = (got, gold) else {
        return;
    };
    let a = got.read(crate::ReadRequest::at_level(0, 0, 0, 64, 64));
    let b = gold.read_region(0, 0, 0, 64, 64);
    match (a, b) {
        (Ok(a), Ok(b)) => assert!(a.into_bytes() == b.data[..]),
        (Err(a), Err(_)) => assert_eq!(a.kind(), ErrorKind::BadInput, "{a}"),
        (a, b) => panic!(
            "read {:?}, golden {:?}",
            a.map(drop).map_err(|e| e.to_string()),
            b.map(drop).map_err(|e| e.to_string())
        ),
    }
}

/// Each awaited read of an open failing in turn (the header's windows, the seektable's head and
/// spans, the label's and the macro's text): an error, never a panic.
#[test]
fn each_failed_read_of_an_open_is_an_error() {
    let fail = crate::formats::restart_damage::fail_each_step;
    // the file, and its header windows (read in one go where nothing is at hand); the label's
    // and the macro's text are kept from the header read and ask the file for nothing
    let steps = fail(&[("s.isyntax", tiny().bytes())], "s.isyntax");
    assert!(steps >= 3, "{steps}");
    // the file, its header window, the seektable's spans
    let steps = fail(&[("s.isyntax", seektable_file())], "s.isyntax");
    assert!(steps >= 3, "{steps}");
}

/// Damaged copies (a few bytes changed anywhere, or the file cut): opened and read at every
/// level, an error or pixels, never a panic.
#[test]
fn damaged_files_fail_cleanly() {
    for (bytes, seed) in [
        (tiny().bytes(), 0x1515_0001),
        (seektable_file(), 0x1515_0002),
    ] {
        let len = bytes.len();
        crate::formats::restart_damage::run(&[("s.isyntax", bytes)], "s.isyntax", len, 400, seed);
    }
}

/// The open's request budget: the seektable file opens in its count of requests, not one
/// fewer; past it the open fails on the limit.
#[test]
fn the_open_holds_its_request_budget() {
    let bytes = seektable_file();
    let open = |n| {
        let blob: Arc<dyn Blob> = Arc::new(Fetched(MemBlob::new(bytes.clone())));
        let limits = crate::core::limits::Limits {
            open_requests: n,
            ..crate::core::limits::Limits::DEFAULT
        };
        Engine::builder()
            .threads(2)
            .limits(limits)
            .build()
            .unwrap()
            .open(Location::Blob(blob))
    };
    let n = (1..=16)
        .find(|&n| open(n).is_ok())
        .expect("opens in 16 requests");
    // the file, the probe's head, the header's window, the seektable's span
    assert_eq!(n, 4);
    match open(n - 1) {
        Err(Error::LimitExceeded { limit, .. }) => {
            assert_eq!(limit, crate::core::error::Limit::OpenRequests);
        }
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("opened in {} requests", n - 1),
    }
}

/// The XML header is read up to its 0x04 byte, at most 256 MiB (`header.rs`): a file of
/// 256 MiB without a 0x04 byte has no end of header, one of a byte more a header too large.
/// Both opens fail with the recorded message; the opens stop (sizes just over each
/// limit). The files are sparse: no disk blocks.
#[rstest]
#[case::at_the_cap(256 << 20, "iSyntax: no end of header")]
#[case::over_the_cap((256 << 20) + 1, "iSyntax: header too large")]
fn a_header_past_256_mib(#[case] len: u64, #[case] what: &str) {
    let dir = TempDir::new("isyntax-header-cap");
    let path = dir.0.join("s.isyntax");
    let f = std::fs::File::create(&path).unwrap();
    {
        use std::io::Write as _;
        (&f).write_all(
            b"<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\r\n\
              <DataObject ObjectType=\"DPUfsImport\">",
        )
        .unwrap();
    }
    // the rest zeros: no 0x04 byte
    f.set_len(len).unwrap();
    drop(f);
    let engine = Engine::builder().threads(2).build().unwrap();
    let e = engine
        .open(&path)
        .err()
        .expect("the open of a header without its end");
    assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
    assert!(e.to_string().ends_with(what), "{e}");
    golden_summary!("isyntax", &path);
    let Err(gold) = golden!("isyntax", &path) else {
        panic!("the recorded open succeeded")
    };
    assert_eq!(e.to_string(), gold.to_string());
}
