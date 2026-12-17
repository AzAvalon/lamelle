//! Physical advice for the already planned prefix of a stream.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::{Arc, OnceLock, Weak},
};

use super::ReadJob;
use crate::core::{
    cache::Retention,
    chunk::ChunkKey,
    io::{Advice, Blob},
    owner::Core,
    plan::{self, Plan, Resolved, StepKind, Tables},
    source::{CacheClass, Layout},
};

// Independent ceilings: one native step may name many disjoint byte ranges.
const MAX_STEPS: usize = 256;
const MAX_RANGES: usize = 256;
const MAX_BYTES: u64 = 4 << 20;
type Interest = OnceLock<Arc<Retention>>;
type ObjectRanges<'a> = (&'a Arc<dyn Blob>, Vec<Range<u64>>);

/// Only a second live consumer activates retention.
#[derive(Default)]
pub(crate) struct Lookahead {
    active: HashMap<ChunkKey, Weak<Interest>>,
}

/// Only retain chunks that would already be decoded whole. In particular,
/// never widen a region decode into a full decode of potentially damaged data.
pub(crate) fn plan_window(
    window: &mut Lookahead,
    core: &Core,
    jobs: &[(usize, ReadJob<'_>)],
    pins: &mut [Vec<Arc<Interest>>],
) {
    window.active.retain(|_, w| w.strong_count() != 0);
    let mut left = MAX_STEPS - window.active.len();
    let mut plans = Vec::new();
    let cache = core.cache(CacheClass::Chunks);
    for (ordinal, job) in jobs {
        if left == 0 || job.reduce != 0 || !job.cache {
            continue;
        }
        let Some(src) = super::read::level_src(job, job.level) else {
            continue;
        };
        let grid = match &src.layout {
            Layout::Grid { grid, .. } => Some(*grid),
            Layout::Placed { .. } => None,
            Layout::Derived(_) => continue,
        };
        if super::read::part_worth(core, job, grid).is_some() {
            continue;
        }
        let slide = job.slide;
        let mut limits = *slide.limits.as_deref().unwrap_or_else(|| core.limits());
        limits.planned_tiles = limits.planned_tiles.min(left as u64);
        let Ok(p) = plan::plan(
            &slide.desc,
            slide.id,
            job.image,
            job.level,
            job.rect,
            job.reduce,
            core.decoders(),
            &limits,
        ) else {
            continue;
        };
        if p.steps.len() > left {
            break;
        }
        left -= p.steps.len();
        for step in &p.steps {
            if matches!(step.what, StepKind::Stored { .. }) && cache.get(&step.key).is_none() {
                let entry = window.active.entry(step.key).or_default();
                let interest = if let Some(existing) = entry.upgrade() {
                    existing.get_or_init(|| cache.retain_for_window(step.key));
                    existing
                } else {
                    let new = Arc::new(OnceLock::new());
                    *entry = Arc::downgrade(&new);
                    new
                };
                pins[*ordinal].push(interest);
            }
        }
        plans.push((job, p));
    }
    advise_known(core, &plans);
}

/// The caller supplies native plans eligible for whole-chunk decoding only.
/// Never run a need loop or touch a potentially blocking local mapping here.
/// Any failure (including a table being built elsewhere) belongs to demand.
fn advise_known(core: &Core, jobs: &[(&ReadJob<'_>, Plan)]) {
    let cache = core.cache(CacheClass::Chunks);
    let mut seen = HashSet::new();
    let mut cold = Vec::new();
    let mut objects: Vec<ObjectRanges<'_>> = Vec::new();
    let mut steps = MAX_STEPS;
    let mut ranges_left = MAX_RANGES;
    let mut bytes_left = MAX_BYTES;

    for (job, planned) in jobs.iter().take(MAX_STEPS) {
        let slide = job.slide;
        if slide.blocking_io || job.reduce != 0 || !job.cache {
            continue;
        }
        if planned.steps.len() > steps || ranges_left == 0 {
            break;
        }
        steps -= planned.steps.len();
        cold.clear();
        for (i, step) in (0u32..).zip(&planned.steps) {
            if matches!(step.what, StepKind::Stored { .. })
                && cache.get(&step.key).is_none()
                && !cache.in_flight(&step.key)
                && seen.insert(step.key)
            {
                cold.push(i);
            }
        }
        if cold.is_empty() {
            continue;
        }
        let limits = slide.limits.as_deref().unwrap_or_else(|| core.limits());
        let tables = Tables::new(&slide.desc.blobs, core.meta(), slide.id, limits);
        let Ok(located) = plan::resolve(
            &slide.desc,
            job.image,
            job.level,
            planned,
            &cold,
            &tables,
            core.decoders(),
            limits,
        ) else {
            continue;
        };
        bytes_left = bytes_left.min(limits.read_bytes);
        for item in located {
            let Resolved::Stored { loc, .. } = item else {
                continue;
            };
            if loc.ranges.is_empty() || loc.ranges.len() > ranges_left {
                continue;
            }
            // resolve validated the blob and every range. Blob numbers alone
            // are slide-relative; only the same object can share an interval.
            let blob = &slide.desc.blobs[loc.blob.0 as usize];
            ranges_left -= loc.ranges.len();
            if let Some((_, ranges)) = objects.iter_mut().find(|(b, _)| Arc::ptr_eq(b, blob)) {
                ranges.extend(loc.ranges);
            } else {
                objects.push((blob, loc.ranges.into_vec()));
            }
        }
    }
    for (blob, mut ranges) in objects {
        union_within(&mut ranges, &mut bytes_left);
        if !ranges.is_empty() {
            blob.advise(Advice::WillNeed(ranges));
        }
    }
}

/// Merge overlaps and exact adjacency, never charging duplicates or
/// announcing the holes between disjoint spans.
fn union_within(ranges: &mut Vec<Range<u64>>, left: &mut u64) {
    ranges.sort_unstable_by_key(|r| r.start);
    ranges.dedup_by(|next, prev| {
        if next.start > prev.end {
            return false;
        }
        prev.end = prev.end.max(next.end);
        true
    });
    ranges.retain(|r| {
        let len = r.end - r.start;
        if len == 0 || len > *left {
            return false;
        }
        *left -= len;
        true
    });
}

#[test]
fn advice_counts_unique_bytes_and_preserves_holes() {
    let mut spans = vec![20..24, 1..5, 3..8, 8..10, 1..5, 30..40];
    let mut bytes = 13;
    union_within(&mut spans, &mut bytes);
    assert_eq!(spans, [1..10, 20..24]);
    assert_eq!(bytes, 0);
}
