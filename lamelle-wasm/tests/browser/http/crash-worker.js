// lamelle's worker for the restart tests (index.html): a read at (13, 13) stops it as a
// WebAssembly trap does, an error outside any reply.
import "./pkg/worker.js";

const real = self.onmessage;
self.onmessage = (e) => {
  if (e.data.type === "read" && e.data.x === 13 && e.data.y === 13) {
    throw new WebAssembly.RuntimeError("test trap");
  }
  return real(e);
};
