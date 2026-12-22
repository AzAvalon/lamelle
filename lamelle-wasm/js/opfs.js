// The browser disk cache of lamelle-wasm: byte ranges of files on HTTP servers kept in the
// origin private file system (OPFS) across visits. Imported by the module (src/binding/disk.rs);
// runs in its Web Worker, where OPFS has synchronous access handles.
//
// * One file per range, named by a hash of its key; the key (the file's URL without its
//   fragment, its size, its strong ETag, the range) is written in the file too. One record per
//   URL holds its last size and ETag, for the next visit's conditional open and checked on
//   every read, so two keys of one hash never mix: the other key's file is a miss.
// * A file ends with a trailer (the key, its length, the data's length, a magic): one cut short
//   (a tab closed mid-write) is never read.
// * Written through an exclusive access handle: two workers writing one range at once is a
//   failure ignored, not two writers in one file.
// * Within a budget: at a worker's first write, then each time it wrote a tenth of the budget
//   since its last sweep, the files written longest ago go until the cache is 90 % of it; a
//   range larger than the budget is not kept. One sweep at a time: a Web Lock between workers
//   (every current worker context has Web Locks; without them two workers may sweep at once),
//   and a worker that finds the lock taken keeps its count and sweeps at its next write. Each
//   worker writes under a tenth of the budget and one range unswept, so with W workers writing
//   the cache passes its budget by at most W tenths of it and W ranges.
// * A write that fails after its file was made (quota mid-write) takes the file out.
// * Best effort: any failure (quota, no OPFS, a file another worker holds) is a miss or a
//   write not kept.

const DIR = "lamelle-ranges";
const MAGIC = 0x4c4d4c32; // "LML2"
const TRAILER = 12;

/** Bytes this worker wrote since its last sweep. */
let unswept = 0;
/** Whether this worker has swept once. */
let swept = false;
/** Whether this worker sweeps now: one sweep at a time. */
let sweeping = false;
let root = null;

async function dir() {
  root ??= await navigator.storage.getDirectory();
  return root.getDirectoryHandle(DIR, { create: true });
}

/** Longest record of unknown length read (`diskRead` with a length below 0). */
const MAX_RECORD = 4096;

/** The bytes `name` whose key is `key` and length `len` (below 0: any up to 4 KiB, a record),
 *  or `null`. */
export async function diskRead(name, key, len) {
  try {
    if (!navigator.storage?.getDirectory) return null;
    const f = await (await (await dir()).getFileHandle(name)).getFile();
    const keyBytes = new TextEncoder().encode(key);
    const size = len >= 0 ? len : f.size - keyBytes.length - TRAILER;
    if (size < 0 || (len < 0 && size > MAX_RECORD)) return null;
    // the file's own length: what its trailer must say
    if (f.size !== size + keyBytes.length + TRAILER) return null;
    const buf = new Uint8Array(await f.arrayBuffer());
    if (buf.length !== f.size) return null;
    const t = new DataView(buf.buffer, buf.length - TRAILER, TRAILER);
    if (t.getUint32(8, true) !== MAGIC || t.getUint32(4, true) !== size || t.getUint32(0, true) !== keyBytes.length) return null;
    len = size;
    const stored = buf.subarray(len, len + keyBytes.length);
    for (let i = 0; i < keyBytes.length; i++) if (stored[i] !== keyBytes[i]) return null;
    return buf.subarray(0, len);
  } catch {
    return null;
  }
}

/** Keeps `bytes` as the range `name` of key `key`, the cache within `budget` bytes; whether
 *  it was kept. */
export async function diskWrite(name, key, bytes, budget) {
  let d = null;
  let made = false;
  try {
    if (!navigator.storage?.getDirectory || budget <= 0) return false;
    const keyBytes = new TextEncoder().encode(key);
    // the trailer holds lengths in 32 bits; the module asks for ranges far below
    if (bytes.length > 0xffffffff - keyBytes.length - TRAILER) return false;
    // a range the budget cannot hold would only push the others out
    const size = bytes.length + keyBytes.length + TRAILER;
    if (size > budget) return false;
    d = await dir();
    const fh = await d.getFileHandle(name, { create: true });
    const h = await fh.createSyncAccessHandle();
    made = true;
    try {
      h.truncate(0);
      const t = new DataView(new ArrayBuffer(TRAILER));
      t.setUint32(0, keyBytes.length, true);
      t.setUint32(4, bytes.length, true);
      t.setUint32(8, MAGIC, true);
      const written =
        h.write(bytes, { at: 0 }) +
        h.write(keyBytes, { at: bytes.length }) +
        h.write(new Uint8Array(t.buffer), { at: bytes.length + keyBytes.length });
      // a browser may write less than asked without throwing: the file is cut short
      if (written !== size) throw new Error(`${written} bytes written of ${size}`);
      h.flush();
    } finally {
      h.close();
    }
    made = false;
    unswept += size;
    if (!sweeping && (!swept || unswept >= budget / 10)) {
      // the writes ending while it runs are the next sweep's
      const counted = unswept;
      sweeping = true;
      try {
        if (await sweepAlone(d, budget)) {
          swept = true;
          unswept -= counted;
        }
      } catch {
        // the next write sweeps
      } finally {
        sweeping = false;
      }
    }
    return true;
  } catch {
    // another worker writes it, no quota, no OPFS, the page's thread: not kept; a file cut
    // short by the failure goes (one another worker holds stays: its write is that worker's)
    if (made) {
      try {
        await d.removeEntry(name);
      } catch {
        // held, or gone
      }
    }
    return false;
  }
}

/** `sweep`, unless another worker sweeps now (two sweeps of one listing would each take
 *  their share out, and together all of it); whether it swept. */
async function sweepAlone(d, budget) {
  if (!navigator.locks?.request) return sweep(d, budget);
  return navigator.locks.request(`${DIR}-sweep`, { ifAvailable: true }, (lock) => (lock ? sweep(d, budget) : false));
}

/** The files written longest ago out until the cache is 90 % of `budget`; true. */
async function sweep(d, budget) {
  const files = [];
  let total = 0;
  for await (const [name, h] of d.entries()) {
    if (h.kind !== "file") continue;
    try {
      const f = await h.getFile();
      files.push({ name, size: f.size, t: f.lastModified });
      total += f.size;
    } catch {
      // being written
    }
  }
  if (total <= budget) return true;
  files.sort((a, b) => a.t - b.t);
  for (const f of files) {
    if (total <= budget * 0.9) break;
    try {
      await d.removeEntry(f.name);
      total -= f.size;
    } catch {
      // open in another worker: the next sweep
    }
  }
  return true;
}
