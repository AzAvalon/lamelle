//! The `.vms` / `.vmu` key file: a small GLib key file whose group names the images of the slide
//! (JPEGs for VMS, NGR files for VMU), and what both formats take from it.

use crate::{
    core::{
        error::{CorruptKind, Result, bail, corrupt},
        io::path::child,
    },
    formats::properties::{Properties, fmt_f64},
};

/// Key files are small: larger files are not VMS or VMU (OpenSlide's limit).
const MAX_KEY_FILE: u64 = 64 << 10;

/// The two flavours of key file, told apart by their group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// `[Virtual Microscope Specimen]`: a grid of JPEGs.
    Vms,
    /// `[Uncompressed Virtual Microscope Specimen]`: NGR images, a 1 x 1 grid.
    Vmu,
}

impl Kind {
    fn group(self) -> &'static str {
        match self {
            Kind::Vms => "Virtual Microscope Specimen",
            Kind::Vmu => "Uncompressed Virtual Microscope Specimen",
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Kind::Vms => "VMS",
            Kind::Vmu => "VMU",
        }
    }

    /// The flavour of a key file: VMS when both groups are present (OpenSlide checks it first).
    fn of(text: &str) -> Option<Kind> {
        let has = |k: Kind| {
            text.lines().any(|l| {
                l.trim().strip_prefix('[').and_then(|g| g.strip_suffix(']')) == Some(k.group())
            })
        };
        [Kind::Vms, Kind::Vmu].into_iter().find(|&k| has(k))
    }
}

/// The key file of a VMS or VMU slide: a small UTF-8 text file with either group. `len` is
/// the file's length, `head` its first bytes (the whole file when it is a key file).
pub(crate) fn detect(len: u64, head: &[u8]) -> bool {
    if len > MAX_KEY_FILE {
        return false;
    }
    if head.len() < 4 || head.starts_with(b"II") || head.starts_with(b"MM") {
        return false;
    }
    let Some(text) = usize::try_from(len).ok().and_then(|n| head.get(..n)) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(text) else {
        return false;
    };
    Kind::of(text).is_some()
}

/// `key = value` lines of the group, in file order (GLib key file syntax).
fn key_values(text: &str, group: &str) -> Vec<(String, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = Vec::new();
    let mut in_group = false;
    for line in text.lines() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(g) = line.strip_prefix('[') {
            in_group = g.trim_end().strip_suffix(']') == Some(group);
            continue;
        }
        if let (true, Some((k, v))) = (in_group, line.split_once('=')) {
            let (k, v) = (k.trim().to_string(), v.trim().to_string());
            // a key given twice keeps its last value
            out.retain(|(o, _): &(String, String)| *o != k);
            out.push((k, v));
        }
    }
    out
}

/// GLib `get_string` escapes.
fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(o) => out.push(o),
            None => {}
        }
    }
    out
}

/// (column, row) of an `ImageFile` key of layer 0, `None` for other layers.
fn image_cell(key: &str) -> Result<Option<(i64, i64)>> {
    let suffix = &key["ImageFile".len()..];
    let mut parts: Vec<String> = if suffix.is_empty() {
        Vec::new()
    } else {
        suffix.split(',').map(str::to_string).collect()
    };
    if let Some(last) = parts.last_mut()
        && let Some(s) = last.strip_suffix(')')
    {
        *last = s.to_string();
    }
    let int = |s: &str| {
        s.trim().parse::<i64>().map_err(|_| {
            corrupt(
                CorruptKind::Other,
                format!("Hamamatsu key file: bad image coordinates {suffix:?}"),
            )
        })
    };
    let first = |p: &str| p.get(1..).unwrap_or("").to_string();
    let (layer, col, row) = match parts.len() {
        0 => (0, 0, 0),
        1 => (int(&first(&parts[0]))?, 0, 0),
        2 => (0, int(&first(&parts[0]))?, int(&parts[1])?),
        3 => (int(&first(&parts[0]))?, int(&parts[1])?, int(&parts[2])?),
        n => bail!(Other, "Hamamatsu key file: {n} image dimensions"),
    };
    Ok((layer == 0).then_some((col, row)))
}

/// The largest key file read.
pub(super) const MAX_READ: u64 = 1 << 20;

/// A parsed key file: its flavour, the `key = value` pairs of its group. The files it names
/// are in its directory.
pub(super) struct KeyFile {
    pub(super) kind: Kind,
    pub(super) kv: Vec<(String, String)>,
}

impl KeyFile {
    /// The key file of `len` bytes from its bytes `text` (read only when `len` is at most
    /// [`MAX_READ`]).
    pub(super) fn read(len: u64, text: &[u8]) -> Result<KeyFile> {
        if len > MAX_READ {
            bail!(Other, "Hamamatsu key file of {len} bytes");
        }
        let text = std::str::from_utf8(text)
            .map_err(|_| corrupt(CorruptKind::Other, "Hamamatsu key file is not UTF-8"))?;
        let kind = Kind::of(text)
            .ok_or_else(|| corrupt(CorruptKind::Unrecognised, "not a VMS or VMU key file"))?;
        Ok(KeyFile {
            kind,
            kv: key_values(text, kind.group()),
        })
    }

    pub(super) fn get(&self, k: &str) -> Option<&str> {
        self.kv
            .iter()
            .find(|(o, _)| o == k)
            .map(|(_, v)| v.as_str())
    }

    /// An integer value; absent or not an integer: 0 (GLib's `get_integer` with its error
    /// ignored).
    pub(super) fn int(&self, k: &str) -> i64 {
        self.get(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0)
    }

    /// A string value (escapes resolved), `None` when absent or empty.
    pub(super) fn string(&self, k: &str) -> Option<String> {
        self.get(k).filter(|v| !v.is_empty()).map(unescape)
    }

    /// The path of a file the key file names, relative to its directory: a plain file name.
    pub(super) fn path(&self, name: &str) -> Result<String> {
        child("", name)
    }

    /// The paths of the `cols x rows` images of focal plane 0, row-major; every cell must have
    /// exactly one.
    pub(super) fn image_files(&self, cols: usize, rows: usize) -> Result<Vec<String>> {
        let what = self.kind.name();
        let mut cells: Vec<Option<String>> = vec![None; cols * rows];
        for (k, v) in &self.kv {
            if !k.starts_with("ImageFile") {
                continue;
            }
            let Some((c, r)) = image_cell(k)? else {
                continue;
            };
            let (Some(col), Some(row)) = (
                usize::try_from(c).ok().filter(|&c| c < cols),
                usize::try_from(r).ok().filter(|&r| r < rows),
            ) else {
                bail!(
                    OutOfRange,
                    "{what}: image ({c}, {r}) outside the {cols}x{rows} grid"
                );
            };
            let i = row * cols + col;
            if cells[i].is_some() {
                bail!(Inconsistent, "{what}: two images for ({c}, {r})");
            }
            cells[i] = Some(self.path(&unescape(v))?);
        }
        cells
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                c.ok_or_else(|| corrupt(CorruptKind::Other, format!("{what}: no image {i}")))
            })
            .collect()
    }

    /// The map image's path (required).
    pub(super) fn map_file(&self) -> Result<String> {
        let m = self.string("MapFile").ok_or_else(|| {
            corrupt(
                CorruptKind::Other,
                format!("{}: no map file", self.kind.name()),
            )
        })?;
        self.path(&m)
    }

    /// The macro JPEG's path, when the key file names one (an associated image: the levels
    /// do not need it).
    pub(super) fn macro_file(&self) -> Option<Result<String>> {
        self.string("MacroImage").map(|m| self.path(&m))
    }

    /// `openslide.vendor`, `hamamatsu.<key>` for every key (raw values), the objective power and
    /// the pixel size from the level-0 size.
    pub(super) fn properties(&self, width0: u64, height0: u64) -> Properties {
        let mut props = Properties::new();
        props.insert("openslide.vendor".into(), "hamamatsu".into());
        for (k, v) in &self.kv {
            props.insert(format!("hamamatsu.{k}"), v.clone());
        }
        if let Some(l) = self
            .get("SourceLens")
            .and_then(|v| v.replace(',', ".").parse::<f64>().ok())
            // a power, not NaN, inf, 0 or negative
            .filter(|l| l.is_finite() && *l > 0.0)
        {
            props.insert("openslide.objective-power".into(), fmt_f64(l));
        }
        for (k, size, p) in [
            ("PhysicalWidth", width0, "openslide.mpp-x"),
            ("PhysicalHeight", height0, "openslide.mpp-y"),
        ] {
            let nm = self.int(k);
            if nm > 0 {
                // as OpenSlide, in floating point
                #[allow(clippy::cast_precision_loss, reason = "OpenSlide's arithmetic")]
                let mpp = nm as f64 / (1000.0 * size as f64);
                props.insert(p.into(), fmt_f64(mpp));
            }
        }
        props
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::bare("ImageFile", Ok(Some((0, 0))))]
    #[case::column_row("ImageFile(1,0)", Ok(Some((1, 0))))]
    #[case::layer_column_row("ImageFile(0,2,3)", Ok(Some((2, 3))))]
    #[case::other_layer("ImageFile(1)", Ok(None))]
    #[case::other_layer_cell("ImageFile(2,1,1)", Ok(None))]
    #[case::layer_zero("ImageFile(0)", Ok(Some((0, 0))))]
    #[case::spaces("ImageFile( 1 , 2 )", Ok(Some((1, 2))))]
    #[case::negative("ImageFile(-1,0)", Ok(Some((-1, 0))))]
    #[case::i64_max("ImageFile(9223372036854775807,0)", Ok(Some((i64::MAX, 0))))]
    // no closing parenthesis, any opening character: as OpenSlide, the first character is skipped
    #[case::not_closed("ImageFile(1,0", Ok(Some((1, 0))))]
    #[case::other_opening("ImageFile[1,0)", Ok(Some((1, 0))))]
    #[case::bad_number("ImageFile(1z,0)", Err("bad image coordinates"))]
    #[case::empty_parentheses("ImageFile()", Err("bad image coordinates"))]
    #[case::past_i64("ImageFile(9223372036854775808,0)", Err("bad image coordinates"))]
    #[case::four_dimensions("ImageFile(0,1,2,3)", Err("Hamamatsu key file: 4 image dimensions"))]
    #[case::unicode_suffix("ImageFile\u{e9}", Err("bad image coordinates"))]
    #[case::unicode_inside("ImageFile(\u{e9},1)", Err("bad image coordinates"))]
    #[case::trailing_comma("ImageFile(1,)", Err("bad image coordinates"))]
    fn image_file_keys(
        #[case] key: &str,
        #[case] want: std::result::Result<Option<(i64, i64)>, &str>,
    ) {
        match want {
            Ok(c) => assert_eq!(image_cell(key).unwrap(), c),
            Err(m) => {
                let e = image_cell(key).unwrap_err().to_string();
                assert!(e.contains(m), "{e}");
            }
        }
    }

    #[rstest]
    #[case::space(r"a\sb", "a b")]
    #[case::controls(r"\n\t\r", "\n\t\r")]
    #[case::backslash(r"a\\b", r"a\b")]
    #[case::unknown_escape(r"\x\;", "x;")]
    #[case::trailing_backslash(r"ab\", "ab")]
    #[case::unicode("\u{e9}\\s\u{e9}", "\u{e9} \u{e9}")]
    #[case::none("plain", "plain")]
    #[case::empty("", "")]
    fn escapes(#[case] v: &str, #[case] want: &str) {
        assert_eq!(unescape(v), want);
    }

    fn key_file(kind: Kind, kv: &[(&str, &str)]) -> KeyFile {
        KeyFile {
            kind,
            kv: kv
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[rstest]
    #[case::grid(2, 1, &[("ImageFile", "a.jpg"), ("ImageFile(1,0)", "b.jpg")], Ok(vec!["a.jpg", "b.jpg"]))]
    #[case::escaped_name(1, 1, &[("ImageFile", r"a\sb.jpg")], Ok(vec!["a b.jpg"]))]
    #[case::other_layers_ignored(1, 1, &[("ImageFile(1,0,0)", "x.jpg"), ("ImageFile", "a.jpg"), ("Other", "y")], Ok(vec!["a.jpg"]))]
    #[case::outside(1, 1, &[("ImageFile(1,0)", "a.jpg")], Err("VMS: image (1, 0) outside the 1x1 grid"))]
    #[case::negative(1, 1, &[("ImageFile(-1,0)", "a.jpg")], Err("VMS: image (-1, 0) outside the 1x1 grid"))]
    #[case::two_for_a_cell(1, 1, &[("ImageFile", "a.jpg"), ("ImageFile(0,0)", "b.jpg")], Err("VMS: two images for (0, 0)"))]
    #[case::missing(2, 1, &[("ImageFile", "a.jpg")], Err("VMS: no image 1"))]
    #[case::traversal(1, 1, &[("ImageFile", "../a.jpg")], Err("outside the slide"))]
    #[case::empty_name(1, 1, &[("ImageFile", "")], Err("outside the slide"))]
    #[case::no_grid(0, 0, &[("ImageFile", "a.jpg")], Err("VMS: image (0, 0) outside the 0x0 grid"))]
    fn image_files(
        #[case] cols: usize,
        #[case] rows: usize,
        #[case] kv: &[(&str, &str)],
        #[case] want: std::result::Result<Vec<&str>, &str>,
    ) {
        let r = key_file(Kind::Vms, kv).image_files(cols, rows);
        match want {
            Ok(p) => assert_eq!(r.unwrap(), p),
            Err(m) => {
                let e = r.unwrap_err().to_string();
                assert!(e.contains(m), "{e}");
            }
        }
    }

    #[rstest]
    #[case::integer("12", 12)]
    #[case::negative("-5", -5)]
    #[case::plus("+3", 3)]
    #[case::fraction("1.5", 0)]
    #[case::text("x", 0)]
    #[case::past_i64("9223372036854775808", 0)]
    fn integers(#[case] v: &str, #[case] want: i64) {
        assert_eq!(key_file(Kind::Vms, &[("K", v)]).int("K"), want);
        assert_eq!(key_file(Kind::Vms, &[]).int("K"), 0);
    }

    #[test]
    fn strings_and_map() {
        let k = key_file(
            Kind::Vmu,
            &[("A", ""), ("B", r"x\sy"), ("MapFile", r"m\s1.jpg")],
        );
        assert_eq!(k.string("A"), None);
        assert_eq!(k.string("B").as_deref(), Some("x y"));
        assert_eq!(k.string("C"), None);
        assert_eq!(k.map_file().unwrap(), "m 1.jpg");
        let e = key_file(Kind::Vmu, &[("MapFile", "")])
            .map_file()
            .unwrap_err();
        assert_eq!(e.to_string(), "corrupt file: VMU: no map file");
        let e = key_file(Kind::Vms, &[("MapFile", "a/b.jpg")])
            .map_file()
            .unwrap_err();
        assert!(e.to_string().contains("outside the slide"), "{e}");
    }

    /// Objective power from `SourceLens` (a decimal comma accepted), pixel size from the
    /// physical size in nanometres over the level-0 size.
    #[rstest]
    #[case::lens(&[("SourceLens", "20")], "openslide.objective-power", Some("20"))]
    #[case::lens_comma(&[("SourceLens", "40,5")], "openslide.objective-power", Some("40.5"))]
    #[case::lens_text(&[("SourceLens", "x20")], "openslide.objective-power", None)]
    // a SourceLens that is not a positive finite number is no objective power
    #[case::lens_nan(&[("SourceLens", "NaN")], "openslide.objective-power", None)]
    #[case::lens_infinite(&[("SourceLens", "inf")], "openslide.objective-power", None)]
    #[case::lens_negative(&[("SourceLens", "-20")], "openslide.objective-power", None)]
    #[case::mpp(&[("PhysicalWidth", "1000000")], "openslide.mpp-x", Some("1"))]
    #[case::mpp_y(&[("PhysicalHeight", "250000")], "openslide.mpp-y", Some("0.5"))]
    #[case::mpp_zero(&[("PhysicalWidth", "0")], "openslide.mpp-x", None)]
    #[case::mpp_negative(&[("PhysicalWidth", "-7")], "openslide.mpp-x", None)]
    #[case::mpp_text(&[("PhysicalWidth", "1e6")], "openslide.mpp-x", None)]
    #[case::raw_value(&[("Weird", "  v ")], "hamamatsu.Weird", Some("  v "))]
    fn properties(#[case] kv: &[(&str, &str)], #[case] key: &str, #[case] want: Option<&str>) {
        let p = key_file(Kind::Vms, kv).properties(1000, 500);
        assert_eq!(p["openslide.vendor"], "hamamatsu");
        assert_eq!(p.get(key).map(String::as_str), want);
    }

    #[rstest]
    #[case::vms("[Virtual Microscope Specimen]\n", true)]
    #[case::vmu_indented("  [Uncompressed Virtual Microscope Specimen]  \n", true)]
    #[case::other_group("[Specimen]\n", false)]
    #[case::lowercase("[virtual microscope specimen]\n", false)]
    #[case::three_bytes("[V]", false)]
    #[case::tiff_le("II*\0[Virtual Microscope Specimen]\n", false)]
    #[case::tiff_be("MM\0*[Virtual Microscope Specimen]\n", false)]
    fn detection(#[case] text: &str, #[case] want: bool) {
        assert_eq!(detect(text.len() as u64, text.as_bytes()), want);
    }

    #[test]
    fn detection_limits() {
        let mut big = b"[Virtual Microscope Specimen]\n".to_vec();
        big.resize(64 << 10, b'#');
        assert!(detect(big.len() as u64, &big));
        big.push(b'#');
        assert!(!detect(big.len() as u64, &big));
        let mut bad = b"[Virtual Microscope Specimen]\n".to_vec();
        bad.push(0xff);
        assert!(!detect(bad.len() as u64, &bad));
        // a head shorter than the file: not all of it seen
        assert!(!detect(1000, b"[Virtual Microscope Specimen]\n"));
    }

    #[rstest]
    #[case::not_utf8(vec![b'[', 0xff, b']'], "Hamamatsu key file is not UTF-8")]
    #[case::no_group(b"[Other]\nA=1\n".to_vec(), "not a VMS or VMU key file")]
    #[case::too_large(vec![b'#'; (1 << 20) + 1], "Hamamatsu key file of 1048577 bytes")]
    fn key_files_refused(#[case] b: Vec<u8>, #[case] want: &str) {
        let e = KeyFile::read(b.len() as u64, &b).err().unwrap();
        assert!(e.to_string().contains(want), "{e}");
    }

    #[test]
    fn key_file_read() {
        let text = "[Virtual Microscope Specimen]\nA=1\n;B=2\n[Other]\nC=3\n";
        let k = KeyFile::read(text.len() as u64, text.as_bytes()).unwrap();
        assert_eq!(k.kind, Kind::Vms);
        // GLib comments start with # only
        assert_eq!(
            k.kv,
            vec![
                ("A".to_string(), "1".to_string()),
                (";B".to_string(), "2".to_string())
            ]
        );
        assert_eq!(k.path("x.jpg").unwrap(), "x.jpg");
    }

    #[test]
    fn key_file_group_and_crlf() {
        let text = "\u{feff}[Other]\r\nA=1\r\n[Virtual Microscope Specimen]\r\n# c\r\nNoJpegColumns=2\r\nMapFile = m.jpg\r\nNoJpegColumns=3\r\n";
        assert_eq!(Kind::of(text), Some(Kind::Vms));
        let kv = key_values(text, Kind::Vms.group());
        assert_eq!(
            kv,
            vec![
                ("MapFile".to_string(), "m.jpg".to_string()),
                ("NoJpegColumns".to_string(), "3".to_string())
            ]
        );
        assert_eq!(unescape(r"a\sb\\c"), r"a b\c");
    }

    #[test]
    fn vmu_group_and_vms_first() {
        let vmu = "[Uncompressed Virtual Microscope Specimen]\nImageFile=a.ngr\n";
        assert_eq!(Kind::of(vmu), Some(Kind::Vmu));
        assert_eq!(
            Kind::of(&format!("{vmu}[Virtual Microscope Specimen]\n")),
            Some(Kind::Vms)
        );
        assert_eq!(Kind::of("[Uncompressed]\n"), None);
    }
}
