use std::cell::Cell;

use lamelle::{ByteSize, Engine, Error, Image, ReadRequest, Result, StreamOptions};
use lamelle_testkit::slides::{TempDir, tiff_bytes};

fn request(level: usize, x: i64) -> ReadRequest {
    ReadRequest::builder()
        .level(level)
        .location(x, 0)
        .size(8, 8)
        .build()
}

fn fixture(dir: &TempDir) -> std::path::PathBuf {
    let path = dir.0.join("slide.tif");
    std::fs::write(&path, tiff_bytes(64, 64, 16)).unwrap();
    path
}

#[tokio::test]
async fn batches_and_streams_match_individual_reads() -> Result<()> {
    let dir = TempDir::new("batch");
    let path = fixture(&dir);
    let engine = Engine::builder().threads(2).build()?;
    let slide = engine.open(&path).await?;
    let sync = engine.open_blocking(&path)?;
    let a = request(0, 0);
    let b = request(0, 32);
    let requests = [a, b, a];
    let expected = requests
        .into_iter()
        .map(|r| sync.read(r))
        .collect::<Result<Vec<_>>>()?;
    let tiny = StreamOptions::builder()
        .max_in_flight(0)
        .max_output_bytes(ByteSize::bytes(0))
        .build();
    assert_eq!(tiny.max_in_flight(), 1);
    assert_eq!(tiny.max_output_bytes(), ByteSize::bytes(1));
    assert_eq!(StreamOptions::default().max_in_flight(), 8);
    assert_eq!(
        StreamOptions::default().max_output_bytes(),
        ByteSize::mib(64)
    );
    assert!(slide.read_batch([]).await?.is_empty());
    assert!(sync.read_batch([])?.is_empty());
    assert_eq!(slide.read_batch_with(requests, tiny).await?, expected);
    assert_eq!(sync.read_batch_with(requests, tiny)?, expected);
    assert_eq!(
        sync.read_stream_with(requests, tiny)
            .collect::<Result<Vec<_>>>()?,
        expected
    );
    let mut stream = slide.read_stream_with(requests, tiny);
    drop(slide);
    for image in expected {
        assert_eq!(stream.next().await.unwrap()?, image);
    }
    assert!(stream.next().await.is_none());
    assert!(stream.next().await.is_none());
    Ok(())
}

fn check_results(
    results: impl IntoIterator<Item = (usize, Result<Image>)>,
    expected: &[Result<Image>],
) -> Result<()> {
    let mut seen = [false; 4];
    for (index, result) in results {
        assert!(!seen[index], "duplicate index {index}");
        seen[index] = true;
        match &expected[index] {
            Ok(image) => assert_eq!(&result?, image),
            Err(Error::InvalidRequest(_)) => {
                assert!(matches!(result, Err(Error::InvalidRequest(_))))
            }
            Err(error) => panic!("unexpected single-read error: {error}"),
        }
    }
    assert_eq!(seen, [true; 4]);
    Ok(())
}

#[tokio::test]
async fn errors_keep_their_positions_and_do_not_end_streams() -> Result<()> {
    let dir = TempDir::new("stream-errors");
    let path = fixture(&dir);
    let engine = Engine::builder().threads(2).build()?;
    let slide = engine.open(&path).await?;
    let sync = engine.open_blocking(&path)?;
    let a = request(0, 0);
    let b = request(0, 32);
    let requests = [a, request(99, 0), b, a];
    let expected = requests.map(|request| sync.read(request));
    assert!(matches!(
        slide.read_batch(requests).await,
        Err(Error::InvalidRequest(_))
    ));
    assert!(matches!(
        sync.read_batch(requests),
        Err(Error::InvalidRequest(_))
    ));
    check_results(sync.read_stream(requests).enumerate(), &expected)?;
    check_results(sync.read_stream_unordered(requests), &expected)?;
    let mut ordered = slide.read_stream(requests);
    let mut results = Vec::new();
    while let Some(result) = ordered.next().await {
        results.push(result);
    }
    check_results(results.into_iter().enumerate(), &expected)?;
    let mut ready = slide.read_stream_unordered(requests);
    let mut results = Vec::new();
    while let Some(item) = ready.next().await {
        results.push(item);
    }
    check_results(results, &expected)?;
    assert!(ready.next().await.is_none());
    Ok(())
}

#[tokio::test]
async fn stalled_consumer_stops_pulling_infinite_input() -> Result<()> {
    let dir = TempDir::new("lazy");
    let path = fixture(&dir);
    let engine = Engine::builder().threads(1).build()?;
    let slide = engine.open(&path).await?;
    let sync = engine.open_blocking(&path)?;
    let a = request(0, 0);
    let expected = sync.read(a)?;
    let pulls = Cell::new(0);
    let input = || {
        std::iter::repeat(a).inspect(|_| {
            pulls.set(pulls.get() + 1);
            assert!(pulls.get() <= 6, "unbounded read-ahead");
        })
    };
    let options = StreamOptions::builder().max_in_flight(2).build();
    let mut stream = slide.read_stream_unordered_with(input(), options);
    assert_eq!(pulls.get(), 0);
    for _ in 0..3 {
        assert_eq!(stream.next().await.unwrap().1?, expected);
        let before = pulls.get();
        tokio::task::yield_now().await;
        assert_eq!(pulls.get(), before);
    }
    drop(stream);
    pulls.set(0);
    let iter = sync.read_stream_unordered_with(input(), options);
    drop(sync);
    assert_eq!(pulls.get(), 0);
    assert_eq!(
        iter.take(3)
            .map(|(_, r)| r)
            .collect::<Result<Vec<_>>>()?
            .len(),
        3
    );
    assert!(slide.read_stream([]).next().await.is_none());
    assert_eq!(slide.read_stream([a]).next().await.unwrap()?, expected);
    Ok(())
}
