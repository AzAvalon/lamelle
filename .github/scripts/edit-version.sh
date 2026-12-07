#!/bin/bash
# Sets the release version (semantic-release, prepare step) everywhere a package has one:
# - every crate of the workspace (semantic-release-cargo), then their entries in Cargo.lock, which
#   semantic-release-cargo leaves at the old version (a --locked build then fails)
# - the Python package's pyproject.toml
# - the npm package's lamelle-wasm/npm/package.json
set -euo pipefail

echo "Editing files with given version: $1"

semantic-release-cargo prepare "$1"
cargo update --workspace

python3 - "$1" <<'PY'
import re, sys

def set_version(path, pattern, line):
    text = open(path).read()
    text, n = re.subn(pattern, line, text, count=1)
    assert n == 1, f"no version line in {path}"
    open(path, "w").write(text)

semver = sys.argv[1]

# a PEP 440 version: 1.2.0-dev.3 (semantic-release prerelease) is 1.2.0.dev3
pep440 = re.sub(r"-(dev|rc|exp)\.?(\d+)", lambda m: {"dev": ".dev", "rc": "rc", "exp": ".dev"}[m[1]] + m[2], semver)
set_version("pyproject.toml", r'(?m)^version = ".*"$', f'version = "{pep440}"')
print(f"pyproject.toml: {pep440}")

# npm takes the semantic-release version as it is (1.2.0-dev.3)
set_version("lamelle-wasm/npm/package.json", r'(?m)^  "version": ".*",$', f'  "version": "{semver}",')
print(f"lamelle-wasm/npm/package.json: {semver}")
PY
