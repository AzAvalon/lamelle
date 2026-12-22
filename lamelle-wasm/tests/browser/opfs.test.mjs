// The disk cache's file writes (js/opfs.js) over a fake origin private file system: no browser.
// Run by `make wasm-test`:
//   node --test lamelle-wasm/tests/browser/opfs.test.mjs
import assert from "node:assert/strict";
import { test } from "node:test";

/** The files of the cache's directory, by name. */
const files = new Map();
/** Bytes one `write` keeps at most, as when the disk is nearly full. */
let room = Infinity;

const directory = {
  getDirectoryHandle: async () => directory,
  async getFileHandle(name, { create = false } = {}) {
    if (!files.has(name)) {
      if (!create) throw new DOMException("no file", "NotFoundError");
      files.set(name, new Uint8Array(0));
    }
    return {
      getFile: async () => new Blob([files.get(name)]),
      createSyncAccessHandle: async () => ({
        truncate: (n) => files.set(name, files.get(name).slice(0, n)),
        write(bytes, { at }) {
          const kept = bytes.subarray(0, Math.min(bytes.length, room));
          const grown = new Uint8Array(Math.max(files.get(name).length, at + kept.length));
          grown.set(files.get(name));
          grown.set(kept, at);
          files.set(name, grown);
          return kept.length;
        },
        flush() {},
        close() {},
      }),
    };
  },
  removeEntry: async (name) => files.delete(name),
  async *entries() {},
};
Object.defineProperty(globalThis, "navigator", { value: { storage: { getDirectory: async () => directory } } });
const { diskRead, diskWrite } = await import("../../js/opfs.js");

test("a range written whole is read back", async () => {
  const bytes = Uint8Array.from({ length: 100 }, (_, i) => i);
  assert.equal(await diskWrite("whole", "key", bytes, 1 << 20), true);
  assert.deepEqual(await diskRead("whole", "key", 100), bytes);
});

test("a short write is a failed write: not kept, its file taken out", async () => {
  room = 40;
  try {
    assert.equal(await diskWrite("short", "key", new Uint8Array(100), 1 << 20), false);
  } finally {
    room = Infinity;
  }
  assert.equal(files.has("short"), false);
  assert.equal(await diskRead("short", "key", 100), null);
});
