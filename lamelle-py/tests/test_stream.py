"""Delivery, backpressure and cancellation for Slide's multi-read methods."""

import asyncio
from contextlib import closing
from pathlib import Path
from threading import Event

import numpy as np
import pytest

import lamelle
from lamelle import _stream


GOOD = dict(level=0, location=(7, 8), size=16)
OTHER = dict(level=1, location_level0=(10, 20), size=(8, 4), pixel_format="rgba")
BAD = dict(GOOD, level=999)


def test_batch_and_streams(grid: Path) -> None:
    with lamelle.open(grid) as slide:
        assert slide.read_batch([]) == []
        for method in (slide.read_stream, slide.read_stream_unordered):
            empty = method([])
            assert list(empty) == list(empty) == []
        requests = [OTHER, GOOD, OTHER]
        for result, request in zip(slide.read_batch(iter(requests)), requests, strict=True):
            np.testing.assert_array_equal(result, slide.read(**request))
        with pytest.raises(IndexError):
            slide.read_batch([GOOD, BAD, {}])

        requests = [GOOD, BAD, GOOD, OTHER, {}, GOOD]
        indexed = sorted(slide.read_stream_unordered(requests), key=lambda pair: pair[0])
        assert [i for i, _ in indexed] == list(range(len(requests)))
        for results in (list(slide.read_stream(requests)), [r for _, r in indexed]):
            assert isinstance(results[1], IndexError)
            assert isinstance(results[4], TypeError)
            for i in (0, 2, 3, 5):
                np.testing.assert_array_equal(results[i], slide.read(**requests[i]))


@pytest.mark.parametrize("unordered", [False, True])
@pytest.mark.parametrize("depth, budget, ahead", [(3, 4096, 2), (8, 768, 0), (0, 0, 0)])
def test_infinite_source(grid: Path, unordered, depth, budget, ahead) -> None:
    pulled = 0

    def requests():
        nonlocal pulled
        while True:
            pulled += 1
            yield GOOD

    with lamelle.open(grid) as slide:
        method = slide.read_stream_unordered if unordered else slide.read_stream
        stream = method(requests(), max_in_flight=depth, max_output_bytes=budget)
        assert pulled == 0
        with closing(stream):
            for n in range(1, 4):
                next(stream)
                assert pulled == n + ahead
        assert list(stream) == []
        assert pulled == 3 + ahead


def test_async(grid: Path) -> None:
    async def run(slide):
        assert await slide.read_batch_async([]) == []
        with pytest.raises(IndexError):
            await slide.read_batch_async([BAD, {}])
        (expected,) = await slide.read_batch_async([GOOD])
        requests = [GOOD, BAD, GOOD]
        ordered = [item async for item in slide.read_stream_async(requests)]
        indexed = [item async for item in slide.read_stream_unordered_async(requests)]
        assert sorted(i for i, _ in indexed) == [0, 1, 2]
        for results in (ordered, dict(indexed)):
            np.testing.assert_array_equal(results[0], expected)
            assert isinstance(results[1], IndexError)
            np.testing.assert_array_equal(results[2], expected)

    with lamelle.open(grid) as slide:
        asyncio.run(run(slide))


class Blocked:
    """Control completion independently of filesystem and engine timing."""

    def __init__(self):
        self.started = Event()
        self.cancelled = Event()

    def _stream_read(self, cancelled, *, size):
        if size == 2:
            assert self.started.wait(5)
            return size
        self.started.set()
        for _ in range(500):
            if cancelled():
                self.cancelled.set()
                return size
            self.cancelled.wait(0.01)
        raise AssertionError("read was not cancelled")


def test_ready_passes_blocked_and_close_cancels() -> None:
    slide = Blocked()
    with closing(_stream.read_stream_unordered(slide, [{"size": 1}, {"size": 2}])) as stream:
        assert next(stream) == (1, 2)
    assert slide.cancelled.wait(5)


def test_byte_limit_stages_one_descriptor_without_starting_it() -> None:
    slide = Blocked()
    pulled = []

    def requests():
        for size in (2, 1, 2):
            pulled.append(size)
            yield {"size": size}

    # The first read fits (12 bytes); the second would need three more.
    slide.started.set()
    with closing(_stream.read_stream(slide, requests(), max_output_bytes=14)) as stream:
        assert next(stream) == 2
        assert pulled == [2, 1]


def test_cancel_ordered_consumer() -> None:
    async def run():
        slide = Blocked()
        stream = _stream.read_stream_async(slide, [{"size": 1}, {"size": 2}])
        task = asyncio.create_task(anext(stream))
        assert await asyncio.to_thread(slide.started.wait, 5)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert await asyncio.to_thread(slide.cancelled.wait, 5)
        assert await anext(stream, None) is None

    asyncio.run(run())
