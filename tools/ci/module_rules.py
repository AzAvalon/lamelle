#!/usr/bin/env python3
"""Module rules of lamelle (ARCHITECTURE.md, Module rules): which module may use which.

Reads every `.rs` file under `crates/lamelle-core/src/<module>/`, without its comments and its
test code (a `#[cfg(test)] mod tests { .. }` block runs to the end of the file; files named
`tests.rs`; modules declared under `#[cfg(test)]`), and lists the modules it names: `crate::x`,
`crate::{x, y}`, a name `lib.rs` re-exports (`crate::Slide` is `api`; `crate::*` is every
module it re-exports from), a `super::` path that
leaves the module, and the crates `tokio` and `object_store` (`::tokio::` too). A module that
names one it must not use fails the check.

Usage: tools/ci/module_rules.py [crate source dir]. Exit 0 when every rule holds, 1 otherwise.
"""

import re
import sys
from pathlib import Path

# module -> (modules of this crate it must not use, crates it must not use)
RULES = {
    "core": ({"fuzzing", "codecs", "formats", "store", "api", "deepzoom", "local"}, {"tokio", "object_store"}),
    "codecs": ({"fuzzing", "formats", "store", "api", "deepzoom", "local"}, {"tokio", "object_store"}),
    "formats": ({"fuzzing", "store", "deepzoom", "api", "local"}, {"tokio", "object_store"}),
    "store": ({"fuzzing", "codecs", "formats", "api", "deepzoom", "local"}, {"tokio", "object_store"}),
    "store::adapter": ({"fuzzing", "codecs", "formats", "api", "deepzoom", "local"}, set()),
    "deepzoom": ({"fuzzing", "formats", "store", "api", "local"}, {"tokio", "object_store"}),
    # the Deep Zoom handle reads through the public `Slide` and returns `Image`
    "deepzoom/handle.rs": ({"fuzzing", "formats", "store", "local"}, {"tokio", "object_store"}),
    "local": ({"fuzzing", "codecs", "formats", "store", "api", "deepzoom"}, {"tokio", "object_store"}),
}

# a test module block (`mod tests { .. }`) that runs to the end of its file; `mod tests;` is a
# declaration, handled by TEST_DECL
TEST_MOD = re.compile(r"^\s*#\[cfg\(test\)\]\s*\n\s*(pub(\(\w+\))?\s+)?mod tests\s*\{", re.M)
TOP = {"api", "codecs", "core", "deepzoom", "formats", "fuzzing", "local", "store"}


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

def module_of(rel: Path):
    parts = rel.parts
    if len(parts) < 2:
        return None  # lib.rs, fuzzing.rs: the crate root re-exports everything
    top = parts[0]
    if top == "store" and len(parts) > 2 and parts[1] == "adapter":
        return "store::adapter"
    return top


def production_code(text: str) -> str:
    text = strip_test_blocks(text)
    m = TEST_MOD.search(text)
    if m:
        text = text[: m.start()]
    # comments: line comments (a URL in a string may be cut too: only content is lost)
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    return "\n".join(line.split("//")[0] for line in text.splitlines())


def group_heads(text: str, start: int):
    """The first segment of each item of the brace group opening at `start`."""
    depth, item, heads = 0, "", []
    for ch in text[start:]:
        if ch == "{":
            depth += 1
            if depth == 1:
                continue
        elif ch == "}":
            depth -= 1
            if depth == 0:
                heads.append(item)
                break
        if depth == 1 and ch == ",":
            heads.append(item)
            item = ""
        elif depth >= 1:
            item += ch
    out = []
    for h in heads:
        h = h.strip()
        name = re.match(r"(\w+)", h)
        if name:
            out.append(name.group(1))
    return out


def use_tree_leaves(tree: str, prefix: list):
    """(path, leaf name) of every leaf of a `use` tree such as `api::{A, b::C}, local::D`."""
    out, depth, item = [], 0, ""
    items = []
    for ch in tree:
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
        if ch == "," and depth == 0:
            items.append(item)
            item = ""
        else:
            item += ch
    items.append(item)
    for it in items:
        it = it.strip()
        if not it:
            continue
        if "{" in it:
            head = it[: it.index("{")].rstrip(":").split("::")
            inner = it[it.index("{") + 1 : it.rindex("}")]
            out += use_tree_leaves(inner, prefix + [h for h in head if h])
        else:
            parts = it.split(" as ")
            path = prefix + [p for p in parts[0].split("::") if p]
            name = parts[-1].strip().split("::")[-1]
            out.append((path, name))
    return out


def root_exports(lib: str):
    """The names `lib.rs` re-exports, each with the module it comes from: `Slide` -> api."""
    out = {}
    code = re.sub(r"//.*", "", lib)
    for m in re.finditer(r"\bpub\s+use\s+crate::", code):
        end = code.index(";", m.end())
        tree = code[m.end() : end]
        for path, name in use_tree_leaves(tree, []):
            if path and path[0] in TOP:
                out[name] = path[0]
    return out


def resolve_super(rel: Path, path: list):
    """The top module a `super::..` path of the file `rel` reaches, or None inside its own."""
    here = list(rel.with_suffix("").parts)
    if here[-1] == "mod":
        here = here[:-1]
    ups = 0
    while ups < len(path) and path[ups] == "super":
        ups += 1
    base = here[: len(here) - ups]
    if len(base) == 0 and ups < len(path):
        return path[ups]
    return None


def used(text: str, rel: Path, exports: dict):
    mods, crates = set(), set()
    # a glob of the crate root brings in everything lib.rs re-exports
    if re.search(r"\bcrate::\*", text):
        mods.update(exports.values())
    for m in re.finditer(r"\bcrate::(\{|\w+)", text):
        if m.group(1) == "{":
            heads = group_heads(text, m.start(1))
        else:
            heads = [m.group(1)]
        for h in heads:
            mods.add(exports.get(h, h))
    for m in re.finditer(r"(?<![\w:])((?:super::)+)(\w+)", text):
        top = resolve_super(rel, m.group(1).rstrip(":").split("::") + [m.group(2)])
        if top:
            mods.add(top)
    for c in ("tokio", "object_store"):
        if re.search(rf"(?<![\w:])(?:::)?{c}::", text) or re.search(rf"\buse\s+(?:::)?{c}\b", text):
            crates.add(c)
    mods.discard("self")
    return mods, crates


TEST_DECL = re.compile(
    r"^\s*#\[cfg\((?:test|all\(test\b[^\]]*)\)\]\s*\n(?:\s*#\[[^\n]*\]\s*\n)*"
    r"\s*(?:pub(?:\(\w+\))?\s+)?mod (\w+);",
    re.M,
)


def test_only(src: Path):
    """Files and directories of the modules declared under `#[cfg(test)]` (or `all(test, ..)`)."""
    out = set()
    for f in src.rglob("*.rs"):
        here = f.parent if f.name in ("mod.rs", "lib.rs") else f.with_suffix("")
        for m in TEST_DECL.finditer(f.read_text()):
            out.add(here / f"{m.group(1)}.rs")
            out.add(here / m.group(1))
    return out


def is_test(f: Path, tests) -> bool:
    return f.name == "tests.rs" or any(t == f or t in f.parents for t in tests)


def main() -> int:
    src = Path(sys.argv[1] if len(sys.argv) > 1 else "crates/lamelle-core/src")
    tests = test_only(src)
    exports = root_exports((src / "lib.rs").read_text())
    failures = 0
    checked = 0
    for f in sorted(src.rglob("*.rs")):
        rel = f.relative_to(src)
        module = module_of(rel)
        if module is None or module not in RULES or is_test(f, tests):
            continue
        checked += 1
        mods, crates = used(production_code(f.read_text()), rel, exports)
        bad_mods, bad_crates = RULES.get(rel.as_posix(), RULES[module])
        for m in sorted(mods & bad_mods):
            print(f"{rel}: module {module} uses crate::{m}")
            failures += 1
        for c in sorted(crates & bad_crates):
            print(f"{rel}: module {module} uses the crate {c}")
            failures += 1
    print(f"module rules: {checked} files, {failures} violations")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
