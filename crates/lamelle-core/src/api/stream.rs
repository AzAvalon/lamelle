//! The reads of a list of windows known in advance: which are read at once, and in what order.
//!
//! Each window is read by [`Slide::read_async`], as any other. The list only says more than a reader
//! alone knows: as many windows are read at once as their tiles and images fit in the budget of the
//! tile cache, so their requests go out together, and when no order is asked for, the windows over
//! the same tiles are read together, so a tile is decoded once.

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    future::poll_fn,
    ops::Range,
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::{Stream, stream::FuturesUnordered};

use super::{
    request::{Image, ReadRequest},
    slide::Slide,
};
use crate::core::{error::Result, io::BoxFut, source::CacheClass};

/// The images not given yet take this share of the tile cache's budget at most, beside it. The tiles
/// of the windows being read take the whole of it: most of them end in the cache.
const IMAGES_SHARE: u64 = 4;

/// The budget of a stream whose engine has a smaller tile cache, or none.
const LEAST_BUDGET: u64 = 16 << 20;

/// Windows read at once at most, for each request slot of a store: windows side by side share their
/// requests. And for each thread, for a slide on this machine.
const A_SLOT: usize = 8;
const A_THREAD: usize = 16;

/// Tiles of one window that are told apart. A window over more counts for the tiles it holds at once,
/// those of a band ([`Under::band`]), whichever others need them.
const MOST_TILES: u64 = 256;

/// One window in this many at least shares a tile with the next one, or the list is read in its own
/// order: tiles read once each are often decoded in part, which windows side by side prevent.
const SHARED: usize = 8;

/// The order in which [`Slide::read_stream`] gives its images.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    /// As they are ready.
    #[default]
    Unordered,
    /// As in the list.
    Ordered,
}

/// One image of [`Slide::read_stream`].
#[non_exhaustive]
#[derive(Debug)]
pub struct StreamedRead {
    /// The place of the request in the list.
    pub index: usize,
    /// The request.
    pub request: ReadRequest,
    /// Its image, or why it failed.
    pub image: Result<Image>,
}

/// A stored tile: image, level, reduction, column, row.
type Tile = (usize, usize, u8, i64, i64);

/// The tiles under a window, by columns and rows, and the bytes of one decoded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Under {
    pub(super) cols: Range<i64>,
    pub(super) rows: Range<i64>,
    pub(super) tile_bytes: u64,
}

impl Under {
    fn meets(&self, other: &Under) -> bool {
        let meet = |a: &Range<i64>, b: &Range<i64>| a.start < b.end && b.start < a.end;
        meet(&self.cols, &other.cols) && meet(&self.rows, &other.rows)
    }

    /// The bytes of the tiles a read holds at once: all of them, or a band of `band` bytes, which has
    /// one row at least.
    fn band(&self, band: u64) -> u64 {
        let count = |of: &Range<i64>| of.end.abs_diff(of.start);
        let row = count(&self.cols).saturating_mul(self.tile_bytes);
        row.saturating_mul(count(&self.rows)).min(row.max(band))
    }

    /// The tiles, those of `r`; `None` for too many.
    fn tiles(&self, r: &ReadRequest) -> Option<impl Iterator<Item = Tile> + use<>> {
        let count = |of: &Range<i64>| of.end.abs_diff(of.start);
        let all = count(&self.cols).checked_mul(count(&self.rows))?;
        let (image, level, reduce) = (r.image, r.level, r.reduce);
        let (cols, rows) = (self.cols.clone(), self.rows.clone());
        (all <= MOST_TILES).then(|| {
            rows.flat_map(move |row| {
                cols.clone()
                    .map(move |col| (image, level, reduce, col, row))
            })
        })
    }
}

/// The tiles of the windows being read.
#[derive(Debug, Default)]
struct Tiles {
    /// How many of the windows need each.
    readers: HashMap<Tile, usize>,
    bytes: u64,
    /// The bytes of a band of a read.
    band: u64,
}

impl Tiles {
    /// The bytes `r` adds.
    fn new_bytes(&self, r: &ReadRequest, under: &Under) -> u64 {
        under.tiles(r).map_or_else(
            || under.band(self.band),
            |tiles| {
                tiles
                    .filter(|tile| !self.readers.contains_key(tile))
                    .fold(0, |sum, _| sum.saturating_add(under.tile_bytes))
            },
        )
    }

    fn begin(&mut self, r: &ReadRequest, under: &Under) {
        self.bytes = self.bytes.saturating_add(self.new_bytes(r, under));
        for tile in under.tiles(r).into_iter().flatten() {
            *self.readers.entry(tile).or_default() += 1;
        }
    }

    fn end(&mut self, r: &ReadRequest, under: &Under) {
        for tile in under.tiles(r).into_iter().flatten() {
            if let Some(readers) = self.readers.get_mut(&tile) {
                *readers -= 1;
                if *readers == 0 {
                    self.readers.remove(&tile);
                }
            }
        }
        // what nobody else needs any more is what it would add now
        self.bytes = self.bytes.saturating_sub(self.new_bytes(r, under));
    }
}

/// The bytes of the image `r` asks for, 0 past `limit`: that read is refused.
fn image_bytes(r: &ReadRequest, limit: u64) -> u64 {
    let pixel = u64::try_from(r.format.bytes_per_pixel()).unwrap_or(u64::MAX);
    let bytes = (u64::from(r.w) * u64::from(r.h)).saturating_mul(pixel);
    if bytes > limit { 0 } else { bytes }
}

/// The images of a list of windows ([`Slide::read_stream`]).
pub struct ReadStream {
    slide: Slide,
    requests: Vec<ReadRequest>,
    order: Order,
    /// The places in the list in the order they are read in; `None` for the list's own.
    plan: Option<Vec<usize>>,
    /// Windows started and images given.
    started: usize,
    given: usize,
    reading: FuturesUnordered<BoxFut<'static, (usize, Result<Image>)>>,
    tiles: Tiles,
    /// Images that wait for those before them.
    early: BTreeMap<usize, Result<Image>>,
    /// The bytes of the images started and not given.
    images: u64,
    /// Bytes of one image at most, past which its read is refused.
    limit: u64,
    /// Windows started and not given at most.
    most: usize,
    /// The images of this many windows, one more than the threads, may take the whole of `room`: they
    /// keep every thread busy.
    few: usize,
    /// The bytes the tiles may take. Those of images: see [`IMAGES_SHARE`]. One window is read whatever
    /// it takes.
    room: u64,
}

impl fmt::Debug for ReadStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadStream")
            .field("requests", &self.requests.len())
            .field("order", &self.order)
            .field("started", &self.started)
            .field("given", &self.given)
            .finish_non_exhaustive()
    }
}

impl Slide {
    /// Reads every window of `requests` and gives the images one by one, each request exactly once,
    /// with its own error when it fails. The list is taken whole here. No window starts before the
    /// first image is asked for, nor while none is; those already started end. What is left stops
    /// when the stream is dropped.
    #[must_use]
    pub fn read_stream(
        &self,
        requests: impl IntoIterator<Item = ReadRequest>,
        order: Order,
    ) -> ReadStream {
        ReadStream::new(self.clone(), requests.into_iter().collect(), order)
    }
}

/// `requests` by level, then along the rows of its tiles; `None` when few of them share a tile.
fn by_tiles(slide: &Slide, requests: &[ReadRequest]) -> Option<Vec<usize>> {
    let mut all: Vec<_> = requests
        .iter()
        .enumerate()
        .map(|(index, r)| {
            let level = (r.image, r.level, r.reduce);
            (level, slide.tiles_under(r).unwrap_or_default(), index)
        })
        .collect();
    all.sort_unstable_by_key(|(level, under, index)| {
        (*level, under.rows.start, under.cols.start, *index)
    });
    let shared = all
        .windows(2)
        .filter(|w| matches!(w, [a, b] if a.0 == b.0 && a.1.meets(&b.1)))
        .count();
    (shared.saturating_mul(SHARED) >= requests.len())
        .then(|| all.into_iter().map(|(_, _, index)| index).collect())
}

impl ReadStream {
    fn new(slide: Slide, requests: Vec<ReadRequest>, order: Order) -> ReadStream {
        let core = slide.engine().core();
        let threads = core.pool().threads();
        let few = threads.saturating_add(1);
        let band = core.tuning().band_bytes;
        let most = if slide.in_store() {
            slide.engine().request_slots().saturating_mul(A_SLOT)
        } else {
            threads.saturating_mul(A_THREAD)
        };
        let limit = slide.read_limit();
        let room = core.cache(CacheClass::Chunks).budget().max(LEAST_BUDGET);
        let plan = match order {
            Order::Unordered => by_tiles(&slide, &requests),
            Order::Ordered => None,
        };
        ReadStream {
            slide,
            requests,
            order,
            plan,
            started: 0,
            given: 0,
            reading: FuturesUnordered::new(),
            tiles: Tiles {
                band,
                ..Tiles::default()
            },
            early: BTreeMap::new(),
            images: 0,
            limit,
            most: most.max(few),
            few,
            room,
        }
    }

    /// The next image, `None` after the last one. Dropping this future loses no image.
    pub async fn next(&mut self) -> Option<StreamedRead> {
        poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }

    /// Windows started and not given, the bytes of their images, and those of the tiles being read.
    #[cfg(all(test, feature = "object-store"))]
    pub(crate) fn held(&self) -> (usize, u64, u64) {
        (self.started - self.given, self.images, self.tiles.bytes)
    }

    /// The next window to start: its place in the list, and what it asks for.
    fn upcoming(&self) -> Option<(usize, ReadRequest)> {
        let index = match &self.plan {
            Some(plan) => *plan.get(self.started)?,
            None => self.started,
        };
        Some((index, *self.requests.get(index)?))
    }

    /// Starts the next windows, as many as may be read at once.
    fn start(&mut self) {
        while let Some((index, request)) = self.upcoming() {
            let under = self.slide.tiles_under(&request).unwrap_or_default();
            let bytes = image_bytes(&request, self.limit);
            let open = self.started.saturating_sub(self.given);
            let image_room = if open < self.few {
                self.room
            } else {
                self.room / IMAGES_SHARE
            };
            let tiles = self.tiles.new_bytes(&request, &under);
            if open > 0
                && (open >= self.most
                    || self.images.saturating_add(bytes) > image_room
                    || self.tiles.bytes.saturating_add(tiles) > self.room)
            {
                return;
            }
            self.tiles.begin(&request, &under);
            self.images = self.images.saturating_add(bytes);
            self.started += 1;
            let slide = self.slide.clone();
            self.reading.push(Box::pin(async move {
                (index, slide.read_of_many(request).await)
            }));
        }
    }

    /// Window `index` is read.
    fn end(&mut self, index: usize) {
        if let Some(request) = self.requests.get(index) {
            let under = self.slide.tiles_under(request).unwrap_or_default();
            self.tiles.end(request, &under);
        }
    }

    fn give(&mut self, index: usize, image: Result<Image>) -> Option<StreamedRead> {
        let request = *self.requests.get(index)?;
        self.given += 1;
        self.images = self
            .images
            .saturating_sub(image_bytes(&request, self.limit));
        Some(StreamedRead {
            index,
            request,
            image,
        })
    }
}

impl Stream for ReadStream {
    type Item = StreamedRead;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamedRead>> {
        let this = &mut *self;
        loop {
            this.start();
            // in order, the first image not given was started before the others: it is here, or it is
            // being read and waits for none of them
            if let Some(image) = this.early.remove(&this.given) {
                return Poll::Ready(this.give(this.given, image));
            }
            match Pin::new(&mut this.reading).poll_next(cx) {
                Poll::Ready(Some((index, image))) => {
                    this.end(index);
                    if this.order == Order::Unordered {
                        return Poll::Ready(this.give(index, image));
                    }
                    this.early.insert(index, image);
                }
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.requests.len().saturating_sub(self.given);
        (left, Some(left))
    }
}
