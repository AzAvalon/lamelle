//! Reads many regions concurrently from async code: decoding runs on the library's threads and
//! object-store requests are awaited, so the caller's thread never blocks on one read.
//!
//! ```text
//! cargo run --release -p lamelle --example async_read -- CMU-1.svs
//! cargo run --release -p lamelle --features s3 --example async_read -- s3://bucket/CMU-1.svs
//! ```
//!
//! The futures run on any executor: lamelle does not need tokio. This example drives them with
//! a small executor written with the standard library only (`run_all` below).

use std::{
    error::Error,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
    time::Instant,
};

use lamelle::{ReadRequest, Slide};

const TILE: u32 = 512;

fn main() -> Result<(), Box<dyn Error>> {
    let location = std::env::args()
        .nth(1)
        .ok_or("usage: async_read SLIDE_OR_URL")?;
    let slide = run_all(vec![Slide::open(&location)])
        .pop()
        .ok_or("the open did not run")??;

    // a viewport of 8×5 tiles of 512 px around the centre of level 0
    let level = &slide.levels()[0];
    let (cx, cy) = (
        i64::try_from(level.width / 2)?,
        i64::try_from(level.height / 2)?,
    );
    let step = i64::from(TILE);
    let mut reads = Vec::new();
    for row in -2..3 {
        for col in -4..4 {
            let (x, y) = (cx.saturating_add(col * step), cy.saturating_add(row * step));
            reads.push(
                slide.read(
                    ReadRequest::builder()
                        .location(x, y)
                        .level(0)
                        .size(TILE, TILE)
                        .build(),
                ),
            );
        }
    }

    // the futures do nothing until they are polled: all 40 start together here
    let start = Instant::now();
    let mut tiles = 0;
    for result in run_all(reads) {
        result?;
        tiles += 1;
    }
    println!(
        "{tiles} tiles in {:.1} ms",
        start.elapsed().as_secs_f64() * 1e3
    );
    Ok(())
}

/// Wakes the thread that waits in `run_all`.
struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Polls every future on this thread until all are done, and returns their outputs in order.
/// Between two rounds the thread sleeps until a future wakes it.
fn run_all<F: Future>(futures: Vec<F>) -> Vec<F::Output> {
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut futures: Vec<Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    let mut outputs: Vec<Option<F::Output>> = futures.iter().map(|_| None).collect();
    loop {
        let mut pending = false;
        for (future, output) in futures.iter_mut().zip(outputs.iter_mut()) {
            if output.is_none() {
                match future.as_mut().poll(&mut cx) {
                    Poll::Ready(value) => *output = Some(value),
                    Poll::Pending => pending = true,
                }
            }
        }
        if !pending {
            return outputs.into_iter().flatten().collect();
        }
        // a wake that came during the round makes `park` return at once
        thread::park();
    }
}
