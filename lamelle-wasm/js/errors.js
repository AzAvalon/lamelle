// The error of lamelle.js: `LamelleError` (exported by lamelle.js).

/** An error of lamelle: `kind` is `"NotFound"`, `"UnknownFormat"`, `"Unsupported"`,
 *  `"Corrupt"`, `"Decode"`, `"Storage"`, `"Changed"`, `"OutOfRange"`, `"TooLarge"`,
 *  `"InvalidArgument"`, `"Panic"` or `"Other"`. */
export class LamelleError extends Error {
  constructor({ message, kind, fatal }) {
    super(message);
    this.name = "LamelleError";
    this.kind = kind;
    this.fatal = !!fatal;
  }
}
