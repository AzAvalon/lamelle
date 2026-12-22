"""The calls that wait for a lock of the library release the GIL: the thread that holds the lock may
be handing a record to `logging`, which needs the GIL."""

import subprocess
import sys
from pathlib import Path

import pytest

# A thread hands a record to `logging` while it holds a lock of the library, and `call` waits for
# that lock. The handler sleeps, so the GIL is free and `call` starts while the lock is held.
SCRIPT = """
import faulthandler, http.server, logging, pathlib, re, socketserver, sys, threading, time
import lamelle

# a process that hangs says where each of its threads waits
faulthandler.dump_traceback_later(25, exit=True)

class Ranges(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args): pass
    def do_HEAD(self): self.answer(False)
    def do_GET(self): self.answer(True)
    def answer(self, body):
        data = root.joinpath(self.path.rsplit("/", 1)[1]).read_bytes()
        asked = re.fullmatch(r"bytes=(\\d+)-(\\d+)", self.headers.get("Range") or "")
        first, last = (int(asked[1]), min(int(asked[2]), len(data) - 1)) if asked else (0, len(data) - 1)
        self.send_response(206 if asked else 200)
        if asked: self.send_header("Content-Range", f"bytes {first}-{last}/{len(data)}")
        self.send_header("Content-Length", str(last + 1 - first))
        self.send_header("ETag", '"1"')
        self.end_headers()
        if body: self.wfile.write(data[first:last + 1])

class Server(http.server.ThreadingHTTPServer):
    # not HTTPServer's, which looks up the name of the host: half a minute on some Macs
    server_bind = socketserver.TCPServer.server_bind

class Slow(logging.Handler):
    def emit(self, record):
        if WAITED in record.getMessage():
            logged.set()
            time.sleep(1)

root, cache, WAITED, before, call = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), *sys.argv[3:]
logged = threading.Event()
logging.getLogger("lamelle").addHandler(Slow())
logging.getLogger("lamelle").setLevel(logging.DEBUG)
server = Server(("127.0.0.1", 0), Ranges)
threading.Thread(target=server.serve_forever, daemon=True).start()
url = f"http://127.0.0.1:{server.server_address[1]}/"
engine = lamelle.Engine(store=lamelle.StoreOptions(disk_cache=lamelle.DiskCache(directory=cache)))
exec(before)
other = threading.Thread(target=engine.open, args=(url + "b.tif",))
other.start()
assert logged.wait(20), "no such record"
exec(call)
other.join()
print("done")
"""

# the engine's first remote open logs while it makes the store
RUNTIME = "I/O runtime started"
# an object whose copy on disk cannot be made is logged while the list of copies is locked
NO_COPY = "cannot create"
OPEN_THEN_NO_CACHE = """
import resource
slide = engine.open(url + "a.tif")
# no file of this process may grow past 1000 bytes
resource.setrlimit(resource.RLIMIT_FSIZE, (1000, resource.RLIM_INFINITY))
"""


@pytest.mark.parametrize(
    ("waited", "before", "call"),
    [
        (RUNTIME, "", "engine.stats()"),
        (RUNTIME, "", "engine.config()"),
        (RUNTIME, "", "repr(engine)"),
        (RUNTIME, "", "engine.clear()"),
        (NO_COPY, OPEN_THEN_NO_CACHE, "slide.close()"),
        (NO_COPY, OPEN_THEN_NO_CACHE, "del slide"),
        (NO_COPY, OPEN_THEN_NO_CACHE + "slide.__enter__()", "slide.__exit__(None, None, None)"),
        (
            NO_COPY,
            OPEN_THEN_NO_CACHE + "dz = lamelle.DeepZoom(slide, tile_size=254)\ndel slide",
            "del dz",
        ),
    ],
)
@pytest.mark.skipif(sys.platform == "win32", reason="no resource module")
def test_a_call_does_not_hold_the_gil_while_another_thread_logs(
    grid: Path, tmp_path: Path, waited: str, before: str, call: str
) -> None:
    for name in ("a.tif", "b.tif"):
        (tmp_path / name).write_bytes(grid.read_bytes())
    cache = tmp_path / "cache"
    cache.mkdir()
    args = [sys.executable, "-c", SCRIPT, str(tmp_path), str(cache), waited, before, call]
    done = subprocess.run(args, capture_output=True, text=True, timeout=60, check=False)
    assert done.stdout == "done\n", f"{call} failed, or waits for a thread that waits for the GIL:\n{done.stderr}"
