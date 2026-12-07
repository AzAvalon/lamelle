// Errors of lamelle.js: `LamelleError` (exported by lamelle.js) and cancellations.

/** An error of lamelle: `kind` is `"NotFound"`, `"UnknownFormat"`, `"Unsupported"`,
 *  `"Corrupt"`, `"Decode"`, `"Storage"`, `"OutOfRange"`, `"TooLarge"`, `"InvalidArgument"`,
 *  `"Panic"` or `"Other"`. */
export class LamelleError extends Error {
  constructor({ message, kind, fatal }) {
    super(message);
    this.name = "LamelleError";
    this.kind = kind;
    this.fatal = !!fatal;
  }
}

export const abortError = () => new DOMException("aborted", "AbortError");
