"""The import-time CPU check of the x86-64-v3 wheels (lamelle/_cpu.py)."""

import pytest

from lamelle import _cpu

HASWELL = "processor\t: 0\nflags\t\t: fpu sse4_2 avx avx2 bmi1 bmi2 f16c fma abm movbe xsave\n"
SANDY_BRIDGE = "processor\t: 0\nflags\t\t: fpu sse4_2 avx xsave\n"


def test_linux_flags():
    assert _cpu.missing_linux(HASWELL) == []
    assert _cpu.missing_linux(SANDY_BRIDGE) == ["abm", "avx2", "bmi1", "bmi2", "f16c", "fma", "movbe"]
    # no flags line (another architecture): nothing known missing
    assert _cpu.missing_linux("processor\t: 0\n") == []


def test_check_refuses_an_old_cpu(monkeypatch):
    monkeypatch.setattr(_cpu, "X86_64_V3", True)
    monkeypatch.setattr(_cpu.platform, "machine", lambda: "x86_64")
    monkeypatch.setattr(_cpu, "missing", lambda: ["avx2"])
    with pytest.raises(ImportError, match="x86-64-v3.*avx2"):
        _cpu.check()


def test_check_passes_a_source_build(monkeypatch):
    monkeypatch.setattr(_cpu, "X86_64_V3", False)
    monkeypatch.setattr(_cpu, "missing", lambda: ["avx2"])
    _cpu.check()
