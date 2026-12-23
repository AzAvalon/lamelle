//! The NDPI driver: the NDPI cases of the TIFF vendors, and strips cut by restart markers
//! read against the golden tables, with each source of segment offsets.

use lamelle_testkit::{
    restart::jpeg as grey_jpeg,
    slides::MACRO_JPEG,
    tiff::{ASCII, FLOAT, LONG, NdpiEnt, SHORT, ndpi, write},
};
use rstest::rstest;

use crate::{
    ByteSize,
    api::{Engine, Slide},
};

const SOURCE_LENS: u16 = 65421;
const FOCAL_PLANE: u16 = 65424;
const REFERENCE: u16 = 65427;
const PROPERTY_MAP: u16 = 65449;
const MCU_STARTS: u16 = 65426;
const MCU_STARTS_HIGH: u16 = 65432;

/// An engine of two decode threads.
fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// An NDPI: a 24 x 16 level (the test JPEG, one strip, 20x lens) and a macro (the same JPEG,
/// lens -1); `edit` changes the level's entries. Returns the bytes and the directories (offset,
/// next-pointer position).
fn ndpi_slide(edit: impl Fn(&mut Vec<NdpiEnt>)) -> (Vec<u8>, Vec<(u64, usize)>) {
    let jpeg = MACRO_JPEG;
    let len = jpeg.len() as u32;
    ndpi(
        &[jpeg, b"XYZ\0", b"k=v\r\nempty=\r\n=noval\r\nx=y=z\0"],
        |at| {
            let level = |lens: f32| -> Vec<NdpiEnt> {
                vec![
                    (256, LONG, 1, 24, 0),
                    (257, LONG, 1, 16, 0),
                    (259, SHORT, 1, 7, 0),
                    (273, LONG, 1, at[0], 0),
                    (279, LONG, 1, len, 0),
                    (65420, LONG, 1, 1, 0),
                    (SOURCE_LENS, FLOAT, 1, lens.to_bits(), 0),
                ]
            };
            let mut l0 = level(20.0);
            l0.push((PROPERTY_MAP, ASCII, 27, at[2], 0));
            edit(&mut l0);
            vec![l0, level(-1.0)]
        },
    )
}

fn open_ok(name: &str, bytes: &[u8]) -> (Slide, lamelle_testkit::slides::TempDir) {
    let (p, dir) = write(name, bytes);
    (engine().open(&p).unwrap(), dir)
}

fn open_err(bytes: &[u8]) -> crate::Error {
    let (p, _dir) = write("bad.ndpi", bytes);
    engine().open(&p).err().expect("refused")
}

#[test]
fn ndpi_minimal_slide() {
    let (b, _) = ndpi_slide(|_| {});
    let (s, _dir) = open_ok("s.ndpi", &b);
    assert_eq!(s.info().flavor, "hamamatsu");
    let sizes: Vec<_> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(sizes, [(24, 16), (12, 8), (6, 4), (3, 2)]);
    let names: Vec<_> = s.associated().iter().map(|a| a.name.clone()).collect();
    assert_eq!(names, ["macro"]);
    let full = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 24, 16))
        .unwrap();
    let mac = s.read_associated("macro").unwrap();
    assert_eq!(full.as_bytes(), mac.as_bytes());
    let p = s.properties();
    assert_eq!(p["hamamatsu.SourceLens"], "20");
    assert_eq!(p["openslide.objective-power"], "20");
    assert_eq!(p["hamamatsu.k"], "v");
    assert_eq!(p["hamamatsu.x"], "y=z");
    assert!(!p.contains_key("hamamatsu.empty") && !p.contains_key("hamamatsu."));
}

/// NDPI short strings: an offset to a NUL-terminated text, or (OpenSlide #774) the bytes of the
/// entry itself.
#[rstest]
#[case::offset_to_text(None, "XYZ")]
#[case::bytes_in_the_entry(Some(u32::from_le_bytes(*b"AB1\0")), "AB1")]
fn ndpi_short_reference(#[case] inline: Option<u32>, #[case] want: &str) {
    let (b, _) = ndpi_slide(|e| {
        // the second blob ("XYZ\0") is right after the JPEG, at an even offset
        let at = (b"II*\0".len() + 8 + MACRO_JPEG.len()).next_multiple_of(2) as u32;
        e.push((REFERENCE, ASCII, 4, inline.unwrap_or(at), 0));
    });
    let (s, _dir) = open_ok("ref.ndpi", &b);
    assert_eq!(s.properties()["hamamatsu.Reference"], want);
}

/// NDPI damage: offsets whose high word points past 4 GiB, directory loops through the 64-bit
/// next pointers, levels that are not one JPEG strip.
#[rstest]
#[case::strip_high_word(|e: &mut Vec<NdpiEnt>| e.iter_mut().filter(|e| e.0 == 273).for_each(|e| e.4 = 1), "past the end")]
#[case::two_strips(|e: &mut Vec<NdpiEnt>| e.iter_mut().filter(|e| e.0 == 273 || e.0 == 279).for_each(|e| e.2 = 2), "2 strips")]
#[case::no_lens(|e: &mut Vec<NdpiEnt>| e.retain(|e| e.0 != SOURCE_LENS), "NDPI: no pyramid level")]
#[case::focal_plane_only(|e: &mut Vec<NdpiEnt>| e.push((FOCAL_PLANE, 8, 1, 1, 0)), "NDPI: no pyramid level")]
#[case::not_a_jpeg(|e: &mut Vec<NdpiEnt>| e.iter_mut().filter(|e| e.0 == 273).for_each(|e| e.3 += 100), "JPEG")]
fn ndpi_damaged_levels_are_refused(#[case] edit: fn(&mut Vec<NdpiEnt>), #[case] want: &str) {
    let (b, _) = ndpi_slide(edit);
    let e = open_err(&b);
    assert!(e.to_string().contains(want), "{e}");
}

#[rstest]
#[case::self_loop(0)]
#[case::back_to_first(1)]
fn ndpi_directory_loops_are_refused(#[case] from: usize) {
    let (mut b, dirs) = ndpi_slide(|_| {});
    let link = dirs[from].1;
    b[link..link + 8].copy_from_slice(&dirs[0].0.to_le_bytes());
    let e = open_err(&b);
    assert!(e.to_string().contains("TIFF directory loop"), "{e}");
}

/// An NDPI macro out of the file: listed, its read fails, the levels read.
#[test]
fn ndpi_broken_macro_fails_alone() {
    let jpeg = MACRO_JPEG;
    let (b, _) = ndpi(&[jpeg], |at| {
        let level = |lens: f32, off: u32| -> Vec<NdpiEnt> {
            vec![
                (256, LONG, 1, 24, 0),
                (257, LONG, 1, 16, 0),
                (273, LONG, 1, off, 0),
                (279, LONG, 1, jpeg.len() as u32, 0),
                (65420, LONG, 1, 1, 0),
                (SOURCE_LENS, FLOAT, 1, lens.to_bits(), 0),
            ]
        };
        vec![level(20.0, at[0]), level(-1.0, 1 << 30)]
    });
    let (s, _dir) = open_ok("m.ndpi", &b);
    let names: Vec<_> = s.associated().iter().map(|a| a.name.clone()).collect();
    assert_eq!(names, ["macro"]);
    // the level is the test JPEG: the pixels of the same level in an intact slide
    let (good, _d) = open_ok("good.ndpi", &ndpi_slide(|_| {}).0);
    let want = good
        .read(crate::ReadRequest::at_level(0, 0, 0, 24, 16))
        .unwrap();
    for _ in 0..2 {
        let e = s.read_associated("macro").unwrap_err();
        assert!(e.to_string().contains("past the end"), "{e}");
        let got = s
            .read(crate::ReadRequest::at_level(0, 0, 0, 24, 16))
            .unwrap();
        assert_eq!(got.as_bytes(), want.as_bytes());
    }
}

/// Each read of the open failing in turn, the first directory's included: the storage's error
/// fails the open. It does not make the file a classic TIFF, nor the offset of a short text the
/// text itself.
#[test]
fn a_storage_fault_fails_the_open_of_an_ndpi() {
    let (bytes, _) = ndpi(&[MACRO_JPEG, b"XYZ\0"], |at| {
        let level = |lens: f32| -> Vec<NdpiEnt> {
            vec![
                (256, LONG, 1, 24, 0),
                (257, LONG, 1, 16, 0),
                (259, SHORT, 1, 7, 0),
                (273, LONG, 1, at[0], 0),
                (279, LONG, 1, MACRO_JPEG.len() as u32, 0),
                (65420, LONG, 1, 1, 0),
                (SOURCE_LENS, FLOAT, 1, lens.to_bits(), 0),
                (REFERENCE, ASCII, 4, at[1], 0),
            ]
        };
        vec![level(20.0), level(-1.0)]
    });
    let (s, _dir) = open_ok("clean.ndpi", &bytes);
    assert_eq!(s.properties()["hamamatsu.Reference"], "XYZ");
    crate::formats::restart_damage::faults_leave_nothing_out("slide.ndpi", bytes);
}

/// An NDPI (one JPEG strip level and a macro), and one cut by restart markers with McuStarts:
/// damaged anywhere, the JPEG included, it fails cleanly.
#[test]
fn damaged_ndpi_fails_cleanly() {
    use crate::formats::restart_damage::run;
    let jpeg = MACRO_JPEG;
    let (bytes, _) = ndpi(&[jpeg, b"k=v\r\nx=y\0"], |at| {
        let level = |lens: f32| -> Vec<NdpiEnt> {
            vec![
                (256, 4, 1, 24, 0),
                (257, 4, 1, 16, 0),
                (273, 4, 1, at[0], 0),
                (279, 4, 1, jpeg.len() as u32, 0),
                (65420, 4, 1, 1, 0),
                (65421, 11, 1, lens.to_bits(), 0),
                (65449, 2, 9, at[1], 0),
            ]
        };
        vec![level(20.0), level(-1.0)]
    });
    run(
        &[("slide.ndpi", bytes.clone())],
        "slide.ndpi",
        bytes.len(),
        // under AddressSanitizer, a fifth: the cases are minutes there
        if cfg!(lamelle_asan) { 300 } else { 1500 },
        0x1f83_d9ab,
    );
    let bytes = restart_ndpi(Offsets::Tags);
    run(
        &[("slide.ndpi", bytes.clone())],
        "slide.ndpi",
        bytes.len(),
        if cfg!(lamelle_asan) { 60 } else { 300 },
        0x5eed_0dd1,
    );
}

// --- strips cut by restart markers, against the golden tables ---

/// Where a restart strip's segment offsets come from.
#[derive(Clone, Copy, Debug)]
enum Offsets {
    /// McuStarts, right.
    Tags,
    /// McuStarts and McuStartsHigh (all zero).
    TagsHigh,
    /// No McuStarts: the strip is scanned.
    None,
    /// McuStarts of another count: scanned.
    Short,
    /// McuStarts out of order: scanned.
    Disordered,
}

/// Grey of MCU (x, y).
fn grey(x: u32, y: u32) -> u8 {
    (20 + x * 3 + y * 7) as u8
}

/// The segment starts of a grey JPEG, relative to it: the end of its header, then the byte
/// after each restart marker.
fn starts(j: &[u8]) -> Vec<u32> {
    let h = crate::codecs::jpeg_header(j).unwrap().unwrap();
    let mut s = vec![h.len as u32];
    for i in h.len..j.len() - 1 {
        if j[i] == 0xff && (0xd0..=0xd7).contains(&j[i + 1]) {
            s.push(i as u32 + 2);
        }
    }
    s
}

/// An NDPI of a restart level of 64 x 150 MCUs (restart interval 4: segments of 32 x 8)
/// declared 507 x 1197 (a partial last segment column and row), a one-strip level (the test
/// JPEG) and a macro; the restart level's segment offsets as `offsets` says.
fn restart_ndpi(offsets: Offsets) -> Vec<u8> {
    let (j, _) = grey_jpeg(64, 150, 4, grey);
    let mut s = starts(&j);
    assert_eq!(s.len(), 16 * 150);
    match offsets {
        Offsets::Short => {
            s.pop();
        }
        Offsets::Disordered => s.swap(5, 6),
        _ => {}
    }
    let n = s.len() as u32;
    let table: Vec<u8> = s.iter().flat_map(|v| v.to_le_bytes()).collect();
    let high = vec![0u8; table.len()];
    let mac = MACRO_JPEG;
    let (b, _) = ndpi(&[&j, mac, &table, &high, b"k=v\0"], |at| {
        let level = |w: u32, h: u32, strip: u32, len: usize, lens: f32| -> Vec<NdpiEnt> {
            vec![
                (256, LONG, 1, w, 0),
                (257, LONG, 1, h, 0),
                (259, SHORT, 1, 7, 0),
                (273, LONG, 1, strip, 0),
                (279, LONG, 1, len as u32, 0),
                (65420, LONG, 1, 1, 0),
                (SOURCE_LENS, FLOAT, 1, lens.to_bits(), 0),
            ]
        };
        let mut l0 = level(507, 1197, at[0], j.len(), 40.0);
        l0.push((PROPERTY_MAP, ASCII, 4, at[4], 0));
        match offsets {
            Offsets::None => {}
            Offsets::TagsHigh => {
                l0.push((MCU_STARTS, LONG, n, at[2], 0));
                l0.push((MCU_STARTS_HIGH, LONG, n, at[3], 0));
            }
            _ => l0.push((MCU_STARTS, LONG, n, at[2], 0)),
        }
        vec![
            l0,
            level(24, 16, at[1], mac.len(), 40.0),
            level(24, 16, at[1], mac.len(), -1.0),
        ]
    });
    b
}

/// Reads compared with the recorded answers, per level: the whole level, and windows across
/// block edges, past the level and before its origin.
fn windows(w: u64, h: u64) -> Vec<(i64, i64, u32, u32)> {
    let (w, h) = (w as i64, h as i64);
    vec![
        (0, 0, w as u32, h as u32),
        (-7, -3, 40, 30),
        (w / 2 - 13, h / 3 - 9, 70, 90),
        (w - 20, h - 25, 64, 64),
        (100, 500, 1, 1),
    ]
}

/// Opens of `bytes` (`name`): mapped, read with pread, and from a store.
fn opens(
    name: &str,
    bytes: &[u8],
) -> (Vec<(&'static str, Slide)>, lamelle_testkit::slides::TempDir) {
    let (p, dir) = write(name, bytes);
    let opened = vec![
        ("mapped", engine().open(&p).unwrap()),
        (
            "pread",
            engine()
                .open_with(&p, crate::OpenOptions::default().with_mmap(false))
                .unwrap(),
        ),
    ];
    #[cfg(feature = "object-store")]
    let opened = {
        let mut opened = opened;
        let e = engine();
        let loc = in_store(&e, name, bytes);
        opened.push(("store", e.open(loc).unwrap()));
        opened
    };
    (opened, dir)
}

/// `bytes` as `name` in a new store in memory on `engine`.
#[cfg(feature = "object-store")]
fn in_store(engine: &Engine, name: &str, bytes: &[u8]) -> crate::Location {
    use std::sync::Arc;

    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    use crate::core::task::block_on;
    let mem = Arc::new(InMemory::new());
    block_on(mem.put(&ObjPath::from(name), bytes.to_vec().into())).unwrap();
    let store: Arc<dyn ObjectStore> = mem;
    let key = format!("mem://{}", name.replace(['_', '.'], "-"));
    engine.remotes().with_client(&key, store).unwrap();
    crate::Location::Url(format!("{key}/{name}"))
}

/// Every level, its geometry, the properties, the macro and the reads of [`windows`], cold
/// and warm, equal to the recorded answers, whatever the segment offsets come from.
#[rstest]
#[case::tags(Offsets::Tags)]
#[case::tags_high(Offsets::TagsHigh)]
#[case::scanned(Offsets::None)]
#[case::short_table(Offsets::Short)]
#[case::disordered(Offsets::Disordered)]
fn restart_strips_read_as_recorded(#[case] offsets: Offsets) {
    let bytes = restart_ndpi(offsets);
    let name = format!("restart-{offsets:?}.ndpi").to_lowercase();
    let (p, _d) = write(&name, &bytes);
    golden_summary!("ndpi", &p);
    let gold = golden!("ndpi", &p).unwrap();
    let (opened, _dir) = opens(&name, &bytes);
    for (how, s) in opened {
        let levels: Vec<_> = s
            .levels()
            .iter()
            .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
            .collect();
        let want: Vec<_> = gold
            .levels()
            .iter()
            .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
            .collect();
        assert_eq!(levels, want, "{how}");
        assert_eq!(levels.len(), 8, "{how}: 4 decodes of each strip");
        assert_eq!(s.properties(), gold.properties(), "{how}");
        let mac = s.read_associated("macro").unwrap();
        assert_eq!(
            mac.as_bytes(),
            gold.read_associated_image("macro").unwrap().data,
            "{how}"
        );
        for pass in ["cold", "warm"] {
            for (l, lv) in want.iter().enumerate() {
                for (x, y, w, h) in windows(lv.0, lv.1) {
                    let got = s.read(crate::ReadRequest::at_level(l, x, y, w, h)).unwrap();
                    let want = gold.read_region(l, x, y, w, h).unwrap().data;
                    assert!(
                        got.as_bytes() == want,
                        "{how} {pass} level {l} window {x},{y} {w}x{h}"
                    );
                }
            }
        }
    }
}

/// An NDPI of one restart level, the JPEG `j` of `w` x `h` pixels without McuStarts (its
/// strip is scanned), and a macro.
fn scanned_ndpi(j: &[u8], w: u32, h: u32) -> Vec<u8> {
    let mac = MACRO_JPEG;
    let (b, _) = ndpi(&[j, mac], |at| {
        let level = |w: u32, h: u32, strip: u32, len: usize, lens: f32| -> Vec<NdpiEnt> {
            vec![
                (256, LONG, 1, w, 0),
                (257, LONG, 1, h, 0),
                (259, SHORT, 1, 7, 0),
                (273, LONG, 1, strip, 0),
                (279, LONG, 1, len as u32, 0),
                (65420, LONG, 1, 1, 0),
                (SOURCE_LENS, FLOAT, 1, lens.to_bits(), 0),
            ]
        };
        vec![
            level(w, h, at[0], j.len(), 40.0),
            level(24, 16, at[1], mac.len(), -1.0),
        ]
    });
    b
}

/// A strip without McuStarts longer than the piece a scan asks for at
/// once (about 9.5 MiB; pieces of one 4 MiB chunk under a `tile_table_bytes` of 8 MiB), read
/// cold at its bottom with pread and from a store under `plan_rounds` 1. The scan's
/// rounds only move forward (they are not charged) and its pieces are held for one round: the
/// read is as recorded, and the
/// metadata cache holds the segment offsets, not the strip.
#[test]
#[cfg_attr(
    lamelle_asan,
    ignore = "a 16384 x 12800 JPEG strip decoded cold: minutes under AddressSanitizer"
)]
fn a_long_strip_without_mcu_starts_is_scanned_in_bounded_pieces() {
    // 2048 x 1600 MCUs, restart interval 64: 32 x 1600 segments
    let (j, _) = grey_jpeg(2048, 1600, 64, grey);
    assert!(j.len() > 2 * (4 << 20), "{} bytes: three chunks", j.len());
    let (w, h) = (2048 * 8, 1600 * 8);
    let bytes = scanned_ndpi(&j, w, h);
    let name = "long-strip.ndpi";
    let (p, _d) = write(name, &bytes);
    golden_summary!("ndpi", &p);
    let gold = golden!("ndpi", &p).unwrap();
    let limits = crate::core::limits::Limits {
        plan_rounds: 1,
        tile_table_bytes: ByteSize::mib(8),
        ..Default::default()
    };
    let opts = crate::OpenOptions::default().with_limits(limits);
    let pread = engine();
    let s = pread.open_with(&p, opts.clone().with_mmap(false)).unwrap();
    let opened = vec![("pread", pread, s)];
    #[cfg(feature = "object-store")]
    let opened = {
        let mut opened = opened;
        let e = engine();
        let loc = in_store(&e, name, &bytes);
        let s = e.open_with(loc, opts).unwrap();
        opened.push(("store", e, s));
        opened
    };
    for (how, e, s) in opened {
        assert_eq!(
            (s.levels()[0].width, s.levels()[0].height),
            (w.into(), h.into())
        );
        let (w, h) = (i64::from(w), i64::from(h));
        for (x, y) in [(w - 40, h - 40), (0, 0), (w / 2, h / 2)] {
            let got = s
                .read(crate::ReadRequest::at_level(0, x, y, 32, 32))
                .unwrap();
            let want = gold.read_region(0, x, y, 32, 32).unwrap().data;
            assert!(got.as_bytes() == want, "{how} window {x},{y}");
        }
        // 51 200 offsets twice (the chunks' and the strip's), not 9.5 MiB of strip
        let (held, _) = e.core().meta().usage();
        assert!(held < 1 << 20, "{how}: {held} bytes in the metadata cache");
    }
}

/// Bits of entropy-coded data, 0xFF stuffed, the last byte padded with 1 bits.
#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Bits {
    fn put(&mut self, v: u32, len: u32) {
        for i in (0..len).rev() {
            self.acc = self.acc << 1 | (v >> i & 1);
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.acc as u8);
                if self.acc == 0xff {
                    self.out.push(0);
                }
                (self.acc, self.n) = (0, 0);
            }
        }
    }

    fn flush(&mut self) {
        while self.n != 0 {
            self.put(1, 1);
        }
    }
}

/// A baseline 4:2:0 JPEG of `cols` x ceil(`height` / 16) MCUs of 16 x 16, `height` pixels high,
/// restart interval `ri`: each MCU's luma one grey ([`grey`]), Cb a vertical cosine (one AC
/// coefficient quantised by 255: its rows differ inside a block), Cr flat. The last luma row of
/// a height of 16 k - 2 is upsampled from chroma rows 6 and 7 of the last MCU row when the
/// frame is taller than the image, from row 6 alone when it is not.
fn jpeg_420(cols: u32, height: u32, ri: u32) -> Vec<u8> {
    let rows = height.div_ceil(16);
    let mut f = vec![0xff, 0xd8];
    // quantization: table 0 all 1 (luma), table 1 DC 1 and AC 255 (chroma)
    f.extend_from_slice(&[0xff, 0xdb, 0, 132, 0]);
    f.extend_from_slice(&[1; 64]);
    f.extend_from_slice(&[1, 1]);
    f.extend_from_slice(&[255; 63]);
    f.extend_from_slice(&[0xff, 0xc0, 0, 17, 8]);
    f.extend_from_slice(&(height as u16).to_be_bytes());
    f.extend_from_slice(&((cols * 16) as u16).to_be_bytes());
    f.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    // DC: categories 0 to 11, 4-bit codes 0000 to 1011
    f.extend_from_slice(&[0xff, 0xc4, 0, 31, 0x00]);
    let mut counts = [0u8; 16];
    counts[3] = 12;
    f.extend_from_slice(&counts);
    f.extend(0..12u8);
    // AC: end of block "00", run 0 size 1 "01", run 1 size 1 "100"
    f.extend_from_slice(&[0xff, 0xc4, 0, 22, 0x10]);
    let mut counts = [0u8; 16];
    counts[1] = 2;
    counts[2] = 1;
    f.extend_from_slice(&counts);
    f.extend_from_slice(&[0x00, 0x01, 0x11]);
    f.extend_from_slice(&[0xff, 0xdd, 0, 4]);
    f.extend_from_slice(&(ri as u16).to_be_bytes());
    f.extend_from_slice(&[0xff, 0xda, 0, 12, 3, 1, 0, 2, 0, 3, 0, 0, 63, 0]);
    let (mut bits, mut pred, mut rst) = (Bits::default(), 0i32, 0u8);
    let total = cols * rows;
    for i in 0..total {
        let dc = 8 * (i32::from(grey(i % cols, i / cols)) - 128);
        for b in 0..4 {
            let d = if b == 0 { dc - pred } else { 0 };
            pred = dc;
            let size = 32 - d.unsigned_abs().leading_zeros();
            bits.put(size, 4);
            if size > 0 {
                let v = if d >= 0 { d } else { d + (1 << size) - 1 };
                bits.put(v as u32, size);
            }
            bits.put(0, 2);
        }
        // Cb: DC 0, AC +1 at zigzag 2 (vertical), end of block; Cr: DC 0, end of block
        bits.put(0, 4);
        bits.put(0b100, 3);
        bits.put(1, 1);
        bits.put(0, 2);
        bits.put(0, 4);
        bits.put(0, 2);
        if (i + 1) % ri == 0 && i + 1 < total {
            bits.flush();
            bits.out.extend_from_slice(&[0xff, 0xd0 + rst]);
            rst = (rst + 1) % 8;
            pred = 0;
        }
    }
    bits.flush();
    f.extend_from_slice(&bits.out);
    f.extend_from_slice(&[0xff, 0xd9]);
    f
}

/// The bottom block of a 4:2:0 strip 126 pixels high (8 MCU rows of 16,
/// less 2) decodes with the strip's remaining height as its frame, as recorded: the
/// chroma upsampling of the last row depends on it, where a 4:4:4 grey strip decodes the same
/// visible rows from a taller frame. Every level, mapped, pread and from a store.
#[test]
fn a_bottom_block_decodes_with_the_strip_height() {
    let bytes = scanned_ndpi(&jpeg_420(16, 126, 4), 256, 126);
    let name = "bottom-420.ndpi";
    let (p, _d) = write(name, &bytes);
    golden_summary!("ndpi", &p);
    let gold = golden!("ndpi", &p).unwrap();
    let (opened, _dir) = opens(name, &bytes);
    for (how, s) in opened {
        assert_eq!(s.levels().len(), 4, "{how}");
        for (l, lv) in gold.levels().iter().enumerate() {
            let (w, h) = (lv.width as u32, lv.height as u32);
            let got = s.read(crate::ReadRequest::at_level(l, 0, 0, w, h)).unwrap();
            let want = gold.read_region(l, 0, 0, w, h).unwrap().data;
            assert!(got.as_bytes() == want, "{how} level {l}");
        }
    }
}

// --- an NDPI read reads only the offsets of the blocks in view ---

/// Reads through a file that records what it hands out (the test-only local open needs the
/// feature object-store).
#[cfg(feature = "object-store")]
mod recorded {
    use std::{
        ops::Range,
        sync::{Arc, Mutex},
    };

    use bytes::Bytes;

    use super::*;
    use crate::core::{
        io::{Access, Blob, BoxFut, Dir, MemBlob, Version},
        task::block_on,
    };

    /// The NDPI of [`restart_ndpi`] (McuStarts), with nothing at hand, as on a store: records the
    /// ranges of every metadata `get`, one entry a call. With `at_hand`, a mapped file: records
    /// every range it hands out at once.
    struct Recorded {
        bytes: MemBlob,
        at_hand: bool,
        ranges: Mutex<Vec<Vec<Range<u64>>>>,
    }

    impl Blob for Recorded {
        fn len(&self) -> u64 {
            self.bytes.len()
        }

        fn version(&self) -> Option<Version> {
            Some(Version::Tag("v1".into()))
        }

        fn try_get(&self, r: Range<u64>) -> Option<Bytes> {
            if !self.at_hand {
                return None;
            }
            self.ranges.lock().unwrap().push(vec![r.clone()]);
            self.bytes.try_get(r)
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            why: Access,
        ) -> BoxFut<'a, crate::Result<Vec<Bytes>>> {
            if why == Access::Metadata {
                self.ranges.lock().unwrap().push(ranges.to_vec());
            }
            self.bytes.get(ranges, why)
        }
    }

    /// A directory of one file, `slide.ndpi`.
    struct RecordedDir(Arc<dyn Blob>);

    impl Dir for RecordedDir {
        fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<Arc<dyn Blob>>> {
            let got: crate::Result<Arc<dyn Blob>> = if path == "slide.ndpi" {
                Ok(Arc::clone(&self.0))
            } else {
                Err(crate::Error::not_found(path))
            };
            Box::pin(std::future::ready(got))
        }

        fn list<'a>(
            &'a self,
            _: &'a str,
            _: usize,
        ) -> BoxFut<'a, crate::Result<Vec<crate::Entry>>> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn is_dir<'a>(&'a self, _: &'a str) -> BoxFut<'a, crate::Result<bool>> {
            Box::pin(std::future::ready(Ok(false)))
        }
    }

    /// Where the McuStarts values of [`restart_ndpi`] are: the third blob of the file.
    fn mcu_starts_range(bytes: &[u8]) -> Range<u64> {
        let f = MemBlob::new(bytes.to_vec());
        let tiff = block_on(crate::formats::tiff::Tiff::open(
            &f,
            &crate::core::limits::Limits::DEFAULT,
        ))
        .unwrap()
        .unwrap();
        let e = tiff.entry(&tiff.ifds[0], MCU_STARTS).unwrap();
        match tiff.endian.int_array(&e, e.count).unwrap() {
            crate::formats::tiff::IntArray::At { range, .. } => range,
            crate::formats::tiff::IntArray::Inline(_) => panic!("out of line"),
        }
    }

    /// A cold read of one block of level 0 asks for the McuStarts entries of that block's
    /// segments only, in one metadata round on a store; mapped, it takes only those bytes of the
    /// table. Level 0 has 16 x 150 segments in blocks of 4 x 64: block (1, 1) holds segments
    /// 64 * 16 + 4 to 127 * 16 + 8, its entries 1028..=2040 of 2400.
    #[rstest]
    #[case::store(false)]
    #[case::mapped(true)]
    fn a_read_takes_only_the_offsets_of_its_blocks(#[case] at_hand: bool) {
        let bytes = restart_ndpi(Offsets::Tags);
        let table = mcu_starts_range(&bytes);
        let file = Arc::new(Recorded {
            bytes: MemBlob::new(bytes),
            at_hand,
            ranges: Mutex::new(Vec::new()),
        });
        let s = open_recorded(&file);
        file.ranges.lock().unwrap().clear();
        s.read(crate::ReadRequest::at_level(0, 130, 520, 16, 16))
            .unwrap();
        let got = file.ranges.lock().unwrap().clone();
        let in_table: Vec<Range<u64>> = got
            .iter()
            .flatten()
            .filter(|r| r.start < table.end && r.end > table.start)
            .cloned()
            .collect();
        let want = table.start + 4 * 1028..table.start + 4 * 2041;
        assert_eq!(in_table, [want], "{got:?}");
        if !at_hand {
            assert_eq!(got.len(), 1, "one round of tables: {got:?}");
        }
        // the same block again: the first read decoded a part of it, uncached, so this one
        // decodes it whole and caches it; the next one reads nothing
        s.read(crate::ReadRequest::at_level(0, 130, 520, 16, 16))
            .unwrap();
        file.ranges.lock().unwrap().clear();
        s.read(crate::ReadRequest::at_level(0, 130, 520, 16, 16))
            .unwrap();
        assert!(file.ranges.lock().unwrap().is_empty());
    }

    /// A read over two blocks of different block rows (block column 1,
    /// rows 0 and 1: x 130, y 500 to 530) asks for the McuStarts entries of those two blocks
    /// only, two ranges in one round on a store (entries 4..=1016 and 1028..=2040), not one
    /// span from the first block's entries to the last's.
    #[rstest]
    #[case::store(false)]
    #[case::mapped(true)]
    fn a_read_of_two_blocks_takes_the_offsets_of_each(#[case] at_hand: bool) {
        let bytes = restart_ndpi(Offsets::Tags);
        let table = mcu_starts_range(&bytes);
        let file = Arc::new(Recorded {
            bytes: MemBlob::new(bytes),
            at_hand,
            ranges: Mutex::new(Vec::new()),
        });
        let s = open_recorded(&file);
        file.ranges.lock().unwrap().clear();
        s.read(crate::ReadRequest::at_level(0, 130, 500, 16, 30))
            .unwrap();
        let got = file.ranges.lock().unwrap().clone();
        let in_table: Vec<Range<u64>> = got
            .iter()
            .flatten()
            .filter(|r| r.start < table.end && r.end > table.start)
            .cloned()
            .collect();
        let at = |entry: u64| table.start + 4 * entry;
        assert_eq!(in_table, [at(4)..at(1017), at(1028)..at(2041)], "{got:?}");
        if !at_hand {
            assert_eq!(got.len(), 1, "one round of tables: {got:?}");
        }
    }

    fn open_recorded(file: &Arc<Recorded>) -> Slide {
        block_on(engine().open_as_local(Arc::new(RecordedDir(Arc::clone(file) as _)), "slide.ndpi"))
            .unwrap()
    }

    /// `bytes` followed by zeros up to `len` bytes, all at hand (a sparse file).
    struct Padded {
        bytes: MemBlob,
        len: u64,
    }

    impl Padded {
        fn range(&self, r: &Range<u64>) -> Option<Bytes> {
            if r.start > r.end || r.end > self.len {
                return None;
            }
            let mut v = vec![0u8; usize::try_from(r.end - r.start).ok()?];
            let n = self.bytes.len();
            if r.start < n {
                let got = self.bytes.try_get(r.start..r.end.min(n))?;
                v[..got.len()].copy_from_slice(&got);
            }
            Some(Bytes::from(v))
        }
    }

    impl Blob for Padded {
        fn len(&self) -> u64 {
            self.len
        }

        fn version(&self) -> Option<Version> {
            Some(Version::Tag("v1".into()))
        }

        fn try_get(&self, r: Range<u64>) -> Option<Bytes> {
            self.range(&r)
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            _: Access,
        ) -> BoxFut<'a, crate::Result<Vec<Bytes>>> {
            let got = ranges
                .iter()
                .map(|r| {
                    self.range(r)
                        .ok_or_else(|| crate::Error::not_found("past the end"))
                })
                .collect();
            Box::pin(std::future::ready(got))
        }
    }

    /// A macro strip of more than 256 MiB, within the file (a sparse
    /// file of 300 MiB), is listed broken with its size as the error;
    /// the slide's levels read.
    #[test]
    fn a_macro_over_256_mib_is_listed_broken() {
        // a 24 x 16 level and a macro whose StripByteCounts says 256 MiB + 1
        let jpeg = MACRO_JPEG;
        let (bytes, _) = ndpi(&[jpeg], |at| {
            let level = |lens: f32, len: u32| -> Vec<NdpiEnt> {
                vec![
                    (256, LONG, 1, 24, 0),
                    (257, LONG, 1, 16, 0),
                    (259, SHORT, 1, 7, 0),
                    (273, LONG, 1, at[0], 0),
                    (279, LONG, 1, len, 0),
                    (65420, LONG, 1, 1, 0),
                    (SOURCE_LENS, FLOAT, 1, lens.to_bits(), 0),
                ]
            };
            vec![level(20.0, jpeg.len() as u32), level(-1.0, (256 << 20) + 1)]
        });
        let file: Arc<dyn Blob> = Arc::new(Padded {
            bytes: MemBlob::new(bytes),
            len: 300 << 20,
        });
        let s =
            block_on(engine().open_as_local(Arc::new(RecordedDir(file)), "slide.ndpi")).unwrap();
        let names: Vec<_> = s.associated().iter().map(|a| a.name.clone()).collect();
        assert_eq!(names, ["macro"]);
        let e = s.read_associated("macro").unwrap_err().to_string();
        assert!(e.contains("limits.tile_bytes of 268435457"), "{e}");
        s.read(crate::ReadRequest::at_level(0, 0, 0, 24, 16))
            .unwrap();
    }
}

/// A macro whose JPEG frame declares a side of 0 (a DNL height, or damaged) has no size before
/// its scan: listed with size 0, a JPEG decode error on each read, as recorded (the
/// shared associated-JPEG sizing).
#[test]
fn ndpi_macro_frame_of_size_0_is_damaged() {
    use crate::formats::associated::frame_0::{SIDES, check, with_frame};
    for (w, h) in SIDES {
        let mac = with_frame(MACRO_JPEG, w, h);
        let (b, _) = ndpi(&[MACRO_JPEG, &mac], |at| {
            let level = |lens: f32, off: u32, len: usize| -> Vec<NdpiEnt> {
                vec![
                    (256, LONG, 1, 24, 0),
                    (257, LONG, 1, 16, 0),
                    (273, LONG, 1, off, 0),
                    (279, LONG, 1, len as u32, 0),
                    (65420, LONG, 1, 1, 0),
                    (SOURCE_LENS, FLOAT, 1, lens.to_bits(), 0),
                ]
            };
            vec![
                level(20.0, at[0], MACRO_JPEG.len()),
                level(-1.0, at[1], mac.len()),
            ]
        });
        let (s, dir) = open_ok("m0.ndpi", &b);
        golden_summary!("ndpi", dir.0.join("m0.ndpi"));
        let gold = golden!("ndpi", dir.0.join("m0.ndpi")).unwrap();
        check(&s, &gold, "macro", &format!("{w}x{h}"));
        // the level still reads
        assert!(
            s.read(crate::ReadRequest::at_level(0, 0, 0, 24, 16))
                .is_ok()
        );
    }
}

/// The NDPI fuzz seed: the minimal slide above, and the one cut in restart blocks.
#[cfg(feature = "fuzzing")]
#[test]
#[ignore = "writes the fuzz seeds: LAMELLE_FUZZ_SEEDS=<dir>"]
fn write_fuzz_seed() {
    crate::fuzzing::write_fuzz_seed("ndpi", "minimal.ndpi", &ndpi_slide(|_| {}).0);
}
