// The worker's side of the bytes its pool shares (imported by the module, src/binding/page_bytes.rs):
// a range of a file at a URL that another worker fetched is asked of the page before it is
// fetched, and given to the page once fetched here. Messages with pool.js:
//
// * `bytes-ask` { req, file, start, end }: answered by `bytes-answer` { req, bytes }: the bytes
//   (pieces other workers fetched that cover the range), or `null` (fetch them; the others
//   asking for an overlapping range wait for this worker meanwhile). `req` numbers the asks of
//   this worker, whichever slide asks (`bytesNext`): two slides open in one worker never share one.
// * `bytes-give` { file, start, end, bytes }: fetched here. `bytes-release` { file, start, end }:
//   not fetched after all. `bytes-cancel` { req, file }: an ask nobody waits for any more.

const waiting = new Map();
let asks = 0;

addEventListener("message", (e) => {
  if (e.data?.type !== "bytes-answer") return;
  const resolve = waiting.get(e.data.req);
  waiting.delete(e.data.req);
  resolve?.(e.data.bytes ?? null);
});

/** The number of the next ask of this worker: unique in it (exact below 2^53 asks). */
export function bytesNext() {
  asks += 1;
  return asks;
}

/** The bytes of `start..end` of `file` other workers fetched (a Uint8Array), or `null`. */
export function bytesAsk(req, file, start, end) {
  return new Promise((resolve) => {
    waiting.set(req, resolve);
    postMessage({ type: "bytes-ask", req, file, start, end });
  });
}

/** Ask `req` of `file` dropped before its answer. */
export function bytesCancel(req, file) {
  waiting.delete(req);
  postMessage({ type: "bytes-cancel", req, file });
}

/** The bytes of `start..end` of `file` (a Uint8Array of their own), fetched here. */
export function bytesGive(file, start, end, bytes) {
  postMessage({ type: "bytes-give", file, start, end, bytes }, [bytes.buffer]);
}

/** `start..end` of `file` not fetched after all: another worker may. */
export function bytesRelease(file, start, end) {
  postMessage({ type: "bytes-release", file, start, end });
}
