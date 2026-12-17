"""Bounded delivery over the engine's GIL-free, cancellable read futures."""

import asyncio
import concurrent.futures as futures
import operator
from contextlib import aclosing, closing
from threading import Event


def _prepare(request):
    # Snapshot iterators that reuse a dictionary. Normalize integer-like sizes
    # once so the engine sees exactly the dimensions charged to the window.
    try:
        args = dict(request)
        if "size" not in args:
            # Let the native signature report missing required arguments.
            return args, 0
        size = args["size"]
        if isinstance(size, tuple):
            w, h = map(operator.index, size)
            args["size"] = (w, h)
        else:
            w = h = args["size"] = operator.index(size)
        channels = {"rgb": 3, "gray": 1, "rgba": 4, "bgra": 4}
        cost = max(w, 0) * max(h, 0) * channels.get(args.get("pixel_format", "rgb"), 4)
        return args, cost
    except Exception as error:
        return error.with_traceback(None), 0


def _read(slide, cancelled, args):
    if isinstance(args, Exception):
        return args
    try:
        return slide._stream_read(cancelled, **args)
    except Exception as error:
        # An outcome must not keep the worker's stack and other reads alive.
        return error.with_traceback(None)


class _Window:
    def __init__(self, slide, requests, *, max_in_flight=8, max_output_bytes=64 << 20):
        self.slide = slide
        self.source = enumerate(requests)
        self.limit = max(1, operator.index(max_in_flight))
        self.room = max(1, operator.index(max_output_bytes))
        self.pending = {}
        self.staged = None
        self.cancelled = Event()
        self.pool = futures.ThreadPoolExecutor(max_workers=self.limit)

    def fill(self, *, asynchronous=False):
        while len(self.pending) < self.limit and self.room > 0:
            if self.staged is None:
                item = next(self.source, None)
                if item is None:
                    break
                index, request = item
                self.staged = index, *_prepare(request)
            index, args, cost = self.staged
            if self.pending and cost > self.room:
                break
            self.staged = None
            future = self.pool.submit(_read, self.slide, self.cancelled.is_set, args)
            key = asyncio.wrap_future(future) if asynchronous else future
            self.pending[key] = index, cost
            self.room -= cost
        return bool(self.pending)

    def take(self, future, unordered):
        index, cost = self.pending.pop(future)
        self.room += cost
        result = future.result()
        return (index, result) if unordered else result

    def close(self):
        self.cancelled.set()
        self.pool.shutdown(wait=False, cancel_futures=True)
        self.pending.clear()


def _stream(slide, requests, unordered, options):
    with closing(_Window(slide, requests, **options)) as window:
        while window.fill():
            if unordered:
                future = next(futures.as_completed(window.pending))
            else:
                future = next(iter(window.pending))
            yield window.take(future, unordered)
            del future


async def _async_stream(slide, requests, unordered, options):
    with closing(_Window(slide, requests, **options)) as window:
        while window.fill(asynchronous=True):
            if unordered:
                ready = await asyncio.wait(window.pending, return_when=asyncio.FIRST_COMPLETED)
                future = ready[0].pop()
                del ready
            else:
                future = next(iter(window.pending))
                await future
            yield window.take(future, unordered)
            del future


def read_stream(self, requests, **options):
    """Yield arrays or individual exceptions in request order. Call close() to stop."""
    return _stream(self, requests, False, options)


def read_stream_unordered(self, requests, **options):
    """Yield (input index, array or exception) as ready. Call close() to stop."""
    return _stream(self, requests, True, options)


def read_stream_async(self, requests, **options):
    """Async iterator like read_stream. Await aclose() to stop."""
    return _async_stream(self, requests, False, options)


def read_stream_unordered_async(self, requests, **options):
    """Async iterator like read_stream_unordered. Await aclose() to stop."""
    return _async_stream(self, requests, True, options)


def read_batch(self, requests, **options):
    """Collect finite input in order, raising the first error in input order."""
    results = []
    with closing(read_stream(self, requests, **options)) as stream:
        for result in stream:
            if isinstance(result, Exception):
                results.clear()
                raise result
            results.append(result)
    return results


async def read_batch_async(self, requests, **options):
    """Await an ordered batch, raising the first error in input order."""
    results = []
    async with aclosing(read_stream_async(self, requests, **options)) as stream:
        async for result in stream:
            if isinstance(result, Exception):
                results.clear()
                raise result
            results.append(result)
    return results
