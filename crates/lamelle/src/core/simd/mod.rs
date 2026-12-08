//! Pixel loops that use vector instructions the CPU has, found at run time: a library built for
//! a baseline CPU (the Python wheel, x86-64 without AVX2) runs them as fast as one built for
//! the CPU it runs on.

mod native;

pub use native::bgr8_to_rgb8;
#[cfg(feature = "turbojpeg")]
pub use native::planes_to_rgb8;
