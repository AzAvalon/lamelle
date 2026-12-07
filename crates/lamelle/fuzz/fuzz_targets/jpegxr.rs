//! The `jpegxr` codec target, on lamelle's decoders
//! (`lamelle::fuzzing::jpegxr`).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    lamelle::fuzzing::jpegxr(data);
});
