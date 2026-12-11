//! The stored answers to a unit test's own calls: where a test compares this crate's opens
//! (pread, a store, other options, tight limits, cold and warm) with a reference, it opens a
//! [`Stored`] (`golden!`), which answers as recorded. Every call is a keyed entry of the test's
//! table in `golden/units/<format>.json`, under `<test>/<slide>/calls/` (see
//! [`super::recorded`] for the slide's name): the open, format, levels, properties, associated
//! images, ICC profile, data regions, and every read at the test's own windows; a failure
//! with the recorded error variant and message (the slide's directory as `<dir>`), this
//! crate's error kind, and whether this crate's message was the same. A replay checks the kind
//! and that message, and gives the test the recorded variant and message.
//!
//! Each answer was recorded beside this crate's default open of the same slide (a value on
//! which the two differed is stored with a leading `~`, a difference the test accepts, and not
//! checked). A [`Stored`] is this crate opened with the decoders of the recording in a build
//! with the same features (libjpeg-turbo and OpenJPEG when built in, as the format tests ask
//! for them), against the table of that back-end set: every answer is checked against the
//! stored one before it is given, so the test's comparisons of other opens with it are
//! comparisons with the recorded answers. A build with one C decoder has no table and checks
//! nothing here.
//!
//! A test that opens many slides in a loop (a file cut at every length) keeps them in one
//! [`Ledger`] (`golden_many!`): its answers are then stored as one digest a kind of call.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};

use lamelle_testkit::golden::{
    Build, hash,
    table::{Table, pixels},
};

use super::recorded::{slide_id, stored_build, table, table_path, this_build, update};
use crate::{
    CodecOptions, J2kChoice, JpegChoice,
    api::{Engine, Slide},
    core::{error::Error, geom::Region, pixel::PixelFormat},
};

/// The prefix of the entries of a [`Stored`] under its test and slide.
pub(crate) const PREFIX: &str = "calls/";

/// The pixel formats of the recorded reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoredPixels {
    Rgb8,
    Rgba8,
}

/// A level, as recorded.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredLevel {
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) downsample: f64,
    pub(crate) tile_width: u32,
    pub(crate) tile_height: u32,
}

/// A data region, as recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredRegion {
    pub(crate) x: i64,
    pub(crate) y: i64,
    pub(crate) width: u64,
    pub(crate) height: u64,
}

/// Pixels of a read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) data: Vec<u8>,
}

/// A failed call as recorded: its error's variant (`Decode/Jpeg` for a decode error of a
/// codec), and its message. In a replay, the message is this crate's (equal to the recorded
/// one when the stored entry says so) and the variant the stored one.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct StoredError {
    pub(crate) variant: String,
    pub(crate) message: String,
}

impl StoredError {
    /// Whether the error is of `variant` (`Decode` matches `Decode/Jpeg`).
    pub(crate) fn is(&self, variant: &str) -> bool {
        self.variant == variant
            || self
                .variant
                .strip_prefix(variant)
                .is_some_and(|r| r.starts_with('/'))
    }
}

impl std::fmt::Display for StoredError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::fmt::Debug for StoredError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.variant, self.message)
    }
}

/// What one crate answered to a call: the answer's text (a hash for pixels), or a failure.
pub(crate) enum Answer {
    Ok(String),
    /// `variant`: the recorded one (empty for this crate's); `kind`: this crate's error kind
    /// (empty for a recorded one); `message` with the slide's directory as `<dir>`.
    Err {
        variant: String,
        kind: String,
        message: String,
    },
}

/// The calls a [`Stored`] answers.
pub(crate) trait Side: Send + Sync {
    fn format(&self) -> String;
    fn levels(&self) -> Vec<StoredLevel>;
    fn properties(&self) -> BTreeMap<String, String>;
    fn associated(&self) -> Vec<String>;
    fn read_associated(&self, name: &str, as_: StoredPixels) -> Result<StoredImage, StoredError>;
    fn icc(&self) -> Result<Option<Vec<u8>>, StoredError>;
    fn data_regions(&self, level: usize) -> Result<Vec<StoredRegion>, StoredError>;
    #[allow(
        clippy::too_many_arguments,
        reason = "a read takes a level, a window and a format"
    )]
    fn read(
        &self,
        level: usize,
        x: i64,
        y: i64,
        w: u32,
        h: u32,
        as_: StoredPixels,
    ) -> Result<StoredImage, StoredError>;
}

/// This crate's error as a [`StoredError`]: no recorded variant, its kind kept in
/// the variant's place until the answer is noted.
fn new_error(e: &Error) -> StoredError {
    StoredError {
        variant: format!("kind:{:?}", e.kind()),
        message: e.to_string(),
    }
}

impl Side for Slide {
    fn format(&self) -> String {
        self.info().flavor.into()
    }

    fn levels(&self) -> Vec<StoredLevel> {
        Slide::levels(self)
            .iter()
            .map(|l| StoredLevel {
                width: l.width,
                height: l.height,
                downsample: l.downsample,
                tile_width: l.tile_width,
                tile_height: l.tile_height,
            })
            .collect()
    }

    fn properties(&self) -> BTreeMap<String, String> {
        Slide::properties(self)
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn associated(&self) -> Vec<String> {
        Slide::associated(self)
            .iter()
            .map(|a| a.name.clone())
            .collect()
    }

    fn read_associated(&self, name: &str, as_: StoredPixels) -> Result<StoredImage, StoredError> {
        let i = Slide::read_associated(self, name).map_err(|e| new_error(&e))?;
        let (width, height) = (i.width(), i.height());
        let rgb = i.into_bytes();
        let data = match as_ {
            StoredPixels::Rgb8 => rgb,
            StoredPixels::Rgba8 => rgb
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[r, g, b]| [r, g, b, 255])
                .collect(),
        };
        Ok(StoredImage {
            width,
            height,
            data,
        })
    }

    fn icc(&self) -> Result<Option<Vec<u8>>, StoredError> {
        self.icc_profile()
            .map(|p| p.map(|b| b.to_vec()))
            .map_err(|e| new_error(&e))
    }

    fn data_regions(&self, level: usize) -> Result<Vec<StoredRegion>, StoredError> {
        Slide::data_regions(self, level)
            .map(|rs| {
                rs.iter()
                    .map(|r| StoredRegion {
                        x: r.x,
                        y: r.y,
                        width: r.width,
                        height: r.height,
                    })
                    .collect()
            })
            .map_err(|e| new_error(&e))
    }

    fn read(
        &self,
        level: usize,
        x: i64,
        y: i64,
        w: u32,
        h: u32,
        as_: StoredPixels,
    ) -> Result<StoredImage, StoredError> {
        let format = match as_ {
            StoredPixels::Rgb8 => PixelFormat::Rgb8,
            StoredPixels::Rgba8 => PixelFormat::Rgba8,
        };
        let i = Slide::read(self, Region::level(level, x, y, w, h).format(format))
            .map_err(|e| new_error(&e))?;
        Ok(StoredImage {
            width: i.width(),
            height: i.height(),
            data: i.into_bytes(),
        })
    }
}

/// The answers of the [`Stored`] slides of one test call: their checks, the digests of many
/// slides checked when the last of them is dropped.
pub(crate) struct Ledger {
    format: &'static str,
    /// `<test>/` and, for a ledger of many slides, its label and `/`.
    prefix: String,
    /// Many slides: one digest a kind of call.
    many: bool,
    /// The stored entries (a replay).
    stored: Option<Table>,
    /// Whether the stored entries are checked: the table of this build's decoders, CPU level
    /// and architecture. Otherwise (another build, or a back-end set never recorded: the
    /// pure-Rust table then) they only give the recorded error variants and messages.
    check: bool,
    /// A ledger's lines of a kind of call.
    lines: BTreeMap<String, String>,
    /// The answers recorded again ([`lamelle_testkit::golden::updating`]).
    updates: BTreeMap<String, String>,
}

impl Ledger {
    /// The ledger of `test` (a function's item path, as `golden_summary!` takes it) in the table of
    /// `format`; `label` names it among the test's ledgers of many slides (`None`: one slide).
    pub(crate) fn new(format: &'static str, test: &str, label: Option<&str>) -> Arc<Mutex<Ledger>> {
        let test = super::recorded::test_name(test);
        let (prefix, many) = match label {
            Some(l) => (format!("{test}/{l}/{PREFIX}"), true),
            None => (format!("{test}/"), false),
        };
        let updating = lamelle_testkit::golden::updating();
        let (stored, check) = match table(&stored_build(), format) {
            Some(t) => (Some(t), true),
            None if updating => (Table::read(&table_path(&stored_build(), format)).ok(), true),
            None => (
                Table::read(&table_path(&stored_build(), format))
                    .or_else(|_| Table::read(&table_path(&this_build(), format)))
                    .ok(),
                false,
            ),
        };
        Arc::new(Mutex::new(Ledger {
            format,
            prefix,
            many,
            stored,
            check,
            lines: BTreeMap::new(),
            updates: BTreeMap::new(),
        }))
    }

    /// The stored text of `key`, `None` when this build skips the table.
    fn stored(&self, key: &str) -> Option<Option<&String>> {
        self.stored.as_ref().map(|t| t.entries.get(key))
    }

    /// Notes this crate's answer `got` to call `key` of slide `slide`. Returns the recorded
    /// variant and message of a failure (`<dir>` for the slide's directory), read from
    /// the stored entry (`?` and no message when nothing is stored).
    fn note(&mut self, slide: &str, key: &str, got: &Answer) -> (String, Option<String>) {
        let (variant, message) = match got {
            Answer::Err {
                variant, message, ..
            } => (variant.clone(), Some(message.clone())),
            Answer::Ok(_) => (String::new(), None),
        };
        if self.many {
            let text = |a: &Answer, kind: &str| match a {
                Answer::Ok(t) => t.clone(),
                Answer::Err { .. } => format!("error kind:{kind}"),
            };
            let call = key.split(' ').next().unwrap_or(key).to_string();
            let line = match got {
                Answer::Err { kind, .. } => text(got, kind),
                Answer::Ok(_) => text(got, ""),
            };
            let all = self.lines.entry(call).or_default();
            all.push_str(&format!("{slide} {key} {line}\n"));
            return (variant, message);
        }
        let full = format!("{slide}/{PREFIX}{key}");
        let Some(stored) = self.stored(&format!("{}{full}", self.prefix)) else {
            return ("?".into(), None);
        };
        if lamelle_testkit::golden::updating() {
            let stored = stored.cloned();
            return self.update(&full, got, stored);
        }
        if !self.check {
            // another build: no check, the failure as stored
            let parts: Vec<&str> = stored.map_or_else(Vec::new, |s| s.splitn(5, ' ').collect());
            return match (got, parts.as_slice()) {
                (Answer::Err { .. }, ["error", v, _, _, m]) => {
                    (v.to_string(), m.strip_prefix("msg:").map(str::to_string))
                }
                _ => ("?".into(), None),
            };
        }
        let stored = stored.unwrap_or_else(|| {
            panic!(
                "{}: {}{full} was not recorded (a new call, or the slide's bytes changed)",
                self.format, self.prefix
            )
        });
        if stored.starts_with('~') {
            return ("?".into(), None);
        }
        let at = format!("{}: {}{full}", self.format, self.prefix);
        match got {
            Answer::Ok(t) => {
                assert_eq!(stored, t, "{at}: recorded {stored}, now {t}");
                (String::new(), None)
            }
            Answer::Err { kind, message, .. } => {
                let mut parts = stored.splitn(5, ' ');
                let (Some("error"), Some(v), Some(k), Some(same), Some(m)) = (
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next().and_then(|m| m.strip_prefix("msg:")),
                ) else {
                    panic!("{at}: recorded {stored}, now an error ({message})");
                };
                assert_eq!(k, format!("kind:{kind}"), "{at}: error kind");
                if same == "same:true" {
                    assert_eq!(m, message, "{at}: error message");
                }
                (v.to_string(), Some(m.to_string()))
            }
        }
    }

    /// [`Self::note`] recording `got` again ([`lamelle_testkit::golden::updating`]). A failure
    /// keeps the recorded variant, and takes the variant of the C decoders' recording where the
    /// call succeeded before (a stream the pure-Rust decoder now refuses as libjpeg-turbo does).
    fn update(
        &mut self,
        full: &str,
        got: &Answer,
        stored: Option<String>,
    ) -> (String, Option<String>) {
        let key = format!("{}{full}", self.prefix);
        if stored.as_deref().is_some_and(|s| s.starts_with('~')) {
            return ("?".into(), None);
        }
        let (kind, message) = match got {
            Answer::Ok(t) => {
                self.updates.insert(key, t.clone());
                return (String::new(), None);
            }
            Answer::Err { kind, message, .. } => (kind, message),
        };
        let c = Build::this("turbojpeg", "openjpeg");
        let recorded = stored
            .filter(|s| s.starts_with("error "))
            .or_else(|| {
                Table::read(&table_path(&c, self.format))
                    .ok()
                    .and_then(|t| t.entries.get(&key).cloned())
                    .filter(|s| s.starts_with("error "))
            })
            .unwrap_or_else(|| panic!("{key}: now an error ({message}), recorded as none"));
        let parts: Vec<&str> = recorded.splitn(5, ' ').collect();
        let (v, same) = (parts[1].to_string(), parts[3]);
        self.updates
            .insert(key, format!("error {v} kind:{kind} {same} msg:{message}"));
        (v, Some(message.clone()))
    }

    /// Checks the digests of a ledger of many slides.
    fn finish(&mut self) {
        let mut digests = BTreeMap::new();
        for (kind, text) in std::mem::take(&mut self.lines) {
            digests.insert(
                format!("{}{kind}", self.prefix),
                format!("{} {}", text.lines().count(), hash(text.as_bytes())),
            );
        }
        if lamelle_testkit::golden::updating() {
            let build = stored_build();
            if self.many {
                let prefix = self.prefix.clone();
                update(&build, self.format, digests, |k| k.starts_with(&prefix));
            } else {
                let updates = std::mem::take(&mut self.updates);
                let keys: Vec<String> = updates.keys().cloned().collect();
                update(&build, self.format, updates, |k| {
                    keys.iter().any(|x| x == k)
                });
            }
            return;
        }
        if !self.many {
            return;
        }
        let (Some(t), true) = (&self.stored, self.check) else {
            return;
        };
        let want: BTreeMap<String, String> = t
            .entries
            .range(self.prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&self.prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let expect = Table {
            entries: want,
            ..Table::default()
        };
        expect.assert_matches(&digests, &format!("{} {}", self.format, self.prefix));
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.finish();
        }
    }
}

/// A slide answering as recorded (see the module).
pub(crate) struct Stored {
    ledger: Arc<Mutex<Ledger>>,
    /// The slide's name under the test: its content's (one slide), or the label the test gave
    /// it (many).
    slide: String,
    /// The slide's directory, written `<dir>` in messages.
    dir: String,
    side: Box<dyn Side>,
    format: String,
    levels: Vec<StoredLevel>,
    properties: BTreeMap<String, String>,
    associated: Vec<String>,
}

/// What `r` answered, as an [`Answer`]: `ok` the text of a success.
fn answer<T>(r: &Result<T, StoredError>, dir: &str, ok: impl Fn(&T) -> String) -> Answer {
    match r {
        Ok(v) => Answer::Ok(ok(v)),
        Err(e) => {
            let (variant, kind) = match e.variant.strip_prefix("kind:") {
                Some(k) => (String::new(), k.to_string()),
                None => (e.variant.clone(), String::new()),
            };
            Answer::Err {
                variant,
                kind,
                message: if dir.is_empty() {
                    e.message.clone()
                } else {
                    e.message.replace(dir, "<dir>")
                },
            }
        }
    }
}

fn image_text(i: &StoredImage) -> String {
    pixels(i.width.into(), i.height.into(), &i.data)
}

impl Stored {
    /// The slide at `path` in `ledger`, named `label` there when the ledger holds many.
    pub(crate) fn open(
        ledger: &Arc<Mutex<Ledger>>,
        path: &Path,
        label: Option<&str>,
    ) -> Result<Stored, StoredError> {
        let slide = match label {
            Some(l) => l.to_string(),
            None => slide_id(path),
        };
        let dir = match (path.is_file(), path.parent()) {
            (true, Some(d)) => d,
            _ => path,
        }
        .to_string_lossy()
        .to_string();
        // the decoders of the recording in a build with these features, as the format tests
        // ask for them
        let mut codecs = CodecOptions::default();
        if cfg!(feature = "turbojpeg") {
            codecs = codecs.jpeg(JpegChoice::Turbo);
        }
        if cfg!(feature = "openjpeg") {
            codecs = codecs.j2k(J2kChoice::OpenJpeg);
        }
        let side = Engine::builder()
            .codecs(codecs)
            .build()
            .unwrap()
            .open(path)
            .map(|s| Box::new(s) as Box<dyn Side>)
            .map_err(|e| new_error(&e));
        #[allow(clippy::borrowed_box, reason = "the open's result as it is")]
        let ok = |_: &Box<dyn Side>| "ok".to_string();
        let got = answer(&side, &dir, ok);
        let (variant, message) = ledger.lock().unwrap().note(&slide, "open", &got);
        let side = match side {
            Ok(s) => s,
            Err(e) => {
                return Err(StoredError {
                    variant,
                    message: message.map_or(e.message, |m| m.replace("<dir>", &dir)),
                });
            }
        };
        let mut f = Stored {
            ledger: ledger.clone(),
            slide,
            dir,
            format: side.format(),
            levels: side.levels(),
            properties: side.properties(),
            associated: side.associated(),
            side,
        };
        f.check_metadata();
        Ok(f)
    }

    /// Notes the format, levels, properties and associated names.
    fn check_metadata(&mut self) {
        let levels = |l: &[StoredLevel]| {
            l.iter()
                .map(|l| {
                    format!(
                        "{}x{} {:?} {}x{}",
                        l.width, l.height, l.downsample, l.tile_width, l.tile_height
                    )
                })
                .collect::<Vec<_>>()
                .join("; ")
        };
        let props = |p: &BTreeMap<String, String>| {
            let text: String = p.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
            format!("{} {}", p.len(), hash(text.as_bytes()))
        };
        let facts = [
            ("format", self.format.clone()),
            ("levels", levels(&self.levels)),
            ("properties", props(&self.properties)),
            ("associated", self.associated.join(", ")),
        ];
        let mut l = self.ledger.lock().unwrap();
        for (key, got) in facts {
            l.note(&self.slide, key, &Answer::Ok(got));
        }
    }

    /// Notes a call answered by `side`.
    fn call<T>(
        &self,
        key: &str,
        f: impl Fn(&dyn Side) -> Result<T, StoredError>,
        text: impl Fn(&T) -> String,
    ) -> Result<T, StoredError> {
        let r = f(&*self.side);
        let got = answer(&r, &self.dir, &text);
        let (variant, message) = self.ledger.lock().unwrap().note(&self.slide, key, &got);
        r.map_err(|e| StoredError {
            variant,
            message: message.map_or(e.message, |m| m.replace("<dir>", &self.dir)),
        })
    }

    pub(crate) fn levels(&self) -> &[StoredLevel] {
        &self.levels
    }

    /// Size of level 0.
    pub(crate) fn dimensions(&self) -> (u64, u64) {
        (self.levels[0].width, self.levels[0].height)
    }

    /// Microns per level-0 pixel, from the stored properties, as recorded.
    pub(crate) fn mpp(&self) -> Option<(f64, f64)> {
        let get = |k: &str| {
            self.properties
                .get(k)
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0)
        };
        Some((get("openslide.mpp-x")?, get("openslide.mpp-y")?))
    }

    pub(crate) fn properties(&self) -> &BTreeMap<String, String> {
        &self.properties
    }

    pub(crate) fn associated_images(&self) -> &[String] {
        &self.associated
    }

    pub(crate) fn read_associated_image(&self, name: &str) -> Result<StoredImage, StoredError> {
        self.read_associated_image_as(name, StoredPixels::Rgb8)
    }

    pub(crate) fn read_associated_image_as(
        &self,
        name: &str,
        as_: StoredPixels,
    ) -> Result<StoredImage, StoredError> {
        self.call(
            &format!("associated {name} {as_:?}"),
            |s| s.read_associated(name, as_),
            image_text,
        )
    }

    pub(crate) fn icc_profile(&self) -> Result<Option<Vec<u8>>, StoredError> {
        self.call(
            "icc",
            |s| s.icc(),
            |p| p.as_ref().map_or_else(|| "none".into(), |b| hash(b)),
        )
    }

    pub(crate) fn data_regions(&self, level: usize) -> Result<Vec<StoredRegion>, StoredError> {
        self.call(
            &format!("regions L{level}"),
            |s| s.data_regions(level),
            |r| {
                let t: Vec<String> = r
                    .iter()
                    .map(|r| format!("({}, {}, {}, {})", r.x, r.y, r.width, r.height))
                    .collect();
                hash(t.join(",").as_bytes())
            },
        )
    }

    pub(crate) fn read_region(
        &self,
        level: usize,
        x: i64,
        y: i64,
        w: u32,
        h: u32,
    ) -> Result<StoredImage, StoredError> {
        self.read_region_as(level, x, y, w, h, StoredPixels::Rgb8)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "a read takes a level, a window and a format"
    )]
    pub(crate) fn read_region_as(
        &self,
        level: usize,
        x: i64,
        y: i64,
        w: u32,
        h: u32,
        as_: StoredPixels,
    ) -> Result<StoredImage, StoredError> {
        self.call(
            &format!("read L{level} {x},{y} {w}x{h} {as_:?}"),
            |s| s.read(level, x, y, w, h, as_),
            image_text,
        )
    }
}
