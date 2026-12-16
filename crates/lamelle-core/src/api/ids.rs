//! The ids of slide contents. An identity that names a place is interned: every open
//! of it gets the same id, so its slides share cached chunks. Its entry is pinned while a slide
//! of it is alive, then kept in a bounded list of unpinned entries, oldest dropped first. A
//! content whose entry was dropped gets a fresh id on its next open; its old chunks age out of
//! the cache. An id number is never handed out twice, so chunks of a dropped id are never read
//! as another content's.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use crate::core::{
    chunk::SlideId,
    error::{CorruptKind, Result, corrupt},
    source::SlideIdentity,
    sync::lock,
};

/// Unpinned entries kept, by default: a slide reopened within this many other contents finds
/// its cached chunks again. The bound counts entries, not bytes: each holds its identity once
/// (shared by the map, the unpinned list and the pins), a few hundred bytes for a slide of one
/// file and some 50 more a file beside it: tens of MB at the bound for single-file slides.
pub(super) const KEEP_UNPINNED: usize = 65_536;

pub(super) struct Ids {
    by_identity: HashMap<Arc<SlideIdentity>, Entry>,
    /// The unpinned entries, oldest first, by the tick they were unpinned at.
    unpinned: BTreeMap<u64, Arc<SlideIdentity>>,
    tick: u64,
    next: u32,
    keep: usize,
}

struct Entry {
    id: SlideId,
    /// Slides of this content alive now.
    pins: usize,
    /// The key of the entry in `unpinned` while `pins` is 0.
    since: u64,
}

impl Ids {
    pub(super) fn counts(&self) -> (usize, usize) {
        let retained = self.unpinned.len();
        (self.by_identity.len() - retained, retained)
    }

    pub(super) fn new(keep: usize) -> Ids {
        Ids {
            by_identity: HashMap::new(),
            unpinned: BTreeMap::new(),
            tick: 0,
            next: 1,
            keep,
        }
    }

    fn fresh(&mut self) -> Result<SlideId> {
        let id = SlideId(self.next);
        self.next = self.next.checked_add(1).ok_or_else(|| {
            corrupt(
                CorruptKind::OutOfRange,
                "an engine opened 2^32 slide contents",
            )
        })?;
        Ok(id)
    }

    /// The id of `identity`, pinned, and the identity as the entry holds it. `shared` false (a
    /// caller's blob or directory, which name no place) or a blob of no version: a fresh id
    /// shared with no other open, and nothing to pin (`None`).
    fn pin(
        &mut self,
        identity: &SlideIdentity,
        shared: bool,
    ) -> Result<(SlideId, Option<Arc<SlideIdentity>>)> {
        let known = shared && identity.versions.iter().all(Option::is_some);
        if !known {
            return Ok((self.fresh()?, None));
        }
        if let Some((held, e)) = self.by_identity.get_key_value(identity) {
            let held = Arc::clone(held);
            let since = e.since;
            if e.pins == 0 {
                self.unpinned.remove(&since);
            }
            let e = self
                .by_identity
                .get_mut(identity)
                .unwrap_or_else(|| unreachable!("found above"));
            e.pins += 1;
            return Ok((e.id, Some(held)));
        }
        let id = self.fresh()?;
        let held = Arc::new(identity.clone());
        self.by_identity.insert(
            Arc::clone(&held),
            Entry {
                id,
                pins: 1,
                since: 0,
            },
        );
        Ok((id, Some(held)))
    }

    /// One slide of `identity` was dropped. The last one moves the entry to the unpinned list,
    /// which drops its oldest entries past `keep`.
    fn unpin(&mut self, identity: &Arc<SlideIdentity>) {
        let Some(e) = self.by_identity.get_mut(identity.as_ref()) else {
            return;
        };
        e.pins = e.pins.saturating_sub(1);
        if e.pins > 0 {
            return;
        }
        self.tick += 1;
        e.since = self.tick;
        self.unpinned.insert(self.tick, Arc::clone(identity));
        while self.unpinned.len() > self.keep {
            let Some((_, old)) = self.unpinned.pop_first() else {
                break;
            };
            self.by_identity.remove(&old);
        }
    }

    /// Entries held: pinned and unpinned.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.by_identity.len()
    }

    #[cfg(test)]
    pub(super) fn set_keep(&mut self, keep: usize) {
        self.keep = keep;
    }
}

/// Keeps one slide's identity pinned; dropping it unpins.
pub(super) struct IdPin {
    ids: Arc<Mutex<Ids>>,
    identity: Arc<SlideIdentity>,
}

impl Drop for IdPin {
    fn drop(&mut self) {
        lock(&self.ids).unpin(&self.identity);
    }
}

/// The id of `identity`, and the pin that keeps its entry while the slide lives (`None` when
/// the content is not interned).
pub(super) fn pin(
    ids: &Arc<Mutex<Ids>>,
    identity: &SlideIdentity,
    shared: bool,
) -> Result<(SlideId, Option<IdPin>)> {
    let (id, held) = lock(ids).pin(identity, shared)?;
    Ok((
        id,
        held.map(|identity| IdPin {
            ids: Arc::clone(ids),
            identity,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::io::Version;

    fn identity(driver: &'static str, place: &str, ino: u64) -> SlideIdentity {
        SlideIdentity {
            driver,
            location: place.into(),
            versions: vec![Some(Version::Local {
                dev: 1,
                ino,
                len: 10,
                mtime: 2,
                ctime: 3,
            })],
            limits: None,
        }
    }

    fn ids(keep: usize) -> Arc<Mutex<Ids>> {
        Arc::new(Mutex::new(Ids::new(keep)))
    }

    /// An entry holds its identity once, shared by the map, the
    /// unpinned list and the pins of its slides.
    #[test]
    fn an_identity_is_held_once() {
        let ids = ids(8);
        let x = identity("tiff", "x", 1);
        let (_, p1) = pin(&ids, &x, true).unwrap();
        let (_, p2) = pin(&ids, &x, true).unwrap();
        let (p1, p2) = (p1.unwrap(), p2.unwrap());
        assert!(Arc::ptr_eq(&p1.identity, &p2.identity));
        let key =
            |ids: &Arc<Mutex<Ids>>| Arc::clone(lock(ids).by_identity.get_key_value(&x).unwrap().0);
        assert!(Arc::ptr_eq(&key(&ids), &p1.identity));
        drop((p1, p2));
        let g = lock(&ids);
        let (_, kept) = g.unpinned.first_key_value().unwrap();
        assert!(Arc::ptr_eq(
            kept,
            g.by_identity.get_key_value(&x).unwrap().0
        ));
        // the map's key and the unpinned list: no other copy
        assert_eq!(Arc::strong_count(kept), 2);
    }

    #[test]
    fn two_drivers_on_one_place_get_two_ids() {
        let ids = ids(8);
        let (a, _pa) = pin(&ids, &identity("tiff", "file-id:1:5", 5), true).unwrap();
        let (b, _pb) = pin(&ids, &identity("vsi", "file-id:1:5", 5), true).unwrap();
        let (c, _pc) = pin(&ids, &identity("tiff", "file-id:1:5", 5), true).unwrap();
        assert_ne!(a, b);
        assert_eq!(a, c);
    }

    #[test]
    fn an_entry_is_pinned_while_a_slide_lives_then_kept_then_dropped() {
        let ids = ids(2);
        let x = identity("tiff", "x", 1);
        let (id, p1) = pin(&ids, &x, true).unwrap();
        let (_, p2) = pin(&ids, &x, true).unwrap();
        drop(p1);
        // still pinned by the second slide: other contents cannot push it out
        for i in 10..20 {
            let (_, p) = pin(&ids, &identity("tiff", "y", i), true).unwrap();
            drop(p);
        }
        assert_eq!(pin(&ids, &x, true).unwrap().0, id, "pinned");
        drop(p2);
        assert_eq!(lock(&ids).len(), 2, "x and the newest unpinned");
        // reopened while kept: the same id
        let (again, p) = pin(&ids, &x, true).unwrap();
        assert_eq!(again, id);
        drop(p);
        // pushed out by two newer contents: a fresh id
        for i in 30..32 {
            let (_, p) = pin(&ids, &identity("tiff", "z", i), true).unwrap();
            drop(p);
        }
        assert_eq!(lock(&ids).len(), 2);
        let (fresh, _p) = pin(&ids, &x, true).unwrap();
        assert_ne!(fresh, id);
        assert!(fresh.0 > id.0, "an id number is never handed out twice");
    }

    #[test]
    fn ids_are_released_when_their_slides_drop() {
        let ids = ids(4);
        let pins: Vec<_> = (0..100)
            .map(|i| pin(&ids, &identity("tiff", "p", i), true).unwrap().1)
            .collect();
        assert_eq!(lock(&ids).len(), 100);
        drop(pins);
        assert_eq!(lock(&ids).len(), 4);
        lock(&ids).set_keep(0);
        let (_, p) = pin(&ids, &identity("tiff", "q", 1000), true).unwrap();
        drop(p);
        assert_eq!(lock(&ids).len(), 0, "nothing kept");
    }

    #[test]
    fn unnamed_or_unversioned_contents_are_never_interned() {
        let ids = ids(8);
        let x = identity("tiff", "x", 1);
        let (a, pa) = pin(&ids, &x, false).unwrap();
        let (b, _) = pin(&ids, &x, false).unwrap();
        assert_ne!(a, b);
        assert!(pa.is_none());
        let mut y = x.clone();
        y.versions.push(None);
        let (c, pc) = pin(&ids, &y, true).unwrap();
        let (d, _) = pin(&ids, &y, true).unwrap();
        assert_ne!(c, d);
        assert!(pc.is_none());
        assert_eq!(lock(&ids).len(), 0);
    }

    #[test]
    fn ids_run_out_with_an_error() {
        let ids = ids(8);
        lock(&ids).next = u32::MAX;
        assert!(pin(&ids, &identity("tiff", "x", 1), true).is_err());
    }
}
