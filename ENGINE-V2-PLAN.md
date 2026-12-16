# Lamelle engine V2 — implementation specification and pull request plan

Split the integration work into independently reviewable PRs. Keep structural
changes separate from execution changes so a regression can be traced to the
PR that introduced it. This document is self-contained. The experimental
`refactor/engine-v2` checkout has a separate `ENGINE-V2.md` audit; neither
that checkout nor its uncommitted changes are included on this docs branch.
Numbers below are planning labels, not GitHub IDs.

**How to read this spec:** the numbered sections define the target, not what
0.2.0 ships. Implement each contract at its owning step. “Prototype” describes
evidence from the experimental checkout, not a dependency or a requirement to
copy its internals. “Candidate” means measure before adopting. Keep the static
engine in scope: no adaptive controller, automatic memory probing, public
planner knobs or separate `Optimization` enum in this series.

| If implementing… | Start here |
|---|---|
| Rust surface and bindings | [Facade contract](#facade-contract), [request contract](#request-contract) |
| Instrumentation | [Snapshot contract](#snapshot-contract), [metric dictionary](#metric-dictionary), [stats tests](#stats-tests) |
| Resource limits | [Memory ownership](#memory-ownership), [scheduler rules](#scheduler-rules) |
| Many requests | [Delivery contract](#delivery-contract), [planning algorithm](#planning-algorithm) |
| Workload hints | [Policy selection](#policy-selection), [policy tests](#policy-tests) |
| Performance evidence | [Benchmark protocol](#benchmark-protocol) |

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
engine changes, verify that the harness can replay identical request traces against the baseline and candidate,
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
| `Slide` from step 6 | `read_stream`, `read_stream_with` construct lazy streams | `read_batch`, `read_batch_with` |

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

- Expose `engine.stats()` for shared resources and `slide.stats()` for
  slide-specific activity. Document units, scope, snapshot semantics and
  counters that overlap. Record reads, decodes, cache activity and storage work.
- Use cheap counters without per-read allocations or a global hot-path lock.
  Expose useful snapshots to bindings and record them in benchmark results.
  Add memory, scheduling and planning metrics with their respective PRs.
- **Gate:** verify counts against known traces and measure overhead against
  the parent. Target less than 1% throughput overhead; investigate noisy or
  workload-specific results rather than relying on an aggregate.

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

**Additional decision counters required for steps 7–8.** The prototype's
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

**Histograms and bindings.** Use fixed-size buckets, no per-event allocation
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
simultaneous peak. Keep Rust docs, Python stubs, TypeScript types and benchmark
record schema in sync.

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
   Benchmark hot cache hits as well as decoder-heavy reads to detect counter
   contention. Do not infer overhead solely from an I/O-bound run.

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

**Open regression observed in the experimental checkout:**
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

Bound retained async demand, prefetch and ready decode jobs. Window large reads,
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

Test with barriers: fill the prefetch lane, submit demand and prove it runs;
hold a large grant while issuing small reads and prove eventual large-read
progress; cancel a queued read, a running read and a joined waiter. Drain and
assert all active, waiting and queued gauges return to their starting values.

### 6. Batch and streaming primitives

Introduce `read_batch`, `read_stream` and their `_with` variants. Preserve
request order, define error delivery, consume streams lazily and bound work in
flight. Support async consumption, blocking `Iterator` and binding equivalents.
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
- Stream construction is lazy. `next().await` returns `Option<Result<Image>>`;
  a failed item occupies its own position and does not terminate later reads.
  Once exhausted return `None` on repeated pulls. Python iterator and JS
  async iterator must document how errors and early close map to this contract.
- Bound running reads, outstanding output bytes and pulled-but-not-started
  descriptors independently. Track `next_to_emit` and a bounded reorder
  buffer. A slow head cannot generate unbounded completions behind it.
  Stop pulling when the consumer stalls. Dropping the stream or batch future
  cancels its interests, not shared producers still needed elsewhere.
- Under `Fixed`, leave room for the next working band, not merely its output.
  Example: a held 48 KiB result plus a 224 KiB next read exceeds 256 KiB.
  Deliver the held result before admitting the next read; do not deadlock,
  fail a feasible sequence or raise the budget.

Test empty, singleton, duplicates, reversed completion, `[good, bad, good]`,
an infinite counted iterator consumed for three items, an intentionally slow
consumer, a blocked first item and drop during storage. Reproduce the 256 KiB
case over 35 requests repeatedly. Compare each output to individual reads.
Use explicit started/cancelled signals in the fake backend before releasing it.

### 7. Format-aware planning and smart lookahead

Formats describe native chunks, dependencies, physical ranges and estimated
costs. The shared planner uses that information to deduplicate work, merge
profitable ranges, reuse decodes and release chunks after their last consumer.
Bound lookahead by available resources and preserve output order.

Validate tile offsets in TIFF/SVS, restart segments in NDPI, CZI subblocks,
MRXS file placement and iSyntax dependencies where supported. Compare against
PR 6 on aligned, overlapping and scattered requests. Report decodes, bytes,
GETs, peak memory and throughput, not just elapsed time.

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
5. Prioritize the next deliverable item. Compose available results, release
   window-local references at last use and deliver in input order. Refill as
   capacity returns. Do not require permanent cache admission for planned reuse.
6. On cancellation remove outstanding interests, release grants and ignore
   obsolete speculation. Bytes already fetched may remain in a bounded cache.

| Format | Knowledge to exploit | Specific correctness risk |
|---|---|---|
| SVS / tiled TIFF | Tile offsets, lengths, edge tile extents | Logical neighbors need not be consecutive in the file |
| NDPI / VMS | JPEG restart intervals and legal partial spans | Missing restart index requires fallback |
| CZI | Subblock extents, physical offsets and mosaic overlap | Sorting I/O must not change paint order |
| MRXS | Logical tile mapping into data files | Equal offsets in different files are not equivalent |
| iSyntax | Wavelet dependencies shared across regions | Keep prerequisites until every consumer finishes |
| DICOM WSI | Frame identifiers, fragments and placement | Sparse or fragmented frames invalidate simple stride arithmetic |
| VMU | Raw row stride and contiguous runs | Respect padding and image boundaries |

Only enable paths supported by the parent decoder. Acceptance fixture: four
256 × 256 quadrants of a single cold 512 × 512 native tile in one window,
in shuffled order. For the full-tile path require one payload fetch, one
decode, four correct crops and no dangling pin after delivery. Count metadata
I/O separately. Repeat with disjoint tiles, repeated offsets across files,
incompatible reductions, a truncated payload and a window smaller than the
input. Compare planned results byte-for-byte with single-read results.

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

#### Policy selection

```rust
let slide = engine.open_with(source, OpenOptions::default()
    .access_pattern(AccessPattern::Scan)).await?;
let viewer = ReadOptions::default()
    .access_pattern(AccessPattern::Interactive).session_id(42u64);
let image = slide.read_with(request, viewer).await?;
let scan = slide.read_stream(requests); // still inherits Scan
```

Resolve once per operation: explicit `ReadOptions` pattern, otherwise the
open default, otherwise `Auto`. An explicit `Auto` overrides a `Scan` default;
unset is not the same as `Auto`. Never mutate the slide's default. Pass the
resolved policy through single, sink, batch, stream and Deep Zoom paths that
accept read options. Bindings accept `auto`, `scan`, `interactive`, `random`
and reject unknown values. Keep option names idiomatic (`access_pattern`
versus `accessPattern`). Hints cannot affect output pixels or error ordering.

| Decision | Scan | Interactive | Random |
|---|---|---|---|
| Inputs | Known sequence, spatial progression | Visible work and recent same-session viewports | Explicit requests only |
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

### 9. Decode, composition and buffer reuse

Isolate direct-to-canvas decode, recycled buffers, redundant initialization,
color conversion and Deep Zoom composition changes. Split by optimization
where practical. Require pixel equivalence and evidence of lower CPU,
allocation count or copying without a memory-budget regression.

Start with a direct path only when destination layout, format, stride and
ownership are compatible. Retain a reference fallback for transforms, overlap,
partial edges and codec restrictions. Recycled storage must be fully written
before exposure, including padding and sparse regions. Poison reused buffers
in tests; exercise odd widths, 16-bit samples, channel order, alpha, clipped
edges, decode errors and cancellation. Compare composed Deep Zoom tiles with
overlap against the existing path. Report allocations, copied bytes, CPU per
output and peak charged memory for each optimization separately.

### 10. Storage and remote I/O

Evaluate range coalescing, local read-ahead, bounded GET concurrency, latency
hiding and cancellation separately from planner changes. Compare local and S3
results independently. Track useful versus transferred bytes, GET utilization,
request count, throughput and tail latency.

Measure queue depth and slot wait before raising concurrency. Distinguish an
empty planner queue from full GET slots, retry throttling and decoder pressure.
Compare fixed request traces with merging on/off and prefetch on/off, not
several changed defaults at once. Test adjacent, gapped, overlapping and
different-object ranges, short responses, delayed and failed requests, retry,
hedge wins/losses and cancellation. One failed speculative request must not
poison later demand. Check object version and range boundaries on every reuse.
For local runs separate mapping from read-ahead advice; for remote runs include
GET count and transferred bytes even when throughput improves.

### 11. Mixed-workload fairness

Run scans and interactive sessions on the same slide and engine. Compare
isolated and mixed workloads, including 32 viewers. Measure per-session
p95/p99, scan progress, cancellation and global memory use. Protect viewer
latency without starving scans or duplicating caches.

Start a sustained scan, then introduce paced pan/zoom traces; repeat in the
opposite order. Measure each session from viewport submission until the last
visible tile completes. Record scan progress in time windows during contention,
not just final completion. Compare one viewer, 32 viewers, scan alone and
scan plus viewers under generous and tight budgets. Include simultaneous reads
of the same tile and unrelated slides. Require bounded queues, progress for
each active class, no leaked permits after disconnect and unchanged pixels.
Report viewer p95/p99 alongside scan throughput loss. Reject prioritization
that achieves low latency by indefinitely postponing scan work.

## Validation and release gates

PRs 1–8 form the main stack. PRs 9 and 10 can branch after PR 5 if independent;
retest against the integrated planner and hints. PR 11 follows PR 8. Run the
final gate with all changes combined.

### Benchmark protocol

1. Produce a trace manifest with format, fixture version/checksum, source
   (local/S3), level, patch size, ordered coordinates or generator and seed,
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

### Per-PR checklist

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
