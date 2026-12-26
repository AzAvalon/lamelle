"""``Slide.read_stream``: every request of a list gives one image, the one ``read`` gives."""

import gc
import signal
import sys
import threading
import time
import weakref
from pathlib import Path

import numpy as np
import pytest

import conftest
import lamelle
from conftest import expected
from lamelle import ReadRequest

SPOTS = [(x * 37 % 900, x * 91 % 600) for x in range(150)]
LIST = [ReadRequest(level=0, location=at, size=48) for at in SPOTS]


@pytest.mark.parametrize("order", ["unordered", "ordered"])
def test_each_request_gives_one_image(grid: Path, order: str) -> None:
    s = lamelle.open(grid)
    requests = LIST[:]
    requests[60] = ReadRequest(level=9, location=(0, 0), size=8)
    seen = []
    for read in s.read_stream(iter(requests), order):  # type: ignore[arg-type]
        seen.append(read.index)
        assert read.request is requests[read.index]
        if read.index == 60:
            assert isinstance(read.error, IndexError)
            with pytest.raises(IndexError, match="level"):
                read.image
            continue
        assert read.error is None
        np.testing.assert_array_equal(read.image, expected(*SPOTS[read.index], 48, 48))
    assert sorted(seen) == list(range(len(requests)))
    if order == "ordered":
        assert seen == sorted(seen)


def test_the_loop_may_read_the_same_slide(grid: Path) -> None:
    s = lamelle.Engine(threads=1).open(grid)
    for read in s.read_stream(LIST[:30]):
        again = s.read(level=0, location=SPOTS[read.index], size=48)
        np.testing.assert_array_equal(read.image, again)


def test_a_loop_ended_by_an_error_is_freed(grid: Path) -> None:
    """The error's traceback holds the frame of the loop, whose `read` holds the error."""

    class Local:
        pass

    refs = []

    def loop() -> None:
        local = Local()
        refs.append(weakref.ref(local))
        for read in lamelle.open(grid).read_stream([ReadRequest(level=9, location=(0, 0), size=8)]):
            read.image

    try:
        loop()
    except IndexError:
        pass
    else:
        pytest.fail("no error")
    gc.collect()
    assert refs[0]() is None


def test_a_request_takes_the_arguments_of_read(grid: Path) -> None:
    s = lamelle.open(grid)
    requests = [
        ReadRequest(level=1, location_level0=(100, 60), size=(30, 20), pixel_format="rgba"),
        ReadRequest(level=0, location=np.array([4, 5]), size=np.int64(9)),
    ]
    level0, plain = s.read_stream(requests, order="ordered")
    assert level0.image.shape == (20, 30, 4)
    np.testing.assert_array_equal(
        level0.image, s.read(level=1, location_level0=(100, 60), size=(30, 20), pixel_format="rgba")
    )
    np.testing.assert_array_equal(plain.image, expected(4, 5, 9, 9))
    first, second = requests
    assert (first.location, first.location_level0, first.pixel_format) == (None, (100, 60), "rgba")
    assert (second.level, second.size, second.location) == (0, (9, 9), (4, 5))
    assert (second.image, second.reduce) == (0, 0)
    same = ReadRequest(level=0, location=(4, 5), size=9)
    assert second == same and hash(second) == hash(same) and first != second
    assert repr(same) == (
        "ReadRequest(level=0, size=(9, 9), location=(4, 5), pixel_format='rgb', image=0, reduce=0)"
    )
    assert "error=None" in repr(plain)


def test_bad_arguments(grid: Path) -> None:
    s = lamelle.open(grid)
    with pytest.raises(ValueError, match="order"):
        s.read_stream(LIST, "sorted")  # type: ignore[arg-type]
    with pytest.raises(TypeError, match="ReadRequest"):
        s.read_stream([(0, 0)])  # type: ignore[list-item]
    with pytest.raises(TypeError):
        s.read_stream(3)  # type: ignore[arg-type]
    with pytest.raises(TypeError, match="exactly one"):
        ReadRequest(level=0, size=8)  # type: ignore[call-overload]
    with pytest.raises(IndexError, match="level"):
        ReadRequest(level=-1, location=(0, 0), size=8)
    with pytest.raises(ValueError, match="size"):
        ReadRequest(level=0, location=(0, 0), size=-8)
    with pytest.raises(ValueError, match="format"):
        ReadRequest(level=0, location=(0, 0), size=8, pixel_format="bgr")  # type: ignore[call-overload]
    s.close()
    with pytest.raises(ValueError, match="closed"):
        s.read_stream(LIST)


def test_a_stream_ends_once_and_close_ends_it(grid: Path) -> None:
    engine = lamelle.Engine(threads=2)
    s = engine.open(grid)
    assert list(s.read_stream([])) == []
    reads = s.read_stream(LIST)
    assert iter(reads) is reads
    assert len(list(reads)) == len(LIST)
    assert next(reads, None) is None
    reads = s.read_stream(LIST)
    next(reads)
    s.close()  # the stream has the slide still
    next(reads)
    reads.close()
    reads.close()
    assert next(reads, None) is None


def test_a_stream_of_a_url_releases_the_gil(server: tuple[str, list[str]]) -> None:
    """The server is a thread of this process: it answers only while the reads release the GIL."""
    s = lamelle.Engine().open(server[0])
    for read in s.read_stream(LIST):
        np.testing.assert_array_equal(read.image, expected(*SPOTS[read.index], 48, 48))


def test_close_ends_a_next_that_waits(
    server: tuple[str, list[str]], monkeypatch: pytest.MonkeyPatch
) -> None:
    engine = lamelle.Engine()
    s = engine.open(server[0])
    asked, answer, get = threading.Event(), threading.Event(), conftest._Ranges.do_GET

    def late(self: conftest._Ranges) -> None:
        asked.set()
        answer.wait(20)
        get(self)

    monkeypatch.setattr(conftest._Ranges, "do_GET", late)
    reads = s.read_stream(LIST)
    got: list[int] = []
    # the tiles that the open brought are read at once, the others wait for the server
    waiting = threading.Thread(target=lambda: got.extend(read.index for read in reads))
    waiting.start()
    try:
        assert asked.wait(20)
        time.sleep(0.5)  # every tile at hand is read: the thread waits
        assert waiting.is_alive()
        reads.close()
        waiting.join(5)
        assert not waiting.is_alive()
        assert len(got) < len(LIST)
        assert next(reads, None) is None
    finally:
        answer.set()
        waiting.join()


@pytest.mark.skipif(sys.platform == "win32", reason="SIGINT from a thread")
def test_ctrl_c_interrupts_a_stream_and_loses_no_image(
    server: tuple[str, list[str]], monkeypatch: pytest.MonkeyPatch
) -> None:
    s = lamelle.Engine().open(server[0])
    answer, get = threading.Event(), conftest._Ranges.do_GET

    def late(self: conftest._Ranges) -> None:
        answer.wait(20)
        get(self)

    monkeypatch.setattr(conftest._Ranges, "do_GET", late)
    reads = s.read_stream(LIST)
    seen = []
    threading.Timer(0.3, signal.raise_signal, (signal.SIGINT,)).start()
    start = time.monotonic()
    with pytest.raises(KeyboardInterrupt):
        for read in reads:
            seen.append(read.index)
    assert time.monotonic() - start < 5
    answer.set()
    seen += [read.index for read in reads]
    assert sorted(seen) == list(range(len(LIST)))


def test_one_thread_waits_at_a_time(grid: Path) -> None:
    """As a generator: a second thread gets a ValueError, and no image is lost nor given twice."""
    reads = lamelle.open(grid).read_stream(LIST * 20)
    seen: list[int] = []

    def take() -> None:
        while True:
            try:
                read = next(reads)
            except StopIteration:
                return
            except ValueError as e:
                assert "another thread" in str(e)
                continue
            seen.append(read.index)

    threads = [threading.Thread(target=take) for _ in range(4)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert sorted(seen) == list(range(len(LIST) * 20))
