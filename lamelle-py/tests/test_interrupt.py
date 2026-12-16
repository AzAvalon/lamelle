"""Ctrl-C interrupts a call that waits: an open of a server that never answers."""

import signal
import socket
import sys
import threading
import time

import pytest

import lamelle


@pytest.mark.skipif(sys.platform == "win32", reason="SIGINT from a thread")
def test_ctrl_c_interrupts_a_waiting_open() -> None:
    server = socket.socket()
    server.bind(("127.0.0.1", 0))
    server.listen()
    held = []
    threading.Thread(target=lambda: held.append(server.accept()), daemon=True).start()
    url = f"http://127.0.0.1:{server.getsockname()[1]}/slide.svs"
    engine = lamelle.Engine(store=lamelle.StoreOptions(request_timeout=30, retries=0))
    timer = threading.Timer(0.3, signal.raise_signal, (signal.SIGINT,))
    timer.start()
    start = time.monotonic()
    with pytest.raises(KeyboardInterrupt):
        engine.open(url)
    assert time.monotonic() - start < 5
    server.close()
