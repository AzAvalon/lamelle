"""OME-Zarr 0.5 images: a directory, and a codec under a name of the caller's."""

import gzip
import json
from pathlib import Path

import numpy as np
import pytest
from conftest import expected

import lamelle

SIDE, CHUNK = 100, 64
FILL = 40


@pytest.fixture
def image(tmp_path: Path) -> Path:
    """A level of 100 x 100 in gzip chunks of 64 x 64 whose codec has a name of its own; the last
    chunk is not stored."""
    root = tmp_path / "s.zarr"
    axes = [
        {"name": "y", "type": "space", "unit": "micrometer"},
        {"name": "x", "type": "space", "unit": "micrometer"},
        {"name": "c", "type": "channel"},
    ]
    scale = [{"type": "scale", "scale": [0.5, 0.5, 1.0]}]
    multiscale = {"axes": axes, "datasets": [{"path": "0", "coordinateTransformations": scale}]}
    group = {
        "zarr_format": 3,
        "node_type": "group",
        "attributes": {"ome": {"version": "0.5", "multiscales": [multiscale]}},
    }
    array = {
        "zarr_format": 3,
        "node_type": "array",
        "shape": [SIDE, SIDE, 3],
        "data_type": "uint8",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [CHUNK, CHUNK, 3]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": FILL,
        "codecs": [{"name": "bytes"}, {"name": "example.gzip", "configuration": {"level": 5}}],
    }
    for row, col in [(0, 0), (0, 1), (1, 0)]:
        file = root / "0" / "c" / str(row) / str(col) / "0"
        file.parent.mkdir(parents=True)
        file.write_bytes(gzip.compress(expected(col * CHUNK, row * CHUNK, CHUNK, CHUNK).tobytes()))
    (root / "zarr.json").write_text(json.dumps(group))
    (root / "0" / "zarr.json").write_text(json.dumps(array))
    return root


def test_a_codec_under_a_name_of_the_callers(image: Path) -> None:
    with pytest.raises(lamelle.UnsupportedError, match=r'"example\.gzip".*`zarr_codecs` in Python'):
        lamelle.open(image)
    engine = lamelle.Engine(zarr_codecs={"example.gzip": "gzip"})
    assert engine.config()["zarr_codecs"] == {"example.gzip": "gzip"}
    want = expected(0, 0, SIDE, SIDE)
    want[CHUNK:, CHUNK:] = FILL
    for location in (image, str(image / "zarr.json")):
        with engine.open(location) as s:
            assert (s.info.container, s.info.mpp) == ("Zarr", (0.5, 0.5))
            np.testing.assert_array_equal(s.read(level=0, location=(0, 0), size=SIDE), want)


def test_a_codec_lamelle_does_not_have() -> None:
    assert lamelle.Engine().config()["zarr_codecs"] == {}
    with pytest.raises(ValueError, match='zarr_codecs: "blosc" is not a Zarr codec .*: jpeg, png, webp'):
        lamelle.Engine(zarr_codecs={"example.blosc": "blosc"})  # type: ignore[dict-item]
    with pytest.raises(ValueError, match='the Zarr codec "bytes" already has a meaning'):
        lamelle.Engine(zarr_codecs={"bytes": "gzip"})
    with pytest.raises(TypeError):
        lamelle.Engine(zarr_codecs={"example.webp": 3})  # type: ignore[dict-item]
