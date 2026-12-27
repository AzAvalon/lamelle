//! OME-Zarr 0.5 images written byte by byte: the group, an array a level, and the chunks, in files
//! of their own or in shards. The layouts are those of `specs/zarr.md`.

use std::ops::Range;

/// The samples of a chunk, encoded: the samples, its width and its height, its colours.
pub type Encode = fn(&[u8], u32, u32, u32) -> Vec<u8>;

/// An OME-Zarr image of 8-bit RGB.
#[derive(Clone)]
pub struct Zarr {
    /// Width and height of the levels.
    pub levels: Vec<(u32, u32)>,
    /// Width and height of a chunk.
    pub chunk: (u32, u32),
    /// Chunks across and down in a shard; `None`: each is a file.
    pub shard: Option<(u32, u32)>,
    /// The dimensions of the array, rows, columns and colours, the last one fastest: `yxc`, `cyx`
    /// or any other order.
    pub axes: &'static str,
    /// The order of the samples in a chunk, by a codec `transpose`; `None`: that of the array.
    pub stored: Option<&'static str>,
    /// The colours are chunks of their own.
    pub planes_apart: bool,
    /// Axes of one step before the others: `["t", "z"]`...
    pub singles: Vec<&'static str>,
    /// The codecs of the chunks, as JSON.
    pub codecs: String,
    pub encode: Encode,
    pub fill: u8,
    /// Chunks that are not stored, by level, column, row and colour.
    pub is_missing: fn(usize, u32, u32, u32) -> bool,
    /// The index of a shard is at its start.
    pub index_at_start: bool,
    /// A CRC-32C behind the index.
    pub index_checksum: bool,
    /// `chunk_key_encoding`, as JSON.
    pub keys: String,
    /// Attributes of the group beside `ome`, as JSON members with a comma at the end.
    pub attributes: String,
    /// Members of the `zarr.json` of each array beside those of its layout, as JSON, each with a
    /// comma before it.
    pub fields: String,
}

/// The codec of plain samples.
pub const BYTES: &str = r#"{"name":"bytes"}"#;

/// The directory of the image in [`Zarr::files`].
pub const ZARR_DIR: &str = "s.zarr";

/// The pixel (`x`, `y`) of `level`: every one differs from its neighbours, in every colour.
pub fn zarr_pixel(level: usize, x: u32, y: u32) -> [u8; 3] {
    let level = u32::try_from(level).unwrap();
    [
        (x * 3 + y + level * 50) as u8,
        (y * 5 + x / 7) as u8,
        (x ^ y ^ level) as u8,
    ]
}

/// The CRC-32C of `data`, a bit at a time.
pub fn crc32c(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |crc, &b| {
        (0..8).fold(crc ^ u32::from(b), |crc, _| {
            crc >> 1 ^ if crc & 1 == 1 { 0x82f6_3b78 } else { 0 }
        })
    })
}

/// `data` with its CRC-32C behind it.
pub fn with_crc32c(mut data: Vec<u8>) -> Vec<u8> {
    let crc = crc32c(&data);
    data.extend_from_slice(&crc.to_le_bytes());
    data
}

impl Default for Zarr {
    /// Two levels of 100 x 70 and 50 x 35 pixels in chunks of 32 x 32, not packed.
    fn default() -> Zarr {
        Zarr {
            levels: vec![(100, 70), (50, 35)],
            chunk: (32, 32),
            shard: None,
            axes: "yxc",
            stored: None,
            planes_apart: false,
            singles: Vec::new(),
            codecs: BYTES.into(),
            encode: |samples, _, _, _| samples.to_vec(),
            fill: 0,
            is_missing: |_, _, _, _| false,
            index_at_start: false,
            index_checksum: true,
            keys: r#"{"name":"default","configuration":{"separator":"/"}}"#.into(),
            attributes: String::new(),
            fields: String::new(),
        }
    }
}

/// Of a row, a column and a colour, the one of `axis`.
fn along(axis: char, [y, x, c]: [u32; 3]) -> u32 {
    match axis {
        'y' => y,
        'x' => x,
        'c' => c,
        other => panic!("no axis {other}"),
    }
}

/// Every place (row, column, colour) of a block of `size`, in the order of `axes`: the last one
/// fastest.
fn places(axes: &str, size: [u32; 3]) -> Vec<[u32; 3]> {
    let mut all = vec![[0; 3]];
    for axis in axes.chars() {
        let mut longer = Vec::with_capacity(all.len() * along(axis, size) as usize);
        for place in all {
            for i in 0..along(axis, size) {
                let mut place = place;
                place["yxc".find(axis).unwrap()] = i;
                longer.push(place);
            }
        }
        all = longer;
    }
    all
}

impl Zarr {
    /// One value a dimension, as a JSON list.
    fn list(&self, y: u32, x: u32, c: u32) -> String {
        let mut all: Vec<String> = self.singles.iter().map(|_| "1".into()).collect();
        all.extend(self.axes.chars().map(|a| along(a, [y, x, c]).to_string()));
        format!("[{}]", all.join(","))
    }

    /// The codecs of the chunks, with the one that puts the samples in the order they are stored.
    fn chunk_codecs(&self) -> String {
        let Some(stored) = self.stored else {
            return self.codecs.clone();
        };
        let n = self.singles.len();
        let mut order: Vec<String> = (0..n).map(|d| d.to_string()).collect();
        order.extend(
            stored
                .chars()
                .map(|a| (n + self.axes.find(a).unwrap()).to_string()),
        );
        format!(
            r#"{{"name":"transpose","configuration":{{"order":[{}]}}}},{}"#,
            order.join(","),
            self.codecs
        )
    }

    /// The colours of a chunk.
    fn colors(&self) -> u32 {
        if self.planes_apart { 1 } else { 3 }
    }

    /// The `zarr.json` of the group.
    pub fn group(&self) -> String {
        let space = |n: &str| format!(r#"{{"name":"{n}","type":"space","unit":"micrometer"}}"#);
        let mut axes: Vec<String> = self
            .singles
            .iter()
            .map(|n| match *n {
                "t" => r#"{"name":"t","type":"time"}"#.into(),
                n => space(n),
            })
            .collect();
        axes.extend(self.axes.chars().map(|a| match a {
            'c' => r#"{"name":"c","type":"channel"}"#.to_string(),
            a => space(&a.to_string()),
        }));
        let datasets: Vec<String> = self
            .levels
            .iter()
            .enumerate()
            .map(|(i, _)| {
                let mpp = 0.25 * 2f64.powi(i32::try_from(i).unwrap());
                let mut scale: Vec<String> = self.singles.iter().map(|_| "1.0".into()).collect();
                let of = |a| if a == 'c' { 1.0 } else { mpp };
                scale.extend(self.axes.chars().map(|a| of(a).to_string()));
                format!(
                    r#"{{"path":"{i}","coordinateTransformations":[{{"type":"scale","scale":[{}]}}]}}"#,
                    scale.join(",")
                )
            })
            .collect();
        format!(
            r#"{{"zarr_format":3,"node_type":"group","attributes":{{{}"ome":{{"version":"0.5","multiscales":[{{"name":"sample","axes":[{}],"datasets":[{}]}}]}}}}}}"#,
            self.attributes,
            axes.join(","),
            datasets.join(",")
        )
    }

    /// The `zarr.json` of `level`.
    pub fn array(&self, level: usize) -> String {
        let (w, h) = self.levels[level];
        let (cw, ch) = self.chunk;
        let (sx, sy) = self.shard.unwrap_or((1, 1));
        let file_colors = if self.shard.is_some() {
            3
        } else {
            self.colors()
        };
        let codecs = match self.shard {
            None => self.chunk_codecs(),
            Some(_) => format!(
                r#"{{"name":"sharding_indexed","configuration":{{"chunk_shape":{},"codecs":[{}],"index_codecs":[{{"name":"bytes","configuration":{{"endian":"little"}}}}{}],"index_location":"{}"}}}}"#,
                self.list(ch, cw, self.colors()),
                self.chunk_codecs(),
                if self.index_checksum {
                    r#",{"name":"crc32c"}"#
                } else {
                    ""
                },
                if self.index_at_start { "start" } else { "end" },
            ),
        };
        format!(
            r#"{{"zarr_format":3,"node_type":"array","shape":{},"data_type":"uint8","chunk_grid":{{"name":"regular","configuration":{{"chunk_shape":{}}}}},"chunk_key_encoding":{},"fill_value":{},"codecs":[{}]{}}}"#,
            self.list(h, w, 3),
            self.list(ch * sy, cw * sx, file_colors),
            self.keys,
            self.fill,
            codecs,
            self.fields
        )
    }

    /// The encoded chunk at column `cx` and row `cy` of `level`, of the colours `c`; `None` when
    /// it is not stored. Pixels past the edges of the level are of the fill value.
    fn chunk_at(&self, level: usize, cx: u32, cy: u32, c: Range<u32>) -> Option<Vec<u8>> {
        if (self.is_missing)(level, cx, cy, c.start) {
            return None;
        }
        let (w, h) = self.levels[level];
        let (cw, ch) = self.chunk;
        let at = |x: u32, y: u32, c: u32| {
            let (x, y) = (cx * cw + x, cy * ch + y);
            if x < w && y < h {
                zarr_pixel(level, x, y)[c as usize]
            } else {
                self.fill
            }
        };
        let colors = u32::try_from(c.len()).unwrap();
        let samples: Vec<u8> = places(self.stored.unwrap_or(self.axes), [ch, cw, colors])
            .into_iter()
            .map(|[y, x, of]| at(x, y, c.start + of))
            .collect();
        Some((self.encode)(&samples, cw, ch, colors))
    }

    /// The shard at column `fx` and row `fy` of `level`, `None` when it holds nothing.
    fn shard_at(&self, level: usize, fx: u32, fy: u32, (sx, sy): (u32, u32)) -> Option<Vec<u8>> {
        let (w, h) = self.levels[level];
        let planes = 3 / self.colors();
        let places = places(self.axes, [sy, sx, planes]);
        let entries = places.len() * 16;
        let index_len = entries + if self.index_checksum { 4 } else { 0 };
        let mut data = vec![0; if self.index_at_start { index_len } else { 0 }];
        let mut index = Vec::with_capacity(index_len);
        let mut is_empty = true;
        for [y, x, c] in places {
            let (cx, cy) = (fx * sx + x, fy * sy + y);
            let inside = cx * self.chunk.0 < w && cy * self.chunk.1 < h;
            let colors = c * self.colors()..(c + 1) * self.colors();
            let chunk = inside
                .then(|| self.chunk_at(level, cx, cy, colors))
                .flatten();
            let [offset, len] = match &chunk {
                Some(chunk) => [data.len() as u64, chunk.len() as u64],
                None => [u64::MAX; 2],
            };
            index.extend_from_slice(&offset.to_le_bytes());
            index.extend_from_slice(&len.to_le_bytes());
            is_empty &= chunk.is_none();
            data.extend(chunk.unwrap_or_default());
        }
        if self.index_checksum {
            index = with_crc32c(index);
        }
        if self.index_at_start {
            data[..index_len].copy_from_slice(&index);
        } else {
            data.extend(index);
        }
        (!is_empty).then_some(data)
    }

    /// The files of the image, by path: those of the group first, then of each level.
    pub fn files(&self) -> Vec<(String, Vec<u8>)> {
        let mut out = vec![(format!("{ZARR_DIR}/zarr.json"), self.group().into_bytes())];
        for (level, &(w, h)) in self.levels.iter().enumerate() {
            out.push((
                format!("{ZARR_DIR}/{level}/zarr.json"),
                self.array(level).into_bytes(),
            ));
            let (sx, sy) = self.shard.unwrap_or((1, 1));
            let planes = if self.shard.is_some() {
                1
            } else {
                3 / self.colors()
            };
            for fy in 0..h.div_ceil(self.chunk.1 * sy) {
                for fx in 0..w.div_ceil(self.chunk.0 * sx) {
                    for c in 0..planes {
                        let file = match self.shard {
                            Some(shard) => self.shard_at(level, fx, fy, shard),
                            None => {
                                let colors = c * self.colors()..(c + 1) * self.colors();
                                self.chunk_at(level, fx, fy, colors)
                            }
                        };
                        if let Some(file) = file {
                            out.push((format!("{ZARR_DIR}/{level}/{}", self.key(fx, fy, c)), file));
                        }
                    }
                }
            }
        }
        out
    }

    /// The path of a file in the directory of its array.
    fn key(&self, x: u32, y: u32, c: u32) -> String {
        let mut all: Vec<String> = self.singles.iter().map(|_| "0".into()).collect();
        all.extend(self.axes.chars().map(|a| along(a, [y, x, c]).to_string()));
        let separator = if self.keys.contains(r#""separator":"/""#) {
            "/"
        } else {
            "."
        };
        if self.keys.contains(r#""default""#) {
            all.insert(0, "c".into());
        }
        all.join(separator)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checksum_is_the_one_of_the_standard() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
    }

    /// 100 x 70 pixels in chunks of 32 x 32: 4 x 3 files a level 0; in shards of 2 x 2, 2 x 2.
    #[test]
    fn files_of_the_default_image() {
        let paths = |z: Zarr| z.files().into_iter().map(|f| f.0).collect::<Vec<_>>();
        let plain = paths(Zarr::default());
        assert_eq!(plain.len(), 1 + 1 + 12 + 1 + 4);
        assert!(plain.contains(&"s.zarr/0/c/2/3/0".to_string()));
        let sharded = paths(Zarr {
            shard: Some((2, 2)),
            ..Zarr::default()
        });
        assert_eq!(sharded.len(), 1 + 1 + 4 + 1 + 1);
    }
}
