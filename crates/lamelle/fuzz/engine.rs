//! The engine of the driver targets: one per process, made on first use.

use std::sync::OnceLock;

use lamelle::{Engine, fuzzing};

pub fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(fuzzing::engine)
}
