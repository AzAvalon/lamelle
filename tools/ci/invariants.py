#!/usr/bin/env python3
"""The invariant greps of lamelle (ARCHITECTURE.md, Invariants).

- I1: no `claim(`, `submit(` or `Sink` in the production code of `src/formats/`.
- I6: `static` only as `crates/lamelle-core/tests/statics.rs` allows (its `ALLOWED` table is
  the allow-list; that test checks the same with a word scan, this check runs without a build).
- I7: `set_len` on a buffer only in the disk tier's `pread`.
- I11: `target_arch`, `target_family` or `wasm` only in files named `browser.rs` or `native.rs`; a `#[cfg]` on a module
  declaration (the module is built or not, no logic branches on it) and test code are allowed.
- I12: `unsafe` only in the allow-listed modules, each block or function with a `SAFETY`
  comment in the comment block right above it; every crate of the workspace denies `unsafe_code`.
- Bindings: `lamelle-py` and `lamelle-wasm` do not enable `testing` or `fuzzing` on either crate.

Comments are not code: a word in a comment does not count. Test code (a `#[cfg(test)] mod
tests` block to the end of its file, inline `#[cfg(test)] mod x { .. }` blocks, files named
`tests.rs`, and the file of a module declared `#[cfg(test)] mod x;`) is skipped for I1, I7 and
I11.

Usage: tools/ci/invariants.py [repository root]. Exit 0 when every check holds, 1 otherwise.
"""

import re
import sys
import tomllib
from pathlib import Path

# I12: the modules that may hold `unsafe` (under crates/lamelle-core/src): the file map, the disk
# tier's reads and the call of a loop's AVX2 build once the CPU is checked
UNSAFE_ALLOWED = {
    "core/simd/native.rs",
    "local/native.rs",
    "store/adapter/disk/pread.rs",
}
# I7: `set_len` on a buffer, after a read wrote it
SET_LEN_ALLOWED = {
    "store/adapter/disk/pread.rs",
}
# I12: the crates whose root must deny `unsafe_code`
CRATE_ROOTS = [
    "crates/lamelle-core/src/lib.rs",
    "crates/lamelle/src/lib.rs",
    "crates/lamelle-testkit/src/lib.rs",
    "lamelle-py/src/lib.rs",
    "lamelle-wasm/src/lib.rs",
]
# known exceptions, each with its reason; remove the line when it is fixed
CRATE_ROOT_EXCEPTIONS: dict[str, str] = {}
# the bindings use the public API (and the hidden binding hooks) only: never the features that
# expose the core or the fuzz entry points
BINDINGS = ["lamelle-py/Cargo.toml", "lamelle-wasm/Cargo.toml"]
LIBRARIES = {"lamelle", "lamelle-core"}
PRIVATE_FEATURES = {"testing", "fuzzing"}

TEST_MOD = re.compile(r"^\s*#\[cfg\(test\)\]\s*\n\s*(pub(\(\w+\))?\s+)?mod tests\s*\{", re.M)
CFG_ATTR = re.compile(r"^\s*#\[cfg\(.*\)\]\s*$")
MOD_DECL = re.compile(r"\s*(pub(\(\w+\))?\s+)?mod \w+;")


# a `#[cfg(test)]` (or `all(test, ..)`) item: a module, a function, a constant, a `use`...
TEST_BLOCK = re.compile(
    r"^[ \t]*#\[cfg\((?:test|all\(test\b[^\]]*)\)\]\s*\n(?:[ \t]*#\[[^\n]*\]\s*\n)*",
    re.M,
)


def strip_test_blocks(text: str) -> str:
    """`text` without its test-only items (`#[cfg(test)]` on a module, a function, a constant,
    a `use`...): the attribute and the item to its `;` or the end of its braces, lines kept."""
    pos = 0
    while True:
        m = TEST_BLOCK.search(text, pos)
        if not m:
            return text
        depth, end, i = 0, len(text), m.end()
        while i < len(text):
            ch = text[i]
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    end = i + 1
                    break
            elif ch == ";" and depth == 0:
                end = i + 1
                break
            i += 1
        cut = text[m.start() : end]
        text = text[: m.start()] + re.sub(r"[^\n]", " ", cut) + text[end:]
        pos = m.start() + 1

def strip_comments(text: str) -> str:
    """Comments replaced by spaces, lines kept: line numbers stay right."""
    text = re.sub(r"/\*.*?\*/", lambda m: re.sub(r"[^\n]", " ", m.group(0)), text, flags=re.S)
    return "\n".join(re.sub(r"//.*", "", line) for line in text.splitlines())


def production(text: str) -> str:
    text = strip_test_blocks(text)
    m = TEST_MOD.search(text)
    return text[: m.start()] if m else text


def allowed_statics(crate: Path):
    text = (crate / "tests/statics.rs").read_text()
    table = text[text.index("const ALLOWED") : text.index("];", text.index("const ALLOWED"))]
    return set(re.findall(r'\("([^"]+)",\s*"([^"]+)"\)', table))


def statics(code: str):
    words = code.split()
    out = []
    for i, w in enumerate(words):
        if w != "static" or i + 1 >= len(words):
            continue
        name = words[i + 1]
        if name in ("mut", "ref") and i + 2 < len(words):
            name = words[i + 2]
        m = re.match(r"\$?\w+", name)
        if m:
            out.append(m.group(0))
    return out


def binding_features(m: dict) -> set:
    """Every feature of lamelle or lamelle-core a manifest turns on: in `dependencies` (and the
    target-specific ones, dev ones included) and in the values of `[features]`."""
    out = set()
    tables = [m.get("dependencies", {}), m.get("dev-dependencies", {})]
    for t in m.get("target", {}).values():
        tables += [t.get("dependencies", {}), t.get("dev-dependencies", {})]
    for deps in tables:
        for name in LIBRARIES:
            dep = deps.get(name)
            if isinstance(dep, dict):
                out.update(dep.get("features", []))
    for values in m.get("features", {}).values():
        for v in values:
            name, _, feat = v.partition("/")
            if name.rstrip("?") in LIBRARIES and feat:
                out.add(feat)
    return out


def test_files(src: Path) -> set:
    """The files of the modules declared `#[cfg(test)] mod x;` (or `#[cfg(all(test, ..))]`):
    test code from their first line."""
    out = set()
    decl = re.compile(r"#\[cfg\((?:all\()?test\b[^\]]*\]\s*(?:pub(?:\([a-z]+\))?\s+)?mod\s+(\w+)\s*;")
    for f in src.rglob("*.rs"):
        base = f.parent if f.name in ("mod.rs", "lib.rs") else f.parent / f.stem
        for name in decl.findall(strip_comments(f.read_text())):
            for c in (base / f"{name}.rs", base / name / "mod.rs"):
                if c.exists():
                    out.add(c)
    return out


def check_sources(crate: Path) -> list[str]:
    src = crate / "src"
    is_core = crate.name == "lamelle-core"
    errors = []
    allowed = allowed_statics(crate) if is_core else set()
    tests = test_files(src)
    for f in sorted(src.rglob("*.rs")):
        rel = f.relative_to(src).as_posix()
        raw = f.read_text()
        code = strip_comments(raw)
        prod = code if f.name != "tests.rs" and f not in tests else ""
        prod = production(prod)
        lines = code.splitlines()
        prod_lines = prod.splitlines() + [""] * (len(lines) - len(prod.splitlines()))
        raw_lines = raw.splitlines()
        # I1
        if rel.startswith("formats/"):
            for n, line in enumerate(prod.splitlines(), 1):
                if re.search(r"\bclaim\s*\(|\bsubmit\s*\(|\bSink\b", line):
                    errors.append(f"I1 {rel}:{n}: {line.strip()}")
        # I6
        for name in statics(code):
            if (rel, name) not in allowed:
                errors.append(f"I6 {rel}: static {name} is not in tests/statics.rs ALLOWED")
        # I7
        if not is_core or rel not in SET_LEN_ALLOWED:
            for n, line in enumerate(prod.splitlines(), 1):
                if ".set_len(" not in line:
                    continue
                # a file's length (`File::set_len`, `file.set_len`, `self.file` on the line
                # before), not a buffer's
                before = prod.splitlines()[n - 2].strip() if n > 1 else ""
                if re.search(r"File::|\b(?:file|f)\s*\.set_len", line) or before.endswith(".file"):
                    continue
                errors.append(f"I7 {rel}:{n}: {line.strip()}")
        # I11
        if f.name not in ("browser.rs", "native.rs"):
            for n, line in enumerate(prod_lines, 1):
                if not re.search(r"\btarget_(?:arch|family)\b|\bwasm", line):
                    continue
                # a module declaration's gate: the module is built or not, no logic branches
                after = [x for x in lines[n:] if x.strip() and not x.strip().startswith("#[")]
                if CFG_ATTR.match(line) and after and MOD_DECL.match(after[0]):
                    continue
                errors.append(f"I11 {rel}:{n}: {line.strip()}")
        # I12
        for n, line in enumerate(lines, 1):
            if not re.search(r"\bunsafe\b", line) or re.search(r"unsafe_code|unsafe_op", line):
                continue
            if not is_core or rel not in UNSAFE_ALLOWED:
                errors.append(f"I12 {rel}:{n}: unsafe outside the allowed modules")
                continue
            # the comment block right above the line (or the line itself)
            k = n - 1
            while k > 0 and raw_lines[k - 1].strip().startswith(("//", "#[")):
                k -= 1
            above = "\n".join(raw_lines[k:n])
            if "SAFETY" not in above and "# Safety" not in above:
                errors.append(f"I12 {rel}:{n}: unsafe without a SAFETY comment above it")
    return [f"{crate.name}: {error}" for error in errors]


def main() -> int:
    root = Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    errors = []
    for name in sorted(LIBRARIES):
        errors.extend(check_sources(root / "crates" / name))
    for crate in CRATE_ROOTS:
        code = strip_comments((root / crate).read_text())
        if not re.search(r"^\s*#!\[(?:deny|forbid)\(unsafe_code\)\]", code, re.M):
            errors.append(f"I12 {crate}: no #![deny(unsafe_code)]")
        if re.search(r"#!\[allow\(unsafe_code\)\]", code):
            errors.append(f"I12 {crate}: #![allow(unsafe_code)] at the crate root")
    for manifest in BINDINGS:
        for f in binding_features(tomllib.loads((root / manifest).read_text())):
            if f in PRIVATE_FEATURES:
                errors.append(f"bindings {manifest}: feature {f} is not for bindings")
    for crate, why in CRATE_ROOT_EXCEPTIONS.items():
        if "#![deny(unsafe_code)]" in (root / crate).read_text():
            errors.append(f"I12 {crate}: denies unsafe_code now; remove its exception")
        else:
            print(f"note: {crate} does not deny unsafe_code ({why})")
    for e in errors:
        print(e)
    print(f"invariants I1 I6 I7 I11 I12: {len(errors)} violations")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
