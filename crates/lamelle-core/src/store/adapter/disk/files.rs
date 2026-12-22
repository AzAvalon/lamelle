//! The files of the disk tier: the private directory they live in, its lock, their names and
//! how they are opened.

#[cfg(unix)]
use std::hash::{BuildHasher, RandomState};
use std::{
    fs::{File, OpenOptions, TryLockError},
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
};

/// The lock file in the cache directory: not one of the cache's own names, never removed.
const LOCK_FILE: &str = ".lock";

/// The lock of a cache directory, tried once.
pub(super) enum DirLock {
    Held(File),
    /// Locks not supported there (NFS without locks): the directory is used unlocked.
    NoLocks(std::io::Error),
    /// Held by another process or another disk tier, or the lock file cannot be opened.
    Busy(Option<std::io::Error>),
}

/// The exclusive lock on `dir`, tried once. A lock is taken per open file, so a second disk
/// tier of the same process finds the directory busy as a second process would.
pub(super) fn try_lock(dir: &Path) -> DirLock {
    let f = match open_cache_file(options().create(true), &dir.join(LOCK_FILE)) {
        Ok(f) => f,
        Err(e) => return DirLock::Busy(Some(e)),
    };
    match f.try_lock() {
        // removed, or put anew by another process, since it was opened: this lock keeps nobody
        // out of the directory
        Ok(()) if !is_lock_file(&f, dir) => DirLock::Busy(None),
        Ok(()) => DirLock::Held(f),
        Err(TryLockError::WouldBlock) => DirLock::Busy(None),
        Err(TryLockError::Error(e))
            if matches!(e.raw_os_error(), Some(libc::ENOLCK | libc::EOPNOTSUPP)) =>
        {
            DirLock::NoLocks(e)
        }
        Err(TryLockError::Error(e)) => DirLock::Busy(Some(e)),
    }
}

/// Whether `f` is still the lock file of `dir`. Another process may remove it (a cleaner of old
/// files, an administrator): the next process then locks a new file, and the directory is its
/// own.
#[cfg(unix)]
pub(super) fn is_lock_file(f: &File, dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    match (f.metadata(), std::fs::symlink_metadata(dir.join(LOCK_FILE))) {
        (Ok(held), Ok(named)) => (held.dev(), held.ino()) == (named.dev(), named.ino()),
        _ => false,
    }
}

/// When the lock file `f` last changed, in nanoseconds: the system notes it when a file is
/// removed, renamed, linked or replaced by another one of its name. `None` once `f` has no name
/// left. One call on an open file, where [`is_lock_file`] also looks its path up.
#[cfg(unix)]
pub(super) fn lock_changed(f: &File) -> Option<i64> {
    use std::os::unix::fs::MetadataExt;

    let held = f.metadata().ok().filter(|m| m.nlink() > 0)?;
    held.ctime()
        .checked_mul(1_000_000_000)?
        .checked_add(held.ctime_nsec())
}

/// Elsewhere [`is_lock_file`] always holds: nothing changes.
#[cfg(not(unix))]
pub(super) fn lock_changed(_: &File) -> Option<i64> {
    Some(0)
}

/// Elsewhere the standard library does not tell two files apart: the lock file is taken to be
/// there still.
#[cfg(not(unix))]
pub(super) fn is_lock_file(_: &File, _: &Path) -> bool {
    true
}

/// Whether `name` is one the cache gives its files: 32 hex digits ([`file_name`]), the same with
/// `.spans` or `.spans.tmp`. Any other file in the directory is not the cache's: never touched.
pub(super) fn own_name(name: &str) -> bool {
    let stem = name
        .strip_suffix(".spans.tmp")
        .or_else(|| name.strip_suffix(".spans"))
        .unwrap_or(name);
    stem.len() == 32 && stem.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The file name of an object's bytes: 128 bits of hash of its key, two SipHashes of it apart.
/// One 64-bit hash of a fixed function let names from a slide (paths, ETags) be searched for a
/// collision with another object's key, whose file the open would then truncate.
pub(super) fn file_name(key: &str) -> String {
    let half = |seed: u8| {
        let mut h = DefaultHasher::new();
        seed.hash(&mut h);
        key.hash(&mut h);
        h.finish()
    };
    format!("{:016x}{:016x}", half(1), half(2))
}

/// Whether an object open now, of another key than `key`, has its bytes in `path`.
pub(super) fn taken<'a>(
    mut live: impl Iterator<Item = (&'a str, &'a Path)>,
    key: &str,
    path: &Path,
) -> bool {
    live.any(|(k, p)| p == path && k != key)
}

/// The cache's own files in `dir` (nothing else there is touched).
pub(super) fn own_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| e.file_name().to_str().is_some_and(own_name))
        .map(|e| e.path())
        .collect()
}

/// `FILE_FLAG_OPEN_REPARSE_POINT`: Windows opens a link itself, not what it points to.
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Options for the cache's files: owner only, no symbolic link followed (a directory others
/// can write to must not make the cache truncate their files). Open with [`open_cache_file`].
pub(super) fn options() -> OpenOptions {
    let mut o = File::options();
    o.read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut o, FILE_FLAG_OPEN_REPARSE_POINT);
    o
}

/// The cache file at `path` opened with `o` ([`options`]), refused when it is not a regular
/// file: a link fails the open on Unix (`O_NOFOLLOW`); on Windows it is opened as itself and
/// refused here, so no write reaches what it points to.
pub(super) fn open_cache_file(o: &OpenOptions, path: &Path) -> std::io::Result<File> {
    let f = o.open(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{}: not a regular file", path.display()),
        ));
    }
    Ok(f)
}

/// A local regular file, opened through a symbolic link only when `follow` (its last component:
/// the directories above may be links either way). FIFOs and devices are refused: the open does
/// not wait for a writer (`O_NONBLOCK`, which reads of regular files ignore), and the file type
/// is checked on the descriptor opened.
pub(in crate::store::adapter) fn open_local(path: &Path, follow: bool) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut o,
        libc::O_NONBLOCK | if follow { 0 } else { libc::O_NOFOLLOW },
    );
    // a link not followed is opened as itself, and refused as not a regular file below
    #[cfg(windows)]
    if !follow {
        std::os::windows::fs::OpenOptionsExt::custom_flags(&mut o, FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = follow;
    let f = o.open(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{}: not a regular file", path.display()),
        ));
    }
    Ok(f)
}

/// The directory of the effective user inside `base`, created if needed: `<base>/lamelle-<uid>`,
/// mode 0700. `base` is created when missing but never changed: a directory others can write to
/// (`/tmp`, 0777) is fine, its files go in the private one. An existing
/// `lamelle-<uid>` that is a link, owned by another user or open to others is an error: another
/// user could read the slides' bytes there, or plant files the cache would serve. Processes of
/// one user share it (`keep`).
pub(in crate::store::adapter) fn private_dir(base: &Path) -> std::io::Result<PathBuf> {
    use std::fs::DirBuilder;
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let mut b = DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    b.mode(0o700);
    b.create(base)?;
    #[cfg(not(unix))]
    return Ok(base.to_path_buf());
    #[cfg(unix)]
    {
        let uid = effective_uid(base)?;
        let dir = base.join(format!("lamelle-{uid}"));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        // not followed: a link planted by another user is refused, not trusted
        let m = std::fs::symlink_metadata(&dir)?;
        if !m.is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "{} is not a directory of user {uid} closed to others (mode {:o}, owner {})",
                    dir.display(),
                    m.mode() & 0o7777,
                    m.uid()
                ),
            ));
        }
        Ok(dir)
    }
}

/// The effective user id, without `unsafe` (`geteuid`): the owner of a file this process
/// creates in `dir` (and removes), told from its open descriptor.
#[cfg(unix)]
fn effective_uid(dir: &Path) -> std::io::Result<u32> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    // A name nobody can tell in advance: a process killed here leaves its probe behind, and
    // another user may put files in a directory open to all.
    let name = RandomState::new().hash_one(std::process::id());
    let probe = dir.join(format!(".lamelle-uid-{name:016x}"));
    // a new file only: never a file or link someone else put there
    let f = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe)?;
    let uid = f.metadata().map(|m| m.uid());
    drop(f);
    let _ = std::fs::remove_file(&probe);
    uid
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{super::record::object_key, *};

    #[test]
    fn file_names_are_128_bits_and_never_an_open_objects() {
        let (a, b) = (
            object_key("s3://b", "x", 7, "E"),
            object_key("s3://b", "y", 7, "E"),
        );
        let (na, nb) = (file_name(&a), file_name(&b));
        assert_eq!(na.len(), 32);
        assert_ne!(na, nb);
        assert_eq!(file_name(&a), na, "stable");
        assert!(own_name(&na) && own_name(&format!("{nb}.spans")));
        assert!(!own_name("notes.txt") && !own_name(&na[..20]));
        // a colliding name is refused while the other object is open, not for the same key
        let p = Path::new("/cache").join(&na);
        let live = [(b.as_str(), p.as_path())];
        assert!(taken(live.into_iter(), &a, &p));
        assert!(!taken(live.into_iter(), &b, &p));
        assert!(!taken(live.into_iter(), &a, Path::new("/cache/other")));
    }

    #[rstest]
    #[case::current("0123456789abcdef0123456789abcdef", true)]
    #[case::half("0123456789abcdef", false)]
    #[case::half_spans("0123456789abcdef.spans", false)]
    #[case::spans("0123456789abcdef0123456789abcdef.spans", true)]
    #[case::spans_tmp("0123456789abcdef0123456789abcdef.spans.tmp", true)]
    #[case::short("0123456789abcdef0123456789abcde", false)]
    #[case::long("0123456789abcdef0123456789abcdef0", false)]
    #[case::not_hex("0123456789abcdef0123456789abcdeg", false)]
    #[case::other_suffix("0123456789abcdef0123456789abcdef.tmp", false)]
    #[case::spans_twice("0123456789abcdef0123456789abcdef.spans.spans", false)]
    #[case::bare_suffix(".spans", false)]
    #[case::empty("", false)]
    #[case::notes("notes.txt", false)]
    #[case::trace("0123456789abcdef0123456789abcdef.trace", false)]
    #[case::multibyte("0123456789abcdé", false)]
    fn the_cache_knows_its_own_names(#[case] name: &str, #[case] own: bool) {
        assert_eq!(own_name(name), own, "{name:?}");
    }

    #[test]
    fn file_names_are_lowercase_hex_of_the_whole_key() {
        let a = object_key("s3://b", "x", 7, "E");
        let n = file_name(&a);
        assert!(
            n.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{n}"
        );
        // the two halves are two hashes, not one repeated
        assert_ne!(n[..16], n[16..]);
        // every byte of the key counts
        assert_ne!(file_name(&object_key("s3://b", "x", 8, "E")), n);
        assert_ne!(file_name(&object_key("s3://b", "x", 7, "F")), n);
        assert_ne!(file_name(""), file_name(" "));
    }

    /// A probe file that a killed process of the same number left behind does not turn the cache
    /// off.
    #[cfg(unix)]
    #[test]
    fn a_probe_left_behind_is_no_obstacle() {
        let base = std::env::temp_dir().join(format!("lamelle-probe-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        for thread in 0..100 {
            let left = format!(".lamelle-uid-{}-{thread}", std::process::id());
            std::fs::write(base.join(left), "").unwrap();
        }
        assert!(private_dir(&base).is_ok());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A lock file removed, or removed and made again, is no longer the one held.
    #[cfg(unix)]
    #[test]
    fn a_lock_file_removed_is_told() {
        let dir = std::env::temp_dir().join(format!("lamelle-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let DirLock::Held(f) = try_lock(&dir) else {
            panic!("not locked");
        };
        assert!(is_lock_file(&f, &dir));
        std::fs::remove_file(dir.join(LOCK_FILE)).unwrap();
        assert!(!is_lock_file(&f, &dir));
        let DirLock::Held(next) = try_lock(&dir) else {
            panic!("the new file is free");
        };
        assert!(!is_lock_file(&f, &dir) && is_lock_file(&next, &dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The private directory: made 0700 inside a directory open to all (left so), the same one
    /// again for the next process; refused once open to others or replaced by a link.
    #[cfg(unix)]
    #[test]
    fn private_directories_are_the_users_own() {
        use std::os::unix::fs::PermissionsExt;

        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        let base = std::env::temp_dir().join(format!("lamelle-private-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o777)).unwrap();
        let dir = private_dir(&base).unwrap();
        assert_eq!(dir.parent(), Some(base.as_path()));
        assert_eq!((mode(&base), mode(&dir)), (0o777, 0o700));
        assert_eq!(private_dir(&base).unwrap(), dir);
        // no probe file left behind
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 1);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(private_dir(&base).is_err());
        std::fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&base, &dir).unwrap();
        assert!(private_dir(&base).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
