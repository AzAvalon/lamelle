//! Open traces kept in a directory (`StoreOptions::open_traces`): one small file per object
//! and per slide, in a directory of the user's own inside the one given, for every process using
//! it.

use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use super::disk::{open_local, private_dir};
use crate::{core::log, store::TraceFiles};

/// First line of every trace file.
const HEADER: &str = "lamelle open trace 1";

/// Largest trace file read: a trace lists ranges or objects, a few KiB.
const MAX_TRACE_FILE: u64 = 16 << 20;

/// The traces of a directory.
pub(super) struct TraceDir {
    dir: PathBuf,
    /// Numbers the temporary files of this process's writes.
    next: AtomicU64,
}

impl TraceDir {
    /// The traces in a directory of the user's own inside `base` (`None`, with a warning,
    /// when it cannot be had: traces stay in memory).
    pub(super) fn new(base: &Path) -> Option<TraceDir> {
        match private_dir(base) {
            Ok(dir) => Some(TraceDir {
                dir,
                next: AtomicU64::new(0),
            }),
            Err(e) => {
                log::warning!("open traces in memory only: {}: {e}", base.display());
                None
            }
        }
    }
}

/// 64-bit FNV-1a: trace file names stable across builds.
fn fnv(parts: &[&str]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for p in parts {
        for b in p.bytes().chain([0]) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// The line of a key in its trace file: its parts joined by spaces, line breaks (and the
/// backslashes that escape them) escaped, so that the line holds the whole key. Keys of one
/// line are in files of other names ([`fnv`] tells their parts apart).
fn key_line(key: &[&str]) -> String {
    let esc = |p: &str| {
        p.replace('\\', "\\\\")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    };
    key.iter().map(|p| esc(p)).collect::<Vec<_>>().join(" ")
}

/// The trace file of a key, and the key's line in it.
fn trace_file(dir: &Path, key: &[&str]) -> (PathBuf, String) {
    (dir.join(format!("{:016x}.trace", fnv(key))), key_line(key))
}

/// The lines after the header and key of a trace file, when it holds that key.
fn read_trace(path: &Path, key: &str) -> Option<Vec<String>> {
    let mut text = String::new();
    // no link followed, no FIFO waited on: the directory may be shared
    open_local(path, false)
        .ok()?
        .take(MAX_TRACE_FILE)
        .read_to_string(&mut text)
        .ok()?;
    let mut lines = text.lines();
    (lines.next()? == HEADER && lines.next()? == key).then(|| lines.map(String::from).collect())
}

/// Writes a trace file atomically (a temporary file named `tmp`, renamed); failures only lose
/// the trace.
fn write_trace(path: &Path, tmp: &Path, key: &str, body: &str) {
    let text = format!("{HEADER}\n{key}\n{body}");
    // owner only (they name the slides read); no symbolic link followed
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let mut o = std::fs::File::options();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW);
        o.open(tmp)?.write_all(text.as_bytes())
    };
    let ok = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))
        .and_then(|()| write())
        .and_then(|()| std::fs::rename(tmp, path));
    if let Err(e) = ok {
        let _ = std::fs::remove_file(tmp);
        log::debug!("open trace {} not saved: {e}", path.display());
    }
}

impl TraceFiles for TraceDir {
    fn load(&self, key: &[&str]) -> Option<Vec<String>> {
        let (file, line) = trace_file(&self.dir, key);
        read_trace(&file, &line)
    }

    fn save(&self, key: &[&str], body: &str) {
        let (file, line) = trace_file(&self.dir, key);
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let tmp = file.with_extension(format!("{}-{n}.tmp", std::process::id()));
        write_trace(&file, &tmp, &line, body);
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// A scratch directory of its own per test.
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lamelle-trace-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, key: &str, body: &str) {
        write_trace(path, &path.with_extension("tmp"), key, body);
    }

    /// A trace is read from a regular file only: not through a link, not from a FIFO (the open
    /// would wait for a writer).
    #[cfg(unix)]
    #[test]
    fn traces_are_read_from_regular_files_only() {
        let dir = scratch("regular");
        let real = dir.join("real.trace");
        std::fs::write(&real, format!("{HEADER}\nk\nopen a\n")).unwrap();
        assert_eq!(read_trace(&real, "k").unwrap(), ["open a"]);
        std::os::unix::fs::symlink(&real, dir.join("link.trace")).unwrap();
        assert!(read_trace(&dir.join("link.trace"), "k").is_none());
        let made = std::process::Command::new("mkfifo")
            .arg(dir.join("fifo.trace"))
            .status();
        assert!(made.unwrap().success());
        assert!(read_trace(&dir.join("fifo.trace"), "k").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trace_files_are_named_by_the_hash_of_their_key() {
        let (file, line) = trace_file(Path::new("/d"), &["object", "s3://b", "p q", "10", "-"]);
        assert_eq!(line, "object s3://b p q 10 -");
        let name = file.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(
            name,
            format!(
                "{:016x}.trace",
                fnv(&["object", "s3://b", "p q", "10", "-"])
            )
        );
        assert_eq!(name.len(), 16 + 6);
        assert_eq!(file.parent(), Some(Path::new("/d")));
    }

    /// Trace files are read by other processes and other builds: their names must not change.
    /// The hash values and the name of a key are fixed: trace files already
    /// written keep their names.
    #[test]
    fn trace_file_names_are_pinned() {
        assert_eq!(fnv(&["a", "b"]), 0xab40_d782_0d40_8076);
        assert_eq!(fnv(&[]), 0xcbf2_9ce4_8422_2325);
        assert_ne!(fnv(&["ab"]), fnv(&["a", "b"]));
        assert_ne!(fnv(&["a b"]), fnv(&["a", "b"]));
        let (file, _) = trace_file(Path::new("/d"), &["object", "s3://b", "p q", "10", "-"]);
        assert_eq!(file, Path::new("/d/f58445ee51b443a3.trace"));
    }

    /// The files a store's open saves: an object trace (without and with an entity tag) and a
    /// slide trace, under names and key lines that must not change between builds.
    #[test]
    fn a_traced_open_saves_files_of_pinned_names() {
        use std::sync::Arc;

        use crate::{
            core::task::block_on,
            store::{
                backend::Remote,
                mem::{Rig, pattern},
            },
        };
        let base = scratch("pinned");
        let d = Arc::new(TraceDir::new(&base).unwrap());
        let rig = Rig::new();
        rig.mem.put_tagged("s/a", pattern(1000), None);
        rig.mem.put_tagged("s/b", pattern(1000), Some("\"e\""));
        rig.store.set_trace_files(d.clone());
        let backend = Remote::Handed(rig.mem.clone());
        let (dir, s) = rig.store.traced_dir(backend, "mem://x", "s", "s/slide");
        block_on(dir.open("a")).unwrap();
        block_on(dir.open("b")).unwrap();
        s.finish(true);
        let mut files: Vec<(String, String)> = std::fs::read_dir(&d.dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let text = std::fs::read_to_string(e.path()).unwrap();
                let key = text.lines().nth(1).unwrap().to_string();
                (e.file_name().into_string().unwrap(), key)
            })
            .collect();
        files.sort();
        let want = [
            ("9b8d020b42ed1bec.trace", "object mem://x s/a 1000 -"),
            ("9ca3a78408ad1513.trace", "object mem://x s/b 1000 \"e\""),
            ("ae435bdd44673e50.trace", "slide mem://x s/slide"),
        ]
        .map(|(f, k)| (f.to_string(), k.to_string()));
        assert_eq!(files, want);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Escaped line breaks and backslashes of keys stay apart.
    #[test]
    fn key_lines_escape_line_breaks() {
        assert_eq!(key_line(&["a\nb", "c\\d"]), "a\\nb c\\\\d");
        assert_ne!(key_line(&["a\\n"]), key_line(&["a\n"]));
    }

    /// Trace files as written, and as another process or a crash may leave them.
    #[rstest]
    #[case::lines("HEADER\nk\nopen a\nread b\n", "k", Some(vec!["open a", "read b"]))]
    #[case::no_lines("HEADER\nk\n", "k", Some(vec![]))]
    #[case::no_final_line_break("HEADER\nk", "k", Some(vec![]))]
    #[case::crlf("HEADER\r\nk\r\nopen a\r\n", "k", Some(vec!["open a"]))]
    #[case::blank_lines_kept("HEADER\nk\n\nopen a\n", "k", Some(vec!["", "open a"]))]
    #[case::another_key("HEADER\nother\nopen a\n", "k", None)]
    #[case::key_with_trailing_space("HEADER\nk \nopen a\n", "k", None)]
    #[case::key_prefix("HEADER\nk\n", "k2", None)]
    #[case::no_key("HEADER\n", "k", None)]
    #[case::header_only("HEADER", "k", None)]
    #[case::another_version("lamelle open trace 2\nk\n", "k", None)]
    #[case::empty("", "k", None)]
    #[case::spaces_in_the_key("HEADER\nobject s p q 1 -\n0 5\n", "object s p q 1 -", Some(vec!["0 5"]))]
    fn trace_files_are_parsed(
        #[case] text: &str,
        #[case] key: &str,
        #[case] want: Option<Vec<&str>>,
    ) {
        let dir = scratch(&format!("{:016x}", fnv(&[text, key])));
        let path = dir.join("t.trace");
        std::fs::write(&path, text.replace("HEADER", HEADER)).unwrap();
        assert_eq!(
            read_trace(&path, key),
            want.map(|v| v.into_iter().map(String::from).collect::<Vec<_>>())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trace_files_of_other_bytes_or_missing_are_none() {
        let dir = scratch("bytes");
        let path = dir.join("t.trace");
        let mut text = format!("{HEADER}\nk\n").into_bytes();
        text.extend_from_slice(&[0xff, 0xfe, b'\n']);
        std::fs::write(&path, text).unwrap();
        assert!(read_trace(&path, "k").is_none());
        assert!(read_trace(&dir.join("missing.trace"), "k").is_none());
        assert!(read_trace(&dir, "k").is_none(), "a directory");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A trace written, then read back: the same lines, and no temporary file left.
    #[test]
    fn written_traces_read_back() {
        let dir = scratch("write");
        let path = dir.join("sub").join("t.trace");
        write(&path, "a key", "0 5\n10 20\n");
        assert_eq!(read_trace(&path, "a key").unwrap(), ["0 5", "10 20"]);
        write(&path, "a key", "");
        assert_eq!(read_trace(&path, "a key").unwrap(), Vec::<String>::new());
        let names: Vec<String> = std::fs::read_dir(dir.join("sub"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["t.trace"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A trace is not written through a link planted at its name.
    #[cfg(unix)]
    #[test]
    fn traces_are_not_written_through_links() {
        let dir = scratch("link");
        let target = dir.join("victim");
        std::fs::write(&target, "mine").unwrap();
        let path = dir.join("t.trace");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        // the temporary file is renamed over the link: the link goes, its target stays
        write(&path, "k", "0 1\n");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine");
        assert_eq!(read_trace(&path, "k").unwrap(), ["0 1"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A directory saves and loads traces by key; another key is not found.
    #[test]
    fn a_trace_dir_keeps_traces_by_key() {
        let base = scratch("dir");
        let d = TraceDir::new(&base).unwrap();
        d.save(&["object", "s3://b", "k", "10", "-"], "0 5\n");
        assert_eq!(
            d.load(&["object", "s3://b", "k", "10", "-"]).unwrap(),
            ["0 5"]
        );
        assert!(d.load(&["object", "s3://b", "k", "11", "-"]).is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
