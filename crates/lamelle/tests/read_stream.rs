//! `Slide::read_stream`: every request of a list gives one image, the one `read` gives.

use std::pin::pin;

use futures_core::Stream;
use lamelle::{
    ByteSize, Engine, Image, Order, ReadRequest, ReadStream, Slide, StreamedRead, blocking,
};
use lamelle_testkit::slides::{TempDir, tiff_bytes};
use rstest::rstest;

const SIDE: u32 = 512;

fn window(x: i64, y: i64) -> ReadRequest {
    ReadRequest::builder()
        .level(0)
        .location(x, y)
        .size(48, 48)
        .build()
}

/// A level the slide does not have.
fn wrong() -> ReadRequest {
    ReadRequest::builder()
        .level(9)
        .location(0, 0)
        .size(48, 48)
        .build()
}

/// Windows that overlap, out of order, past the edges, twice, and two that fail.
fn list() -> Vec<ReadRequest> {
    let mut list: Vec<ReadRequest> = (0..200)
        .map(|n| window(n * 37 % 540 - 20, n * 91 % 530 - 10))
        .collect();
    list.insert(60, wrong());
    list.insert(120, wrong());
    list.insert(121, list[3]);
    list
}

fn engine(threads: usize) -> Engine {
    // a cache of a few tiles: they leave it during the stream
    Engine::builder()
        .threads(threads)
        .tile_cache(ByteSize::kib(256))
        .build()
        .unwrap()
}

/// A slide of 64 x 64 tiles.
fn slide_file(dir: &TempDir) -> std::path::PathBuf {
    let path = dir.0.join("slide.tif");
    std::fs::write(&path, tiff_bytes(SIDE, SIDE, 64)).unwrap();
    path
}

async fn all(mut reads: ReadStream) -> Vec<StreamedRead> {
    let mut out = Vec::new();
    while let Some(read) = reads.next().await {
        out.push(read);
    }
    assert!(reads.next().await.is_none(), "it stays at its end");
    out
}

/// Every request is there once, with the pixels or the error of its own `read`; in order when asked.
fn check(got: &[StreamedRead], list: &[ReadRequest], alone: &blocking::Slide, order: Order) {
    let places: Vec<usize> = got.iter().map(|read| read.index).collect();
    let mut sorted = places.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, (0..list.len()).collect::<Vec<_>>());
    if order == Order::Ordered {
        assert_eq!(places, sorted);
    }
    for read in got {
        assert_eq!(read.request, list[read.index]);
        match (&read.image, alone.read(read.request)) {
            (Ok(image), Ok(expected)) => assert_eq!(*image, expected, "{}", read.index),
            (Err(error), Err(expected)) => assert_eq!(error.to_string(), expected.to_string()),
            (image, expected) => panic!("{}: {image:?}, not {expected:?}", read.index),
        }
    }
}

#[rstest]
#[tokio::test]
async fn each_request_gives_one_image(
    #[values(1, 4)] threads: usize,
    #[values(Order::Unordered, Order::Ordered)] order: Order,
) -> lamelle::Result<()> {
    let dir = TempDir::new("read-stream");
    let path = slide_file(&dir);
    let alone = engine(2).open_blocking(&path)?;
    let engine = engine(threads);
    let slide = engine.open(&path).await?;
    let got = all(slide.read_stream(list(), order)).await;
    check(&got, &list(), &alone, order);
    let blocking = engine.open_blocking(&path)?;
    let mut reads = blocking.read_stream(list(), order);
    assert_eq!(reads.len(), list().len());
    let got: Vec<StreamedRead> = reads.by_ref().collect();
    assert_eq!(reads.len(), 0);
    check(&got, &list(), &alone, order);
    Ok(())
}

/// Windows over more tiles than a stream tells apart (more than 256), among small ones.
#[rstest]
#[tokio::test]
async fn large_windows_are_read_among_small_ones(
    #[values(Order::Unordered, Order::Ordered)] order: Order,
) -> lamelle::Result<()> {
    let dir = TempDir::new("read-stream-large");
    let path = dir.0.join("slide.tif");
    // 32 x 32 tiles, of which a large window meets 21 x 21 at least
    std::fs::write(&path, tiff_bytes(SIDE, SIDE, 16)).unwrap();
    let list: Vec<ReadRequest> = (0..40)
        .map(|n| match n % 4 {
            0 => ReadRequest::builder()
                .level(0)
                .location(n * 4, n * 3)
                .size(336, 336)
                .build(),
            _ => window(n * 11, n * 7),
        })
        .collect();
    let alone = engine(2).open_blocking(&path)?;
    let slide = engine(2).open(&path).await?;
    let got = all(slide.read_stream(list.clone(), order)).await;
    check(&got, &list, &alone, order);
    Ok(())
}

/// The loop may read the slide its images come from, on an engine of one thread.
#[tokio::test]
async fn the_loop_may_read_the_same_slide() -> lamelle::Result<()> {
    let dir = TempDir::new("read-stream-loop");
    let slide = engine(1).open(&slide_file(&dir)).await?;
    let mut reads = slide.read_stream((0..100).map(|n| window(n * 4, n)), Order::Unordered);
    let whole = async {
        while let Some(read) = reads.next().await {
            assert_eq!(read.image?, slide.read(read.request).await?);
        }
        Ok(())
    };
    let limit = std::time::Duration::from_secs(20);
    tokio::time::timeout(limit, whole).await.expect("it hangs")
}

#[tokio::test]
async fn an_empty_list_gives_nothing() -> lamelle::Result<()> {
    let dir = TempDir::new("read-stream-empty");
    let slide = engine(1).open(&slide_file(&dir)).await?;
    for order in [Order::Unordered, Order::Ordered] {
        assert!(all(slide.read_stream([], order)).await.is_empty());
    }
    let only_errors = all(slide.read_stream([wrong(); 3], Order::Ordered)).await;
    assert_eq!(only_errors.len(), 3);
    assert!(only_errors.iter().all(|read| read.image.is_err()));
    Ok(())
}

/// Two streams of one slide and one of another, each on a task of its own, on one thread.
#[tokio::test]
async fn streams_read_at_once() -> lamelle::Result<()> {
    let dir = TempDir::new("read-stream-two");
    let path = slide_file(&dir);
    let alone = engine(2).open_blocking(&path)?;
    let engine = engine(1);
    let slides = [engine.open(&path).await?, engine.open(&path).await?];
    let streams = [
        (&slides[0], Order::Ordered),
        (&slides[0], Order::Unordered),
        (&slides[1], Order::Unordered),
    ]
    .map(|(slide, order)| (tokio::spawn(all(slide.read_stream(list(), order))), order));
    drop(slides);
    for (task, order) in streams {
        check(&task.await.unwrap(), &list(), &alone, order);
    }
    Ok(())
}

/// A stream dropped midway leaves nothing open: its slide closes, and others read the same windows.
#[tokio::test]
async fn a_dropped_stream_holds_nothing() -> lamelle::Result<()> {
    let dir = TempDir::new("read-stream-drop");
    let path = slide_file(&dir);
    let engine = engine(2);
    for order in [Order::Unordered, Order::Ordered] {
        for taken in [0, 1, 20] {
            let slide = engine.open(&path).await?;
            let mut reads = slide.read_stream(list(), order);
            for _ in 0..taken {
                assert!(reads.next().await.is_some());
            }
            drop((reads, slide));
            lamelle_testkit::faults::wait_for(
                std::time::Duration::from_secs(20),
                "the slide is still open",
                || engine.stats().pinned_slide_ids == 0 && engine.stats().pool.reads == 0,
            );
        }
    }
    let slide = engine.open(&path).await?;
    let read: Vec<Image> =
        all(slide.read_stream((0..64).map(|n| window(n * 8, 0)), Order::Ordered))
            .await
            .into_iter()
            .map(|read| read.image)
            .collect::<lamelle::Result<_>>()?;
    assert_eq!(read.len(), 64);
    Ok(())
}

/// It is a `Stream` of a known length, it moves to other threads, and it outlives its slide.
#[tokio::test]
async fn it_is_a_stream() -> lamelle::Result<()> {
    fn is_stream<S: Stream<Item = StreamedRead> + Send + Unpin + 'static>(stream: S) -> S {
        stream
    }
    let dir = TempDir::new("read-stream-trait");
    let slide: Slide = engine(2).open(&slide_file(&dir)).await?;
    let mut reads = is_stream(slide.read_stream(list(), Order::default()));
    drop(slide);
    let mut left = list().len();
    loop {
        assert_eq!(reads.size_hint(), (left, Some(left)));
        let next = std::future::poll_fn(|cx| pin!(&mut reads).poll_next(cx)).await;
        if next.is_none() {
            break;
        }
        left -= 1;
    }
    assert_eq!(left, 0);
    Ok(())
}
