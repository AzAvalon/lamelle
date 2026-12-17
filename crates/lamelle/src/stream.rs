use std::{
    pin::Pin,
    task::{Context, Poll},
};

use futures_core::Stream;

use crate::{ByteSize, Image, ReadRequest, Result};

/// Per-operation limits for batches and streams. Zero means one for either
/// limit. A request larger than the output limit runs alone.
///
/// ```
/// use lamelle::{ByteSize, StreamOptions};
/// let options = StreamOptions::builder()
///     .max_in_flight(4)
///     .max_output_bytes(ByteSize::mib(16))
///     .build();
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub struct StreamOptions {
    max_in_flight: usize,
    max_output_bytes: ByteSize,
}

impl Default for StreamOptions {
    fn default() -> Self {
        Self::builder().build()
    }
}

#[bon::bon]
impl StreamOptions {
    /// Configure the read window.
    #[builder]
    pub fn new(
        /// Maximum outstanding reads (default 8).
        #[builder(default = 8)]
        max_in_flight: usize,
        /// Maximum outstanding output, including results waiting for delivery
        /// (default 64 MiB). Does not limit images already handed to the caller.
        #[builder(default = ByteSize::mib(64))]
        max_output_bytes: ByteSize,
    ) -> Self {
        Self {
            max_in_flight: max_in_flight.max(1),
            max_output_bytes: max_output_bytes.max(ByteSize::bytes(1)),
        }
    }

    /// Maximum outstanding reads.
    pub fn max_in_flight(self) -> usize {
        self.max_in_flight
    }

    /// Output allowance for outstanding reads.
    pub fn max_output_bytes(self) -> ByteSize {
        self.max_output_bytes
    }

    pub(crate) fn into_core(self) -> lamelle_core::StreamOptions {
        lamelle_core::StreamOptions::new(self.max_in_flight, self.max_output_bytes.as_bytes())
    }
}

pub(crate) struct Requests<I>(pub(crate) I);

impl<I: Iterator<Item = ReadRequest>> Iterator for Requests<I> {
    type Item = lamelle_core::ReadRequest;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|request| request.0)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

/// Lazy, ordered reads from [`crate::Slide::read_stream`]. Drop to stop early.
#[must_use]
pub struct ReadStream<I: Iterator<Item = ReadRequest>>(
    pub(crate) lamelle_core::ReadStream<Requests<I>>,
);

impl<I: Iterator<Item = ReadRequest>> ReadStream<I> {
    /// Return the next result in input order. Errors do not end the stream.
    pub async fn next(&mut self) -> Option<Result<Image>> {
        self.0.next().await
    }
}

impl<I: Iterator<Item = ReadRequest>> Stream for ReadStream<I> {
    type Item = Result<Image>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.0).poll_next(cx)
    }
}

/// Lazy, indexed reads from [`crate::Slide::read_stream_unordered`]. Drop to stop early.
#[must_use]
pub struct UnorderedReadStream<I: Iterator<Item = ReadRequest>>(
    pub(crate) lamelle_core::UnorderedReadStream<Requests<I>>,
);

impl<I: Iterator<Item = ReadRequest>> UnorderedReadStream<I> {
    /// Return a ready result and its zero-based input index, including for errors.
    pub async fn next(&mut self) -> Option<(usize, Result<Image>)> {
        self.0.next().await
    }
}

impl<I: Iterator<Item = ReadRequest>> Stream for UnorderedReadStream<I> {
    type Item = (usize, Result<Image>);

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.0).poll_next(cx)
    }
}
