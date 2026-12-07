//! The OpenJPEG back-end (C, feature `openjpeg`): the FFI, the decode at a reduced resolution,
//! and the interleaving of the decoded component planes into RGB.

use crate::core::error::{CodecName, Error, Result, decode_err};

use super::{
    super::{
        check::{check_frame, check_size},
        env::{Env, Tile},
        set::HEAVY_PIXELS,
        ycbcr::YcbcrTables,
    },
    codestream::{MAX_COMPONENTS, pixels, ycbcr_to_rgb},
};

use ffi::{Decoder, Header, Src, Stream};

/// One decoded component at 8-bit precision: `w` x `h` samples, each covering `dx` x `dy`
/// pixels of the image.
#[derive(Clone, Copy)]
pub(super) struct Comp<'a> {
    pub(super) data: &'a [i32],
    pub(super) w: u32,
    pub(super) h: u32,
    pub(super) dx: u32,
    pub(super) dy: u32,
}

/// Planar components (any subsampling) to interleaved RGB.
pub(super) fn interleave(width: u32, height: u32, comps: &[Comp], ycbcr: bool) -> Tile {
    let (w, h) = (width as usize, height as usize);
    let mut out = vec![0u8; w * h * 3];
    let gray = comps.len() < 3;
    for y in 0..h {
        for x in 0..w {
            let mut px = [0i32; 3];
            for (c, p) in px.iter_mut().enumerate() {
                let Comp {
                    data,
                    w: cw,
                    h: ch,
                    dx,
                    dy,
                } = comps[if gray { 0 } else { c }];
                let sx = (x / dx as usize).min(cw as usize - 1);
                let sy = (y / dy as usize).min(ch as usize - 1);
                *p = data[sy * cw as usize + sx];
            }
            if ycbcr {
                px = ycbcr_to_rgb(px);
            }
            let o = (y * w + x) * 3;
            for c in 0..3 {
                out[o + c] = px[c].clamp(0, 255) as u8;
            }
        }
    }
    Tile::vec(width, height, out)
}

/// The OpenJPEG calls, each a method of the codec, stream or image it acts on.
///
/// No pointer leaves the module: a [`Decoder`] and a [`Stream`] are made by their `new` only
/// and destroyed by their `Drop`; an image comes from [`Decoder::read_header`] only (a
/// [`Header`]), and its samples are read from [`Decoder::decode`]'s result only (a
/// [`Decoded`]). The message and stream callbacks get the `user` pointer given with them,
/// whose referent the decoder or stream borrows for its whole life.
#[allow(unsafe_code)] // FFI: OpenJPEG, and its stream and message callbacks
mod ffi {
    use std::{
        ffi::CStr,
        marker::PhantomData,
        os::raw::{c_char, c_void},
        ptr::NonNull,
    };

    use openjpeg_sys as opj;

    use crate::core::{
        cursor::saturating_usize,
        error::{CodecName, Result, decode_err},
    };

    /// The bytes a stream reads, and its position in them.
    pub(in crate::codecs::j2k) struct Src<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl<'a> Src<'a> {
        pub(in crate::codecs::j2k) fn new(data: &'a [u8]) -> Self {
            Src { data, pos: 0 }
        }
    }

    // The callbacks: OpenJPEG calls them during the calls of the decoder or stream they
    // were set on, with the `user` pointer given with them, a live `Src` (stream) or
    // `String` (messages) that the stream or decoder borrows exclusively (`Stream::new`,
    // `Decoder::new`). One decode on one thread: nothing else reaches them meanwhile.

    /// Copies up to `n` bytes into `buf`; `usize::MAX` (-1) at the end of the data.
    ///
    /// # Safety
    ///
    /// `user` is the `Src` of the stream, `buf` holds `n` bytes.
    unsafe extern "C" fn read(buf: *mut c_void, n: usize, user: *mut c_void) -> usize {
        // SAFETY: `user` is the `Src` of the stream (above)
        let s = unsafe { &mut *user.cast::<Src>() };
        let k = n.min(s.data.len() - s.pos);
        if k == 0 {
            return usize::MAX;
        }
        let from = &s.data[s.pos..][..k];
        // SAFETY: OpenJPEG's `buf` holds `n` bytes, `k <= n`; `from` is not in it
        unsafe { std::ptr::copy_nonoverlapping(from.as_ptr(), buf.cast::<u8>(), k) };
        s.pos += k;
        k
    }

    /// Skips up to `n` bytes forward: the bytes skipped.
    ///
    /// # Safety
    ///
    /// `user` is the `Src` of the stream.
    unsafe extern "C" fn skip(n: i64, user: *mut c_void) -> i64 {
        // SAFETY: `user` is the `Src` of the stream (above)
        let s = unsafe { &mut *user.cast::<Src>() };
        let k = saturating_usize(n.max(0)).min(s.data.len() - s.pos);
        s.pos += k;
        k as i64
    }

    /// Goes to byte `n`: 1, or 0 past the end.
    ///
    /// # Safety
    ///
    /// `user` is the `Src` of the stream.
    unsafe extern "C" fn seek(n: i64, user: *mut c_void) -> i32 {
        // SAFETY: `user` is the `Src` of the stream (above)
        let s = unsafe { &mut *user.cast::<Src>() };
        match usize::try_from(n) {
            Ok(n) if n <= s.data.len() => {
                s.pos = n;
                1
            }
            _ => 0,
        }
    }

    /// Drops a message (warnings and information).
    ///
    /// # Safety
    ///
    /// None: neither argument is read.
    unsafe extern "C" fn quiet(_: *const c_char, _: *mut c_void) {}

    /// Keeps OpenJPEG's first error message, for the error returned.
    ///
    /// # Safety
    ///
    /// `user` is the `String` of the decoder; `msg` null or a NUL-terminated string.
    unsafe extern "C" fn keep(msg: *const c_char, user: *mut c_void) {
        // SAFETY: `user` is the `String` given with the handler (above)
        let first = unsafe { &mut *user.cast::<String>() };
        if first.is_empty() && !msg.is_null() {
            // SAFETY: OpenJPEG passes a NUL-terminated message
            *first = unsafe { CStr::from_ptr(msg) }
                .to_string_lossy()
                .trim()
                .to_string();
        }
    }

    /// An OpenJPEG decoder, which keeps its first error message in the `String` it
    /// borrows.
    ///
    /// Invariant: `ptr` is a live codec made by `opj_create_decompress`, destroyed only by
    /// `Drop`; its error handler writes `message`, borrowed exclusively for `'m`. Upheld by
    /// construction: the fields are private and [`Decoder::new`] the only constructor.
    pub(in crate::codecs::j2k) struct Decoder<'m> {
        ptr: NonNull<opj::opj_codec_t>,
        message: NonNull<String>,
        _message: PhantomData<&'m mut String>,
    }

    impl Drop for Decoder<'_> {
        fn drop(&mut self) {
            // SAFETY: made by `opj_create_decompress` (invariant), destroyed once (here)
            unsafe { opj::opj_destroy_codec(self.ptr.as_ptr()) };
        }
    }

    impl<'m> Decoder<'m> {
        /// A JP2 (`jp2`) or raw codestream decoder: errors kept in `message`, warnings and
        /// information dropped.
        pub(in crate::codecs::j2k) fn new(jp2: bool, message: &'m mut String) -> Result<Self> {
            let format = if jp2 {
                opj::CODEC_FORMAT::OPJ_CODEC_JP2
            } else {
                opj::CODEC_FORMAT::OPJ_CODEC_J2K
            };
            // SAFETY: plain constructor; null on failure
            let ptr = unsafe { opj::opj_create_decompress(format) };
            let Some(ptr) = NonNull::new(ptr) else {
                return Err(decode_err(CodecName::J2k, "OpenJPEG: no codec"));
            };
            let d = Decoder {
                ptr,
                message: NonNull::from(message),
                _message: PhantomData,
            };
            let (codec, user) = (d.ptr.as_ptr(), d.message.as_ptr().cast::<c_void>());
            // SAFETY: live codec; `keep` writes the `String` at `user`, borrowed for the
            // decoder's life
            unsafe { opj::opj_set_error_handler(codec, Some(keep), user) };
            // SAFETY: live codec; `quiet` reads nothing
            unsafe { opj::opj_set_warning_handler(codec, Some(quiet), std::ptr::null_mut()) };
            // SAFETY: as above
            unsafe { opj::opj_set_info_handler(codec, Some(quiet), std::ptr::null_mut()) };
            Ok(d)
        }

        /// OpenJPEG's first error message, empty if none.
        pub(in crate::codecs::j2k) fn message(&self) -> &str {
            // SAFETY: the `String` borrowed for `'m`; OpenJPEG writes it only during the
            // calls below, which take `&mut self`
            unsafe { self.message.as_ref() }
        }

        /// Decodes on `n` threads (before [`Decoder::setup`]).
        pub(in crate::codecs::j2k) fn set_threads(&mut self, n: usize) {
            // SAFETY: live codec (invariant), not set up yet
            unsafe { opj::opj_codec_set_threads(self.ptr.as_ptr(), n as i32) };
        }

        /// Sets the decoder up with the default parameters, at 1/2^`reduce` of the
        /// resolution (`cp_reduce`).
        pub(in crate::codecs::j2k) fn setup(&mut self, reduce: u32) -> bool {
            // SAFETY: a plain C struct of integers, arrays and pointers: all zero is valid
            let mut params: opj::opj_dparameters_t = unsafe { std::mem::zeroed() };
            // SAFETY: fills the struct it is given
            unsafe { opj::opj_set_default_decoder_parameters(&raw mut params) };
            params.cp_reduce = reduce;
            // SAFETY: live codec (invariant); OpenJPEG copies the parameters
            unsafe { opj::opj_setup_decoder(self.ptr.as_ptr(), &raw mut params) != 0 }
        }

        /// Reads the header from `stream`: the image it declares, `None` on failure.
        pub(in crate::codecs::j2k) fn read_header(
            &mut self,
            stream: &mut Stream,
        ) -> Option<Header> {
            let mut image: *mut opj::opj_image_t = std::ptr::null_mut();
            // SAFETY: live codec and stream (their invariants); OpenJPEG stores the image
            // it allocates in `image`, owned by the `Image` made from it below
            let ok = unsafe {
                opj::opj_read_header(stream.ptr.as_ptr(), self.ptr.as_ptr(), &raw mut image)
            };
            // an image given on failure too is destroyed by the drop
            let image = NonNull::new(image).map(Image)?;
            (ok != 0).then_some(Header(image))
        }

        /// Decodes `header`'s image from `stream` and reads to its end: the decoded image,
        /// `None` on failure.
        pub(in crate::codecs::j2k) fn decode(
            &mut self,
            stream: &mut Stream,
            header: Header,
        ) -> Option<Decoded> {
            let (codec, stream) = (self.ptr.as_ptr(), stream.ptr.as_ptr());
            // SAFETY: live codec, stream and image, the image read by this codec
            let decoded = unsafe { opj::opj_decode(codec, stream, header.0.0.as_ptr()) } != 0;
            // SAFETY: live codec and stream
            let ended = decoded && unsafe { opj::opj_end_decompress(codec, stream) } != 0;
            ended.then_some(Decoded(header.0))
        }
    }

    /// An OpenJPEG input stream over the bytes of a [`Src`] it borrows.
    ///
    /// Invariant: `ptr` is a live stream made by `opj_stream_create`, destroyed only by
    /// `Drop`; its callbacks read the `Src` borrowed exclusively for `'s`. [`Stream::new`]
    /// is the only constructor.
    pub(in crate::codecs::j2k) struct Stream<'s> {
        ptr: NonNull<opj::opj_stream_t>,
        _src: PhantomData<&'s mut ()>,
    }

    impl Drop for Stream<'_> {
        fn drop(&mut self) {
            // SAFETY: made by `opj_stream_create` (invariant), destroyed once (here); its
            // user data has no free function
            unsafe { opj::opj_stream_destroy(self.ptr.as_ptr()) };
        }
    }

    impl<'s> Stream<'s> {
        pub(in crate::codecs::j2k) fn new<'d: 's>(src: &'s mut Src<'d>) -> Result<Self> {
            let len = src.data.len() as u64;
            // SAFETY: plain constructor (an input stream, 64 KiB buffer); null when OpenJPEG
            // cannot allocate it
            let ptr = unsafe { opj::opj_stream_create(1 << 16, 1) };
            let Some(ptr) = NonNull::new(ptr) else {
                return Err(decode_err(CodecName::J2k, "OpenJPEG: no stream"));
            };
            let s = Stream {
                ptr,
                _src: PhantomData,
            };
            let (p, user) = (s.ptr.as_ptr(), std::ptr::from_mut(src).cast::<c_void>());
            // SAFETY: live stream; `read` takes the `Src` set below
            unsafe { opj::opj_stream_set_read_function(p, Some(read)) };
            // SAFETY: as above
            unsafe { opj::opj_stream_set_skip_function(p, Some(skip)) };
            // SAFETY: as above
            unsafe { opj::opj_stream_set_seek_function(p, Some(seek)) };
            // SAFETY: live stream; `user` is the `Src` borrowed for the stream's life, not
            // freed by OpenJPEG (no free function)
            unsafe { opj::opj_stream_set_user_data(p, user, None) };
            // SAFETY: live stream
            unsafe { opj::opj_stream_set_user_data_length(p, len) };
            Ok(s)
        }
    }

    /// An image OpenJPEG allocated, destroyed when dropped.
    ///
    /// Invariant: a live image from `opj_read_header`, destroyed only by `Drop`.
    struct Image(NonNull<opj::opj_image_t>);

    impl Drop for Image {
        fn drop(&mut self) {
            // SAFETY: an image OpenJPEG allocated for this decode (invariant), destroyed
            // once (here)
            unsafe { opj::opj_image_destroy(self.0.as_ptr()) };
        }
    }

    impl Image {
        fn get(&self) -> &opj::opj_image_t {
            // SAFETY: live image (invariant), not written while borrowed (OpenJPEG writes
            // it in `Decoder::decode`, which owns it then)
            unsafe { self.0.as_ref() }
        }

        /// The components: `numcomps` at `comps`, none when null.
        fn comps(&self) -> &[opj::opj_image_comp_t] {
            let im = self.get();
            if im.comps.is_null() {
                return &[];
            }
            // SAFETY: OpenJPEG's image holds `numcomps` components at `comps`
            unsafe { std::slice::from_raw_parts(im.comps, im.numcomps as usize) }
        }
    }

    /// The image a header declares (sizes, components), not decoded: [`Decoder::read_header`]
    /// makes it, [`Decoder::decode`] takes it.
    pub(in crate::codecs::j2k) struct Header(Image);

    impl Header {
        pub(in crate::codecs::j2k) fn image(&self) -> &opj::opj_image_t {
            self.0.get()
        }

        pub(in crate::codecs::j2k) fn comps(&self) -> &[opj::opj_image_comp_t] {
            self.0.comps()
        }
    }

    /// A decoded image: [`Decoder::decode`] makes it; its samples can be read.
    pub(in crate::codecs::j2k) struct Decoded(Image);

    impl Decoded {
        pub(in crate::codecs::j2k) fn image(&self) -> &opj::opj_image_t {
            self.0.get()
        }

        pub(in crate::codecs::j2k) fn comps(&self) -> &[opj::opj_image_comp_t] {
            self.0.comps()
        }

        /// The `w` x `h` samples of component `i`; empty when it has none (null data) or
        /// there is no such component.
        pub(in crate::codecs::j2k) fn plane(&self, i: usize) -> &[i32] {
            let Some(c) = self.comps().get(i).filter(|c| !c.data.is_null()) else {
                return &[];
            };
            // held in memory, so it fits `usize`; no samples rather than a truncated count
            let Ok(n) = usize::try_from(u64::from(c.w) * u64::from(c.h)) else {
                return &[];
            };
            // SAFETY: a decoded component holds `w` x `h` samples at `data`, owned by the
            // image
            unsafe { std::slice::from_raw_parts(c.data, n) }
        }
    }
}

/// Threads of OpenJPEG for a large tile read alone (more add little: 3.5 ms for a 512 x 512
/// VSI tile on 4, 3.1 on 8, 6.5 on 1).
const LONE_THREADS: usize = 4;

/// A large tile read alone decodes its code-blocks and wavelet rows on threads of its own
/// (set before the header is read: OpenJPEG sets its tile decoder up then). Each decode
/// starts its threads: smaller tiles and concurrent reads would lose more than they gain.
fn threads(env: Env<'_>, codec: &mut Decoder, data: &[u8]) {
    if !pixels(data).is_some_and(|px| px >= HEAVY_PIXELS) {
        return;
    }
    let n = env.cores.min(LONE_THREADS);
    if n > 1 {
        codec.set_threads(n);
    }
}

/// The error of a failed header read or decode, with OpenJPEG's message.
fn failed(codec: &Decoder) -> Error {
    let message = codec.message();
    decode_err(
        CodecName::J2k,
        if message.is_empty() {
            "OpenJPEG: decode failed".to_string()
        } else {
            format!("OpenJPEG: {message}")
        },
    )
}

/// Decodes at 1/2^`reduce` of the resolution (OpenJPEG's `cp_reduce`: the finest
/// `reduce` wavelet levels are not decoded); `reduce` at most the codestream's levels.
pub(super) fn decode(
    env: Env<'_>,
    data: &[u8],
    ycbcr: bool,
    reduce: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    let jp2 = data.len() >= 12 && data[4..8] == *b"jP  ";
    // the callbacks' user data, declared before the decoder and the stream that borrow
    // them; the image is dropped first, then the stream, then the codec
    let mut message = String::new();
    let mut src = Src::new(data);
    let mut codec = Decoder::new(jp2, &mut message)?;
    let mut stream = Stream::new(&mut src)?;
    threads(env, &mut codec, data);
    let header = if codec.setup(reduce) {
        codec.read_header(&mut stream)
    } else {
        None
    };
    let Some(header) = header else {
        return Err(failed(&codec));
    };
    // what OpenJPEG will allocate for, on its own reading of the header
    header_fits(env, &header, declared)?;
    let Some(image) = codec.decode(&mut stream, header) else {
        return Err(failed(&codec));
    };
    let im = image.image();
    let comps = image.comps();
    // the image's area at the decoded resolution (the header keeps the full one)
    let at = |v: u32| v.div_ceil(1 << reduce);
    let (w, h) = (at(im.x1) - at(im.x0), at(im.y1) - at(im.y0));
    if comps.is_empty() || comps.iter().any(|c| c.data.is_null() || c.prec != 8) {
        return Err(decode_err(CodecName::J2k, "OpenJPEG: only 8-bit images"));
    }
    if w == 0 || h == 0 || comps.iter().any(|c| c.w == 0 || c.h == 0) {
        // interleaving clamps to the last sample of each component
        return Err(decode_err(
            CodecName::J2k,
            "OpenJPEG: empty image component",
        ));
    }
    if let Some(e) = comps
        .iter()
        .find_map(|c| check_size(CodecName::J2k, u64::from(c.w), u64::from(c.h), env.limits).err())
    {
        // the sizes decoded, checked again before they size a slice (the header's were
        // checked before decoding)
        return Err(e);
    }
    let views: Vec<Comp> = comps
        .iter()
        .enumerate()
        .map(|(i, c)| Comp {
            data: image.plane(i),
            w: c.w,
            h: c.h,
            dx: c.dx.max(1),
            dy: c.dy.max(1),
        })
        .collect();
    Ok(
        fast_interleave(env, w, h, &views, ycbcr)
            .unwrap_or_else(|| interleave(w, h, &views, ycbcr)),
    )
}

/// The image and component sizes of a read header within the limits of [`super::decode`].
fn header_fits(env: Env<'_>, header: &Header, declared: Option<(u32, u32)>) -> Result<()> {
    let im = header.image();
    let (w, h) = (im.x1.saturating_sub(im.x0), im.y1.saturating_sub(im.y0));
    check_frame(
        CodecName::J2k,
        u64::from(w),
        u64::from(h),
        declared,
        env.limits,
    )?;
    if im.numcomps == 0 || u64::from(im.numcomps) > MAX_COMPONENTS || im.comps.is_null() {
        return Err(decode_err(
            CodecName::J2k,
            format!("JPEG 2000: {} components", im.numcomps),
        ));
    }
    for c in header.comps() {
        check_size(CodecName::J2k, u64::from(c.w), u64::from(c.h), env.limits)?;
    }
    Ok(())
}

/// Y (or R) at full resolution, the two other components at full or half horizontal
/// resolution and any vertical one (4:4:4, 4:2:2, 4:2:0): one tight loop per row.
pub(super) fn fast_interleave(
    env: Env<'_>,
    w: u32,
    h: u32,
    c: &[Comp],
    ycbcr: bool,
) -> Option<Tile> {
    let [c0, c1, c2] = c else {
        return None;
    };
    let dx = c1.dx;
    let chroma_w = w.div_ceil(dx);
    if c0.w < w
        || c0.dx != 1
        || !matches!(dx, 1 | 2)
        || (c2.w, c2.dx, c2.dy) != (c1.w, c1.dx, c1.dy)
        || c1.w < chroma_w
    {
        return None;
    }
    let (w, h) = (w as usize, h as usize);
    let mut out = env.bufs.empty::<u8>(w * h * 3);
    // row `y` of a component, `n` samples
    fn row<'a>(c: &Comp<'a>, y: usize, n: u32) -> &'a [i32] {
        let sy = (y / c.dy as usize).min(c.h as usize - 1);
        &c.data[sy * c.w as usize..][..n as usize]
    }
    // each row is converted here, then appended (a copy in cache, small next to the decode)
    let mut o = vec![0u8; w * 3];
    let t = &env.tables.jpeg2000;
    for y in 0..h {
        let (r0, r1, r2) = (
            row(c0, y, w as u32),
            row(c1, y, chroma_w),
            row(c2, y, chroma_w),
        );
        match (dx, ycbcr) {
            (1, false) => convert_row::<1, false>(t, &mut o, r0, r1, r2),
            (1, true) => convert_row::<1, true>(t, &mut o, r0, r1, r2),
            (_, false) => convert_row::<2, false>(t, &mut o, r0, r1, r2),
            (_, true) => convert_row::<2, true>(t, &mut o, r0, r1, r2),
        }
        out.extend_from_slice(&o);
    }
    Some(Tile::new(w as u32, h as u32, out))
}

/// Out of line: inlined, the compiler computes it for every pixel and discards it.
#[cold]
#[inline(never)]
fn ycbcr_delta_out_of_range(cb: i32, cr: i32) -> [i32; 3] {
    ycbcr_to_rgb([0, cb, cr])
}

/// One row of RGB pixels; `c1`, `c2`: one sample per `DX` pixels; `YCC`: convert from YCbCr.
#[inline(always)]
fn convert_row<const DX: usize, const YCC: bool>(
    t: &YcbcrTables,
    out: &mut [u8],
    c0: &[i32],
    c1: &[i32],
    c2: &[i32],
) {
    // the pixels sharing chroma samples (c1, c2)
    let put = |o: &mut [u8], c0: &[i32], c1: i32, c2: i32| {
        if YCC {
            // OpenJPEG clamps unsigned 8-bit components to 0..=255
            let d = match (u8::try_from(c1), u8::try_from(c2)) {
                (Ok(cb), Ok(cr)) => t.delta(cb, cr),
                _ => ycbcr_delta_out_of_range(c1, c2),
            };
            for (o, &y) in o.as_chunks_mut::<3>().0.iter_mut().zip(c0) {
                o[0] = (y + d[0]).clamp(0, 255) as u8;
                o[1] = (y + d[1]).clamp(0, 255) as u8;
                o[2] = (y + d[2]).clamp(0, 255) as u8;
            }
        } else {
            let (c1, c2) = (c1.clamp(0, 255) as u8, c2.clamp(0, 255) as u8);
            for (o, &v) in o.as_chunks_mut::<3>().0.iter_mut().zip(c0) {
                *o = [v.clamp(0, 255) as u8, c1, c2];
            }
        }
    };
    // chunks of 3 * DX pixels have no as_chunks (a const generic expression)
    let mut o = out.chunks_exact_mut(3 * DX);
    let (y, rest) = c0.as_chunks::<DX>();
    for (((o, y), &c1), &c2) in (&mut o).zip(y).zip(c1).zip(c2) {
        put(o, y, c1, c2);
    }
    // odd width
    if !rest.is_empty() {
        put(o.into_remainder(), rest, c1[y.len()], c2[y.len()]);
    }
}
