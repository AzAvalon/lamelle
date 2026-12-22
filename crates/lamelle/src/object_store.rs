//! The `object_store` crate, whose [`ObjectStore`] clients the `open_store` functions take
//! (feature `object-store`; not on `wasm32`).
//!
//! Build a client from here and it always has the version this crate uses. Its types are part of
//! the API of this crate: a new incompatible version of `object_store` comes only with an
//! incompatible version of `lamelle`.

pub use ::object_store::*;
