use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use rstest::rstest;

use super::{super::tier::DiskOptions, *};
use crate::store::adapter::disk::Disk;

const NAME: &str = "index-1 0/0/1";

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lamelle-tables-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn kept(base: &Path) -> Arc<Disk> {
    Disk::new(DiskOptions {
        keep: true,
        ..DiskOptions::new(base)
    })
}

/// The object of the tests, its entity tag `etag`.
fn object(disk: &Arc<Disk>, etag: &str) -> Arc<Mirror> {
    disk.object("s3://b", "a.dcm", 1_000, etag).unwrap()
}

/// Keeps `bytes` as the table of `m`, and waits until they are in their file and the file closed:
/// an object opened again while its last reader leaves starts empty.
fn keep(m: &Mirror, bytes: &[u8]) {
    let t = m.table_mirror(NAME).unwrap();
    m.keep_table(NAME, &|| Bytes::copy_from_slice(bytes));
    assert_eq!(
        m.table(NAME).as_deref(),
        Some(bytes),
        "before it is on disk"
    );
    while Arc::strong_count(&t) > 1 {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A table is given back as it was kept, under its name and for the version of the object it was
/// kept for only; the last one kept replaces the one before. Its bytes count as the tier's.
#[test]
fn a_table_is_given_back_for_its_version() {
    let base = scratch("version");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = object(&disk, "E");
    assert_eq!(m.table(NAME), None);
    keep(&m, b"a longer table");
    keep(&m, b"table");
    assert_eq!(m.table(NAME).as_deref(), Some(&b"table"[..]));
    assert_eq!(disk.stats().bytes, HEADER + 5);
    assert_eq!(m.table("index-1 0/1/1"), None, "another table");
    assert_eq!(object(&disk, "F").table(NAME), None, "another version");
    drop((m, disk));
    std::fs::remove_dir_all(&base).unwrap();
}

/// What a disk may do to the file of a table.
enum Harm {
    /// These bytes written at this offset.
    Bytes(u64, &'static [u8]),
    /// The file cut to this size.
    Cut(u64),
}

/// A table whose file was changed or cut short is not given, and nothing of the size it claims
/// is allocated; the next one kept is.
#[rstest]
#[case::a_byte_changed(Harm::Bytes(HEADER + 2, b"X"))]
#[case::checksum_changed(Harm::Bytes(8, b"XXXXXXXX"))]
#[case::shorter_than_kept(Harm::Bytes(0, &[4, 0, 0, 0, 0, 0, 0, 0]))]
#[case::longer_than_kept(Harm::Bytes(0, &[6, 0, 0, 0, 0, 0, 0, 0]))]
#[case::longer_than_its_file(Harm::Bytes(0, &[0, 0, 0, 0, 1, 0, 0, 0]))]
#[case::a_length_past_u64(Harm::Bytes(0, &[0xff; 8]))]
#[case::cut_in_its_bytes(Harm::Cut(HEADER + 2))]
#[case::cut_in_its_header(Harm::Cut(3))]
#[case::emptied(Harm::Cut(0))]
fn a_damaged_table_is_not_given(#[case] harm: Harm) {
    let tag = match &harm {
        Harm::Bytes(at, b) => format!("harm-{at}-{}-{}", b[0], b[b.len() / 2]),
        Harm::Cut(n) => format!("cut-{n}"),
    };
    let base = scratch(&tag);
    let disk = Disk::new(DiskOptions::new(&base));
    let m = object(&disk, "E");
    keep(&m, b"table");
    let t = m.table_mirror(NAME).unwrap();
    match harm {
        Harm::Bytes(at, b) => t.write_file(b, at).unwrap(),
        Harm::Cut(n) => t.file.set_len(n).unwrap(),
    }
    drop(t);
    assert_eq!(m.table(NAME), None);
    keep(&m, b"again");
    assert_eq!(m.table(NAME).as_deref(), Some(&b"again"[..]));
    drop((m, disk));
    std::fs::remove_dir_all(&base).unwrap();
}

/// The longest table that fits its file is kept, a longer one is not, and takes no byte.
#[rstest]
#[case::longest(TABLE_FILE - HEADER, true)]
#[case::past_it(TABLE_FILE - HEADER + 1, false)]
fn a_table_past_the_size_of_its_file_is_not_kept(#[case] len: u64, #[case] fits: bool) {
    let base = scratch(&format!("long-{len}"));
    let disk = Disk::new(DiskOptions::new(&base));
    let m = object(&disk, "E");
    let table = Bytes::from(vec![7; usize::try_from(len).unwrap()]);
    let open = m.table_mirror(NAME);
    m.keep_table(NAME, &|| table.clone());
    assert_eq!(m.table(NAME), fits.then_some(table));
    assert_eq!(disk.stats().bytes, if fits { TABLE_FILE } else { 0 });
    drop((open, m, disk));
    std::fs::remove_dir_all(&base).unwrap();
}

/// Tables are in the budget: past it they go as the least recently used object does, and are
/// not given any more.
#[test]
fn a_table_is_evicted_as_an_object_is() {
    let base = scratch("evicted");
    let disk = Disk::new(DiskOptions {
        max_bytes: 1_000,
        ..DiskOptions::new(&base)
    });
    let m = object(&disk, "E");
    keep(&m, &[1; 400]);
    let other = disk.object("s3://b", "other", 900, "E").unwrap();
    other.write(0, &Bytes::from(vec![2; 900]));
    assert!(disk.stats().bytes <= 1_000, "{:?}", disk.stats());
    assert_eq!(m.table(NAME), None);
    drop((m, other, disk));
    std::fs::remove_dir_all(&base).unwrap();
}

/// A table serves the next tier on the directory (`keep`). Of two tiers at once, the directory
/// is the first one's: the second keeps and gives none, and harms none.
#[test]
fn a_table_is_the_next_tiers_and_not_a_second_ones() {
    let base = scratch("next");
    let first = kept(&base);
    let m = object(&first, "E");
    keep(&m, b"table");
    let second = kept(&base);
    assert!(second.object("s3://b", "a.dcm", 1_000, "E").is_none());
    assert_eq!(m.table(NAME).as_deref(), Some(&b"table"[..]));
    drop(second);
    drop(m);
    // as the end of an engine does: what waits for the disk is written and recorded
    first.finish();
    drop(first);
    let next = kept(&base);
    let m = object(&next, "E");
    assert_eq!(m.table(NAME).as_deref(), Some(&b"table"[..]));
    drop((m, next));
    std::fs::remove_dir_all(&base).unwrap();
}
