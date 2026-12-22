#!/bin/bash
# The browser check of the binding (`make wasm-test`): the pool's and the disk cache's own tests
# (node, a fake Worker, a fake file system), the HTTP behaviour tests (http/index.html, headless Firefox), then every format read
# in headless Firefox through `js/lamelle.js` (a pool of workers, each with its engine), against
# the golden corpus (synthetic slides) and against stored answers (one real slide of each format
# from LAMELLE_TEST_DATA), and two slides read at once in one pool (the page checks their pixels
# itself), and Deep Zoom tiles against stored ones. Fails when the real slides are missing, unless SLIDES=0
# (the golden corpus only). HTTP=0 skips the HTTP behaviour tests: their timings (hedging) need a
# quiet machine, which a run after the real-slide tests is not (CI runs them in the wasm job).
#   LAMELLE_TEST_DATA=<dir> lamelle-wasm/tests/browser/run.sh [query]
#     (`make wasm-build` first; Firefox, node, the module in examples/wasm/pkg)
# `query`: the page's (`lib=lamelle&workers=2&set=all` by default; check.html). The site, the
# results and the server's request log go to target/browser-check.
# LAMELLE_GOLDEN_UPDATE=1 records the stored browser answers again (golden/wasm32 and
# golden-real/wasm32 of the test kit); the golden corpus is still checked.
set -euo pipefail
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
cd "$root"
query=${1:-lib=lamelle&workers=2&set=all}
out=$root/target/browser-check
if [ ! -f examples/wasm/pkg/lamelle_wasm_bg.wasm ]; then
    echo "no examples/wasm/pkg: run make wasm-build first" >&2
    exit 2
fi
node --test lamelle-wasm/tests/browser/pool.test.mjs lamelle-wasm/tests/browser/opfs.test.mjs
# the HTTP behaviour (HEAD refused, retries, hostile and silent servers, the disk cache, a
# crashed worker): its own site of fixtures (Pillow)
if [ "${HTTP:-1}" = 0 ]; then
    echo "HTTP=0: the HTTP behaviour tests are not run" >&2
else
    python3 -c 'import PIL' || { echo "the HTTP tests need Pillow (python3-pil)" >&2; exit 2; }
    rm -rf "$out/http-site"
    mkdir -p "$out/http-site"
    python3 lamelle-wasm/tests/browser/http/fixtures.py "$out/http-site/data"
    cp -r examples/wasm/pkg "$out/http-site/pkg"
    cp lamelle-wasm/tests/browser/http/crash-worker.js "$out/http-site/"
    PAGE=http/index.html SERVER=http/server.mjs \
        node lamelle-wasm/tests/browser/run.mjs "$out/http-site" "$out/results/http"
fi
cargo nextest run -p lamelle-core --run-ignored only -E 'test(write_browser_site)'
rm -rf "$out/site/pkg" "$out/results/lamelle"
cp -r examples/wasm/pkg "$out/site/pkg"
node lamelle-wasm/tests/browser/run.mjs "$out/site" "$out/results" "$query" "$out/requests.log"
# SLIDES=0: no real slides on this machine (a fork's pull request): the golden corpus only,
# said out loud; otherwise the real slides are required
if [ "${SLIDES:-1}" = 0 ]; then
    echo "SLIDES=0: the real slides are not read" >&2
    cargo nextest run -p lamelle-core --run-ignored only \
        -E 'test(golden_from_a_browser) | test(=api::golden::deepzoom_from_a_browser)'
else
    cargo nextest run -p lamelle-core --run-ignored only \
        -E 'test(golden_from_a_browser) | test(real_slides_from_a_browser) | test(deepzoom_from_a_browser)'
fi
# the golden reads are large (gigabytes): kept only until they are checked
rm -rf "$out/results/lamelle/golden"
