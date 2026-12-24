//! What the engine keeps for one open slide, and the levels added to it after its open (the
//! composed levels of a Deep Zoom pyramid).

use std::sync::Arc;

use super::prepare::Ahead;
use crate::core::{
    error::{CorruptKind, Error, InvalidRequest, Result, corrupt},
    geom::Extent,
    limits::Limits,
    source::Synthesize,
};

/// What the engine keeps for one open slide.
pub struct SlideState {
    pub desc: Arc<crate::core::source::SlideDesc>,
    /// The limits of the slide's reads when its open options tightened the engine's; `None`:
    /// the engine's.
    pub limits: Option<Arc<Limits>>,
    pub id: crate::core::chunk::SlideId,
    /// Opened from a local path: producers may block their thread.
    pub blocking_io: bool,
    /// Levels added after open, and the groups that added them. Locked only when a job names
    /// an extra level, or a group is registered or released.
    pub extra: std::sync::RwLock<ExtraLevels>,
    /// The scans of its readers.
    pub ahead: Ahead,
}

/// A level added after open.
pub struct ExtraLevel {
    pub image: u16,
    pub extent: Extent,
    pub synth: Arc<dyn Synthesize>,
    /// The nesting a read of this level may take when the slide keeps the default
    /// `Limits::derive_depth` and this is more (a Deep Zoom pyramid's level count): a composed
    /// chain is as deep as its pyramid, at most the ceiling. A `derive_depth` the caller set is
    /// the bound instead.
    pub depth: u32,
}

/// The extra levels of a slide: a slot per level, `None` once its group is released, and the
/// groups alive, by variant.
#[derive(Default)]
pub struct ExtraLevels {
    pub(super) levels: Vec<Option<ExtraLevel>>,
    groups: Vec<GroupEntry>,
}

/// A group alive, as the slide finds it: by its options or by one of its levels. What it is
/// looked up by is here, so a lookup takes a handle of the group it returns only: another
/// handle, dropped as the last one while the levels are locked, would lock them again.
pub(super) struct GroupEntry {
    variant: u32,
    image: u16,
    levels: Vec<u16>,
    group: std::sync::Weak<ExtraGroup>,
}

/// Extra levels registered together under one variant (one set of Deep Zoom options). Their
/// slots are released when the last handle of the group drops, and taken again by later groups.
pub struct ExtraGroup {
    slide: std::sync::Weak<SlideState>,
    /// Slots in [`ExtraLevels`], in the order the group gave its levels.
    slots: Vec<usize>,
    /// The level number of each slot, as a job names it.
    levels: Vec<u16>,
}

impl ExtraGroup {
    /// The level number of each level of the group, in the order `make` returned them.
    #[must_use]
    pub fn levels(&self) -> &[u16] {
        &self.levels
    }
}

impl Drop for ExtraGroup {
    fn drop(&mut self) {
        let Some(slide) = self.slide.upgrade() else {
            return;
        };
        let mut extra = slide
            .extra
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &slot in &self.slots {
            if let Some(level) = extra.levels.get_mut(slot) {
                *level = None;
            }
        }
        while extra.levels.last().is_some_and(Option::is_none) {
            extra.levels.pop();
        }
        // this group's entry, and any other whose last handle is gone
        extra.groups.retain(|g| g.group.strong_count() > 0);
    }
}

impl SlideState {
    /// The extra levels of image `image` registered under `variant`: the group alive if there
    /// is one, else `count` levels made by `make`, which gets their level numbers first (a level
    /// may name another of its group in an `Input::Read`) and returns the levels in that order.
    ///
    /// Slots of released groups are taken first, so a slide holds no more extra levels than
    /// the groups alive need.
    ///
    /// # Errors
    ///
    /// `image` is not on the slide, the level numbers pass `u16`, or `make` fails.
    #[allow(
        clippy::arc_with_non_send_sync,
        reason = "in a browser nothing is `Send`; slides are shared as `Arc` on every target"
    )]
    pub fn extra_group(
        self: &Arc<Self>,
        image: u16,
        variant: u32,
        count: usize,
        make: impl FnOnce(&[u16]) -> Result<Vec<ExtraLevel>>,
    ) -> Result<Arc<ExtraGroup>> {
        let stored = self
            .desc
            .images
            .get(usize::from(image))
            .map(|i| i.levels.len())
            .ok_or(InvalidRequest::Image {
                image: usize::from(image),
                images: self.desc.images.len(),
            })?;
        let mut extra = self
            .extra
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(group) = extra
            .groups
            .iter()
            .filter(|g| g.variant == variant && g.image == image && g.levels.len() == count)
            .find_map(|g| g.group.upgrade())
        {
            return Ok(group);
        }
        // free slots first, then new ones past the end
        let mut slots = Vec::with_capacity(count);
        slots.extend(
            extra
                .levels
                .iter()
                .enumerate()
                .filter(|(_, l)| l.is_none())
                .map(|(i, _)| i)
                .take(count),
        );
        let mut next = extra.levels.len();
        while slots.len() < count {
            slots.push(next);
            next = next.saturating_add(1);
        }
        let too_many = || {
            Error::from(InvalidRequest::Settings(
                "too many extra levels on one slide".into(),
            ))
        };
        let levels = slots
            .iter()
            .map(|&slot| {
                stored
                    .checked_add(slot)
                    .and_then(|l| u16::try_from(l).ok())
                    .ok_or_else(too_many)
            })
            .collect::<Result<Vec<u16>>>()?;
        let made = make(&levels)?;
        if made.len() != count || made.iter().any(|l| l.image != image) {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                "a group of extra levels made another number of levels than it asked for",
            ));
        }
        if next > extra.levels.len() {
            extra.levels.resize_with(next, || None);
        }
        for (&slot, level) in slots.iter().zip(made) {
            extra.levels[slot] = Some(level);
        }
        let group = Arc::new(ExtraGroup {
            slide: Arc::downgrade(self),
            slots,
            levels: levels.clone(),
        });
        extra.groups.retain(|g| g.group.strong_count() > 0);
        extra.groups.push(GroupEntry {
            variant,
            image,
            levels,
            group: Arc::downgrade(&group),
        });
        Ok(group)
    }

    /// The group alive that level `level` of `image` belongs to; `None` for a stored level (no
    /// lock taken).
    pub(super) fn group_of(&self, image: u16, level: u16) -> Option<Arc<ExtraGroup>> {
        let stored = self.desc.images.get(usize::from(image))?.levels.len();
        if usize::from(level) < stored {
            return None;
        }
        self.extra
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .groups
            .iter()
            .filter(|g| g.image == image && g.levels.contains(&level))
            .find_map(|g| g.group.upgrade())
    }

    /// Extra levels held now: those of the groups alive.
    #[must_use]
    pub fn extra_count(&self) -> usize {
        self.extra
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .levels
            .iter()
            .filter(|l| l.is_some())
            .count()
    }
}

/// The nesting extra level `level` of `image` adds; `None` for a stored level (no lock taken).
pub(super) fn extra_depth(slide: &SlideState, image: u16, level: u16) -> Option<u32> {
    let stored = slide.desc.images.get(usize::from(image))?.levels.len();
    let slot = usize::from(level).checked_sub(stored)?;
    let extra = slide
        .extra
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    extra.levels.get(slot)?.as_ref().map(|l| l.depth)
}
