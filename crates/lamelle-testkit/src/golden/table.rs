//! Keyed golden tables: the recorded answers to a list of named requests, kept as one short
//! text a request. The per-format unit cases, the codec streams, the 17 Deep Zoom option sets
//! and the verify samples are stored this way, so that their tests check every answer against
//! a fixed reference.
//!
//! A table file is a JSON object: `"table"` (what it holds), `"build"` (the decoders and CPU
//! level of the recording, as in a golden file), `"recorded_at"`, `"commit"` (the recording's,
//! [`RECORDING_COMMIT`]), `"recorder"` (what wrote it), any other header members the
//! recorder adds, and `"entries"`, an array of `{"k": key, "v": value}` in key order, one
//! a line. A key names the request (with its seeded coordinates written out, so that a replay
//! reads the file, not the generator); a value is [`pixels`], [`error`] or any short text.

use std::{collections::BTreeMap, path::Path};

use super::{
    RECORDED_AT, hash,
    json::{self, Value},
    read_file, write_file,
};
use crate::golden::Build;

/// The commit every table is recorded from.
pub const RECORDING_COMMIT: &str = "cf98f815c96b5094fd9bed89eecf47b636cf5374";

/// Most entries a table holds.
pub const MAX_ENTRIES: usize = 1 << 20;

/// A keyed golden table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    /// The header members other than `entries`, in file order.
    pub header: Vec<(String, Value)>,
    pub entries: BTreeMap<String, String>,
}

/// `width`x`height` and the [`hash`] of `bytes`: one image.
pub fn pixels(width: u64, height: u64, bytes: &[u8]) -> String {
    format!("{width}x{height} {}", hash(bytes))
}

/// A failed request: `error` and, when the kind is part of the contract, its kind (never the
/// message).
pub fn error(kind: Option<&str>) -> String {
    match kind {
        Some(k) => format!("error {k}"),
        None => "error".to_string(),
    }
}

impl Table {
    /// An empty table of `what`, recorded with `build`.
    pub fn new(what: &str, build: &Build) -> Table {
        Table {
            header: vec![
                ("table".into(), Value::str(what)),
                (
                    "build".into(),
                    Value::object([
                        ("jpeg", Value::str(&build.jpeg)),
                        ("j2k", Value::str(&build.j2k)),
                        ("target_cpu", Value::str(&build.target_cpu)),
                        ("arch", Value::str(&build.arch)),
                    ]),
                ),
                ("recorded_at".into(), Value::str(RECORDED_AT)),
                ("commit".into(), Value::str(RECORDING_COMMIT)),
            ],
            entries: BTreeMap::new(),
        }
    }

    /// Adds a header member.
    pub fn with(mut self, key: &str, v: Value) -> Table {
        self.header.push((key.into(), v));
        self
    }

    /// Sets `key` to `value`. A key set twice is a recorder's bug.
    pub fn put(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        let old = self.entries.insert(key.clone(), value.into());
        assert!(old.is_none(), "golden table: key {key} set twice");
    }

    /// Why the table does not apply to `build`, or `None` when it does: it was recorded with
    /// other decoders, for another CPU level or on another architecture (pixels may differ by
    /// one there). A replay skips such a table and says so, as the golden corpus' checker
    /// refuses another build.
    pub fn other_build(&self, build: &Build) -> Option<String> {
        let want = Table::new("", build);
        let (recorded, this) = (self.get("build"), want.get("build"));
        (recorded != this).then(|| {
            let text = |v: Option<&Value>| {
                v.map_or_else(|| "none".into(), |v| json::write(v).trim_end().to_string())
            };
            format!(
                "recorded by build {}, this is {}",
                text(recorded),
                text(this)
            )
        })
    }

    /// The table recorded again with `build` ([`super::updating`]): the entries for which
    /// `replaced` holds go, `entries` are set, the other header members stay.
    pub fn updated(
        mut self,
        build: &Build,
        replaced: impl Fn(&str) -> bool,
        entries: impl IntoIterator<Item = (String, String)>,
    ) -> Table {
        let fresh = Table::new("", build);
        if let (Some(b), Some(slot)) = (
            fresh.get("build").cloned(),
            self.header.iter_mut().find(|(k, _)| k == "build"),
        ) {
            slot.1 = b;
        }
        self.entries.retain(|k, _| !replaced(k));
        self.entries.extend(entries);
        self
    }

    /// The header member `key`.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.header.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// The table as JSON.
    pub fn to_value(&self) -> Value {
        let mut m = self.header.clone();
        m.push((
            "entries".into(),
            Value::Array(
                self.entries
                    .iter()
                    .map(|(k, v)| Value::object([("k", Value::str(k)), ("v", Value::str(v))]))
                    .collect(),
            ),
        ));
        Value::Object(m)
    }

    /// Writes the table to `path`, creating its directory.
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_file(path, &self.to_value())
    }

    /// Reads the table at `path`: at most [`super::json::MAX_BYTES`] and [`MAX_ENTRIES`], every entry
    /// a `{"k", "v"}` of strings, no key twice, recorded from [`RECORDING_COMMIT`] by a named
    /// recorder.
    pub fn read(path: &Path) -> Result<Table, String> {
        let v = read_file(path)?;
        let t = Table::from_value(&v).map_err(|e| format!("{}: {e}", path.display()))?;
        let text = |k: &str| t.get(k).and_then(Value::as_str);
        if text("commit") != Some(RECORDING_COMMIT) {
            return Err(format!(
                "{}: not recorded from the golden commit {RECORDING_COMMIT}",
                path.display()
            ));
        }
        if text("recorder").is_none_or(str::is_empty) {
            return Err(format!("{}: no recorder named", path.display()));
        }
        Ok(t)
    }

    /// The table of a parsed file.
    pub fn from_value(v: &Value) -> Result<Table, String> {
        let Value::Object(members) = v else {
            return Err("not an object".into());
        };
        let mut t = Table::default();
        let mut entries = None;
        for (k, x) in members {
            if k == "entries" {
                entries = Some(x.as_array().ok_or("entries: not an array")?);
            } else {
                t.header.push((k.clone(), x.clone()));
            }
        }
        let entries = entries.ok_or("no entries")?;
        if entries.len() > MAX_ENTRIES {
            return Err(format!(
                "{} entries, more than {MAX_ENTRIES}",
                entries.len()
            ));
        }
        for e in entries {
            let (Some(k), Some(v)) = (
                e.get("k").and_then(Value::as_str),
                e.get("v").and_then(Value::as_str),
            ) else {
                return Err("an entry without a string k and v".into());
            };
            if t.entries.insert(k.into(), v.into()).is_some() {
                return Err(format!("key {k} twice"));
            }
        }
        Ok(t)
    }

    /// The differences of `actual` from this table: keys missing on either side and values
    /// that differ, at most `limit` lines, then a count of the rest. Empty when they agree.
    pub fn diff(&self, actual: &BTreeMap<String, String>, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut more = 0usize;
        let mut note = |s: String| {
            if out.len() < limit {
                out.push(s);
            } else {
                more += 1;
            }
        };
        for (k, e) in &self.entries {
            match actual.get(k) {
                None => note(format!("{k}: recorded {e}, not replayed")),
                Some(a) if a != e => note(format!("{k}: recorded {e}, now {a}")),
                Some(_) => {}
            }
        }
        for (k, a) in actual {
            if !self.entries.contains_key(k) {
                note(format!("{k}: not recorded, now {a}"));
            }
        }
        if more > 0 {
            out.push(format!("... and {more} more"));
        }
        out
    }

    /// Panics with the differences of `actual` from this table, if any.
    pub fn assert_matches(&self, actual: &BTreeMap<String, String>, what: &str) {
        let d = self.diff(actual, 20);
        assert!(
            d.is_empty(),
            "{what}: {} differences from the golden table of {} entries:\n{}",
            d.len(),
            self.entries.len(),
            d.join("\n")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{Table, error, pixels};
    use crate::golden::Build;

    #[test]
    fn a_table_reads_back_and_tells_differences() {
        let mut t = Table::new("test", &Build::this());
        t.put("a/0", pixels(2, 1, &[1, 2, 3, 4, 5, 6]));
        t.put("b/1", error(Some("Corrupt")));
        t.put("c", error(None));
        let v = t.to_value();
        let back = Table::from_value(&v).unwrap();
        assert_eq!(back, t);
        assert!(t.diff(&back.entries, 10).is_empty());
        let mut flipped = back.entries.clone();
        flipped.insert("a/0".into(), pixels(2, 1, &[1, 2, 3, 4, 5, 7]));
        flipped.remove("c");
        flipped.insert("d".into(), "x".into());
        let d = t.diff(&flipped, 10);
        assert_eq!(d.len(), 3, "{d:?}");
        assert_eq!(t.diff(&flipped, 1).len(), 2);
    }

    #[test]
    fn a_table_of_another_build_is_told() {
        let this = Build::this();
        let t = Table::new("test", &this);
        assert_eq!(t.other_build(&this), None);
        let other = Build {
            target_cpu: "other-cpu".into(),
            ..this.clone()
        };
        let why = t.other_build(&other).unwrap();
        assert!(why.contains("other-cpu"), "{why}");
        let other_jpeg = Build {
            jpeg: "other".into(),
            ..this.clone()
        };
        assert!(t.other_build(&other_jpeg).is_some());
        assert!(Table::default().other_build(&this).is_some());
    }

    #[test]
    fn a_bad_table_is_refused() {
        use crate::golden::json::parse;
        for bad in [
            "[]",
            "{}",
            "{\"entries\": 3}",
            "{\"entries\": [{\"k\": \"a\"}]}",
            "{\"entries\": [{\"k\": \"a\", \"v\": \"1\"}, {\"k\": \"a\", \"v\": \"2\"}]}",
        ] {
            assert!(Table::from_value(&parse(bad).unwrap()).is_err(), "{bad}");
        }
    }
}
