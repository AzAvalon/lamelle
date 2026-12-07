//! The `tiff_samples` codec target, on lamelle's decoders
//! (`lamelle::fuzzing::tiff_samples`).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    lamelle::fuzzing::tiff_samples(data);
});
