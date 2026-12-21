//! Object identities: one id per version of an object (its back-end, key, size and version), the
//! same for every open of that version. The block cache keys its bytes by it, so a slide opened
//! again (an application's handle cache let it go, a script opens it per region) finds its
//! headers, directories and tile tables still cached, and its first request becomes a
//! conditional one (`If-None-Match`): a reply without a body when the object did not change.
//!
//! Objects without a version get a new id at every open: their versions cannot be told apart.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use super::backend::Backend;
use crate::core::{io::Version, sync::lock};

/// Objects remembered; past it, the least recently used half is forgotten (their next open
/// fetches as a first one does).
const MAX_KNOWN: usize = 1 << 16;

/// The version of an object from the entity tag and the size a store gave for it. `None`
/// without a tag, and for a weak one (`W/"..."`): a weak tag says two replies mean the same,
/// not that their bytes are equal, and a store never matches it in `If-Match`.
pub(crate) fn object_version(etag: Option<&str>, len: u64) -> Option<Version> {
    let etag = etag?;
    if etag.is_empty() || etag.starts_with("W/") {
        return None;
    }
    Some(Version::Object {
        etag: Arc::from(etag),
        len,
    })
}

/// The version of an object last opened or read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Known {
    pub len: u64,
    pub version: Version,
    pub id: u64,
}

struct Entry {
    known: Known,
    /// Keeps the back-end's allocation (not the back-end) alive: its address, in the key, is
    /// not reused by another back-end while the entry lives.
    _pin: Weak<dyn Backend>,
    used: u64,
}

/// (back-end address, key) -> the version last seen.
type Key = (usize, String);

/// The address of a back-end: what tells the back-ends of one store apart.
pub(super) fn address(backend: &Arc<dyn Backend>) -> usize {
    Arc::as_ptr(backend).cast::<()>() as usize
}

/// The versions the store has seen, and the ids it gave them.
pub(super) struct Versions {
    table: Mutex<Table>,
    max: usize,
}

struct Table {
    map: HashMap<Key, Entry>,
    clock: u64,
    /// The next id.
    next: u64,
}

impl Versions {
    pub(super) fn new() -> Versions {
        Versions::remembering(MAX_KNOWN)
    }

    fn remembering(max: usize) -> Versions {
        Versions {
            table: Mutex::new(Table {
                map: HashMap::new(),
                clock: 0,
                next: 0,
            }),
            max,
        }
    }

    /// The version of `key` in `backend` last opened or read, if any.
    pub(super) fn last(&self, backend: &Arc<dyn Backend>, key: &str) -> Option<Known> {
        let k = (address(backend), key.to_string());
        let mut g = lock(&self.table);
        g.clock += 1;
        let clock = g.clock;
        let e = g.map.get_mut(&k)?;
        e.used = clock;
        Some(e.known.clone())
    }

    /// The id of version (`len`, `version`) of `key` in `backend`: the one it had when last
    /// seen, else a new one (and this version is remembered).
    pub(super) fn id(
        &self,
        backend: &Arc<dyn Backend>,
        key: &str,
        len: u64,
        version: Option<&Version>,
    ) -> u64 {
        let mut g = lock(&self.table);
        let Some(version) = version else {
            let id = g.next;
            g.next += 1;
            return id;
        };
        let k = (address(backend), key.to_string());
        g.clock += 1;
        let clock = g.clock;
        if let Some(e) = g.map.get_mut(&k)
            && e.known.len == len
            && e.known.version == *version
        {
            e.used = clock;
            return e.known.id;
        }
        let id = g.next;
        g.next += 1;
        g.map.insert(
            k,
            Entry {
                known: Known {
                    len,
                    version: version.clone(),
                    id,
                },
                _pin: Arc::downgrade(backend),
                used: clock,
            },
        );
        if g.map.len() > self.max {
            let mut used: Vec<u64> = g.map.values().map(|e| e.used).collect();
            let (_, &mut median, _) = used.select_nth_unstable(self.max / 2);
            g.map.retain(|_, e| e.used > median);
        }
        id
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::store::mem::MemBackend;

    fn tag(etag: &str, len: u64) -> Version {
        object_version(Some(etag), len).unwrap()
    }

    #[test]
    fn one_id_per_version_and_store() {
        let versions = Versions::new();
        let a: Arc<dyn Backend> = Arc::new(MemBackend::default());
        let b: Arc<dyn Backend> = Arc::new(MemBackend::default());
        let v1 = tag("\"1\"", 10);
        let x = versions.id(&a, "s/x", 10, Some(&v1));
        assert_eq!(versions.id(&a, "s/x", 10, Some(&v1)), x, "the same version");
        assert_eq!(versions.last(&a, "s/x").map(|k| k.id), Some(x));
        assert_ne!(versions.id(&b, "s/x", 10, Some(&v1)), x, "another store");
        assert_ne!(versions.id(&a, "s/y", 10, Some(&v1)), x, "another path");
        let v2 = tag("\"2\"", 10);
        let x2 = versions.id(&a, "s/x", 10, Some(&v2));
        assert_ne!(x2, x, "another ETag");
        assert_eq!(
            versions.last(&a, "s/x").map(|k| k.id),
            Some(x2),
            "the last version"
        );
        assert_ne!(versions.id(&a, "s/x", 11, Some(&v2)), x2, "another size");
        let n = versions.id(&a, "s/z", 10, None);
        assert_ne!(
            versions.id(&a, "s/z", 10, None),
            n,
            "no ETag: a new id every time"
        );
        assert!(versions.last(&a, "s/z").is_none());
    }

    /// Two stores never share an id, nor the versions of one store.
    #[test]
    fn two_tables_share_nothing() {
        let (one, two) = (Versions::new(), Versions::new());
        let a: Arc<dyn Backend> = Arc::new(MemBackend::default());
        let v = tag("\"1\"", 10);
        let x = one.id(&a, "s/x", 10, Some(&v));
        assert!(two.last(&a, "s/x").is_none());
        assert_eq!(one.last(&a, "s/x").map(|k| k.id), Some(x));
    }

    /// Past the most objects remembered, the least recently used half is forgotten: the
    /// objects used last keep their ids.
    #[test]
    fn the_least_recently_used_half_is_forgotten() {
        let versions = Versions::remembering(8);
        let a: Arc<dyn Backend> = Arc::new(MemBackend::default());
        let v = tag("\"1\"", 10);
        let ids: Vec<u64> = (0..8)
            .map(|i| versions.id(&a, &format!("o/{i}"), 10, Some(&v)))
            .collect();
        // the first one used again: it is the most recent
        assert!(versions.last(&a, "o/0").is_some());
        let ninth = versions.id(&a, "o/8", 10, Some(&v));
        let known: Vec<usize> = (0..9)
            .filter(|i| versions.last(&a, &format!("o/{i}")).is_some())
            .collect();
        // nine entries, used at 9 (the first, read again), 2 to 8 and 10: those used after
        // the median stay
        assert_eq!(known, [0, 6, 7, 8]);
        assert_eq!(versions.id(&a, "o/0", 10, Some(&v)), ids[0]);
        assert_eq!(versions.id(&a, "o/8", 10, Some(&v)), ninth);
        assert_ne!(
            versions.id(&a, "o/1", 10, Some(&v)),
            ids[1],
            "forgotten: a new id"
        );
    }

    /// A version comes from a strong entity tag only.
    #[rstest]
    #[case::strong(Some("\"abc\""), true)]
    #[case::unquoted(Some("abc"), true)]
    #[case::weak(Some("W/\"abc\""), false)]
    #[case::empty(Some(""), false)]
    #[case::none(None, false)]
    fn versions_come_from_strong_tags(#[case] etag: Option<&str>, #[case] versioned: bool) {
        let v = object_version(etag, 7);
        assert_eq!(v.is_some(), versioned);
        if let Some(Version::Object { etag: e, len }) = v {
            assert_eq!((&*e, len), (etag.unwrap(), 7));
        }
    }
}
