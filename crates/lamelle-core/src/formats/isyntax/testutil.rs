//! iSyntax files built in memory, for the unit tests: the header of the header tests ([`X`]),
//! and [`Tiny`], a whole openable v1 file of a few tiles whose codeblocks decode to zeros.

use base64::Engine;

use crate::core::{error::Result, io::MemBlob, task::block_on};

use super::{
    codeblocks::{T, first_valid_coef},
    header::parse,
    reader::Header,
};

pub(super) fn enc(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

/// Header of the tests: by default one level of 256 x 256 (262 grid pixels with the padding),
/// a 2 x 2 block grid; what each test changes.
pub(super) struct X {
    pub(super) version: &'static str,
    pub(super) template_range: &'static str,
    /// v1: the block header table (base64).
    pub(super) table: String,
    /// v2: cluster templates and the cluster table (base64).
    pub(super) clusters: Option<(String, String)>,
    /// Bytes after the 0x04 byte.
    pub(super) data: Vec<u8>,
    /// Levels (the general header's fourth range).
    pub(super) levels: u32,
    /// Grid pixels across and down, the padding included (its first two ranges).
    pub(super) size: (i64, i64),
    /// XML of the scanned images after the WSI one (labels, macros).
    pub(super) images: String,
    /// XML of attributes of the root after the interface version.
    pub(super) root: String,
    /// XML of the general header's attributes after its ranges.
    pub(super) general: String,
}

pub(super) fn x() -> X {
    X {
        version: "5.0",
        template_range: "0 1 127",
        table: enc(&full_table(&[([1, 1, 0, 0, 1], 0, 8)])),
        clusters: None,
        data: Vec::new(),
        levels: 1,
        size: (262, 262),
        images: String::new(),
        root: String::new(),
        general: String::new(),
    }
}

/// A v1 table of 80-byte entries (kind 72): coordinates, offset, size.
pub(super) fn full_table(entries: &[([u32; 5], u64, u64)]) -> Vec<u8> {
    let mut raw = (80 * entries.len() as u32).to_le_bytes().to_vec();
    for (c, off, size) in entries {
        let mut b = vec![0u8; 80];
        b[4..8].copy_from_slice(&72u32.to_le_bytes());
        for (k, v) in c.iter().enumerate() {
            b[16 + 4 * k..20 + 4 * k].copy_from_slice(&v.to_le_bytes());
        }
        b[44..52].copy_from_slice(&off.to_le_bytes());
        b[60..68].copy_from_slice(&size.to_le_bytes());
        raw.extend_from_slice(&b);
    }
    raw.extend_from_slice(&[0; 16]);
    raw
}

/// A v1 table of 48-byte entries (offsets in the seektable).
pub(super) fn short_table(entries: &[[u32; 5]]) -> Vec<u8> {
    let mut raw = (48 * entries.len() as u32).to_le_bytes().to_vec();
    for c in entries {
        let mut b = vec![0u8; 48];
        for (k, v) in c.iter().enumerate() {
            b[16 + 4 * k..20 + 4 * k].copy_from_slice(&v.to_le_bytes());
        }
        raw.extend_from_slice(&b);
    }
    raw.extend_from_slice(&[0; 16]);
    raw
}

/// A seektable: its magic, then 40-byte entries (offset at 16, size at 32).
pub(super) fn seektable(entries: &[(u64, u64)]) -> Vec<u8> {
    let mut b = vec![0x1d, 0x30, 0x15, 0x20, 0, 0, 0, 0];
    for (off, size) in entries {
        let mut e = vec![0u8; 40];
        e[16..24].copy_from_slice(&off.to_le_bytes());
        e[32..40].copy_from_slice(&size.to_le_bytes());
        b.extend_from_slice(&e);
    }
    b
}

/// `<DataObject>` holding one attribute.
fn object(name: &str, value: &str) -> String {
    format!("<DataObject><Attribute Name=\"{name}\">{value}</Attribute></DataObject>")
}

impl X {
    pub(super) fn bytes(&self) -> Vec<u8> {
        let range = |r: &str| object("UFS_IMAGE_DIMENSION_RANGE", r);
        let general: String = [
            format!("0 1 {}", self.size.0 - 1),
            format!("0 1 {}", self.size.1 - 1),
            "0 1 2".into(),
            format!("0 1 {}", i64::from(self.levels) - 1),
        ]
        .map(|r| range(&r))
        .concat();
        let v2 = match &self.clusters {
            Some((templates, table)) => format!(
                "<Attribute Name=\"UFS_IMAGE_CLUSTER_HEADER_TEMPLATES\"><Array>{templates}\
                 </Array></Attribute>\
                 <Attribute Name=\"UFS_IMAGE_CLUSTER_HEADER_TABLE\">{table}</Attribute>"
            ),
            None => String::new(),
        };
        let mut f = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\r\n\
             <DataObject ObjectType=\"DPUfsImport\">\
             <Attribute Name=\"PIM_DP_UFS_INTERFACE_VERSION\">{}</Attribute>{}\
             <Attribute Name=\"PIM_DP_SCANNED_IMAGES\"><Array>\
             <DataObject ObjectType=\"DPScannedImage\">\
             <Attribute Name=\"PIM_DP_IMAGE_TYPE\">WSI</Attribute>\
             <Attribute Name=\"UFS_IMAGE_GENERAL_HEADERS\"><Array><DataObject>\
             <Attribute Name=\"UFS_IMAGE_DIMENSION_RANGES\"><Array>{general}</Array></Attribute>{}\
             </DataObject></Array></Attribute>\
             <Attribute Name=\"UFS_IMAGE_BLOCK_HEADER_TEMPLATES\"><Array><DataObject>\
             <Attribute Name=\"UFS_IMAGE_DIMENSION_RANGES\"><Array>{}</Array></Attribute>\
             <Attribute Name=\"UFS_IMAGE_BLOCK_COMPRESSION_METHOD\">16</Attribute>\
             </DataObject></Array></Attribute>\
             <Attribute Name=\"UFS_IMAGE_BLOCK_HEADER_TABLE\">{}</Attribute>{v2}\
             </DataObject>{}</Array></Attribute></DataObject>",
            self.version,
            self.root,
            self.general,
            range(self.template_range),
            self.table,
            self.images,
        )
        .into_bytes();
        f.extend_from_slice(b"\r\n\x04");
        f.extend_from_slice(&self.data);
        f
    }

    pub(super) fn parse(&self) -> Result<Header> {
        block_on(parse(&MemBlob::new(self.bytes())))
    }
}

/// The codeblocks of one tile of a [`Tiny`] file: the colours (bits 0 to 2 of each mask) that
/// have an H codeblock, and, at the top scale, an LL codeblock.
#[derive(Clone, Copy, Debug)]
pub(super) struct TinyTile {
    pub(super) scale: u32,
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) h: u8,
    pub(super) ll: u8,
}

/// A tile of `scale` at (`x`, `y`) with every codeblock it can have (LL at the top scale).
pub(super) fn tile(scale: u32, x: u32, y: u32, top: bool) -> TinyTile {
    TinyTile {
        scale,
        x,
        y,
        h: 0b111,
        ll: if top { 0b111 } else { 0 },
    }
}

/// A v1 iSyntax file of `levels` levels whose `tiles` hold codeblocks of `cb` bytes each, all
/// after the header, in the order of `tiles` (H then LL, colour by colour). A codeblock of 8 bytes
/// or fewer decodes to zeros: a tile whose codeblocks are all there is black at every scale, and
/// a colour without its LL codeblock reads the SDK's (255, 0, 0).
pub(super) struct Tiny {
    pub(super) levels: u32,
    /// Grid pixels with the padding.
    pub(super) size: (i64, i64),
    pub(super) tiles: Vec<TinyTile>,
    pub(super) cb: u32,
    /// The base64 text of the label and of the macro.
    pub(super) label: Option<String>,
    pub(super) macro_image: Option<String>,
    /// Extra root attributes (properties).
    pub(super) root: String,
}

/// A label or macro of a [`Tiny`] file: the JPEG of the test kit.
pub(super) const JPEG: &[u8] = include_bytes!("../../../../lamelle-testkit/data/macro-24x16.jpg");

/// The slide of the driver tests: two levels; level 0 is 1,082 x 282 pixels (grid 6 x 2 tiles),
/// level 1 is 539 x 139 (grid 3 x 1).
/// - Scale 1: tiles 0, 1, 2 of row 0; tile 2 has no LL codeblock of colour 0 (its Y is then 255:
///   white at level 1, and under it at level 0).
/// - Scale 0: tiles 0 to 4 of both rows, but tile (2, 0): a hole inside the first 1,024-pixel
///   chunk of a level-0 read.
/// - A label and a macro (24 x 16 JPEGs), mpp 0.25, a manufacturer.
pub(super) fn tiny() -> Tiny {
    let mut tiles = Vec::new();
    for x in 0..3 {
        let mut t = tile(1, x, 0, true);
        if x == 2 {
            t.ll = 0b110;
        }
        tiles.push(t);
    }
    for y in 0..2 {
        for x in 0..5 {
            if (x, y) != (2, 0) {
                tiles.push(tile(0, x, y, false));
            }
        }
    }
    Tiny {
        levels: 2,
        size: (1100, 300),
        tiles,
        cb: 8,
        label: Some(enc(JPEG)),
        macro_image: Some(enc(JPEG)),
        root: "<Attribute Name=\"DICOM_MANUFACTURER\">PHILIPS</Attribute>".into(),
    }
}

impl Tiny {
    /// The codeblock coordinates (x, y, colour, scale, coefficient) of every codeblock.
    fn blocks(&self) -> Vec<[u32; 5]> {
        let mut out = Vec::new();
        for t in &self.tiles {
            let s = t.scale;
            let side = (T as u32) << s;
            let first = u32::try_from(first_valid_coef(s)).unwrap();
            for (mask, coef, o) in [(t.h, 1, first), (t.ll, 0, first + (1 << s))] {
                for c in 0..3 {
                    if mask >> c & 1 == 1 {
                        out.push([o + side * t.x, o + side * t.y, c, s, coef]);
                    }
                }
            }
        }
        out
    }

    fn header(&self, table: &[([u32; 5], u64, u64)], data: Vec<u8>) -> X {
        let image = |typ: &str, text: &Option<String>| {
            text.as_ref().map_or_else(String::new, |t| {
                format!(
                    "<DataObject ObjectType=\"DPScannedImage\">\
                     <Attribute Name=\"PIM_DP_IMAGE_TYPE\">{typ}</Attribute>\
                     <Attribute Name=\"PIM_DP_IMAGE_DATA\">{t}</Attribute></DataObject>"
                )
            })
        };
        let scale = object("UFS_IMAGE_DIMENSION_SCALE_FACTOR", "0.25");
        X {
            table: enc(&full_table(table)),
            data,
            levels: self.levels,
            size: self.size,
            images: image("LABELIMAGE", &self.label) + &image("MACROIMAGE", &self.macro_image),
            root: self.root.clone(),
            general: format!(
                "<Attribute Name=\"UFS_IMAGE_DIMENSIONS\"><Array>{scale}{scale}</Array>\
                 </Attribute>"
            ),
            ..x()
        }
    }

    /// The file, and where its codeblocks start.
    pub(super) fn build(&self) -> (Vec<u8>, u64) {
        let blocks = self.blocks();
        let cb = u64::from(self.cb);
        // the table's length does not depend on its offsets: the header's length is known
        let probe: Vec<_> = blocks.iter().map(|&c| (c, 0, cb)).collect();
        let at = self.header(&probe, Vec::new()).bytes().len() as u64;
        let table: Vec<_> = (0u64..)
            .zip(&blocks)
            .map(|(i, &c)| (c, at + i * cb, cb))
            .collect();
        let data = vec![0x5a; blocks.len() * self.cb.min(1 << 10) as usize];
        let f = self.header(&table, data).bytes();
        (f, at)
    }

    pub(super) fn bytes(&self) -> Vec<u8> {
        self.build().0
    }
}
