"""The library's events in Python's `logging`, under the `lamelle` logger."""

import logging
import threading
from pathlib import Path

import pytest

import lamelle


def test_events_reach_logging(grid: Path, caplog: pytest.LogCaptureFixture) -> None:
    with caplog.at_level(logging.DEBUG, logger="lamelle"):
        lamelle.Engine().open(grid)
    opened = [r for r in caplog.records if "slide opened" in r.getMessage()]
    assert opened, caplog.records
    record = opened[0]
    assert record.name.startswith("lamelle.")
    assert record.levelno == logging.DEBUG
    assert record.getMessage().startswith(f"{grid}: slide opened, ")


def test_silent_above_the_level(grid: Path, caplog: pytest.LogCaptureFixture) -> None:
    with caplog.at_level(logging.INFO, logger="lamelle"):
        lamelle.Engine().open(grid)
    assert not [r for r in caplog.records if r.name.startswith("lamelle")]


def test_events_from_other_threads(grid: Path, caplog: pytest.LogCaptureFixture) -> None:
    engine = lamelle.Engine()
    with caplog.at_level(logging.DEBUG, logger="lamelle"):
        worker = threading.Thread(target=engine.open, args=(grid,))
        worker.start()
        worker.join()
    # sent from the worker, or from the engine's local-I/O thread it waits on: not this one
    opened = [r for r in caplog.records if "slide opened" in r.getMessage()]
    assert opened, caplog.records
    assert all(r.thread != threading.get_ident() for r in opened), caplog.records


def test_a_level_lowered_after_import_applies_at_the_next_open(
    grid: Path, caplog: pytest.LogCaptureFixture
) -> None:
    engine = lamelle.Engine()
    with caplog.at_level(logging.WARNING, logger="lamelle"):
        engine.open(grid)
    with caplog.at_level(logging.DEBUG, logger="lamelle"):
        engine.open(grid)
    assert [r for r in caplog.records if "slide opened" in r.getMessage()]
