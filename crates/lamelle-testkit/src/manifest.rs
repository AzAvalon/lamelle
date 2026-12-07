//! The slides of `bench/slides.toml`: the subset of TOML that file uses (`[[slide]]` tables of
//! `key = value` lines, comments), read strictly. A line it does not understand is an error,
//! so that a change of the manifest's syntax is noticed rather than skipped.

/// One `[[slide]]` entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// The slide's name (`format` in the manifest): the golden file's name.
    pub name: String,
    /// The file or DICOM directory, relative to the slide data directory.
    pub path: String,
    /// The level-0 point the parity test reads around (`centre`).
    pub centre: Option<(f64, f64)>,
}

/// Largest manifest read, in bytes.
const MAX_BYTES: u64 = 1 << 20;

/// The entries of the manifest at `path`, in file order.
pub fn read(path: &std::path::Path) -> Result<Vec<Entry>, String> {
    let len = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .len();
    if len > MAX_BYTES {
        return Err(format!("{}: {len} bytes", path.display()));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// An entry being read: what its lines gave so far.
#[derive(Default)]
struct Partial {
    name: Option<String>,
    path: Option<String>,
    centre: Option<(f64, f64)>,
}

/// Adds the entry being read, if any, to `out`.
fn finish(cur: Option<Partial>, out: &mut Vec<Entry>) -> Result<(), String> {
    match cur {
        None => Ok(()),
        Some(Partial {
            name: Some(name),
            path: Some(path),
            centre,
        }) => {
            out.push(Entry { name, path, centre });
            Ok(())
        }
        Some(_) => Err("a [[slide]] without format or path".to_string()),
    }
}

/// The entries of a manifest's text.
pub fn parse(text: &str) -> Result<Vec<Entry>, String> {
    let mut out = Vec::new();
    let mut cur: Option<Partial> = None;
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let at = |e: &str| format!("line {}: {e}", n + 1);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[slide]]" {
            finish(cur.take(), &mut out).map_err(|e| at(&e))?;
            cur = Some(Partial::default());
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(at("expected `key = value`"));
        };
        let Some(entry) = cur.as_mut() else {
            return Err(at("a key outside a [[slide]] table"));
        };
        let (key, value) = (key.trim(), value.trim());
        let string = || -> Result<String, String> {
            value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .filter(|v| !v.contains(['"', '\\']))
                .map(String::from)
                .ok_or_else(|| at(&format!("{key}: expected a plain string")))
        };
        match key {
            "format" => entry.name = Some(string()?),
            "path" => entry.path = Some(string()?),
            "file" => {
                string()?;
            }
            "openslide" => {
                if value != "true" && value != "false" {
                    return Err(at("openslide: expected true or false"));
                }
            }
            "centre" => {
                let inner = value
                    .strip_prefix('[')
                    .and_then(|v| v.strip_suffix(']'))
                    .ok_or_else(|| at("centre: expected [x, y]"))?;
                let v: Vec<f64> = inner
                    .split(',')
                    .map(|p| p.trim().parse::<f64>())
                    .collect::<Result<_, _>>()
                    .map_err(|_| at("centre: expected numbers"))?;
                match v[..] {
                    [x, y] => entry.centre = Some((x, y)),
                    _ => return Err(at("centre: expected two numbers")),
                }
            }
            k => return Err(at(&format!("unknown key {k}"))),
        }
    }
    finish(cur, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{Entry, parse};

    #[test]
    fn entries_in_order() {
        let text = "# slides\n[[slide]]\nformat = \"svs\"\npath = \"aperio/CMU-2.svs\"\n\
                    \n[[slide]]\nformat = \"mrxs\"\n\
                    path = \"fmt/mrxs0.mrxs\"\ncentre = [45392, 131566]\nopenslide = false\n";
        assert_eq!(
            parse(text).unwrap(),
            vec![
                Entry {
                    name: "svs".into(),
                    path: "aperio/CMU-2.svs".into(),
                    centre: None
                },
                Entry {
                    name: "mrxs".into(),
                    path: "fmt/mrxs0.mrxs".into(),
                    centre: Some((45392.0, 131_566.0))
                },
            ]
        );
    }

    #[test]
    fn what_it_does_not_understand_is_an_error() {
        for bad in [
            "format = \"svs\"",
            "[[slide]]\nformat = \"svs\"",
            "[[slide]]\nformat = svs\npath = \"a\"",
            "[[slide]]\nformat = \"a\"\npath = \"b\"\nsize = 3",
            "[[slide]]\nformat = \"a\"\npath = \"b\"\ncentre = [1]",
            "[[slide]]\nformat = \"a\"\npath = \"b\"\n[table]",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    /// The repository's manifest reads, and names every slide once.
    #[test]
    fn the_bench_manifest_reads() {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/slides.toml");
        let e = super::read(&p).unwrap();
        assert!(e.len() >= 17, "{}", e.len());
        let mut names: Vec<_> = e.iter().map(|e| &e.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), e.len());
    }
}
