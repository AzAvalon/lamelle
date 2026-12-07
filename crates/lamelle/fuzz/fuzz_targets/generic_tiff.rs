//! The `generic-tiff` driver: the input's layout is in `lamelle::fuzzing::DRIVER_TARGETS`.
#![no_main]

#[path = "../engine.rs"]
mod engine;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let _ = lamelle::fuzzing::open_and_read(engine::engine(), "generic-tiff", data);
});
