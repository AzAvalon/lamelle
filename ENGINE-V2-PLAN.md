# Lamelle engine V2 — pull request plan

Split the integration work into independently reviewable PRs. Keep structural
changes separate from execution changes so a regression can be traced to the
PR that introduced it. This document is self-contained. The experimental
`refactor/engine-v2` checkout has a separate `ENGINE-V2.md` audit; neither
that checkout nor its uncommitted changes are included on this docs branch.
Numbers below are planning labels, not GitHub IDs.

## Instructions for the next agent

1. Read `CONTRIBUTING.md`, `ARCHITECTURE.md`, `BENCH.md` and applicable
   directory instructions. Check `git status --short --branch`, `git remote -v`
   and `git log -1 --oneline`. The pinned 0.2.0 reference is
   `b1352d827108987216a619eb432031e5b2f12e15`. Fetch `origin/develop` and
   record any drift; do not silently substitute a newer performance baseline.
2. Check existing PRs and the latest handoff before choosing work. If starting
   fresh, assess step 0 first, then implement **only step 1** on a new branch
   from `origin/develop`, not this docs branch or the experimental branch.
   For stacked work use the agreed parent PR head and target that branch.
3. If reusing the experimental implementation, ask the owner to attach its
   worktree or provide a snapshot. Do not assume a branch name captures
   uncommitted files. If unavailable, implement from the pinned sources and
   this plan, noting what could not be compared. Never reset or clean another
   checkout to extract a change.
4. For step 1, inventory Rust exports, feature flags and binding imports first.
   Move the implementation mechanically, then wire the thin facades and migrate
   callers. Keep request construction and execution behavior unchanged.
   Use separate commits for mechanical moves and API wiring to ease review.
5. Inspect the parent revision's `Makefile` and CI workflows before running
   checks. Use the validation gates below, respect CPU limits for builds and
   tests too, and never commit credentials or private slide data. If a gate
   fails, reproduce it on the parent before attributing it to the PR.
6. End each PR with a handoff in its description: step, parent and candidate
   SHAs, scope, public migration examples, exact checks and skips, benchmark
   artifacts and deltas, unresolved risks, and next unblocked step. Stop for
   review; do not merge or publish a release without explicit approval.

## Prepare the stack

1. Verify the pinned 0.2.0 baseline above and record the actual parent SHA.
2. Preserve `refactor/engine-v2` and its uncommitted changes as the integration
   reference. Inventory changes by PR, including bindings, tests and docs.
   Split mixed commits by responsibility rather than replaying them wholesale.
3. Start from the pinned base. Each PR must build, pass its own tests and be
   usable without any later PR. Include migration notes with each breaking
   change. Compare the completed stack against the integration reference.

## Delivery order

### 0. Reproducible benchmarks (if needed)

Reuse `bench/sandbox` from the experimental work if available. Before extracting
engine changes, verify that the
harness can replay identical request traces against the baseline and candidate,
record build and machine settings, compare pixel fingerprints and report
results per format and workload. Submit missing harness support separately.
Do not require V2-only telemetry to run the baseline.

### 1. Workspace and public API isolation

- Move shared implementation into `lamelle-core`. Make `lamelle` the curated
  Rust facade; have `lamelle-py` and `lamelle-wasm` consume core directly.
- Expose async `Engine`, `Slide`, streams where available and `DeepZoom` at
  the facade root, with synchronous counterparts under `lamelle::blocking`.
  Omit blocking on browser WASM. Keep the same method names and shared types.
- Share execution, caches and scheduling. No public `Reader`, extra pixel
  copies, new runtime for local blocking reads or blocking of async workers.
- **Gate:** equivalent pixels and execution paths, native and WASM builds,
  binding tests and no measurable performance regression. No new policies.

### 2. Idiomatic Rust API and Bon

Use Bon for `ReadRequest`, keeping the finished request a plain value:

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
  inputs, no additional heap allocation or measurable runtime regression.

### 3. Stats and observability

- Expose `engine.stats()` for shared resources and `slide.stats()` for
  slide-specific activity. Document units, scope, snapshot semantics and
  counters that overlap. Record reads, decodes, cache activity and storage work.
- Use cheap counters without per-read allocations or a global hot-path lock.
  Expose useful snapshots to bindings and record them in benchmark results.
  Add memory, scheduling and planning metrics with their respective PRs.
- **Gate:** verify counts against known traces and measure overhead against
  the parent. Target less than 1% throughput overhead; investigate noisy or
  workload-specific results rather than relying on an aggregate.

### 4. Explicit memory budgeting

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

**Open regression in the experimental checkout, not the 0.2.0 baseline:**
`images_the_caller_keeps_hold_no_reservation`
observed 65,536 managed bytes instead of zero after `engine.clear()`. Determine
whether a worker still owns a reservation or accounting is incorrect. Verify
the ownership contract with a deterministic regression test before accepting
this PR. The last integration run had 4,630 passes, 1 failure and 148 skips.

### 5. Resource admission and bounded scheduling

Bound retained async demand, prefetch and ready decode jobs. Window large reads,
apply backpressure, release cancelled work and avoid charging shared work twice.
Test head-of-line blocking, starvation and forward progress under contention.
Measure queue depth, latency and throughput under normal and saturated loads.

### 6. Batch and streaming primitives

Introduce `read_batch`, `read_stream` and their `_with` variants. Preserve
request order, define error delivery, consume streams lazily and bound work in
flight. Support async consumption, blocking `Iterator` and binding equivalents.
Test slow consumers, drop cancellation and tight budgets including retained
outputs plus upcoming decode and I/O space. Preserve single-read performance.
Establish a simple bounded baseline before adding format-aware planning.

### 7. Format-aware planning and smart lookahead

Formats describe native chunks, dependencies, physical ranges and estimated
costs. The shared planner uses that information to deduplicate work, merge
profitable ranges, reuse decodes and release chunks after their last consumer.
Bound lookahead by available resources and preserve output order.

Validate tile offsets in TIFF/SVS, restart segments in NDPI, CZI subblocks,
MRXS file placement and iSyntax dependencies where supported. Compare against
PR 6 on aligned, overlapping and scattered requests. Report decodes, bytes,
GETs, peak memory and throughput, not just elapsed time.

### 8. Workload-aware execution

Allow a slide default via `OpenOptions` and per-operation overrides via
`ReadOptions`. Keep sessions independent while sharing slide resources.
Treat hints as preferences, never changes to pixel semantics or resource limits.

| Pattern | Policy to evaluate | Primary evidence |
|---|---|---|
| `Auto` | Robust default using observed locality | Baseline across all traces |
| `Scan` | Deep bounded lookahead, planned reuse, avoid retaining fully consumed tiles | Patches/s, decodes, peak bytes |
| `Interactive` | Prioritize visible work, short directional prefetch, session locality | Viewport p95/p99, cancellation |
| `Random` | Limit speculation, prefer economical partial reads, exploit known batches | CPU, GETs and bytes per patch |

Compare Auto, correct hints and deliberately incorrect hints on the same
traces. Keep policies only where measurements justify them. Do not weaken
Auto to manufacture a hint advantage. Defer separate optimization objectives.

### 9. Decode, composition and buffer reuse

Isolate direct-to-canvas decode, recycled buffers, redundant initialization,
color conversion and Deep Zoom composition changes. Split by optimization
where practical. Require pixel equivalence and evidence of lower CPU,
allocation count or copying without a memory-budget regression.

### 10. Storage and remote I/O

Evaluate range coalescing, local read-ahead, bounded GET concurrency, latency
hiding and cancellation separately from planner changes. Compare local and S3
results independently. Track useful versus transferred bytes, GET utilization,
request count, throughput and tail latency.

### 11. Mixed-workload fairness

Run scans and interactive sessions on the same slide and engine. Compare
isolated and mixed workloads, including 32 viewers. Measure per-session
p95/p99, scan progress, cancellation and global memory use. Protect viewer
latency without starving scans or duplicating caches.

## Validation and release gates

PRs 1–8 form the main stack. PRs 9 and 10 can branch after PR 5 if independent;
retest against the integrated planner and hints. PR 11 follows PR 8. Run the
final gate with all changes combined.

- **Every PR:** compare with its immediate parent for attribution and the
  pinned 0.2.0 baseline for cumulative regressions. Check formatting, architecture
  rules, Clippy, Rust tests and doctests, feature combinations, affected bindings
  and pixel equivalence. Record failures and skips explicitly.
- **Performance:** use repeated paired runs, alternate candidate order and
  separate cold and warm results. Report variability per format, storage and
  workload. Neutrality is a goal to verify, not an assumption. Include
  OpenSlide and FastSlide where supported for external context.
- **Traces:** scan and random 224/512, overlapping patches, viewer pan/zoom,
  bounded-memory streams and concurrent scan plus viewers. Reuse identical
  datasets, coordinates, thread counts and budgets for matched comparisons.
- **Execution:** quick checks only on the laptop, at most four performance
  cores and no efficiency cores. Run medium and large benchmarks in the AWS
  sandbox `dev` namespace. Shard by format, storage, workload and repeat,
  keeping matched pairs on equivalent hardware without competing jobs.
  Request SSO renewal if needed; do not move large runs to the laptop.
- **Final gate:** rerun the full correctness suite and cross-format local/S3
  matrix, reconcile the integration inventory and publish the migration guide
  and measured results alongside the proposed breaking release.
