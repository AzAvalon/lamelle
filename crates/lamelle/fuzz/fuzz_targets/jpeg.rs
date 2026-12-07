//! The `jpeg` codec target, on lamelle's decoders
//! (`lamelle::fuzzing::jpeg`).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    lamelle::fuzzing::jpeg(data);
});
