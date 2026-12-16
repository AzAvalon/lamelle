# Engine 5A: execution before admission

Control: [#34, `a412c2b`](https://github.com/AzAvalon/lamelle/pull/34).
This is a native read-path audit, not a new execution contract. The first
change should bound **retained async work**, not replace the decode pool.
Worker counts bound simultaneous execution, not the number of futures,
claims, input buffers or jobs waiting for execution.

## Paired performance baseline

[Self run 49916788175](https://github.com/AzAvalon/lamelle/actions/runs/49916788175)
compared `origin/develop` (`b1352d8`, 0.2.0) with `a412c2b` on the same
runner within each of nine families. All 216 cells had three successful runs
per side (1,296 records), with matching plan fingerprints within each cell.
Throughput is the geometric mean of candidate/base median ratios, not pooled
tiles per second.

| Path | Cells | Throughput | Metrics flagged worse / better |
|---|---:|---:|---:|
| Local files | 72 | 0.999× | 0 / 0 |
| R2, plain and disk cache | 144 | 1.016× | 1 / 0 |
| Combined | 216 | 1.010× | 1 / 0 |

The only flag was iSyntax `scan512@4`, async R2, disk cache, four threads,
cold: median p95 rose from 195.341 to 230.184 ms (+17.8%). Repeat that
cell before attributing the change to code. No throughput metric crossed
the noise threshold. This compares the whole stack, not telemetry alone;
the reporter's 5% throughput floor cannot establish a sub-1% overhead.

Reproduce the report from the repository root without sending new R2 requests:

```sh
d=$(mktemp -d)
gh run download 49916788175 -p '*bench-self-*' -D "$d"
python3 -I bench/ci/ab.py "$d"/*/ab-fs
python3 -I bench/ci/ab.py "$d"/*/ab-bucket
python3 -I bench/ci/ab.py "$d"/*/ab-*
```

For scheduler changes, use `bench.yml` in `self` mode with `base` pinned
to `a412c2b0314597a3669a32f17b6eb85d8f0dcf6c`, three repetitions and
the same 1/4-thread matrix. Compare within that run, not against historical
absolute times. The optional bucket pass incurs R2 requests.

## Where work accumulates

Paths below are relative to [lamelle-core](crates/lamelle-core/src).

| Path | What limits it today | What can still accumulate |
|---|---|---|
| Blocking `api/blocking/native.rs` | Caller drives `Mode::Caller`; inline and worker decodes share slots. | Concurrent callers can each plan and own output. A queued batch occupies one slot for several jobs. |
| Async owned `api/slide.rs::read_untimed` | Local small cache hits paint directly; eligible mapped copies use `Here`. Other local reads use `lane_read`. | `api/lanes/native.rs::Queue::push` has no capacity check. Limiting lane threads does not limit incoming or already polled futures. |
| Nonblocking source and async read-into | `Mode::Pool` hands production to `core/exec/read.rs::pool_drive`. The producer waits for an acknowledgement between bands. | That handshake is per read. Many producers can be retained together. Borrowed output stays with the consumer. |
| Decode and compose | `core/exec/pool.rs::Slots` limits execution. `run_next` prefers older reads. | `queue` pushes onto a heap and schedules a runner per submission without checking capacity. Pool mode collects tickets before awaiting. A long older read can delay a viewer. |
| Remote I/O | `store/limiter.rs` caps active requests globally and optionally per backend, merges queued ranges and unregisters dropped waiters. | Waiting ranges and spawned flights are not bounded by those slots. `store/readahead.rs` registers flights before spawning; one run can include both demand and speculative blocks. |

`pool.reads` is not a retained-task count: `ActiveRead::parked` temporarily
uncounts a read. `pool.queued` counts heap entries, not individual chunks:
`Work::Many` is one entry, and caller-taken jobs can leave entries until
the runner pops them. Neither gauge is an admission primitive.

### Cancellation and dependencies

- Dropping the receiver of a local `lane_read` signals cancellation; the
  lane still drives the future to completion. The pool path sets a flag on
  drop and closes the acknowledgement path. Neither interrupts a running
  codec. Dropping a ticket does not remove its heap entry.
- `core/exec/read.rs` prunes unstarted work without listeners on cancellation.
  Shared producers must still resolve claims; waiters can retry abandoned
  claims. Keep the existing panic, drop and nested-read cases in
  `core/exec/{claims,liveness}.rs`. Local `open_with_async` and `on_lane`
  also spawn work but do not use `lane_read`'s cancellation protocol.
- `split_bands` already groups stored grid rows using a 128 MiB default
  decoded-size target (`core/tuning.rs`). It builds indices for the whole
  plan. Ordered plans and paths without a stored grid can remain one band;
  a wide row can exceed the target. This is neither a job cap nor a limit
  on output memory.

## Smallest changes to test

1. **5B: admit before spawning.** Await demand capacity on the submitting
   future, not inside a lane. Transfer the guard to the retained task until
   it exits, even if the receiver disappears. Keep direct hits direct.
   Reuse admission for nested work rather than waiting on a second permit.
   Give speculation a separate try-only limit before registering flights;
   on refusal preserve the ordinary demand fetch. Test local opens and
   auxiliary lane work separately before claiming an engine-wide bound.
2. **5C: bound ready jobs.** Count jobs inside batches, not just heap
   entries. Do not hold a decode slot while waiting on I/O or a shared
   claim. Preserve caller participation and oldest-read progress. Measure
   viewer delay before changing priority policy.
3. **5D: limit runnable work within existing bands.** Claim only when ready
   to produce. Publish runnable results before waiting on another window;
   demand joining a queued producer should advance that work, not duplicate it.

Use barriers, not sleeps: saturate speculation and admit demand; cancel a
queued task, a running owner and one joined waiter separately. Block a scan
and request a distant tile both before and after it is claimed. Verify viewer
completion without draining the scan, scan progress under continuing demand,
and completion of two windows owning each other's inputs. Check output and
return of task, queue and slot gauges to their initial values after drain.
Record peak queue depth, pool wait, throughput and viewer p95/p99 separately
for isolated and saturated runs. These are follow-up gates, not results from
the throughput matrix.
