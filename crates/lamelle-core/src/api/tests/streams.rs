use std::{
    cell::Cell,
    sync::atomic::Ordering,
    task::{Context, Poll, Waker},
};

use super::*;
use crate::{ReadRequest, StreamOptions, core::test_rng::Rng};

fn request(i: i64) -> ReadRequest {
    ReadRequest::level(0, i * 16, 0, 4, 4)
}

fn held_slide() -> (Arc<Held>, Slide) {
    let held = Arc::new(Held::default());
    let engine = Engine::builder()
        .threads(2)
        .spawner(held.clone())
        .build()
        .unwrap();
    let slide = engine
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(false)))))
        .unwrap();
    (held, slide)
}

fn poll<F: Future>(future: F) -> Poll<F::Output> {
    std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn batch_uses_the_first_input_error_and_streams_keep_going() {
    let slide = engine()
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(false)))))
        .unwrap();
    let opts = StreamOptions::default();
    assert!(
        block_on(slide.read_batch_with([], opts))
            .unwrap()
            .is_empty()
    );
    let good = request(0);
    let bad = ReadRequest::level(3, 0, 0, 4, 4);
    let expected = slide.read(good).unwrap();
    assert_eq!(
        block_on(slide.read_batch_with([good], opts)).unwrap(),
        std::slice::from_ref(&expected)
    );
    assert!(matches!(
        block_on(slide.read_batch_with([good, bad, good.image(5)], opts)),
        Err(Error::InvalidRequest(InvalidRequest::Level {
            level: 3,
            ..
        }))
    ));
    let requests = [good, bad, good];
    let mut ordered = slide.read_stream_with(requests, opts).blocking();
    assert_eq!(ordered.next().unwrap().unwrap(), expected);
    assert!(ordered.next().unwrap().is_err());
    assert_eq!(ordered.next().unwrap().unwrap(), expected);
    assert!(ordered.next().is_none());
    assert!(ordered.next().is_none());
    let mut ready: Vec<_> = slide
        .read_stream_unordered_with(requests, opts)
        .blocking()
        .collect();
    ready.sort_by_key(|item| item.0);
    assert_eq!(ready.len(), 3);
    for (i, (index, outcome)) in ready.into_iter().enumerate() {
        assert_eq!(index, i);
        assert_eq!(outcome.ok(), slide.read(requests[i]).ok());
    }
}

#[test]
fn completions_can_pass_a_blocked_head_only_when_unordered() {
    for seed in 1..=8 {
        for ordered in [true, false] {
            let (held, slide) = held_slide();
            let opts = StreamOptions::new(6, 1024);
            let requests = [
                request(0),
                request(2),
                request(1),
                request(0),
                request(1),
                request(2),
            ];
            let mut stream = slide.read_stream_with(requests, opts);
            let mut ready = slide.read_stream_unordered_with(requests, opts);
            if ordered {
                assert!(poll(stream.next()).is_pending());
            } else {
                assert!(poll(ready.next()).is_pending());
            }
            let mut tasks: Vec<_> = held.0.lock().unwrap().drain(..).enumerate().collect();
            assert_eq!(tasks.len(), requests.len());
            let mut rng = Rng::new(seed);
            let mut seen = [false; 6];
            while !tasks.is_empty() {
                let pos = if tasks.len() == 1 {
                    0
                } else {
                    1 + rng.below(tasks.len() as u64 - 1) as usize
                };
                let (ordinal, task) = tasks.remove(pos);
                block_on(task);
                if ordered {
                    if ordinal != 0 {
                        assert!(poll(stream.next()).is_pending());
                    }
                } else {
                    let Poll::Ready(Some((index, outcome))) = poll(ready.next()) else {
                        panic!("a ready item waited for its predecessor");
                    };
                    assert_eq!(index, ordinal);
                    assert!(!std::mem::replace(&mut seen[index], true));
                    assert_eq!(outcome.unwrap(), slide.read(requests[index]).unwrap());
                }
            }
            if ordered {
                for request in requests {
                    assert_eq!(
                        block_on(stream.next()).unwrap().unwrap(),
                        slide.read(request).unwrap()
                    );
                }
                assert!(block_on(stream.next()).is_none());
            } else {
                assert!(seen.into_iter().all(|x| x));
                assert!(block_on(ready.next()).is_none());
                assert!(block_on(ready.next()).is_none());
            }
        }
    }
}

#[test]
fn ordered_batch_cancels_later_reads_when_its_first_error_is_deliverable() {
    let (held, slide) = held_slide();
    let bad = ReadRequest::level(7, 0, 0, 4, 4);
    let mut batch = Box::pin(slide.read_batch_with(
        [request(0), bad, request(1), request(2)],
        StreamOptions::new(4, 1024),
    ));
    assert!(poll(batch.as_mut()).is_pending());
    let mut tasks = std::mem::take(&mut *held.0.lock().unwrap());
    assert_eq!(tasks.len(), 3);
    // A later result is buffered; another is still outstanding.
    block_on(tasks.pop().unwrap());
    assert!(poll(batch.as_mut()).is_pending());
    block_on(tasks.remove(0));
    assert!(matches!(
        poll(batch.as_mut()),
        Poll::Ready(Err(Error::InvalidRequest(InvalidRequest::Level {
            level: 7,
            ..
        })))
    ));
    assert_eq!(slide.stats().cancelled, 1);
    block_on(tasks.pop().unwrap());
    assert_eq!(slide.engine().stats().tasks.active, 0);
}

#[test]
fn buffered_results_still_count_against_the_byte_target() {
    let (held, slide) = held_slide();
    let pulled = Cell::new(0);
    let requests = (0..).map(|i| {
        pulled.set(pulled.get() + 1);
        request(i % 3)
    });
    let mut stream = slide.read_stream_with(requests, StreamOptions::new(8, 96));
    assert!(poll(stream.next()).is_pending());
    let mut tasks = std::mem::take(&mut *held.0.lock().unwrap());
    assert_eq!(tasks.len(), 2);
    block_on(tasks.pop().unwrap());
    for _ in 0..10 {
        assert!(poll(stream.next()).is_pending());
    }
    assert_eq!(pulled.get(), 3, "two reads and one lookahead");
    assert!(held.0.lock().unwrap().is_empty());
    drop(stream);
    assert_eq!(slide.stats().cancelled, 1);
    block_on(tasks.pop().unwrap());
    assert_eq!(slide.engine().stats().tasks.active, 0);
}

#[test]
fn slow_consumer_never_pulls_an_unbounded_tail() {
    let pulled = Cell::new(0);
    let requests = std::iter::repeat_with(|| {
        pulled.set(pulled.get() + 1);
        request(0)
    });
    let slide = engine()
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(false)))))
        .unwrap();
    let mut stream = slide.read_stream_with(requests, StreamOptions::new(3, 1024));
    assert_eq!(pulled.get(), 0);
    for n in 0..3 {
        block_on(stream.next()).unwrap().unwrap();
        assert_eq!(pulled.get(), 3 + n);
    }
    drop(stream);
    assert_eq!(pulled.get(), 5);
}

#[test]
fn byte_window_does_not_block_its_own_head() {
    let opts = StreamOptions::new(8, 256 << 10);
    let small = ReadRequest::level(0, 0, 0, 128, 128);
    let large = ReadRequest::level(0, 0, 0, 224, 256).format(PixelFormat::Rgba8);
    let huge = ReadRequest::level(0, 0, 0, 320, 320);
    for _ in 0..3 {
        let (held, slide) = held_slide();
        let requests = [small, large, huge].into_iter().cycle().take(35);
        let mut stream = slide.read_stream_with(requests.clone(), opts);
        for r in requests {
            slide.engine().clear();
            assert!(poll(stream.next()).is_pending());
            let mut tasks = std::mem::take(&mut *held.0.lock().unwrap());
            assert_eq!(tasks.len(), 1);
            block_on(tasks.pop().unwrap());
            assert_eq!(
                block_on(stream.next()).unwrap().unwrap(),
                slide.read(r).unwrap()
            );
        }
        assert!(block_on(stream.next()).is_none());
    }
}

#[test]
fn drop_during_storage_cancels_interests_and_releases_admission() {
    let held = Arc::new(Held::default());
    let engine = Engine::builder()
        .threads(1)
        .spawner(held.clone())
        .build()
        .unwrap();
    let gate = Gate::new(slide_bytes(false));
    let slide = engine.open(Location::Blob(gate.clone())).unwrap();
    gate.armed.store(true, Ordering::SeqCst);
    let baseline = engine.stats().tasks;
    let mut stream = slide.read_stream_with([request(0), request(1)], StreamOptions::default());
    assert!(poll(stream.next()).is_pending());
    let mut tasks = std::mem::take(&mut *held.0.lock().unwrap());
    assert_eq!(tasks.len(), 2);
    assert!(poll(tasks[0].as_mut()).is_pending());
    assert!(!gate.open.lock().unwrap().1.is_empty());
    drop(stream);
    assert_eq!(slide.stats().cancelled, 2);
    gate.release();
    for task in tasks {
        block_on(task);
    }
    assert_eq!(engine.stats().tasks, baseline);
}
