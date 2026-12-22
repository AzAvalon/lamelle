//! The pixel check of a lamelle run, after its timed passes and on an engine of its own
//! ([`side_engine`]): nothing it opens or fetches is left for a timed pass (open traces, disk
//! cache, latency estimates). A sample of the plan is read the way the run reads (`--api`),
//! each piece compared byte for byte with lamelle's blocking `read` of the same window. A
//! check that compared nothing fails. The pixels themselves are checked against stored
//! references elsewhere (the golden corpus, `verify --against`).

use lamelle::{PixelFormat, ReadRequest};
use lamelle_bench::{
    Backend,
    backend::{
        clear_caches,
        lamelle_slide::{LamelleSlide, Piece, PieceAt},
    },
    side_engine,
};
use serde_json::{Value, json};

use crate::{spec::Spec, workload::Workload};

/// Pieces sampled from a plan.
const SAMPLE: usize = 8;

/// Checks a sample of `wl` on the first slide of `specs`; the record's `pixels` value, or why
/// the check could not run. `api_async`: read with the async calls.
pub fn check(specs: &[Spec], wl: &Workload, api_async: bool) -> Result<Value, String> {
    let spec = &specs[0];
    let engine = side_engine();
    let lam = LamelleSlide::open_on(&engine, spec.location.as_str())
        .ok_or_else(|| format!("lamelle cannot open {}", spec.location))?;
    let levels = vec![lam.levels(); specs.len()];
    let plan: Vec<_> = wl
        .regions(&levels)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|(s, _)| *s == 0)
        .map(|(_, r)| r)
        .collect();
    let step = plan.len().div_ceil(SAMPLE).max(1);
    let rt = api_async.then(|| {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("pixel check runtime")
    });
    let sample: Vec<_> = plan.iter().step_by(step).copied().collect();
    let (pieces, skipped) = lam.pieces(&sample, rt.as_ref())?;
    let v = compare(&pieces, skipped, "lamelle read", |at| match *at {
        PieceAt::Window { level, x, y, w, h } => Some(
            lam.0
                .read(
                    ReadRequest::at_level(level as usize, x, y, w, h)
                        .with_format(PixelFormat::Rgb8),
                )
                .map(|i| i.into_bytes())
                .map_err(|e| e.to_string()),
        ),
    })?;
    drop((lam, engine));
    clear_caches();
    Ok(v)
}

/// The `pixels` value of `pieces` against `want` (the reference's bytes of a piece, `None`
/// when it has none: left out). `skipped`: pieces the reader left out itself.
pub fn compare(
    pieces: &[Piece],
    skipped: usize,
    against: &str,
    want: impl Fn(&PieceAt) -> Option<Result<Vec<u8>, String>>,
) -> Result<Value, String> {
    let (mut checked, mut identical, mut left_out) = (0, 0, skipped);
    let mut first_diff = None;
    for p in pieces {
        let Some(want) = want(&p.at) else {
            left_out += 1;
            continue;
        };
        checked += 1;
        if want? == p.rgb {
            identical += 1;
        } else if first_diff.is_none() {
            first_diff = Some(format!("{:?}", p.at));
        }
    }
    Ok(json!({
        "checked": checked,
        "identical": identical,
        "left_out": left_out,
        "reference": against,
        "first_difference": first_diff,
    }))
}

/// Why a `pixels` value fails the run, if it does: an error, a piece that differs, or no
/// piece compared at all.
pub fn verdict(v: &Value) -> Option<String> {
    if let Some(e) = v.get("error") {
        return Some(format!("pixel check: {e}"));
    }
    let checked = v["checked"].as_u64().unwrap_or(0);
    if checked == 0 {
        return Some("pixel check compared no piece".into());
    }
    if v["identical"] != v["checked"] {
        return Some(format!(
            "pixels differ from {} in {} of {checked} pieces, first {}",
            v["reference"],
            checked - v["identical"].as_u64().unwrap_or(0),
            v["first_difference"]
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use lamelle_bench::backend::lamelle_slide::{Piece, PieceAt};

    use super::{compare, verdict};

    fn piece(rgb: Vec<u8>) -> Piece {
        Piece {
            at: PieceAt::Window {
                level: 0,
                x: 0,
                y: 0,
                w: 2,
                h: 1,
            },
            rgb,
        }
    }

    /// A batch that wrote nothing leaves its marker bytes: the check fails the run.
    #[test]
    fn a_batch_that_writes_nothing_fails() {
        let reference = vec![10, 20, 30, 40, 50, 60];
        let unwritten = vec![piece(vec![0xA5; 6]), piece(reference.clone())];
        let v = compare(&unwritten, 0, "lamelle read", |_| {
            Some(Ok(reference.clone()))
        })
        .unwrap();
        let why = verdict(&v).expect("a failing check");
        assert!(why.contains("1 of 2"), "{why}");
        let written = vec![piece(reference.clone()); 2];
        let v = compare(&written, 0, "lamelle read", |_| Some(Ok(reference.clone()))).unwrap();
        assert_eq!(verdict(&v), None);
    }

    /// A check that compared nothing (every piece left out) fails, never passes silently.
    #[test]
    fn a_check_of_nothing_fails() {
        let v = compare(&[piece(vec![1; 6])], 3, "lamelle read", |_| None).unwrap();
        assert_eq!(
            (v["checked"].as_u64(), v["left_out"].as_u64()),
            (Some(0), Some(4))
        );
        assert!(verdict(&v).unwrap().contains("no piece"));
        assert!(verdict(&serde_json::json!({"error": "open"})).is_some());
    }
}
