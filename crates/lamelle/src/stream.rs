use std::{
    pin::Pin,
    task::{Context, Poll},
};

use futures_core::Stream;

use crate::{Image, ReadRequest, Result};

/// The order in which [`Slide::read_stream`](crate::Slide::read_stream) gives its images.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    /// As they are ready: each image comes with the place of its request in the list. When windows of
    /// the list share stored tiles, they are read together, so that a tile is decoded once: images
    /// that follow each other are then neighbours in the slide, even when the list is random.
    /// Training code that needs the random order must ask for [`Order::Ordered`].
    #[default]
    Unordered,
    /// As in the list. The images that are ready early wait for those before them.
    Ordered,
}

/// One image of [`Slide::read_stream`](crate::Slide::read_stream).
#[non_exhaustive]
#[derive(Debug)]
pub struct StreamedRead {
    /// The place of the request in the list, from 0.
    pub index: usize,
    /// The request.
    pub request: ReadRequest,
    /// Its image, or why it failed. An error of one request does not stop the others.
    pub image: Result<Image>,
}

/// The images of a list of windows, from [`Slide::read_stream`](crate::Slide::read_stream). It is
/// also a [`Stream`].
#[derive(Debug)]
pub struct ReadStream(pub(crate) lamelle_core::ReadStream);

impl ReadStream {
    pub(crate) fn new(
        slide: &lamelle_core::Slide,
        requests: impl IntoIterator<Item = ReadRequest>,
        order: Order,
    ) -> Self {
        let order = match order {
            Order::Unordered => lamelle_core::Order::Unordered,
            Order::Ordered => lamelle_core::Order::Ordered,
        };
        Self(slide.read_stream(requests.into_iter().map(|r| r.0), order))
    }

    /// The next image, `None` after the last one. Dropping this future loses no image: the next
    /// call gives it.
    pub async fn next(&mut self) -> Option<StreamedRead> {
        self.0.next().await.map(streamed)
    }
}

impl Stream for ReadStream {
    type Item = StreamedRead;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamedRead>> {
        Pin::new(&mut self.0)
            .poll_next(cx)
            .map(|read| read.map(streamed))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

pub(crate) fn streamed(read: lamelle_core::StreamedRead) -> StreamedRead {
    StreamedRead {
        index: read.index,
        request: ReadRequest(read.request),
        image: read.image,
    }
}
