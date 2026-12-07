"""Refuses, at import, an x86-64 CPU the native module cannot run on.

The x86-64 wheels are built for x86-64-v3 (AVX2, BMI2, FMA: Intel Haswell from 2013, AMD Zen
from 2017, every x86 cloud instance in use); publish.yml sets ``X86_64_V3`` in them. On an older
CPU, loading the native module would kill the process with an illegal instruction: this check
raises ``ImportError`` first. A build from source (``X86_64_V3`` left false) runs on any CPU.
"""

import platform
import sys

X86_64_V3 = False

# the CPU features of x86-64-v3 as Linux names them in /proc/cpuinfo (abm: LZCNT)
LINUX_FLAGS = frozenset({"avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "abm", "movbe"})

# IsProcessorFeaturePresent: PF_AVX2_INSTRUCTIONS_AVAILABLE
WINDOWS_AVX2 = 40


def missing_linux(cpuinfo: str) -> list[str]:
    """The x86-64-v3 features absent from the first ``flags`` line of /proc/cpuinfo."""
    for line in cpuinfo.splitlines():
        key, _, value = line.partition(":")
        if key.strip() == "flags":
            return sorted(LINUX_FLAGS - set(value.split()))
    return []


def missing() -> list[str]:
    """The x86-64-v3 features this CPU lacks; empty when they cannot be read."""
    if sys.platform == "linux":
        try:
            with open("/proc/cpuinfo", encoding="ascii", errors="replace") as f:
                return missing_linux(f.read())
        except OSError:
            return []
    if sys.platform == "win32":
        import ctypes

        if not ctypes.windll.kernel32.IsProcessorFeaturePresent(WINDOWS_AVX2):
            return ["avx2"]
    return []


def check() -> None:
    """Raises ``ImportError`` when this wheel needs x86-64-v3 and the CPU does not have it."""
    if not X86_64_V3 or platform.machine().lower() not in ("x86_64", "amd64"):
        return
    absent = missing()
    if absent:
        raise ImportError(
            "this lamelle wheel needs an x86-64-v3 CPU (Intel Haswell, AMD Zen or later); "
            f"this one lacks {', '.join(absent)}. "
            "Build lamelle for it from source: pip install --no-binary lamelle lamelle"
        )
