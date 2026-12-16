# Lamelle engine V2 — independent implementation guide

Build a shared whole-slide image engine for Rust, Python and browser WASM.
Preserve correct pixels, make resource use observable and bounded, and use
knowledge of future reads to improve throughput without sacrificing viewer
latency. Deliver one independently testable change at a time.

**Start from the supported parent, not from the WIP.** This document and the
repository at the parent revision are sufficient. No previous conversation,
private notes, experimental checkout or already-running service is required.
The numbered steps are proposed PR boundaries, not GitHub issue numbers.

## Start here

| Input | Decision |
|---|---|
| Repository | `AzAvalon/lamelle`, integration target `develop` |
| Historical control | Lamelle 0.2.0, `b1352d827108987216a619eb432031e5b2f12e15` |
| Implementation parent | Current `origin/develop` for the first PR; agreed parent head for a stacked PR |
| Optional research | `refactor/engine-v2` (local WIP; not assumed published). See [research notes](#research-notes) |
| First deliverable | Start directly with [PR #1: workspace and public API isolation](#1-workspace-and-public-api-isolation) |
| Completion | [Validation](#validation-and-release-gates) and [handoff](#handoff-template) for the assigned step, then review |

**Requirements** are observable behavior, architecture boundaries, safety and
validation gates. **Examples** illustrate calls, not mandated internals.
**Prototype** describes a past experiment. **Candidate** is a hypothesis to
test, not an instruction to copy it. **Agents own performance decisions.**
Choose, implement, validate and revise internal defaults without waiting for
the owner to select thresholds or approve individual experiments. Prefer a
simpler solution when it meets the contracts. If a public contract would have
to change, preserve it in this PR and document the alternative separately.
Do not port the WIP line by line.

### Clean-start procedure

1. Read `CONTRIBUTING.md`, `ARCHITECTURE.md`, `BENCH.md`, the parent
   `Makefile`, CI workflows and applicable directory instructions. Inspect
   open PRs and handoffs. Do not repeat a delivered step.
2. Check the repository and record the base before editing. Example for a
   clean clone with the verified GitHub remote named `origin`:

   ```sh
   git status --short --branch
   git remote -v
   git fetch origin develop
   base=b1352d827108987216a619eb432031e5b2f12e15
   git show -s --oneline "$base"
   git rev-parse origin/develop
   git diff --stat "$base" origin/develop
   ```

   Preserve unrelated edits. In a clean worktree create a **new** feature
   branch from the selected parent (`git switch -c refactor/core-facade origin/develop`).
   Do not branch from `docs/engine-v2-plan`. Fetch this guide
   separately if necessary: `git fetch origin docs/engine-v2-plan` then
   `git show FETCH_HEAD:ENGINE-V2-PLAN.md`. Record the guide SHA too.
3. Map the assigned contract to existing symbols, tests and consumers. Before
   writing code, identify the unchanged reference path and a test that would
   detect an incorrect implementation. For performance work name the metric,
   counter-metric and experiment that could disprove the proposed benefit.
4. Implement only the assigned step. Include tests, docs, examples and
   migration notes in that step. Keep unrelated fixes in separate changes.
   A PR must build and be useful without any later step.
5. Reproduce failures on the parent, record blockers honestly and leave a
   handoff. Never rewrite another checkout, publish artifacts externally,
   merge or release without authorization.

### Non-negotiable boundaries

- One implementation of planning, storage, decoding, composition and accounting.
  Facades change how callers wait, not which engine serves them.
- One engine owns shared resources. No per-facade runtime, per-viewer cache,
  per-read thread pool, public `Reader` or copying pixels to wrap a handle.
- Formats supply facts about geometry, dependencies and placement. Generic
  scheduling must not become a switch on file extensions or slide vendors.
- **Workload hints express intent, not execution policies.** Resolve the hint
  once, but reconsider [execution decisions](#decision-model) as work changes.
  Two `Scan` reads can need different merge gaps, readahead, decode paths and
  retention even within the same slide, level and operation. Never assume
  spatial traversal implies sequential storage. [Lookahead](#lookahead-windows)
  applies equally to local, in-memory, browser and remote sources.
- Preserve pixel, coordinate, ordering and error contracts. Hints cannot
  relax validation. A wrong hint may cost time, not correctness.
- Bound queued work **and** retained bytes. Demand takes precedence over
  speculation. Do not hold a resource while waiting for work that needs it.
- The user chooses `Unbounded` or `Fixed`, never automatic host-memory sizing.
  Runtime estimates of latency, bandwidth, cost and pressure are in scope.
  No public tuning panel, separate `Optimization` axis or general-purpose
  self-training controller is needed.
- Do not hide retuning in structural PRs. From PR #4 onward compare parent
  and 0.2.0 separately; an aggregate speedup does not excuse a per-format regression.

### Work map

**Foundations (PRs #1–3):** move the existing engine, improve the API, then
instrument it. Preserve execution behavior. Use builds, tests, pixel checks
and code review, not performance benchmarks, to validate these PRs. Keep
existing benchmark callers compiling by migrating imports and calls only.
Do not redesign the harness, add scenarios, run timing comparisons or require
AWS access for these steps.

**Memory and execution infrastructure (PRs #4–7):** establish the
[performance baseline](#before-changing-memory-ownership) immediately before
changing memory ownership. Then introduce budgeting, scheduling, streaming
and planning. **Optimization (PRs #8–11):** use measured evidence to select
and validate policies. Benchmarking is part of the relevant PR, not a
separate deliverable.

| Step | Requires | Deliverable and primary gate |
|---|---|---|
| 1 | `develop` | [Facade](#facade-contract); preserve execution and pixels |
| 2 | 1 | [Named requests](#request-contract); compile-time correctness, no extra allocation |
| 3 | 2 | [Snapshots](#snapshot-contract), [fields](#metric-dictionary), [tests](#stats-tests); verify accounting without changing decisions |
| 4 | 3 | [Managed memory](#memory-ownership); bounded peaks, neutral unbounded path |
| 5 | 4 | [Admission](#scheduler-rules); progress under pressure |
| 6 | 5 | [Batch and streams](#delivery-contract); ordered by default, indexed unordered delivery by opt-in |
| 7 | 6 | [Planner](#planning-algorithm), [legal alternatives](#legality-before-preference), [local and remote paths](#backend-independent-execution), [range fixture](#controlled-range-fixture); physical reuse with equivalent results |
| 8 | 7 | [Policies](#policy-selection) and [interaction coverage](#interaction-coverage); measure correct and incorrect hints |
| 9 | 5 | [Pixel paths](#pixel-paths); reduce CPU or copies without breaking layout |
| 10 | 5 | [Remote I/O](#remote-io); latency and bytes, not GET count alone |
| 11 | 8 | [Fairness](#fairness); viewer latency and sustained scan progress |

Steps 9 and 10 can proceed separately after 5 only when they do not depend on
later functionality. Revalidate the combined result. For proposed changes to
heuristics consult the [policy register](#policy-register) before implementation.

## Policy register

For PRs #1–3, preserve existing policies. The experiments below apply only
when the corresponding engine work begins.

**Rule: no hidden, universal performance thresholds.** A Rust `const` is not
itself a problem. A numeric literal, `Default` implementation or table that
quietly fixes a performance decision for all storage backends and workloads
is the problem. Moving the same values to a global `static`, environment
variables or a bag of public setters does not solve it.

Separate four things:

1. **Correctness and safety bounds** (format sizes, arithmetic limits, maximum
   allocation guards, bounded queues, user budgets) stay enforced. Never
   delete a guard to make an implementation "dynamic".
2. **User configuration** is authoritative. A configured maximum is a ceiling,
   not a target. Preserve existing overrides and document any proposed removal.
3. **Policy decisions** should use the request, known future consumers, physical
   placement, available permits, remaining bytes and applicable workload hint.
   Use one internal rule per decision across equivalent execution paths.
4. **Evidence-backed defaults** cover cold start, missing observations and
   cases where a more complex rule offers no reliable gain. Document units,
   data, tested range, uncertainty and why the default is safe outside it.
   Provide reproducible experiments and boundary tests, not a new public knob.
   A benchmark winner on one machine is not a general default.

### How to choose a policy independently

Start with a deterministic rule based on facts already available. Add passive
measurements only when those facts cannot distinguish materially different
costs. Keep an empirically justified default if it performs as well across
representative environments. Do not introduce adaptation for its own sake.
Never branch on a bucket name, cloud region, benchmark fixture or host model.

1. **Name the decision and its cost.** For example, minimizing GET count is
   not the same as minimizing viewer completion time. Select a primary metric
   and guardrails for tail latency, wasted bytes, CPU, memory and fairness.
2. **Measure the right path.** For remote reads separate local queue wait,
   dispatch-to-first-byte latency, payload transfer and decode. Measure
   delivered bytes per elapsed busy interval for aggregate bandwidth; summing
   overlapping GET durations gives a different quantity. Keep per-transfer
   rates separate. Exclude cache hits from network estimates. Track throttles,
   failures, retries and cancelled losers separately to avoid biased tails.
   If the backend cannot expose first byte, mark it unavailable; do not use
   full service time as latency and add transfer time a second time.
3. **Use bounded, local evidence.** Scope estimates to the engine and relevant
   backend/transport, separating materially different request sizes where
   justified. Do not mix local files, warm cache hits, browser fetches and
   remote object stores. Keep updates cheap; no calibration GETs or compulsory
   warm-up. Never retain credentials, raw paths or session IDs as telemetry.
4. **Handle uncertainty.** On first use, sparse samples, clock quantization,
   zero throughput or stale data, use a validated fallback. Decay stale
   observations, limit abrupt increases and avoid oscillating on a single
   outlier. Back off speculative work promptly under demand pressure,
   throttling or sustained slowdown. Verify recovery after conditions improve.
5. **Decide and record.** Compare the parent, simplest viable default and
   candidate on matched traces, including [unseen conditions](#portability-gate).
   Choose the least complex policy that meets the gates. If evidence is
   inconclusive, retain the safe parent path, record the uncertainty and
   continue other work. Do not ask the owner for a magic number.

#### Worked examples, not production formulas

| Decision | Inputs and reasoning | Failure to guard against |
|---|---|---|
| Merge or split | Compare avoided **critical-path** latency with extra uncached gap bytes divided by effective transfer rate, queueing and copy costs | Two independent GETs may overlap. A merged response can delay the first visible tile |
| Outstanding remote work | `bandwidth_bytes_per_s × first_byte_seconds` estimates bytes needed to cover one latency interval. Compare with useful bytes already outstanding and known future ranges | This is neither an allocation nor a mandatory window. Cap by user limits, available slots, memory, demand and consumer pace; do not infer path capacity from an idle link |
| Hedge | Compare expected remaining time with a second request's likely completion and duplicate cost; account for spare capacity, tail distribution and recent failures | A slow shared link or throttled service can make both requests slower. Never displace demand |
| Decode | Compare legal partial work for the known crops with one shared full decode, including fetch, retention and composition | Repeated partial work can be slower than a full decode; a full decode may not fit |

For example, an extra 512 KiB costs about 5 ms at 100 MiB/s but 100 ms at
5 MiB/s. If one **serial** request would save 25 ms of startup, the same
gap can be profitable on the first link and harmful on the second. If both
GETs can run in parallel the saving may disappear. These numbers illustrate
the units; **none belongs in a production threshold**.

### Audit of existing decisions

The entries below identify opportunities, not mandatory algorithms, values
or a closed list. Preserve parent behavior for steps 1–3. In later steps
independently decide which rules to retain, replace or remove using evidence.
Paths refer to `crates/lamelle/src` at 0.2.0 and `crates/lamelle-core/src`
after extraction, except for the WASM binding. Values describe observed code,
not targets for a fresh implementation.

| ID / owner | Existing behavior to challenge | Candidate decision and evidence |
|---|---|---|
| H1 · 10 · `store/adapter/hedge.rs` | Native hedge delay already follows per-size p95. Fixed: 9 classes, 256 observations/class, 64 before use, 10 ms minimum, at most 1 duplicate per 20 requests | Compare estimated tail saved with duplicate bytes, free slots, waiting demand and headroom. Measure wins, failures, extra GETs and viewport p99; never queue a speculative duplicate |
| H2 · 10 · `lamelle-wasm/src/binding/hedge.rs` | Browser estimator: 40 classes, 24 samples before use, 256-window, p95, 10 ms minimum, 1 in 20 budget | Share semantics; justify timing differences by clock precision and traffic per worker. Do not blindly force native thresholds on browser workloads |
| M1 · 7/10 · `store/request.rs`, `store/limiter.rs` | Default permitted gap is `max(32 KiB, min(useful_bytes, 1 MiB))`, not a flat 32 KiB. Merged span capped at 8 MiB. WIP adds an optional fixed gap | Use one decision for planned and queued ranges. Compare saved request latency with transfer of unused bytes, cache overlap, deadline and available memory. Test exact boundary and one byte past it |
| M2 · 10 · `store/request.rs`, `store/blocks.rs` | Large metadata runs spread into pieces of at least 2 MiB, up to 32 requests subject to slots; block runs capped at 8 MiB | Size independent pieces from known range ends, free slots, copy avoidance and transfer cost. Preserve bounded spans and validate reassembly |
| I1 · 10 · `store/options.rs` | Defaults: 4 I/O threads, 64 request slots, 30 s request and retry timeouts, 3 retries, 256 clients, hedging and readahead enabled | Separate configured limits and failure semantics from how much work to issue now. Do not silently change retry or timeout contracts. Measure slot wait, occupancy, CPU and throttling |
| I2 · 7/10 · `store/policy.rs` | Profile table fixes exact vs block reads, block sizes, chunk sizes and lookahead. Generic defaults: 1 MiB blocks, 512 KiB chunks, 2 MiB ahead; some profiles disable readahead | Let offsets, density, useful coverage, known reuse and disk presence drive the choice. Compare sparse vs dense and row vs column walks on the same format |
| I3 · 7/10 · `store/readahead.rs`, `store/blocks.rs` | 1 MiB proximity, 256 history entries, 4 MiB max prefetch request, 64 MiB prefetch cap | Separate history capacity from whether to speculate. Bound by demand slack, expected use and retained bytes. Measure useful, unused and refetched bytes |
| I4 · 10 · `store/tuning.rs`, `store/disk.rs` | Disk tier: whole objects up to 64 MiB, 2 MiB chunks, 8 parallel per object, minimum chunk/ahead 2/8 MiB; disk span bridge 64 KiB | Compare whole vs sparse transfer with actual planned coverage, outstanding writes, disk space and competing demand |
| L1 · 7/10 · `local/native.rs` | The 0.2.0 mapped-file follower uses 128 KiB advice windows. A page fault may stall a decode worker, including on network mounts | Compare ordinary paging, the existing follower and planned advice. Measure faults, blocked worker time, CPU and first-result latency on cold and warm paths |
| D1 · 7/9 · `core/tuning.rs` | 128 MiB decode bands, generic partial decode from 1,048,576 pixels at ≤¼ coverage; restart JPEG special case from 32,768 pixels at ≤½ | Use legal codec boundaries, actual decode work saved, reuse count, output size and working room. Never infer partial support from size alone |
| C1 · 4/8 · `api/engine.rs`, `core/cache.rs` | WIP 64-bit tile/metadata/Deep Zoom budgets 256/64/64 MiB; 16 MiB shard sizing, 50% hot allocation, 4 large chunks. Store block cache defaults to 1 GiB on 64-bit | Respect explicit capacities. Separate capacity from entry admission; compare reuse and eviction under constrained and unbounded engines. No RAM probing |
| Q1 · 5 · `core/owner.rs`, `core/exec/pool.rs` | WIP 4,096 retained tasks, ready jobs `max(64, 4 × threads)`, submissions in half-queue windows | Keep hard ceilings; vary the active window with runnable work, queue pressure and task cost. Test cancellation and saturation |
| Q2 · 4/5 · `core/memory.rs` | WIP speculation stops at 48/64 of budget, 8 idle rechecks, one overtake when the smaller read needs ≤1/16 of head's bytes | Prefer explicit completion signals to timing guesses. Preserve bounded overtaking; compare fairness, refusals, demand waits and p99 |
| S1 · 6/7 · `core/tuning.rs`, `api/batch.rs` | WIP 4 active reads/thread, 1,024 announced descriptors, groups of 16, 64 MiB ahead, 4 held images/active read and 64 MiB extra held bytes | Bound descriptors, I/O, decoded work and completed output separately. Derive actual depth from downstream consumption, geometry, working set and slots |
| V1 · 8 · `core/owner.rs` | WIP 256 sessions, 8 levels/session, 16 recent windows/level, expiry after 65,536 session reads | Keep history bounded, distinguish capacity from relevance. Reset on jumps/zoom and compare independent viewers, stale predictions and eviction |

For each decision under investigation, put the experiment in its owning PR. First capture
the unchanged decision in a test or trace. Compare baseline, alternative and
fallback on the same traces. Report the inputs and outcome in the benchmark
record, not logs containing file contents or raw session IDs. Keep the simpler
rule when the alternate cannot show a benefit. Never turn these IDs into
required public configuration fields.

Honor explicit user limits and documented override semantics. The first valid
hedged reply wins; a failed duplicate cannot invalidate a successful original.
Test merging and hedging with a controlled fake backend, not sleeps.

## Implementation steps

### 1. Workspace and public API isolation

**Starting point:** 0.2.0 has `crates/lamelle` and `crates/lamelle-testkit`,
not `crates/lamelle-core`. Inventory root exports, `[features]`, public error
paths, examples, `lamelle-py`, `lamelle-wasm`, `bench`, fuzz manifests,
packaging and CI path checks. Move implementation files mechanically in a
separate commit from wrapper and caller changes. Keep request construction,
core dispatch, cache defaults and tuning identical to the parent.

- Move shared implementation into `lamelle-core`. Make `lamelle` the curated
  Rust facade; have `lamelle-py` and `lamelle-wasm` consume core directly.
- Expose async `Engine`, `Slide`, streams where available and `DeepZoom` at
  the facade root, with synchronous counterparts under `lamelle::blocking`.
  Omit blocking on browser WASM. Keep the same method names and shared types.
- Share execution, caches and scheduling. No public `Reader`, extra pixel
  copies, new runtime for local blocking reads or blocking of async workers.
- **Gate:** equivalent pixels and execution paths, native and WASM builds,
  binding tests and existing benchmark targets compiling. No new policies.

#### Facade contract

```text
Rust application -> lamelle::{Engine, Slide, DeepZoom}             (async)
                 -> lamelle::blocking::{Engine, Slide, DeepZoom}   (native)
                                      | both delegate
Python -> lamelle-py --------------> lamelle-core <------------- lamelle-wasm <- JS
                                      | plans, formats, codecs, I/O, resources
```

`lamelle` is the supported Rust entry point. Use an explicit export list,
not a wildcard re-export of core. Bindings depend on core, not on the facade
or each other. Do not expose codec, claim, scheduler, session-history or cache
implementation types merely because a binding needs them. Keep feature gates
aligned across the workspace; preserve optional stores and Deep Zoom.

| Object | Synchronous on both facades | Await on root facade only |
|---|---|---|
| `Engine` | `builder`, `default`, `global`, `set_global`, `stats`, `clear` | `open`, `open_with` |
| `Slide` | `engine`, `info`, `properties`, `images`, `levels`, `best_level`, `tiles`, `associated`, `stats` | `open`, `read`, `read_with`, `read_into`, `read_into_with`, `read_associated`, `thumbnail`, `data_regions`, `icc_profile` |
| `DeepZoom` | Geometry and level queries | Tile generation and other I/O |
| `Slide` from step 6 | `read_stream`, `read_stream_with`, `read_stream_unordered`, `read_stream_unordered_with` construct lazy streams | `read_batch`, `read_batch_with` |

This is the **end-state** matrix. Do not introduce new operations just to
fill it in step 1. Stats arrive in step 3; `memory_budget` in step 4; hint
setters in step 8. Shared values (`ReadRequest`, options, metadata, image,
pixel format, stats, errors and results) have one definition. Cloning a slide
shares its open state, not a new cache or worker pool. Engine globals must
not diverge by facade. Use the existing native synchronous path for local
blocking operations; do not create a runtime per call or block an async worker
on synchronous I/O. Browser builds must not export `blocking`.

Migration: synchronous Rust users change the handle import to
`lamelle::blocking`; async users import from `lamelle` and replace
`open_async`/`read_async` with `open`/`read` plus `.await`. No `_sync`,
`_blocking` or `_async` suffixes on the public facade. Test a downstream
consumer of each facade on the same fixture, including invalid input, custom
storage, associated images and Deep Zoom. Compare dimensions, format, bytes
and error variants. Test no-default-features and feature-enabled builds.

### 2. Idiomatic Rust API and Bon

**Deliverable:** replace ambiguous positional request construction with a
Bon builder. Keep the finished request a plain value. Do not change how a
validated request is planned, scheduled, cached or decoded.

```rust
let request = ReadRequest::builder()
    .location(10_000, 20_000)
    .size(512, 512)
    .level(0)
    .pixel_format(PixelFormat::Rgb8)
    .build();
```

- Require size, reject duplicate setters and make `location` and
  `location_level0` mutually exclusive at compile time. Keep `build()`
  infallible for requests and engine construction fallible.
- Keep request geometry separate from `ReadOptions` and `OpenOptions`.
  Evaluate Bon for other builders only where it simplifies the API.
- **Gate:** compile-fail tests, migrated examples and docs, identical execution
  inputs and no additional heap allocation for request construction.

#### Request contract

| Bon setter | Type | Omitted value / meaning |
|---|---|---|
| `location(x, y)` | two `i64` | `(0, 0)` in selected-level pixels |
| `location_level0(x, y)` | two `i64` | Alternative origin in full-resolution pixels |
| `size(width, height)` | two `u32` | Required; selected-level pixels in both modes |
| `level(n)` | `usize` | `0`, full resolution |
| `pixel_format(format)` | `PixelFormat` | `Rgb8` |
| `image(index)` | `usize` | `0`, main image |
| `reduce(shift)` | `u8` | `0`; codec reduction by `2^shift` when supported |

Use Bon's two-argument transforms and one private origin slot with two public
setters consuming the same unset state. Do not expose the origin flag, a
positional constructor as the main API, or typestate on the finished request.
`ReadRequest::builder().size(512, 512).build()` is valid. A request is an
engine-independent, cheap copy. Building it does no I/O. At execution,
validate level, image, reduction, geometry, capacity, checked byte arithmetic
and configured limits before allocating or fetching pixels. Preserve baseline
rounding, clipping and padding, including negative origins and non-integer
downsamples. Do not scale the size twice for a level-zero origin.

```rust
// Final API. Same request and options for both execution models.
use lamelle::{Engine, PixelFormat, ReadOptions, ReadRequest};
let request = ReadRequest::builder().location_level0(1024, 2048)
    .level(2).size(224, 224).pixel_format(PixelFormat::Rgb8).build();
let options = ReadOptions::default();
let slide = Engine::default().open("slide.svs").await?;
let image = slide.read_with(request, options).await?;

// In a separate synchronous program:
let blocking = lamelle::blocking::Engine::default().open("slide.svs")?;
let same = blocking.read_with(request, options)?;
```

`read(request)` is `read_with(request, ReadOptions::default())`.
`read_into_with(request, out, options)` writes to the caller's sink and
returns `Result<()>`; `read_into(request, out)` uses default options. Avoid
an intermediate owned image where the existing path supports direct writes.
`Engine::builder().threads(n).build()?` remains fallible. Keep existing
cache budgets, limits and local/store options separate from requests. Do
not turn every two-field options type into a generated builder by default.

Port the examples, guide and public compile tests with this PR. Include
compile-fail cases for missing size, duplicate level and both origin orders;
compare a level-2 read in both coordinate systems with known fixture pixels.
Python uses keyword arguments (`location=(x, y), size=(w, h), level=2,
pixel_format="rgb8"`), JS an options object (`location: [x, y], size: [w, h],
level: 2, pixelFormat: "rgb8"`). These are binding design targets, not a
requirement to expose Rust builders or break existing binding calls in step 2.

### 3. Stats and observability

**Deliverable:** observe the existing execution paths before optimizing them.
Retain parent behavior when nobody takes a snapshot. This PR measures; it
does not feed metrics back into scheduling, hedging or admission.

- Expose `engine.stats()` for shared resources and `slide.stats()` for
  slide-specific activity. Document units, scope, snapshot semantics and
  counters that overlap. Record reads, decodes, cache activity and storage work.
- Use cheap counters without per-read allocations or a global hot-path lock.
  Expose useful snapshots to bindings.
  Add memory, scheduling and planning metrics with their respective PRs.
- **Gate:** verify counts against deterministic fixtures, check snapshot
  isolation and confirm counters do not feed back into execution decisions.

#### Snapshot contract

`Engine::stats(&self) -> Stats` and `Slide::stats(&self) -> SlideStats`
return owned, non-exhaustive snapshots without I/O. Use the same types on
both facades. The engine counts all its slides, including closed handles;
slide counters belong to **one open and its clones**, not to a pathname.
Opening the same file again starts fresh slide counters even if physical
resources are shared. Dropping a handle must not discard engine totals.

- **C** cumulative counter since creation, **G** current gauge or configuration,
  **P** lifetime peak, **H** cumulative histogram. Rust counters are `u64`;
  sizes of collections and executor capacities may use `usize`. Durations
  are nanoseconds unless explicitly converted. Byte fields are bytes, not MiB.
- `clear()` evicts eligible resources, not counters, peaks or active claims.
  Snapshots are not globally atomic across concurrent workers. Test exact
  cross-field identities only after quiescence. A snapshot must not retain
  pixel buffers, objects, leases or session IDs.
- For an interval, subtract cumulative values from the **same instance**;
  use `Histogram::since(&before)` bucket by bucket. Never subtract percentiles
  or lifetime peaks. Report zero-denominator rates as unavailable, not 0%.
  Do not reset shared counters at the start of a benchmark.
- Count one user-visible region read or Deep Zoom tile once, including
  `read_into`. Do not double count delegated calls, internal chunks, cache
  fills, retries or stream wrappers. A started read ends once: successful
  pixel result, returned error, or cancellation before result. A never-polled
  future or merely announced range is not a read. Track actual completions
  separately from consumer delivery in stream benchmarks.

#### Metric dictionary

The following names match the prototype where available. Implement each
group when its producer exists; do not add zero-valued placeholders for
unsupported measurements. In particular `memory` belongs to step 4 and
bounded task admission to step 5. Extend the existing cache stats rather than
creating a second counter set.

| Rust field path | Kind | Count or measure |
|---|---|---|
| `Stats.reads.latency` | H | Successful call to result, ns; `count()` is completed reads, `sum()` is total time |
| `reads.pixels`, `reads.failed`, `reads.cancelled` | C | Sum of returned widths × heights, failed operations, abandoned started operations |
| `SlideStats.reads`, `read_ns`, `pixels`, `failed`, `cancelled` | C | Same outcomes for this open, successful count and summed ns instead of a histogram |
| `tiles`, `metadata`, `deepzoom` | groups | Separate `CacheStats` for decoded chunks, parsed tables and composed blocks |
| `CacheStats.bytes`, `budget`, `entries` | G | Resident bytes including entry overhead, configured capacity, entry count |
| `hits`, `misses`, `uncached_regions` on each cache | C | Ready reuse, new producer claims, regions that cannot be keyed; partial bypass is neither hit nor miss |
| `pixel_bytes`, `peak_pixel_bytes`, `idle_pixel_bytes` | G/P/G | Checked-out pixel capacity including cached tiles, its maximum, reusable idle capacity. Do not add tile bytes twice |
| `pool.threads`, `pool.queued`, `pool.reads` | G | Decode parallelism, pending jobs, active reads |
| `pool.decode`, `pool.wait` | H | Decode/compose wall time per job including inline jobs; submission to start for queued jobs |
| `pool.caller_jobs`, `pool.caller_ns` | C | Subset run by the calling thread and its busy time |
| `tasks.limit`, `tasks.active`, `tasks.rejected` | G/G/C | Retained task capacity, tasks still owned, refused submissions |
| `pinned_slide_ids`, `retained_slide_ids` | G | Versioned identities held open or retained for reuse after close |
| `reusable_descriptions`, `reusable_files`, `openings_in_flight` | G | Live reusable descriptions, their files counted once, joinable parses |
| `description_reuses`, `opening_joins` | C | Validated reuse of live description, join of a concurrent open |
| `memory.limit`, `used`, `peak` | G/G/P | Optional ceiling (`None` unbounded), currently charged bytes and maximum simultaneous charge |
| `memory.rejected`, `waits`, `waiting`, `speculation_skipped` | C/C/G/C | Reservation refusals, operations that waited, current waiters, opportunistic fetches skipped for lack of room |
| `memory.workspaces`, `memory.structural` | G | Idle decoder workspaces included in `used`; estimated structural bytes outside it |

`Stats.store: Option<StoreStats>` is absent until a store exists. A local-only
run must not fabricate remote GETs. Record these fields in that group:

| Store fields | Kind | Definition |
|---|---|---|
| `requests`, `bytes_requested` | C | GETs sent including opens, prefetch and hedges, and bytes requested by those GETs. Cache-only hits send none |
| `bytes_asked`, `bytes_refetched` | C | Logical ranges before merging/cache, including hits; estimated fetched bytes previously fetched for the same open object |
| `merged` | C | Waiting requests satisfied by another GET, not number of ranges in a merged GET |
| `in_flight`, `peak_in_flight`, `in_flight_bytes`, `peak_in_flight_bytes`, `waiting` | G/P/G/P/G | Active GET slots and their bytes, lifetime maxima, requests awaiting a slot. A hedge race occupies one logical slot |
| `service`, `slot_wait`, `sizes` | H | Slot acquisition to last byte including retry/backoff; time waiting for a slot or merged answer; GET payload sizes in bytes |
| `block_cache_bytes`, `block_cache_budget`, `blocks` | G | Resident compressed block cache bytes, configured budget and block count |
| `prefetches`, `prefetch_tasks` | C/group | Speculative GETs, plus background `TaskStats`; one task may issue several GETs |
| `prefetched_bytes`, `prefetch_used_bytes`, `prefetch_unused_bytes` | C | Speculative blocks admitted, first consumed, or evicted unread. Still-resident unread blocks have no outcome yet |
| `disk_hits`, `disk_hit_bytes`, `disk_bytes`, `disk_skipped_bytes` | C/C/G/C | Reads served from disk, bytes served, resident bytes, fetched bytes not retained because disk writes lagged |
| `hedges`, `hedges_won`, `failed`, `cancelled` | C | Duplicate requests sent, duplicates winning the race, terminal failures after retries, abandoned GETs |
| `retries`, `throttled`, `server_errors`, `transport_errors` | C | Retried GET attempts, HTTP 429/503, other 5xx, attempts with no response; document backend coverage |
| `io_busy_ns` | C | I/O runtime worker busy time, not measured process CPU |

Keep refetch tracking bounded: the prototype uses at most 2^18 granules per
open object (32 KiB bitmap, minimum granule 4 KiB). Partial overlaps are
approximate, not exact wire accounting. Reopening resets overlap history.
Count a prefetched block as used only once, not on every subsequent hit.
Do not claim browser retry coverage when the backend hides attempts.

#### Planner instrumentation for steps 7 and 8

The prototype's
`SlideStats` only contains the five read totals above; it does **not** provide
per-slide physical I/O or detailed decode attribution. Add the following
when instrumenting the planner, with identical definitions at both scopes:

| Proposed field | Increment rule |
|---|---|
| `decoding.full_decodes`, `decoding.partial_decodes` | Once per native decode started by the producer, classified by actual full vs subset path, not requested patch size |
| `decoding.shared_decodes` | Once per consumer joining an in-flight decode; not a new decode, not a ready cache hit |
| `cache.hits`, `cache.misses` on `SlideStats` | Ready tile reuse and producer claims made by this open; exclude metadata, composed blocks and bypasses |
| `storage.requests`, `storage.bytes_read` on `SlideStats` | Physical GETs initiated for this open and payload bytes received, attributed once to the initiating open, not every beneficiary |

Carry the producing open's lightweight attribution token through deferred work.
For merged work, keep the original producer as owner; unowned background work
is engine-only. If a backend cannot attribute physical work, expose the group
as unavailable, not zero or a copy of global totals. Never divide an engine
delta between concurrent viewers and call it per-slide measurement.

#### Histograms and bindings

Use fixed-size buckets, no per-event allocation
or lock. The prototype uses thread-selected shards, relaxed atomic increments
and snapshot-time reduction. Keep exact count/sum, expose `mean()`,
`quantile(q)`, `counts()`, `bounds(i)` and `since()`. Document bucket error
and overflow. Prototype: 122 buckets, first below 1,024, four per power of
two up to 2^40 and a tail bucket. Record timed events on a monotonic clock.
Browser precision can be coarser than the stored unit.

Python `engine.stats()` / `slide.stats()` return detached dictionaries,
durations in seconds. JS `await engine.stats()` / `await slide.stats()` return
objects, durations in milliseconds. Use explicit unit suffixes for converted
scalar times, preserve bytes and counts, map absence to `None`/`null`.
For histograms expose count, sum, mean, p50, p90, p95, p99, max and buckets;
track max separately if reporting an exact maximum. Merge worker **buckets**
before computing quantiles. Never sum worker peaks and label them an observed
simultaneous peak. Keep Rust docs, Python stubs and TypeScript types in sync.

#### Stats tests

1. Snapshot before and after two successful 16 × 8 reads, one invalid level
   and one cancelled started read. Expect success delta 2, pixels 256, failed
   1, cancelled 1. Hold a fake store behind a barrier to force cancellation.
2. Read through a clone, then a second open. Only the clone contributes to
   the first slide's counters. Both contribute to the same engine.
3. Cold cacheable full tile, warm repeat, then a partial bypass: one producer
   miss, one ready hit, no cache event for the bypass. Force simultaneous
   consumers of one cold tile: one producer, one join, two successful reads.
4. Fake store: two disjoint 4 KiB requests merged across a 4 KiB gap fetch
   12 KiB for 8 KiB asked. Assert amplification 1.5; repeat from cache and
   check no new GET. Separately inject retry, cancellation and unread eviction.
5. Verify histogram deltas against known samples, worker merge order, cache
   clearing without counter reset, and no leaked gauges after draining.

### 4. Explicit memory budgeting

#### Before changing memory ownership

**This is where benchmarking starts.** Use the unchanged PR #3 head as the
pre-refactor control. Record its SHA and results **before** editing admission,
allocation or cache ownership. This is the first task within PR #4, not a
separate infrastructure PR.

1. Reuse `bench/README.md`, `bench/slides.toml`, `bench/reference`, `bench/src`
   and `bench/ci`. Use the [benchmark protocol](#benchmark-protocol) and
   [sandbox runbook](#sandbox-runbook). `bench/sandbox` is optional WIP tooling.
2. Verify matching inputs, feature flags and pixel fingerprints. Repeat
   equivalent builds to estimate noise. Compare PR #3 against 0.2.0 for the
   cumulative foundation cost and against PR #2 to isolate telemetry overhead
   (target below 1%). Include warm hits and decoder-heavy reads. Investigate
   regressions before layering memory changes on top.
3. Capture snapshots where supported without requiring V2 APIs on older
   revisions. Add only the records and scenarios needed for the current PR.
   Defer transport simulation, lookahead and mixed-workload experiments to
   the steps that need them.
4. After implementation, compare `Unbounded` with the unchanged control.
   Report `Fixed` pressure scenarios separately. Keep the pre-refactor results
   available alongside immediate-parent comparisons for later engine PRs.

#### Budget contract

**Deliverable:** a testable memory ownership contract. Include only the
admission necessary to enforce the ceiling. Do not roll new queue fairness,
cache replacement or speculative throughput policies into this PR.

- Support `MemoryBudget::Unbounded` (default) and `MemoryBudget::Fixed(bytes)`
  only. Unbounded removes the global ceiling, not individual cache policies.
- Define managed memory versus process RSS and caller-owned pixels. Account
  for reservations, buffers, caches and measurable decode working space.
  Include only admission logic needed to enforce the limit.
- Report usage, reservations and peaks. Handle requests that cannot fit
  predictably. Test concurrency, cancellation, errors, cache clearing and
  ownership transfer.
- **Gate:** target less than 1% overhead when unbounded. Under fixed limits,
  prove bounded usage and forward progress or an explicit error. Measure
  throughput under pressure separately; constrained execution need not be neutral.

#### Memory ownership

```rust
let engine = Engine::builder()
    .memory_budget(MemoryBudget::Fixed(4 * 1024 * 1024 * 1024u64))
    .build()?;
```

`MemoryBudget::Fixed(u64)` is an engine-wide byte ceiling across opens,
clones, bindings and competing workloads, not per slide. Reject `Fixed(0)`
at construction. `Unbounded` must not probe host RAM or remove cache-specific
limits. Maintain one ledger and transfer charges with ownership:

| Resource | Start charging | Stop charging |
|---|---|---|
| Compressed data, decoded tiles, composed blocks | Before allocating or fetching | Last charged owner releases; eviction alone is insufficient if pinned |
| Decoder scratch, pixel buffers | Reserve capacity before use | Release or transfer to idle pool, which remains charged |
| Stream and batch results | Before allocating output | Delivery to caller, error cleanup or drop |
| Caller sink and delivered images | Never charge caller-owned capacity | Still charge any internal temporary, and any independent cache ownership |
| Metadata/indexes, identity and session history | Estimate in `structural` outside ceiling | Update as descriptions and histories expire |

Count capacity once per backing allocation, not once per alias. A reservation
converted into an allocation does not increase the ledger twice. Use checked
arithmetic and scoped permits on all exits, including failed allocations,
panics, failed I/O and cancellation. Explicitly document untracked third-party
codec allocations, allocator overhead, mapped pages and runtime memory.

Before starting, compute output plus the smallest executable working band
(compressed input, scratch, decode and composition). Only producers reserve
shared work. Recheck after claiming; a ready hit should release unused room.
Under pressure first drop speculative bytes, then evict reclaimable composed,
decoded and compressed entries, then trim idle pixels and workspaces. Never
evict live ownership or wait on room held exclusively by this request.
If no band fits, return `Error::MemoryExhausted` without partially starting
an impossible batch. If another running operation can release room, queue
fairly and make the wait cancellable. Skip speculation rather than delaying
demand. `clear()` is not a cancellation barrier; verify resource release
after deterministic worker completion, not a sleep.

#### Regression fixture from the WIP

`images_the_caller_keeps_hold_no_reservation`
observed 65,536 managed bytes instead of zero after `engine.clear()`. Determine
whether a worker still owns a reservation or accounting is incorrect. Verify
the ownership contract with a deterministic regression test before accepting
this PR. The last integration run had 4,630 passes, 1 failure and 148 skips.

Reproducer: use a 2 MiB engine, a 512 × 512 grid fixture and retain 40
96 × 64 results at `(9i, 7i)`, alternating blocking and async reads. Clear
the engine; verify retained pixels and inspect outstanding owners. Do not
change the expected charge to 65,536 or discard the retained results to pass.
Also run concurrent readers with a sampling thread: both `used` and `peak`
must stay within the fixed ceiling even if sampling misses a short excursion.

### 5. Resource admission and bounded scheduling

**Deliverable:** bound retained async demand, prefetch and ready decode jobs. Window large reads,
apply backpressure, release cancelled work and avoid charging shared work twice.
Test head-of-line blocking, starvation and forward progress under contention.
Measure queue depth, latency and throughput under normal and saturated loads.

#### Scheduler rules

1. Keep distinct bounds on retained demand tasks, speculative tasks and
   ready decode jobs. A bounded worker count alone does not bound queue
   memory. Use one shared admission path for single, batch and stream reads.
2. On saturation skip speculation first. Do not silently drop demand.
   Backpressure producers without blocking an executor needed for completion.
   If the API must reject admission, return its documented typed error and
   increment the corresponding refusal counter.
3. Split large reads into runnable bands. A smaller fitting request may pass
   a blocked head only with bounded overtaking; reserve progress for the older
   request. Keep policy thresholds internal and record them in experiments.
4. A waiter on a shared claim does not hold redundant decode capacity. Drop
   one waiter without cancelling a producer still needed by others. Wake
   waiters on success, error and cancellation, including non-cacheable results.
5. A plan is not a reservation. Acquire a producer claim only when admitted
   work is about to fetch or decode, not when a future descriptor is discovered.
   Recheck ready data and other producers at that point. If visible demand
   joins lower-priority work, promote the producer and its required queued
   prerequisites instead of making demand wait behind the entire scan.
   Do not launch a duplicate decode or force an in-flight transfer to restart.
6. Never block a window on a waiter while it owns runnable work another
   window needs. Drive ready producers and publish completed claims before
   suspending. Nested derived reads (including composed Deep Zoom levels)
   obey the same limits and existing recursion guards.

**Gate:** test with barriers. Fill the prefetch lane, submit demand and prove it runs;
hold a large grant while issuing small reads and prove eventual large-read
progress; cancel a queued read, a running read and a joined waiter. Drain and
assert all active, waiting and queued gauges return to their starting values.
With a blocked scan, request a tile far ahead from a viewer. First test an
unclaimed descriptor, then an already queued producer. In both cases the
viewer must progress without draining the scan. Force two windows to join
each other's independently runnable producers and verify both finish.

### 6. Batch and streaming primitives

**Deliverable:** introduce `read_batch`, `read_stream`, `read_stream_unordered`
and their `_with` variants on the existing executor. Preserve input order by
default in Rust, Python and JS. Support async consumption, blocking `Iterator`
and binding equivalents. Ordering is a caller contract, independent of hints.
Test slow consumers, drop cancellation and tight budgets including retained
outputs plus upcoming decode and I/O space. Preserve single-read performance.
Establish a simple bounded baseline before adding format-aware planning.

#### Delivery contract

```rust
let batch: Vec<Image> = slide.read_batch(requests).await?;
let mut stream = slide.read_stream_with(more_requests, options);
while let Some(result) = stream.next().await {
    consume(result?);
}
// Opt in to receiving ready results without waiting for earlier indices.
let mut ready = slide.read_stream_unordered_with(other_requests, options);
while let Some((index, result)) = ready.next().await {
    consume_at(index, result?);
}
// Blocking counterpart implements Iterator<Item = Result<Image>>.
for result in blocking_slide.read_stream(requests_again) {
    consume(result?);
}
```

- Accept `IntoIterator` of requests. `_with(requests, options)` applies one
  copied preference set to the operation. Preserve input ordinals including
  duplicates. Empty input returns an empty vector or immediate `None`.
- Batch requires finite input. Return `Result<Vec<Image>>`; first failure
  **in request order** wins, cancel later unneeded work and release retained
  results. Under `Fixed`, check combined output plus the largest minimum
  working band before starting. Recommend streaming when it cannot fit.
- Both streams are lazy. Ordered `next().await` returns `Option<Result<Image>>`.
  Unordered `next().await` returns `Option<(usize, Result<Image>)>` with the
  original zero-based input index, assigned before scheduling. Blocking
  iterators have the corresponding item types. Use distinct methods rather
  than a runtime flag changing the item type.
- Every submitted position in a fully drained stream produces exactly one
  outcome, including duplicates and failures. An item error does not end the
  stream. Ordered errors occupy their input positions; unordered errors carry
  their indices. Exhaustion stays `None`. Bindings must preserve this mapping
  and document iteration, error handling and early close.
- Unordered means ready items can pass a slow predecessor, **not** a promised
  file order, strict wall-clock completion order or randomized training order.
  Scheduling still respects dependencies, memory, fairness and paint order.
  Share the execution path; only delivery constraints and their costs differ.
- Bound running reads, outstanding output bytes and pulled-but-not-started
  descriptors independently. Ordered delivery tracks `next_to_emit` and a
  bounded reorder buffer. Unordered delivery still bounds the ready queue
  and charges its results until handoff. A slow consumer cannot cause either
  mode to accumulate unbounded completions.
  Stop pulling when the consumer stalls. Dropping the stream or batch future
  cancels its interests, not shared producers still needed elsewhere.
- Under `Fixed`, leave room for the next working band, not merely its output.
  Example: a held 48 KiB result plus a 224 KiB next read exceeds 256 KiB.
  Deliver the held result before admitting the next read; do not deadlock,
  fail a feasible sequence or raise the budget.

**Gate:** test empty, singleton, duplicates, reversed completion, `[good, bad, good]`,
an infinite counted iterator consumed for three items, an intentionally slow
consumer, a blocked first item and drop during storage. Reproduce the 256 KiB
case over 35 requests repeatedly. Compare each output to individual reads.
Use explicit started/cancelled signals in the fake backend before releasing it.
Run both modes with seeded completion permutations. Hold index 0 while a
later index is ready with sufficient room: ordered must wait, unordered must
allow progress. Reassemble by index and compare every outcome to single
reads. Check for lost or duplicated indices, including duplicate rectangles,
early failures and cancellation with a full ready queue.

**Deferred:** a declarative grid or tissue-mask generator may eventually
describe large workloads compactly. Start with lazy request iterators; do not
add a separate `read_grid` execution API or require an ML framework in core.

### 7. Format-aware planning and smart lookahead

**Deliverable:** exploit known future work even without user hints.
Compare the new planner with step 6 on identical input and delivery mode.
Do not require the caller to sort requests.

Formats describe native chunks, dependencies, physical ranges and estimated
costs. The shared planner uses that information to deduplicate work, merge
profitable ranges, reuse decodes and release chunks after their last consumer.
Bound lookahead by available resources and preserve the selected delivery contract.

Validate tile offsets in TIFF/SVS, restart segments in NDPI, CZI subblocks,
MRXS file placement and iSyntax dependencies where supported. Compare against
PR 6 on aligned, overlapping and scattered requests. Report decodes, bytes,
GETs, peak memory and throughput, not just elapsed time.

#### Decision model

Build **one planner**. Step 7 provides legal alternatives and uses known
work under `Auto`. Step 8 adds intent and prediction. Step 10 improves how
backends execute the selected work. Local planning must not wait for step 10.
Do not encode `Scan => {gap, depth, concurrency}` or a cross-product table
of `(format, hint, backend) => settings`. Neither can distinguish two files
of the same format with different placement, or two walks of the same file.

```mermaid
flowchart TD
    A["Explicit requests and output order"] --> P["Bounded execution planner"]
    B["Geometry, physical ranges and codec capabilities"] --> P
    C["Ready data, shared work and remaining resources"] --> P
    D["Latency, bandwidth and decode estimates"] --> P
    E["Workload intent and session history"] --> P
    P --> F["Range grouping, retrieval and readahead"]
    P --> G["Decode, retention and composition"]
    F --> H["Ordered or indexed as-ready delivery"]
    G --> H
    H --> I["Consumption, cancellation and released capacity"]
    I --> P
```

| Input | How to use it |
|---|---|
| Required work | Explicit requests, output order, validated geometry, legal decode units, object versions and dependencies constrain what is correct |
| Observed state | Check cached ranges, in-flight claims, grants, queue occupancy and available output room before committing work. Recheck after waiting |
| Estimated cost | Compare startup and transfer time, parallelism, decoder work, scratch space and expected reuse. Handle uncertain estimates with the [policy register](#policy-register) |
| Workload hint | Weight throughput, responsiveness or avoided work; never treat a hint as evidence that a particular future read exists |
| Prediction | Guessed future viewports or neighboring bytes are expendable. Admit only when profitable and not displacing demand |

Preserve the cheap path for a ready hit or trivial single request. Resolve
only the dependencies needed for the bounded window, not the whole slide.
Reconsider uncommitted choices when a window refills, a new object or level
appears, physical density changes, a consumer slows or resource pressure
changes. Avoid rebuilding a plan per pixel or undoing useful in-flight work
on every sample. A valid decision can be **no readahead at all**.

#### Structural planning and late decisions

| Layer | Reuse | Reconsider |
|---|---|---|
| Structure | Validated geometry, native identities, object versions, crops, prerequisites and resolved offsets | Extend consumer links when the window grows; retire descriptors as consumers leave |
| Execution | Completed work and valid in-flight producers | Range groups, transfer depth, decode coverage, priority, admission and retention as conditions change |

Resolve structural facts incrementally and reuse them across refills. Load
immutable index pieces lazily, coalesce concurrent loads and cache parsed
tables within metadata budgets. For example, a TIFF offset table or NDPI
restart index may be retrieved in pieces, while another format may already
have its directory at open. Do not scan an iterator for every level, fetch
all indexes on `Scan` open, or promise a table can never be evicted. Verify
that a warm hit need not reload location tables. Count metadata I/O separately.

Start delivering from a small useful prefix while later descriptors resolve.
Overlap retrieval, decode and delivery; dispatch independent decodes as their
inputs arrive rather than waiting for the slowest range in the window. Change
unstarted work first. Do not cancel useful transfers for marginal plan gains.

**Already queued single reads are known work.** Opportunistically group
compatible outstanding demand across `read` calls, batches, streams and
Deep Zoom. Keep per-caller outcomes, deadlines, cancellation and ownership
separate. Never add a coalescing timer to an immediately runnable read or
spawn a planning task for an all-hit local read. A sequential loop that waits
after each `read` still reveals no future calls. Compare isolated calls,
concurrent single reads and an explicit stream on the same trace; measure
planning overhead and first-result latency, not just reuse.

#### Legality before preference

First determine which alternatives satisfy object identity, codec coverage,
dependencies, memory limits, sink layout, cancellation and delivery order.
Only then rank feasible choices by estimated cost and workload intent. No
score can legalize an invalid range, cross-version join or infeasible grant.
This separation need not materialize every possible plan or require a new
public trait. Recheck mutable constraints at execution.

**Differential test:** use a seeded test-only chooser among legal options
instead of the production cost model. Vary merge/split, compatible partial
vs full decode, ready-job order, retention, speculative work and window
refills. Reuse golden fixtures, fuzz inputs and concurrency stress cases.
Record the seed, trace and choices so failures can be replayed. Compare valid
pixels, dimensions, format, delivery semantics and deterministic validation
errors against ordinary reads; compare unordered results by index. Check
progress, bounded peaks and released claims. Random testing provides evidence,
not proof that all schedules are correct.

For malformed data, a legal partial decode may never visit damage that a full
decode encounters. Preserve the codec's documented validation boundaries;
test corrupt data inside and outside required spans separately. Do not demand
identical incidental failures for untouched bytes, weaken required checks or
classify an error in required pixels as successful output.

#### Lookahead windows

Track useful work, not just a number of requests. These are logical bounds,
not a requirement for six queues, six worker pools or six public settings.

| Window | What the planner may do | What limits it |
|---|---|---|
| Planning | Resolve upcoming descriptors, geometry, sharing and ranges | Iterator demand, descriptor bytes, planning CPU and marginal reuse |
| Storage | Announce or fetch needed compressed spans | Unique missing bytes, service conditions, available slots and memory |
| Decode | Prepare prerequisites and run legal full or partial decodes | CPU permits, scratch, decoded capacity and delivery priority |
| Retention | Keep reusable chunks or intermediate dependencies alive | Remaining consumers, cost to recompute, pins and cache pressure |
| Composition | Paint ready crops into distinct outputs | Output reservations, layout, paint order and blocked earlier results |
| Delivery | Hold completed results until consumed according to the selected mode | Retained bytes, consumer pace and bounded reorder or ready capacity |

Advancing one window does not advance all others. Resolving a descriptor
does not allocate an image. Announcing a range does not commit to decoding
it. Permit deeper retrieval than decode on a long-latency path, or skip
retrieval entirely on warm data while still sharing decode work. Reserve
room for the earliest deliverable result and its prerequisites. Stop pulling
on backpressure and release interests on cancellation.

For example, 100 crops may use one 2056 × 2464 RGB8 subblock (~14.5 MiB),
100 distinct 256² RGB8 tiles (18.75 MiB), or 100 distinct large subblocks
(~1.4 GiB if fully decoded together). These are payloads, excluding scratch
and outputs, **not recommended window sizes**. Count unique work and the
simultaneously live set, not the sum of all potential future allocations.

Exercise a large descriptor-only workload (e.g. 100,000 shuffled patches)
without making that count a default, minimum or ceiling. Bound descriptor
bytes, chunk references, consumer edges, index overhead and planning CPU.
Account explicitly for this state in the memory ledger or a documented
structural bound. Never require building the full graph before first output.
Even all-new chunks may expose adjacent spans, dependency reuse or useful
parallelism. Stop expanding when marginal benefits no longer justify cost.
Compare ordered retention or recomputation with unordered tile grouping;
never retain a decoded tile indefinitely merely because it has a distant use.

#### Backend-independent execution

| Source | Candidate operations, never automatic prescriptions |
|---|---|
| RAM or warm page cache | Skip redundant I/O. Deduplicate dependencies, reuse decodes and buffers, schedule composition |
| Local NVMe or SSD | Overlap bounded reads with decode, compare aligned range grouping with independent reads |
| Seek-sensitive disk | Compare physical ordering and adjacent spans against delivery delay and extra bytes |
| Memory-mapped file | Compare selective page advice, normal paging and no advice. Avoid faulting an entire mapping or forcing pages in just to inspect residency |
| NFS or SMB mount | Treat filesystem semantics as distinct from performance. Use observed service cost; a path is not proof of low latency |
| HTTP, S3 or browser | Bound range fetches, respect object identity, cancellation and backend capabilities; prefetch compressed data without forcing output allocation |

Use optional backend capabilities, not mandatory platform calls. OS hints
are advisory: unsupported advice must fall back to ordinary reads with the
same bytes. Avoid competing with effective kernel readahead. Compare cold
and warm paths separately, including physical bytes or page faults where
measurable. Do not equate a mapped access with a disk read or a cache hit.

#### Format facts and worked layouts

Allow the format/codec to describe chunk identity, object/version, geometry,
compressed spans, dependency edges, minimum independent decode unit, legal
crops/reductions, direct-output compatibility and estimated work, scratch
and output sizes. These are facts or estimates, not commands to fetch a
particular number of bytes. Preserve a cheap implicit representation for
simple layouts and a demand fallback when placement is unknown.

Consider the same row-major request sequence `A B C D E F G H` with the same
`Scan` hint, JPEG codec and SVS tile dimensions. Brackets show file order;
dashes represent **unneeded bytes**, not distance on the slide.

```text
Logical tiles:       A B C D          Contiguous: [A][B][C][D][E][F][G][H]
                     E F G H          Fragmented: [A][F]----[C][H]----[B][E]----[D][G]
```

The first file may benefit from contiguous retrieval. In the second, if the
window contains all eight requests, consider grouping `A/F`, `C/H`, `B/E`
and `D/G` independently. Only an explicitly unordered stream can deliver `F`
before `B`; a batch still returns input order. If only `A` is known, do not pretend `F` is
required. With MRXS, `A/D/F`, `B/E` and `C` may instead be in three objects:
schedule across them but never merge offsets across object boundaries.

Now hold the file fixed and change only the request sequence:

| Walk of the same level | Opportunity or risk |
|---|---|
| Row-major over row-major placement | Nearby bytes may serve several upcoming outputs |
| Column-major over that placement | Consecutive requests may be far apart. Blind sequential prefetch may be wasted |
| Tissue-only or sparse | Skipped coordinates are not future demand. Suppress unnecessary spans |
| Overlapping or misaligned | A 224² patch can cross several 512² native tiles; share each tile until its last planned crop |

Re-evaluate as a dense region becomes sparse or compressed sizes change
mid-stream. The differences above must be expressible without adding another
public `AccessPattern` or a vendor-specific branch to the scheduler.

#### Per-range and per-chunk comparisons

For a candidate merged span, take the **union** of compatible required ranges
in the window. Subtract ready coverage and work already promised by existing
flights to find missing bytes. Compare the actual transfers for the merged
and separate plans, including bytes fetched again across cached holes,
alignment and legal split boundaries. Do not count overlaps twice. Predicted
reuse is uncertain, not equivalent to a supplied request.

```text
[A]--4 KiB--[B]---------512 KiB---------[C]--8 KiB--[D]
[A]--4 KiB--[B][E][F][G][H][I][J]       [C]--8 KiB--[D]
```

With only `A–D` needed, two groups may beat one large span. If `E–J` are
also required and fill the central gap, the additional wasted transfer can
nearly disappear. If those bytes are cached, merging can waste them again.
Compare critical-path completion, parallelism, slot pressure, transfer cost,
memory and first-result delay using the [worked cost examples](#worked-examples-not-production-formulas).
No single slide-wide merge gap can express all three cases. Use the same
rule for batched spans and requests meeting in the queue.

For each reusable native chunk compare **one full decode plus retention**
with **all necessary partial decodes** over the known window. Include shared
compressed input and prerequisites only once where reusable. For NDPI/VMS,
consider actual restart spans, not just the patch rectangle. For CZI JPEG XR,
many crops may justify a full subblock; a sparse request or tight budget may
favor legal partial work. For iSyntax, preserve shared wavelet prerequisites
through the last dependent crop. Reject infeasible plans before ranking costs.

#### Planning algorithm

Keep format-specific parsing in the format implementation. Use a common
internal description per output: ordinal, target rectangle, native chunk
identity, source crop, destination crop, dependency IDs, object/version and
byte ranges when known, estimated compressed/decoded/scratch bytes and whether
partial decoding is legal. Unknown placement is valid: fall back to ordinary
demand reads rather than guessing physical adjacency.

1. Pull a bounded prefix. Resolve geometry and dependencies using the same
   validity, orientation, reduction and clipping rules as single reads.
2. Group compatible work by object version, image, level, chunk, decode
   parameters and representation. Never share incompatible color conversions,
   partial coverage or reductions. Preserve format paint order for overlaps.
3. Count remaining consumers in the window. Join existing claims before
   reserving work. Prefer one full decode when it covers several requested
   crops more cheaply than repeated partial decodes and fits the budget.
4. Sort known ranges **per object** by offset. Merge only if saved request
   latency justifies gap bytes, size limits and memory cost. Never span files.
   Issue bounded I/O for known future requests while current reads decode;
   announcements alone must not allocate output images or start CPU decodes.
5. Prioritize progress for the ordered head or useful ready work in unordered
   mode. Compose available results, release window-local references at last
   use and honor the selected delivery contract. Refill as
   capacity returns. Do not require permanent cache admission for planned reuse.
6. On cancellation remove outstanding interests, release grants and ignore
   obsolete speculation. Bytes already fetched may remain in a bounded cache.

#### Implementation sequence and failure behavior

Start with a pure planning test over synthetic descriptors, then connect it
to the existing claim and admission paths. Add backend optimizations after
the reference and optimized paths agree. An equivalent simpler implementation
is welcome. Do not fork the codec or pixel composition logic for lookahead.

| Event | Required behavior |
|---|---|
| Iterator yields a request whose geometry fails validation | Save the error at its ordinal. Do not let discovering it early change which batch error wins or suppress preceding stream items |
| Previously missing data becomes ready while waiting for capacity | Join or reuse it and give back unneeded reservations. Do not fetch or decode it a second time |
| A merged speculative range fails | Do not poison unrelated outputs. Recover required subranges through the demand path within its retry and cancellation limits; report actual demand errors at the correct index |
| An ordered result is waiting behind slow earlier work | Bound retained successors and keep progress possible for the head. Never rely on delivering a later output to free the only room the head needs |
| One consumer cancels or changes direction | Remove only its interests. A shared producer still needed by another consumer must keep running |
| A plan cannot fit | Shrink the window, drop optional work, then try the smallest legal demand unit. Fail explicitly only if demand itself cannot fit or another documented limit applies |

Keep speculative descriptors cheap. Refilling a sliding window should reuse
valid range and dependency information instead of reparsing every future
request on each output. Measure planning cost separately on a warm-hit trace.

#### Controlled range fixture

This example tests **why** an execution decision changes. Numbers below are
fixture parameters, not defaults. Start with an exact-range fake backend,
one immutable object, a single serial slot, no block rounding, no outstanding
claims, sufficient memory and no other work. Use a virtual clock. Request
two 64 KiB payloads at half-open offsets `[0, 64)` and `[576, 640)` in KiB.
The gap is 512 KiB. Both outputs are known and the objective is time to
complete the pair. Model service as startup plus transferred bytes divided by
rate, with 25 ms startup. Ignore identical decode cost in this isolated test.

| Only the transfer rate changes | Two 64 KiB reads | One 640 KiB read | Cheaper feasible plan |
|---|---:|---:|---|
| 100 MiB/s | 51.25 ms | 31.25 ms | Merge |
| 5 MiB/s | 75 ms | 150 ms | Separate |

Exercise the planner first with `Auto` in step 7, then repeat with `Scan`
in step 8. Supply the cost observations explicitly in the test or warm the
estimator separately. Test cold-start fallback independently. Keep the same
hint, pixels and request order across the following variants:

1. Move the second payload immediately after the first. With one slot and
   no gap a single range saves a startup even on the slower link.
2. Restore the gap and add independent upcoming consumers covering its
   contents. With the slow rate, all 640 KiB are now useful. Compare against
   the complete set of separate transfers, not the original two alone.
3. Keep those consumers but supply the central bytes from a ready cache.
   The useful bytes missing from storage return to 128 KiB. Check the actual
   backend transcript, not merely the requested logical coverage.
4. Put the two original payloads in different object versions. Never combine
   them, even if an arithmetic cost comparison favors it.
5. Restore the original ranges but allow independent concurrent transfers.
   Compare the new critical path using the backend's shared bandwidth model;
   the serial table no longer predicts the answer.

Verify output bytes, order, number and extent of physical transfers, and
release of reservations. Repeat the layout contrasts on local fixtures and
real storage under the [portability gate](#portability-gate). Do not require
an OS or remote service to reproduce virtual-clock timings.

#### Format acceptance cases

| Format | Knowledge to exploit | Specific correctness risk |
|---|---|---|
| SVS / tiled TIFF | Tile offsets, lengths, edge tile extents | Logical neighbors need not be consecutive in the file |
| NDPI / VMS | JPEG restart intervals and legal partial spans | Missing restart index requires fallback |
| CZI | Subblock extents, physical offsets and mosaic overlap | Sorting I/O must not change paint order |
| MRXS | Logical tile mapping into data files | Equal offsets in different files are not equivalent |
| iSyntax | Wavelet dependencies shared across regions | Keep prerequisites until every consumer finishes |
| DICOM WSI | Frame identifiers, fragments and placement | Sparse or fragmented frames invalidate simple stride arithmetic |
| VMU | Raw row stride and contiguous runs | Respect padding and image boundaries |

**Gate:** only enable paths supported by the parent decoder. Acceptance fixture: four
256 × 256 quadrants of a single cold 512 × 512 native tile in one window,
in shuffled order. For the full-tile path require one payload fetch, one
decode, four correct crops and no dangling pin after delivery. Count metadata
I/O separately. Repeat with disjoint tiles, repeated offsets across files,
incompatible reductions, a truncated payload and a window smaller than the
input. Compare planned results byte-for-byte with single-read results.

### 8. Workload-aware execution

**Deliverable:** choose among safe strategies already supported by the
planner. Allow a slide default via `OpenOptions` and per-operation overrides via
`ReadOptions`. Keep sessions independent while sharing slide resources.
Treat hints as preferences, never changes to pixel semantics or resource limits.

| Pattern | Policy to evaluate | Primary evidence |
|---|---|---|
| `Auto` | Robust default using observed locality | Baseline across all traces |
| `Scan` | Favor sustained consumption and planned reuse; look further only where useful, avoid one-pass pollution | Patches/s, decodes, peak bytes |
| `Interactive` | Prioritize visible work, short directional prefetch, session locality | Viewport p95/p99, cancellation |
| `Random` | Limit speculation, prefer economical partial reads, exploit known batches | CPU, GETs and bytes per patch |

**Gate:** compare Auto, correct hints and deliberately incorrect hints on the same
traces. Keep policies only where measurements justify them. Do not weaken
Auto to manufacture a hint advantage. Defer separate optimization objectives.

#### Policy selection

```rust
let slide = engine.open_with(source, OpenOptions::default()
    .access_pattern(AccessPattern::Scan)).await?;
let viewer = ReadOptions::default()
    .access_pattern(AccessPattern::Interactive).session_id(42u64);
let image = slide.read_with(request, viewer).await?;
let scan = slide.read_stream(requests); // still inherits Scan
```

Resolve **intent** once per operation: explicit `ReadOptions` pattern, otherwise the
open default, otherwise `Auto`. An explicit `Auto` overrides a `Scan` default;
unset is not the same as `Auto`. Never mutate the slide's default. Pass the
resolved hint through single, sink, batch, stream and Deep Zoom paths that
accept read options. Bindings accept `auto`, `scan`, `interactive`, `random`
and reject unknown values. Keep option names idiomatic (`access_pattern`
versus `accessPattern`). Hints cannot change the pixel or delivery contract.

**Do not freeze the plan when resolving intent.** Use the [decision model](#decision-model)
for each eligible range, chunk and refill. The following describes how to
value future work, not preset execution depths. Identical decisions across
hints are acceptable when the evidence supports them.

| API | Known information | Speculation boundary |
|---|---|---|
| `read`, `read_into` | Current request, its dependencies and already registered shared work | Later calls are unknown. A scan hint alone does not reveal the next offset |
| `read_batch` | Explicit finite input, planned in bounded windows | Do not assume more requests after the batch |
| Both stream modes | Only the pulled prefix and existing shared work | Do not exhaust the iterator to discover reuse |
| Deep Zoom | Requested tiles, dependencies and concurrent visible work | Predictions are lower priority than requested tiles; invalidate stale predictions |

`Random` disables *guessed neighbors*, not lookahead into known requests.
For native tile IDs `82, 17, 95, 82, 41, 17, 83, 95`, a compatible cold
window can plan five distinct producers for eight ordered outputs. Tile
numbers 82 and 83 do not establish physical adjacency; check their offsets.
`Interactive` can exploit the same known sharing without waiting to build
a large speculative group. For consistent panning, consider the leading
edge of the viewport; prefetch bytes only, decode ahead, or do neither
depending on available CPU, storage and headroom. On reversal drop obsolete
speculative interests, not still-requested results.

| Decision | Scan | Interactive | Random |
|---|---|---|---|
| Inputs | Known sequence and observed progression, not assumed physical order | Visible work and recent same-session viewports | Explicit requests and shared state |
| Lookahead | Grow bounded window while useful work fits | Short directional prediction after consistent motion | No guessed neighbors; still plan a supplied batch |
| Store | Coalesce profitable physical spans; overlap GETs and decode | Avoid delaying visible data for larger speculative ranges | Independent parallel ranges; avoid expensive gaps |
| Decode | Reuse native chunks across upcoming crops | Prefer immediately useful work | Partial decode when cheaper; full when known reuse justifies it |
| Admission | Avoid retaining one-pass fully consumed tiles | Protect useful recent working set | Avoid one-off pollution, allow demonstrated reuse |
| Cancellation | Stop expanding the window | Invalidate stale direction/zoom predictions promptly | Cancel independent interests separately |

`Auto` is the control: retain good existing locality detection; never remove
an optimization solely to make another mode win. The prototype Scan policy
first looks up cached tiles and joins in-flight work. On a cold miss for a
fully consumed grid-aligned tile, publish to current waiters but skip new
long-term retention. Partial windows retain their reuse path. Do not evict an
existing warm entry merely because a scan touches it.

For interactive prediction, key history by slide and session; keep level,
recent viewport bounds and motion direction. Reset prediction on zoom, jump
or reversal. A session hint is not authentication or cache isolation. Hash
`session_id(impl Hash)` without storing raw IDs; non-interactive reads ignore
it. Keep history bounded. Prototype starting point: at most 256 sessions,
least-recently-used eviction and expiry of histories idle for 65,536 reads.
No public session lifecycle, dedicated per-viewer cache or public `Reader`.

#### Policy tests

Use a bounded, opt-in test or benchmark trace to explain decisions. For each
sampled window record input ordinals, source aliases, known versus predicted
work, missing bytes, joined claims, alternative costs and assumptions,
selected physical ranges, full/partial choices, binding resource constraint
and actual outcomes. Distinguish "nothing useful ahead" from "useful but
blocked by budget" and "prediction invalidated". Do not require allocation
or per-request logging in production; never emit credentials, raw session
IDs or private object paths. A benchmark comparing just the hint labels
cannot establish that planning changed.

- Hold `Scan` fixed. Use identical logical pixels with contiguous and
  fragmented placement, then change traversal on a single file. Include a
  dense-to-sparse transition within one stream. Verify actual backend ranges,
  useful bytes, decode counts, retained bytes and output order, not just the
  chosen hint. Use controlled costs where different plans should win.
- Repeat the same range pair with the gap unused, needed later, and already
  cached. Exercise both queued and planned requests. Test a local source with
  page advice disabled, a warm source requiring no new payload fetches and
  a remote source with a blocked GET. Verify the planner still reuses work.
- Contrast one `Random` call with a shuffled batch containing duplicates.
  Assert no spatial guesses and one producer per compatible shared cold tile
  in a window with sufficient room. Force a small window and verify progress
  without requiring reuse across evicted windows.
- Replay one trace under all four hints; compare bytes, dimensions and errors.
  Interleave overrides on cloned handles and check subsequent default reads.
- Scan a warm tile, then a cold aligned tile with concurrent waiters, then
  overlapping partial patches. Check reuse, waiter delivery and admission
  separately. Test that a large scan does not evict a hot viewer set needlessly.
- Pan right several times, reverse, jump and zoom. Record useful versus stale
  predicted bytes. Interleave a second session moving left; neither should
  steer the other. Check bounded history after more than 256 sessions.
- Random single reads must not issue speculative spatial neighbors. A random
  batch must still deduplicate known chunks, exploit safe ranges and return
  original order. Measure CPU and bytes **per successful patch**.

#### Python worker benchmark

Benchmark the step 6 primitives and step 8 policies in a realistic optional
PyTorch DataLoader integration, outside the engine core. Compare a per-item
loop, batch-aware fetching and both stream modes with sequential and seeded
shuffled samplers. Include one process and multiple workers. Construct the
engine and open slides in each worker after process creation; respect fork
guards and do not assume shared in-memory claims or caches across processes.
Keep total CPU and memory comparable, including worker prefetch and buffers.

Measure duplicate decodes across partitions, throughput, first batch, consumer
stalls and aggregate memory. Compare worker-local spatial grouping only where
the sampler permits it. Unordered completion is not a shuffle: if testing a
bounded shuffle buffer, record its seed, size and effect on sample order.
Verify sample IDs and multiplicities against the sampler, including deliberate
repeats. Preserve deterministic order when requested. Do not silently change
training semantics or make PyTorch a required Lamelle dependency.

### 9. Decode, composition and buffer reuse

**Deliverable:** isolate direct-to-canvas decode, recycled buffers, redundant initialization,
color conversion and Deep Zoom composition changes. Split by optimization
where practical.

#### Pixel paths

Start with a direct path only when destination layout, format, stride and
ownership are compatible. Retain a reference fallback for transforms, overlap,
partial edges and codec restrictions. Recycled storage must be fully written
before exposure, including padding and sparse regions. Poison reused buffers
in tests; exercise odd widths, 16-bit samples, channel order, alpha, clipped
edges, decode errors and cancellation. Compare composed Deep Zoom tiles with
overlap against the existing path.

**Gate:** require equivalent pixels and lower CPU, allocation count or copied
bytes without a memory-budget regression. Report all three metrics and peak
charged memory for each optimization separately.

### 10. Storage and remote I/O

**Deliverable:** evaluate range coalescing, local read-ahead, bounded GET concurrency, latency
hiding and cancellation separately from planner changes. Compare local and S3
results independently. Track useful versus transferred bytes, GET utilization,
request count, throughput and tail latency.

#### Local I/O experiment

For L1 compare demand paging, existing follower advice and planned advice
over known physical ranges. Prevent known-prefetch accesses from being
mistaken for new evidence of consumer direction. Include mapped and explicit
reads on cold and warm local files, and NFS/SMB where available. Investigate
decode workers blocked on faults using platform counters or controlled
traces; do not treat every fault as one network round trip.

On supported Linux paths, a nonblocking read probe such as
`preadv2(RWF_NOWAIT)` with fallback to an I/O worker is an experiment, not a
requirement. Handle partial reads, unsupported flags and would-block without
losing byte coverage. Account for probe overhead on warm hits. Filesystem
type is at most a cold-start clue; observed performance takes precedence.
Keep a portable demand path when advice or probing is unavailable.

#### Incremental merged responses

Experiment with publishing complete member spans of a merged response before
the entire body arrives. Preserve a whole-response fallback for custom or
non-streaming backends. Validate object version, response range and complete
required bytes before exposing a member; never bypass required whole-response
integrity checks. A late member still waits for earlier bytes on the wire.

Use a controlled server to deliver a complete prefix, stall, then finish or
truncate the suffix. Check that eligible early decodes can proceed, a partial
member is never published, retries respect limits and no completed result is
emitted twice. Drop one consumer while another still needs the transfer.
Charge backing storage retained by slices and release it after the last owner.
Compare first-result latency, throughput, retained bytes, copies and retry
cost with whole-body collection. Adopt only with measured benefit.

#### Remote I/O

Measure queue depth and slot wait before raising concurrency. Distinguish an
empty planner queue from full GET slots, retry throttling and decoder pressure.
Compare fixed request traces with merging on/off and prefetch on/off, not
several changed defaults at once. Test adjacent, gapped, overlapping and
different-object ranges, short responses, delayed and failed requests, retry,
hedge wins/losses and cancellation. One failed speculative request must not
poison later demand. Check object version and range boundaries on every reuse.
**Gate:** for local runs separate mapping from read-ahead advice; for remote
runs include GET count and transferred bytes even when throughput improves.
Pass the [portability gate](#portability-gate). Do not accept a cheaper scan
that makes viewer tail latency unacceptable.

### 11. Mixed-workload fairness

**Deliverable:** run scans and interactive sessions on the same slide and engine. Compare
isolated and mixed workloads, including 32 viewers. Measure per-session
p95/p99, scan progress, cancellation and global memory use. Protect viewer
latency without starving scans or duplicating caches.

#### Fairness

Start a sustained scan, then introduce paced pan/zoom traces; repeat in the
opposite order. Measure each session from viewport submission until the last
visible tile completes. Record scan progress in time windows during contention,
not just final completion. Compare one viewer, 32 viewers, scan alone and
scan plus viewers under generous and tight budgets. Include simultaneous reads
of the same tile and unrelated slides.

**Gate:** require bounded queues, progress for
each active class, no leaked permits after disconnect and unchanged pixels.
Report viewer p95/p99 alongside scan throughput loss. Reject prioritization
that achieves low latency by indefinitely postponing scan work.

## Research notes

Use this section to avoid repeating dead ends, **not** to choose the design
in advance. `refactor/engine-v2` contains much of an experimental implementation.
At the time of this guide its local HEAD was `b07044f` and some work existed
only in the working tree. The branch was not listed on GitHub. Never assume
the owner has published it or that HEAD contains the newest work.

If available, inspect `ENGINE-V2.md`, `bench/sandbox` and individual changes
with `git show <sha>`. Do not switch the implementation worktree to the WIP,
merge it wholesale or make its presence a build/test requirement. If absent,
continue from the supported parent. Implement the contract in the simplest
way that meets the gates. Record why a materially different approach is
better (less state, stronger invariant, fewer copies or matched measurements).

| Step | Optional local landmarks, not dependencies |
|---|---|
| 1–2 | WIP `crates/lamelle/src/{asynchronous,blocking}.rs` and `crates/lamelle-core/src/api/request.rs`; facade and Bon changes may be uncommitted |
| 3 | `9871048` read/decode/store telemetry; `80980e1` bench records |
| 4–5 | `569a1eb` initial ledger (discard historical automatic mode), `ff5cdbe` shared claims, `1297768` overtaking, `113f3fc` retained tasks, `aac7fcb` decode windows |
| 6–8 | WIP `api/batch.rs`, `api/streams.rs`, `core/exec/read.rs`; `2d31a66` hints. The integrated stream and Scan changes may be uncommitted |
| 9–10 | `057377d` recycled decoder buffers, `55b83fb` VMS sharing, `381df6f` merge overrides, `48af69d` hedge tests |
| Validation | `b07044f` historical gate for `08be92e`, **not** a clean result for the later WIP |

### What the experiments suggest

Historical observations below are scoped to their fixtures and environment.
Do not encode their numbers as policy or promise them as improvements.

| Observation | Consequence for the next experiment |
|---|---|
| A four-core S3 scan sweep saw 1–13 busy GET slots out of 64, median first byte 23.7 ms. More known in-flight reads helped 10 of 12 cells | Check starvation upstream of the limiter before raising concurrency. Compare lookahead against more decode threads |
| SVS and VMS random/viewer were CPU-bound in that sweep. CZI random approached network capacity with repeated ranges | Separate decode CPU from physical I/O; measure refetches before adding prefetch |
| iSyntax 256 KiB or 1 MiB merge gaps cut GETs 45–64%, but scans lost 5–15% and viewer p99 rose up to 19% | Do not install a format-wide gap just because it reduces request count |
| CZI 256 KiB cached blocks improved viewer throughput 24–33% but slowed random reads 11–17% | Compare the same format under multiple hints and budgets |
| VMS high concurrency held many separate copies of scan pieces even though chunks decoded once | Track compressed input ownership as well as decode counts and output buffers |
| A sequential whole-decode hint barely changed NDPI scan throughput; Auto recognized locality by the second read. Removing repeat promotion hurt NDPI random substantially | Measure first-use, reuse and bypass separately. A spatial walk need not be a physical file walk |
| The native hedge estimator once rounded sub-microsecond samples to the “unknown” sentinel. Timing-dependent tests missed it | Represent missing samples distinctly. Test cold start, fast samples, failing duplicate, slot starvation and cancellation deterministically |
| Earlier single-core warm SVS/NDPI telemetry comparisons ranged from −0.72% to +0.41% paired throughput change | Recheck hot cache hits and multi-core contention. This is not a blanket overhead guarantee |

## Validation and release gates

PRs 1–8 form the main stack. PRs 9 and 10 can branch after PR 5 if independent;
retest against the integrated planner and hints. PR 11 follows PR 8. Run the
final gate with all changes combined. Local correctness checks apply throughout.
The sandbox benchmark runbook, timing protocol and performance matrices apply
from the start of PR #4, **not** to the first three PRs.

### Local checks

Identify performance cores on the actual host. Pin the **whole process tree**
on Linux and cap total concurrent local work to four performance cores across
all agents, never efficiency cores. If placement cannot be verified, do not
guess CPU IDs; use the sandbox for heavy work. Keep fixtures synthetic or
small. These are example checks, not permission to run a large benchmark.

```sh
# Set P_CORES to verified performance CPU IDs and JOBS to their count (1–4).
export CARGO_BUILD_JOBS="${JOBS:?set the local job limit}"
export RUST_TEST_THREADS="$JOBS"
run_local() { taskset -c "${P_CORES:?verify CPU IDs first}" "$@"; }
run_local cargo fmt --all -- --check
run_local make rules
run_local cargo check --locked -p lamelle --no-default-features
run_local cargo check --locked -p lamelle-wasm --target wasm32-unknown-unknown
# After step 1; omit -p lamelle-core when testing the 0.2.0 control.
run_local cargo clippy --locked -p lamelle-core -p lamelle --all-features --all-targets -- -D warnings
run_local cargo test --locked -p lamelle-core -p lamelle --all-features --doc
run_local cargo nextest run --locked --cargo-profile ci -p lamelle-core -p lamelle -p lamelle-testkit --all-features --no-fail-fast -j "$JOBS"
```

Check the selected revision's CI filters, fixtures and prerequisites. Report
skipped golden tests separately. Verify the Python extension was rebuilt from
the candidate before running `lamelle-py/tests`; run binding and browser tests
as applicable. A wasm32 compile is not a browser test. A missing fixture or
toolchain is a blocker to report, not a passing result.

### Sandbox runbook

1. Use the approved AWS sandbox only: `waiv-sandbox-dev` profile, `eu-west-3`,
   `waiv-sandbox-euw3-main` cluster, namespace `dev`. Obtain the expected
   sandbox account ID, approved bucket, CPU node pool and read-only service
   account from approved environment configuration. Do not infer
   the expected account from the credentials being checked.
2. Preflight without creating resources. If SSO expired, ask the owner to
   enable it. Stop on any mismatch. Never use the default context implicitly.

   ```sh
   export AWS_PROFILE=waiv-sandbox-dev AWS_REGION=eu-west-3
   export SANDBOX_PROFILE="$AWS_PROFILE" SANDBOX_CLUSTER=waiv-sandbox-euw3-main
   : "${SANDBOX_ACCOUNT:?obtain approved sandbox account ID first}"
   actual=$(aws sts get-caller-identity --query Account --output text) || exit 1
   test "$actual" = "$SANDBOX_ACCOUNT" || exit 1
   ctx="arn:aws:eks:$AWS_REGION:$SANDBOX_ACCOUNT:cluster/$SANDBOX_CLUSTER"
   k() { kubectl --context "$ctx" -n dev "$@"; }
   k auth can-i create jobs.batch
   k auth can-i delete jobs.batch
   k get jobs -o name
   ```

3. Check `AzAvalon/base-images` for an approved Lamelle image. Pin its digest,
   resource requests/limits, architecture, flags and fixture manifest. Build
   parent and candidate independently once per configuration; record exact
   source and binary hashes. Do not send private sources to unapproved services.
4. Use an approved read-only fixture path. Include sidecars for multi-file
   slides. Do not grant additional IAM rights or copy data to a laptop to
   bypass a missing reader. If `bench/sandbox/gate.py` is available, inspect
   its pinned revisions, options and `--help` before reuse; historical scripts
   may compare the wrong SHAs. Otherwise run the parent benchmark CLI in
   sandbox Jobs with the manifest described below. No WIP-only flag may be
   required of the baseline.
5. Set an owner/run label, finite deadline, resource limits and cleanup policy
   per Job. Build independent matrix shards in parallel within quota. Run
   matched sides sequentially in each shard. Keep job names and logs in a
   private run directory; verify outputs before deleting exact owned Jobs.
   Do not delete by shared prefix or clean up another agent's resources.
6. Save sanitized results, checksums and missing-cell diagnostics. Never put
   credentials, presigned URLs, raw private slide data or cluster identifiers
   into published benchmark artifacts. A blocked sandbox run stays pending;
   only quick local smoke checks are a fallback.

### Benchmark protocol

1. Produce a trace manifest with format, fixture version/checksum, source
   (local, shaped remote, real object store or browser), level, patch size,
   ordered coordinates or generator and seed,
   concurrency, session IDs, pacing, hint, memory limit and cache state.
   Store non-sensitive fixture identifiers, not credentials or signed URLs.
2. For each cell build parent and candidate with the same toolchain, features,
   profile, allocator and CPU target. Record SHAs, machine class, threads,
   limits, repetitions and trace digest. Replay the same public operation
   through a version-specific adapter. Mark unsupported operations N/A.
3. Separate open latency from reads. Distinguish fresh engine, empty Lamelle
   cache, cold OS cache and warm repeated passes; do not claim cold storage
   from `engine.clear()` alone. Alternate AB/BA pairs on the same hardware.
   Start with at least five paired repetitions for performance claims,
   increase samples if noise obscures the effect. Never combine unmatched runs.
4. Compare counts and pixel hashes outside the timed region. Record per-pass
   elapsed and CPU time, successes/errors, output pixels, p50/p95/p99, peak
   managed bytes, RSS separately, counters before/after and histogram deltas.
   Use fresh engines for per-pass lifetime peaks. Include sample counts with
   tails; do not average percentiles across pods.
5. Report per-cell paired median change and spread, raw record locations,
   regressions and rejected candidates. Require an explanation and review for
   repeatable regressions, even when overall throughput improves. Treat an
   inconclusive result as inconclusive, not proof of a sub-1% overhead.

| Derived metric | Formula over one matched pass |
|---|---|
| Throughput | Successful delivered outputs / elapsed seconds |
| CPU per patch | Process CPU time / delivered outputs; pool busy time is not CPU time |
| Cache hit ratio | Hits / (hits + producer misses); report bypasses and joins separately |
| Read amplification | `Δbytes_requested / Δbytes_asked`; may be below 1 due to cache hits |
| Prefetch usefulness | `Δprefetch_used_bytes / (Δprefetch_used_bytes + Δprefetch_unused_bytes)` for resolved blocks; disclose outstanding blocks |
| Mean occupied GET slots | `Δservice.sum() / elapsed_ns` over a drained interval; divide by configured slots for utilization |
| Viewport latency | Last required visible tile completion minus viewport submission; report superseded views separately |

Shard a manifest into independent `(format, source, trace, budget, repeat)`
jobs in AWS sandbox namespace `dev`. Keep A/B members together. Cap parallel
jobs to available capacity, avoid competing tests on the same hardware and
collect results per shard. Verify all expected keys exactly once; rerun only
missing/invalid pairs, preserve failures and clean up only resources created
for this run. Compare OpenSlide and FastSlide where pixel semantics match.
No AWS credentials in manifests or Git. For local smoke tests identify
performance cores on that machine rather than hardcoding CPU numbers.

### Portability gate

**AWS is execution capacity, not the target environment.** A fast same-region
S3 result alone cannot justify a general policy. For changes affecting I/O,
prefetch, concurrency, lookahead or workload selection, test the decision
under differing latency, bandwidth and contention, not merely different
bucket names. For CPU/cache-only work vary compute and memory pressure instead.

| Environment | What to vary | What to verify |
|---|---|---|
| Local filesystem | Cold vs warm, mapped vs explicit reads where supported, one vs several readers | No network assumptions, unnecessary fetches or CPU overhead on hot hits |
| Low latency with ample bandwidth | Fast range server and real same-region object storage | Avoid overhead when demand already saturates decode |
| Long latency with ample bandwidth | Increase first-byte delay alone | Hide latency with useful known work; check queue growth and time to first image |
| Bandwidth-constrained link | Cap **shared** throughput independently of latency, including low- and high-latency cases | Reduce wasted gaps and duplicates; more connections cannot multiply the link cap |
| Unstable or shared service | Seeded jitter, slow outliers, competing demand, bounded 429/503 and retry scenarios | No hedge storm, retry amplification, runaway memory or starvation |
| Changing path | Fast → slow → fast in one engine, then concurrent fast and slow backends | Adapt or safely fall back; quantify recovery, oscillation and cross-backend interference |
| Browser / alternate transport | Browser worker clocks and HTTP range semantics or a second supported backend | No dependency on S3-specific timing, credentials or unavailable native signals |

Use a deterministic fake clock and range backend for decision tests. For
performance, run an isolated, **separate** range server or shaping proxy in
the sandbox with a real byte stream, a shared link budget and replayable
delay/error traces. Do not modify host or cluster-wide networking or inject
failures into shared services. Validate delivered throughput and latency
against the intended profile. Label synthetic results separately from real
storage and browser measurements. A simulator tests a hypothesis; it cannot
establish real backend overhead.

Start with a crossed low/high latency × low/high bandwidth sweep, then add
contention and path changes. Select ranges from target deployment traces
when available; otherwise cover distinct cost regimes on both sides of the
decision boundary. Record actual units, profiles, seeds and transport
capabilities. Reserve at least one unseen profile and a different slide or
trace **before** selecting defaults. Do not tune against the holdout; if
used for retuning, reserve a new one. Compare the same traces on parent and
candidate, including cold start and steady state.

Report per-profile throughput, first result, p95/p99, bytes per output,
CPU, memory peak, outstanding work and error rate. For changing paths include
time-series windows before, during and after the change. Explain why the
chosen rule wins or falls back in each regime. A reproducible regression
requires narrowing the rule to the conditions where it helps, improving it,
or keeping the parent behavior. If representative checks cannot run, report
the missing coverage and do not promote a machine-specific default.

### Interaction coverage

**Equivalent-layout fixture:** generate private test variants of a tiled SVS
or TIFF with identical compressed tile payloads but shuffled, column-major or
level-interleaved placement. Use a format-aware writer and update offsets,
byte counts and any affected references. Preserve logical tile indices,
metadata and associated images. Never overwrite the original. Validate the
rewritten fixture independently against the original before using its golden
answers; compare per-tile payload hashes and decoded regions including edge
tiles and every affected level. Record the layout seed and source digest.
Use synthetic fixtures if redistribution rights or format constraints rule
out a real slide. Compare physical transfer traces as well as output pixels.

Test **interactions**, not just one representative slide per extension.
Select targeted comparisons rather than the entire Cartesian product. Use
synthetic equivalent layouts for causal tests and multiple real slides per
relevant format for generalization. Document unsupported cases and separate
fixture effects from policy effects.

| Hold constant | Vary | Question |
|---|---|---|
| Same hint, codec, tile geometry and pixels | Contiguous vs fragmented offsets, density, one vs multiple objects where legal | Does the planner use physical facts instead of the format name? |
| Same file, level and `Scan` | Row, column, shuffled, tissue-only, overlapping and mid-stream transitions | Does readahead follow useful upcoming bytes rather than spatial direction alone? |
| Same traversal | 224, 256, 512 and larger crops, aligned vs misaligned, no/moderate/heavy overlap | Do partial/full decode, lifetime and sharing decisions follow actual coverage? |
| Same format family | Small tiles, strips, large subblocks, supported codecs and compression ratios across distinct slides | Does the rule generalize beyond one geometry or decoder? |
| Same trace and layout | RAM, warm/cold local file, network mount where available, shaped HTTP, S3 and browser | Does the bottleneck shift correctly between CPU, storage and delivery? |
| Same resources and requests | Cold, partial and warm caches; existing claims; fast, slow and intermittent consumers | Are lookahead stages independently bounded and responsive to backpressure? |

Pair each selected contrast with `Auto`, the intended hint and a mismatched
hint. Include constrained memory and mixed workloads where relevant. Prioritize
cases around predicted decision boundaries and hold back a different layout
and trace for validation. Shard independent contrasts, keeping matched sides
together. Record planning CPU and peak descriptor, compressed, decoded and
held-output bytes alongside latency, throughput and wasted transfers. A planner
that saves I/O but spends more time planning than it saves is not a win.

### Minimum comparison matrix

| Axis | Required comparisons where supported |
|---|---|
| Versions | Immediate parent vs candidate; pinned 0.2.0 vs candidate. Use equivalent single reads for historical controls lacking batch API; label the adapter |
| Work | Row and column scans at 224/512, overlapping crops, random 224/512, pan/zoom, slow consumers, mixed scan/viewer |
| Delivery | Sequential calls, concurrent single reads, batch, ordered and indexed unordered streams. Compare first result, retained output bytes and throughput on the same input |
| Sources | Same fixture versions on local, shaped remote and real storage; cover the portability gate, multi-file, sparse and large-chunk cases |
| Resources | Single and multiple decode threads, `Unbounded` and representative fixed budgets, including one tight case |
| Viewers | Single session, 8 × 6 and 32 × 2 (sessions × in-flight reads), shared slide and separate slides |
| Hints | Auto vs appropriate and deliberately inappropriate hint on identical traces. A/A control when attributing small differences |

From PR #4 onward run the relevant subset and explain exclusions. For final
integration run the whole applicable matrix and full correctness suite.
Compare OpenSlide and FastSlide where available; report unsupported cells
explicitly. Tolerances for external decoder comparisons are not permission
to loosen Lamelle-to-Lamelle equivalence.

### Definition of done

- [ ] One assigned change; no unrelated tuning or dependency on later PRs.
- [ ] Public examples and migration notes compile on the supported features.
- [ ] Architecture rules, formatting, lints, tests, doctests and affected
      bindings checked. Failures, unavailable checks and skips itemized.
- [ ] Pixel, error and cancellation behavior checked against the reference.
- [ ] Ownership, peak charge and progress tested where applicable.
- [ ] PRs #1–3: existing benchmark targets still build; no timing gate.
- [ ] PR #4 onward: matched evidence against parent and 0.2.0 attached, or
      explicitly pending. No unverified performance claim or hidden per-cell regression.
- [ ] Each tuning decision records contextual inputs or evidence for its default,
      cold-start behavior, alternatives, holdout results and rollback criteria.
- [ ] Next agent can reproduce the result without the WIP or this conversation.

### Handoff template

Copy this into each PR description or the project handoff if no PR was opened.
Do not mark a step complete with unresolved required gates.

```text
Step / scope / non-goals:
Guide revision / branch / parent SHA / candidate SHA / historical baseline:
Public migration example and affected consumers:
Implementation choice, rejected alternatives and evidence:
Policy decisions changed or retained, evidence and fallback behavior:
Exact checks, environment, pass/fail/skip counts and blockers:
PR #4 onward only — trace IDs, sanitized artifacts, repeats and per-cell deltas:
Unresolved correctness or performance risks and rollback plan:
Next unblocked step and its parent:
```
