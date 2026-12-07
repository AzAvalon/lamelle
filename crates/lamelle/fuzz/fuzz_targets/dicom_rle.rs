//! The `dicom_rle` codec target, on lamelle's decoders
//! (`lamelle::fuzzing::dicom_rle`).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    lamelle::fuzzing::dicom_rle(data);
});
