//! Pull-driven reads. The delivery queue owns every read until handoff, including
//! results waiting for their ordinal. There is no detached stream driver.

use std::{
    iter::{Enumerate, Fuse, Peekable},
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::{
    Stream, StreamExt,
    stream::{FuturesOrdered, FuturesUnordered},
};

use super::{Image, ReadRequest, Slide};
use crate::{BoxFut, Result};

/// Per-operation bounds, independent of engine-wide task and decode admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamOptions {
    max_in_flight: usize,
    max_output_bytes: u64,
    #[cfg(test)]
    baseline: bool,
}

impl StreamOptions {
    #[cfg(test)]
    pub(crate) fn baseline(mut self) -> Self {
        self.baseline = true;
        self
    }

    /// Zero limits become one. A request larger than the byte target runs alone,
    /// subject to the slide's normal allocation limits.
    pub const fn new(max_in_flight: usize, max_output_bytes: u64) -> Self {
        Self {
            #[cfg(test)]
            baseline: false,
            max_in_flight: if max_in_flight == 0 { 1 } else { max_in_flight },
            max_output_bytes: if max_output_bytes == 0 {
                1
            } else {
                max_output_bytes
            },
        }
    }
}

impl Default for StreamOptions {
    fn default() -> Self {
        Self::new(8, 64 << 20)
    }
}

type Completion = (usize, u64, Result<Image>);
type Read = BoxFut<'static, Completion>;

struct Window<I: Iterator<Item = ReadRequest>> {
    lookahead: crate::core::exec::Lookahead,
    slide: Slide,
    requests: Peekable<Enumerate<Fuse<I>>>,
    options: StreamOptions,
    outstanding: usize,
    bytes: u64,
}

impl<I: Iterator<Item = ReadRequest>> Window<I> {
    fn new(slide: &Slide, requests: I, options: StreamOptions) -> Self {
        Self {
            slide: slide.clone(),
            lookahead: Default::default(),
            requests: requests.fuse().enumerate().peekable(),
            options,
            outstanding: 0,
            bytes: 0,
        }
    }

    // Peek at most one descriptor beyond the window. Never skip a large
    // request: an infinite tail of smaller ones must not starve it.
    fn fill(&mut self, mut push: impl FnMut(Read)) {
        let mut prefix = Vec::new();
        while self.outstanding < self.options.max_in_flight.min(256) {
            let Some(&(index, request)) = self.requests.peek() else {
                break;
            };
            let cost = (u64::from(request.w) * u64::from(request.h))
                .saturating_mul(request.format.bytes_per_pixel() as u64);
            if self.outstanding != 0
                && (self.bytes >= self.options.max_output_bytes
                    || cost > self.options.max_output_bytes - self.bytes)
            {
                break;
            }
            self.requests.next();
            self.outstanding += 1;
            self.bytes += cost;
            prefix.push((index, cost, request));
        }
        let mut pins = vec![Vec::new(); prefix.len()];
        let plan = !prefix.is_empty() && self.outstanding > 1;
        #[cfg(test)]
        let plan = plan && !self.options.baseline;
        if plan {
            let jobs: Vec<_> = prefix
                .iter()
                .enumerate()
                .filter_map(|(i, (_, _, request))| {
                    self.slide.job_of(request).ok().map(|job| (i, job))
                })
                .collect();
            crate::core::exec::plan_window(
                &mut self.lookahead,
                self.slide.engine().core(),
                &jobs,
                &mut pins,
            );
        }
        for ((index, cost, request), guards) in prefix.into_iter().zip(pins) {
            let slide = self.slide.clone();
            push(Box::pin(async move {
                let result = slide.read_async(request).await;
                drop(guards);
                (index, cost, result)
            }));
        }
    }

    fn deliver(&mut self, (index, cost, result): Completion) -> (usize, Result<Image>) {
        self.outstanding -= 1;
        self.bytes -= cost;
        (index, result)
    }
}

/// A lazy stream that delivers one outcome per request, in input order.
#[must_use = "streams do no work until polled"]
pub struct ReadStream<I: Iterator<Item = ReadRequest>> {
    window: Window<I>,
    reads: FuturesOrdered<Read>,
}

/// A lazy stream that delivers ready outcomes with their original input indices.
#[must_use = "streams do no work until polled"]
pub struct UnorderedReadStream<I: Iterator<Item = ReadRequest>> {
    window: Window<I>,
    reads: FuturesUnordered<Read>,
}

// The iterator is never pinned; only the boxed read futures are.
impl<I: Iterator<Item = ReadRequest>> Unpin for ReadStream<I> {}
impl<I: Iterator<Item = ReadRequest>> Unpin for UnorderedReadStream<I> {}

impl<I: Iterator<Item = ReadRequest>> Stream for ReadStream<I> {
    type Item = Result<Image>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Self { window, reads } = self.get_mut();
        window.fill(|read| reads.push_back(read));
        reads
            .poll_next_unpin(cx)
            .map(|item| item.map(|done| window.deliver(done).1))
    }
}

impl<I: Iterator<Item = ReadRequest>> Stream for UnorderedReadStream<I> {
    type Item = (usize, Result<Image>);

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Self { window, reads } = self.get_mut();
        window.fill(|read| reads.push(read));
        reads
            .poll_next_unpin(cx)
            .map(|item| item.map(|done| window.deliver(done)))
    }
}

impl<I: Iterator<Item = ReadRequest>> ReadStream<I> {
    /// Wait for the next input position. An item error does not end the stream.
    pub async fn next(&mut self) -> Option<Result<Image>> {
        StreamExt::next(self).await
    }

    /// Drive this stream on the calling thread.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn blocking(mut self) -> impl Iterator<Item = Result<Image>> {
        std::iter::from_fn(move || crate::core::task::block_on(self.next()))
    }
}

impl<I: Iterator<Item = ReadRequest>> UnorderedReadStream<I> {
    /// Wait for any ready input position, not necessarily the earliest one.
    pub async fn next(&mut self) -> Option<(usize, Result<Image>)> {
        StreamExt::next(self).await
    }

    /// Drive this stream on the calling thread.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn blocking(mut self) -> impl Iterator<Item = (usize, Result<Image>)> {
        std::iter::from_fn(move || crate::core::task::block_on(self.next()))
    }
}

impl Slide {
    /// Read a finite input, returning the first error in input order. Collected
    /// outputs are not bounded by the stream window; stream large inputs instead.
    pub async fn read_batch_with(
        &self,
        requests: impl IntoIterator<Item = ReadRequest>,
        options: StreamOptions,
    ) -> Result<Vec<Image>> {
        let mut stream = self.read_stream_with(requests, options);
        let mut images = Vec::new();
        while let Some(item) = stream.next().await {
            images.push(item?);
        }
        Ok(images)
    }

    /// Lazily read in input order. Drop the stream to cancel remaining interests.
    pub fn read_stream_with<R: IntoIterator<Item = ReadRequest>>(
        &self,
        requests: R,
        options: StreamOptions,
    ) -> ReadStream<R::IntoIter> {
        ReadStream {
            window: Window::new(self, requests.into_iter(), options),
            reads: FuturesOrdered::new(),
        }
    }

    /// Lazily read in readiness order, preserving each original ordinal.
    pub fn read_stream_unordered_with<R: IntoIterator<Item = ReadRequest>>(
        &self,
        requests: R,
        options: StreamOptions,
    ) -> UnorderedReadStream<R::IntoIter> {
        UnorderedReadStream {
            window: Window::new(self, requests.into_iter(), options),
            reads: FuturesUnordered::new(),
        }
    }
}
