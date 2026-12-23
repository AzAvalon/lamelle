//! What NDPI and VMS share: JPEG images cut by restart markers, whose blocks of segments are
//! the chunks of a level ([`RestartJpeg`]).

use std::sync::Arc;

use bytes::Bytes;

use crate::{
    codecs::JpegHeader,
    core::{
        geom::Size,
        source::{Codec, RestartJpeg},
    },
};

/// The codec of a level whose chunks are blocks of `h`'s restart segments, each `segment`
/// pixels, decoded at 1/2^`shift`. `header` is the image's header, SOI to the end of SOS.
pub(crate) fn restart_codec(
    header: Bytes,
    h: &JpegHeader,
    segment: Size,
    ends_marked: bool,
    shift: u8,
) -> Codec {
    Codec::RestartJpeg(Arc::new(RestartJpeg {
        header,
        sof: h.sof,
        segment,
        ends_marked,
        shift,
    }))
}
