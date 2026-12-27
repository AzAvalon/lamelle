//! Format detection and the drivers: the TIFF container and its vendors, DICOM, MIRAX, CZI,
//! VSI, VMS, iSyntax, KFB and OME-Zarr.
//!
//! A driver implements [`Format`]: it probes what the registry has read of a slide and, on a hit,
//! turns the slide into [`SlideParts`], pure data plus a few pure functions. [`open`] tries the drivers in the order
//! of [`drivers`], which is OpenSlide's precedence and must not change.

// In a browser nothing is `Send` (one thread), and the traits of the core still hand out
// `Arc`: the lint only speaks there.
#![allow(
    clippy::arc_with_non_send_sync,
    reason = "blobs are shared as `Arc` on every target"
)]

/// `golden_summary!("<format>", path)`: the slide at `path` checked against its summary stored
/// for the calling test (`recorded::check`).
#[cfg(test)]
macro_rules! golden_summary {
    ($format:literal, $path:expr) => {
        $crate::formats::recorded::check(
            $format,
            {
                fn f() {}
                ::std::any::type_name_of_val(&f)
            },
            ::std::path::Path::new(&$path),
        )
    };
}

/// `golden!("<format>", path)`: the slide at `path` answering as recorded for the calling
/// test, a [`stored::Stored`].
#[cfg(test)]
macro_rules! golden {
    ($format:literal, $path:expr) => {
        $crate::formats::stored::Stored::open(
            &$crate::formats::stored::Ledger::new(
                $format,
                {
                    fn f() {}
                    ::std::any::type_name_of_val(&f)
                },
                None,
            ),
            ::std::path::Path::new(&$path),
            None,
        )
    };
}

/// `golden_many!("<format>", label)`: a [`stored::Ledger`] of many slides for the calling
/// test, each opened with `Stored::open(&ledger, path, Some(name))`.
#[cfg(test)]
macro_rules! golden_many {
    ($format:literal, $label:expr) => {
        $crate::formats::stored::Ledger::new(
            $format,
            {
                fn f() {}
                ::std::any::type_name_of_val(&f)
            },
            Some(&$label),
        )
    };
}

/// `golden_summary_many!("<format>", label)`: a [`recorded::Many`] for the calling test.
#[cfg(test)]
macro_rules! golden_summary_many {
    ($format:literal, $label:expr) => {
        $crate::formats::recorded::Many::new(
            $format,
            {
                fn f() {}
                ::std::any::type_name_of_val(&f)
            },
            &$label,
        )
    };
}

mod aperio;
mod argos;
mod associated;
mod bif;
mod cells;
mod check;
mod czi;
mod dicom;
mod fields;
mod format;
mod generic_tiff;
mod huron;
mod isyntax;
mod kfb;
mod lazy;
mod leica;
mod mrxs;
mod ndpi;
mod ome_tiff;
#[cfg(test)]
mod opened;
mod paths;
mod philips_tiff;
mod placed;
mod properties;
#[cfg(test)]
pub(crate) mod recorded;
mod regions;
mod registry;
mod restart;
#[cfg(test)]
pub(crate) mod stored;
pub(crate) mod tiff;
mod trestle;
mod vms;
mod vsi;
#[cfg(test)]
mod watched;
mod xml;
mod zarr;

pub(crate) use check::{MAX_LEVEL_SIDE, MAX_METADATA, check_level_count, level_side};
pub use format::Sample;
pub(crate) use format::{Format, FormatInfo, FormatOptions, Paths, SlideParts};
pub use paths::slide_path;
#[cfg(any(all(test, unix), feature = "fuzzing"))]
pub(crate) use registry::Driver;
#[cfg(all(test, unix))]
pub(crate) use registry::by_name_first;
#[cfg(feature = "fuzzing")]
pub(crate) use registry::fuzz_driver;
pub(crate) use registry::{
    LazyFiles, Loose, OpenCtx, Probe, drivers, fails_the_open, main_file_fails_the_open,
    mean_downsample, open_in, optional,
};
#[cfg(test)]
pub(crate) use registry::{open, test_cx};
#[cfg(feature = "fuzzing")]
pub(crate) use xml::parse_xml;
pub use zarr::{UnknownZarrCodec, ZarrCodec};
