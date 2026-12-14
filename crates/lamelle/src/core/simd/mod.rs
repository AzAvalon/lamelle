//! Pixel loops that use vector instructions the CPU has, found at run time: a library built for
//! a baseline CPU (the Python wheel, x86-64 without AVX2) runs them as fast as one built for
//! the CPU it runs on.

mod native;

pub use native::{
    bgr8_to_rgb8, bgr48_to_rgb8, gray_alpha8_to_rgb8, gray8_to_rgb8, planes8_to_rgb8,
    rgb8_to_rgba8, rgba8_to_rgb8, undo_predictor2_u8, undo_predictor2_u16,
};
