//! The `j2k` codec target, on lamelle's decoders
//! (`lamelle::fuzzing::j2k`).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    lamelle::fuzzing::j2k(data);
});
