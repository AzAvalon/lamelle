//! libjpeg-turbo through the TurboJPEG 3 API: 8-bit streams at 1/1 to 1/8 scale, and 12-bit
//! and lossless ones (which the `turbojpeg` crate does not wrap: it decodes 8-bit samples only).
//!
//! The FFI is in [`ffi`], the only place with `unsafe`: a handle that owns its TurboJPEG
//! instance, and a [`ffi::Header`] read from a stream with it, the only way to decode.

use std::{cell::RefCell, thread::LocalKey};

use crate::core::{
    buf::{BufPool, PoolBuf},
    error::{CodecName, Result, decode_err},
};

use super::{
    super::{
        check::check_frame,
        env::{Env, Tile},
    },
    header::parse_header,
};

use ffi::{Format, Handle};

/// Largest stream copy a thread keeps for the next decode: tiles are a few dozen KiB, NDPI
/// and VMS blocks of segments a few MiB.
const KEPT_INPUT: usize = 16 << 20;

/// The TurboJPEG 3 calls, each a method of the instance it acts on.
///
/// libjpeg-turbo writes every byte of the image it decodes (`tj3Decompress8/12/16` fill all
/// rows, or fail): it decodes into the spare capacity of an empty buffer, whose length is
/// set once it returned success. That, and the calls themselves, are this module's `unsafe`.
///
/// No pointer leaves the module: a [`Handle`] is made by [`Handle::new`] only and destroyed
/// by its `Drop`; an image is decoded only from the [`Header`] read from that same stream
/// with that same handle, which sizes the output, so a buffer is never sized from another
/// stream's header (the stale sizes of fuzz bundle crash-64a427ed).
#[allow(unsafe_code)] // FFI: the TurboJPEG 3 API
pub(super) mod ffi {
    use std::{ffi::CStr, os::raw::c_void, ptr::NonNull};

    use turbojpeg::raw;

    use crate::core::{
        buf::{BufPool, PoolBuf},
        error::{CodecName, CorruptKind, Error, Result, corrupt, decode_err},
        simd::planes_to_rgb8,
    };

    /// Most scans of a progressive stream (the limit libjpeg-turbo's `tjbench -limitscans`
    /// sets).
    const MAX_SCANS: i32 = 500;

    /// The pixel formats this crate decodes to.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(in crate::codecs::jpeg) enum Format {
        Rgb,
        Gray,
    }

    impl Format {
        /// Samples a pixel.
        pub(in crate::codecs::jpeg) fn comps(self) -> usize {
            match self {
                Format::Rgb => 3,
                Format::Gray => 1,
            }
        }

        fn raw(self) -> raw::TJPF {
            match self {
                Format::Rgb => raw::TJPF_TJPF_RGB,
                Format::Gray => raw::TJPF_TJPF_GRAY,
            }
        }
    }

    /// A TurboJPEG decompression instance.
    ///
    /// Invariant: the pointer is a live instance made by `tj3Init` for decompression, with
    /// the scan limit set, destroyed only by `Drop`. Upheld by construction: the field is
    /// private and [`Handle::new`] the only constructor.
    pub(in crate::codecs::jpeg) struct Handle(NonNull<c_void>);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: made by tj3Init (invariant), destroyed once (here)
            unsafe { raw::tj3Destroy(self.0.as_ptr()) };
        }
    }

    impl Handle {
        /// A decompression instance with the scan limit set.
        pub(in crate::codecs::jpeg) fn new() -> Result<Handle> {
            // SAFETY: plain constructor; null on failure
            let p = unsafe { raw::tj3Init(raw::TJINIT_TJINIT_DECOMPRESS as i32) };
            let Some(p) = NonNull::new(p) else {
                return Err(decode_err(CodecName::Jpeg, "turbojpeg: tj3Init failed"));
            };
            let handle = Handle(p);
            // a progressive stream of a few KiB can hold thousands of scans, each a pass
            // over the image: refused past MAX_SCANS (slide tiles are baseline, one scan)
            handle.set(raw::TJPARAM_TJPARAM_SCANLIMIT, MAX_SCANS)?;
            Ok(handle)
        }

        /// The address of the instance, to tell handles apart in tests.
        #[cfg(test)]
        pub(in crate::codecs::jpeg) fn addr(&self) -> usize {
            self.0.addr().get()
        }

        fn message(&self) -> String {
            // SAFETY: live handle (invariant); the message is a C string owned by it
            let m = unsafe { raw::tj3GetErrorStr(self.0.as_ptr()) };
            // SAFETY: tj3GetErrorStr returns a NUL-terminated string, never null, valid
            // until the next call on the handle (copied out at once)
            let m = unsafe { CStr::from_ptr(m) };
            m.to_string_lossy().into_owned()
        }

        fn err(&self) -> Error {
            decode_err(CodecName::Jpeg, format!("JPEG: {}", self.message()))
        }

        fn set(&self, p: raw::TJPARAM, v: i32) -> Result<()> {
            // SAFETY: live handle (invariant); an unknown parameter or value is an error
            if unsafe { raw::tj3Set(self.0.as_ptr(), p as i32, v) } != 0 {
                return Err(self.err());
            }
            Ok(())
        }

        fn get(&self, p: raw::TJPARAM) -> i32 {
            // SAFETY: live handle (invariant); an unknown parameter reads -1
            unsafe { raw::tj3Get(self.0.as_ptr(), p as i32) }
        }

        /// Decodes at 1/`denom` scale from the next header on.
        fn set_scaling_factor(&mut self, denom: u32) -> Result<()> {
            let factor = raw::tjscalingfactor {
                num: 1,
                denom: denom as i32,
            };
            // SAFETY: live handle (invariant); a factor libjpeg-turbo has no IDCT for is an
            // error
            if unsafe { raw::tj3SetScalingFactor(self.0.as_ptr(), factor) } != 0 {
                return Err(decode_err(
                    CodecName::Jpeg,
                    format!("JPEG scale 1/{denom}: {}", self.message()),
                ));
            }
            Ok(())
        }

        /// Reads the header of `stream` to decode it at 1/`denom` scale (1, 2, 4 or 8).
        ///
        /// The frame size libjpeg-turbo reads must be at least 1 x 1 and equal the one this
        /// crate parses from the frame header (`own`, [`super::frame_size`], parsed before
        /// libjpeg-turbo reads anything): the output is sized from it. The handle stays
        /// borrowed while the header lives: nothing else is read with it in between.
        pub(in crate::codecs::jpeg) fn header<'h, 's>(
            &'h mut self,
            stream: &'s [u8],
            denom: u32,
        ) -> Result<Header<'h, 's>> {
            self.set_scaling_factor(denom)?;
            let own = super::frame_size(stream)?;
            // SAFETY: live handle (invariant); the stream outlives the call
            let r = unsafe {
                raw::tj3DecompressHeader(
                    self.0.as_ptr(),
                    stream.as_ptr(),
                    stream.len() as raw::size_t,
                )
            };
            if r != 0 {
                return Err(self.err());
            }
            let (w, ht) = (
                self.get(raw::TJPARAM_TJPARAM_JPEGWIDTH),
                self.get(raw::TJPARAM_TJPARAM_JPEGHEIGHT),
            );
            let (Ok(w @ 1..), Ok(ht @ 1..)) = (usize::try_from(w), usize::try_from(ht)) else {
                return Err(decode_err(
                    CodecName::Jpeg,
                    format!("JPEG: frame of {w}x{ht}"),
                ));
            };
            if (w, ht) != own {
                return Err(corrupt(
                    CorruptKind::Inconsistent,
                    format!(
                        "JPEG: libjpeg-turbo read a {w}x{ht} frame, the frame header says {}x{}",
                        own.0, own.1
                    ),
                ));
            }
            Ok(Header {
                precision: self.get(raw::TJPARAM_TJPARAM_PRECISION).clamp(0, 16) as u32,
                colorspace: self.get(raw::TJPARAM_TJPARAM_COLORSPACE),
                subsamp: self.get(raw::TJPARAM_TJPARAM_SUBSAMP),
                lossless: self.get(raw::TJPARAM_TJPARAM_LOSSLESS) != 0,
                handle: self,
                stream,
                denom,
                width: w,
                height: ht,
            })
        }
    }

    /// The header of `stream` as `handle` read it: the only way to decode the stream, into
    /// a buffer sized from this header.
    ///
    /// Made by [`Handle::header`] only; it borrows the handle (no other stream is read with
    /// it until the decode) and the stream (the one decoded is the one whose header this
    /// is).
    pub(in crate::codecs::jpeg) struct Header<'h, 's> {
        handle: &'h Handle,
        stream: &'s [u8],
        denom: u32,
        /// The frame size, at least 1 x 1, equal to the frame header's.
        width: usize,
        height: usize,
        precision: u32,
        colorspace: i32,
        subsamp: i32,
        lossless: bool,
    }

    impl Header<'_, '_> {
        /// The frame size, unscaled.
        pub(in crate::codecs::jpeg) fn size(&self) -> (usize, usize) {
            (self.width, self.height)
        }

        /// The image size decoded, at the scale of the header; rounded up like libjpeg's
        /// (`TJSCALED`).
        pub(in crate::codecs::jpeg) fn output_size(&self) -> (usize, usize) {
            let d = self.denom as usize;
            (self.width.div_ceil(d), self.height.div_ceil(d))
        }

        /// Bits a sample, 0 to 16.
        pub(in crate::codecs::jpeg) fn precision(&self) -> u32 {
            self.precision
        }

        pub(in crate::codecs::jpeg) fn lossless(&self) -> bool {
            self.lossless
        }

        /// Samples coded as YCbCr.
        pub(in crate::codecs::jpeg) fn ycbcr(&self) -> bool {
            self.colorspace == raw::TJCS_TJCS_YCbCr as i32
        }

        /// Three 8-bit components coded as RGB, none subsampled, not lossless: what
        /// [`Header::decompress8_planes`] decodes.
        pub(in crate::codecs::jpeg) fn rgb_planes(&self) -> bool {
            self.colorspace == raw::TJCS_TJCS_RGB as i32
                && self.subsamp == raw::TJSAMP_TJSAMP_444
                && self.precision == 8
                && !self.lossless
        }

        /// One grey component.
        pub(in crate::codecs::jpeg) fn grey(&self) -> bool {
            self.colorspace == raw::TJCS_TJCS_GRAY as i32
        }

        /// Rows of [`Header::output_size`], `comps` samples a pixel: the pitch in samples,
        /// and the samples. The pitch passed is never 0: libjpeg-turbo would then pack the
        /// rows of the size it reads, whatever the buffer was sized for.
        fn layout(&self, comps: usize) -> Option<(i32, usize)> {
            let (w, ht) = self.output_size();
            let pitch = w.checked_mul(comps)?;
            let n = pitch.checked_mul(ht).filter(|&n| n > 0)?;
            Some((i32::try_from(pitch).ok()?, n))
        }

        /// A lossless stream is decoded unscaled: a buffer sized at another scale would be
        /// too small.
        fn check_scale(&self) -> Result<()> {
            if self.denom != 1 && self.lossless {
                return Err(decode_err(
                    CodecName::Jpeg,
                    format!("JPEG scale 1/{}: lossless stream", self.denom),
                ));
            }
            Ok(())
        }

        /// The stream's 8-bit samples in format `fmt`, at the scale of the header, in an
        /// [`BufPool::empty`] buffer.
        pub(in crate::codecs::jpeg) fn decompress8(
            self,
            fmt: Format,
            bufs: &BufPool,
        ) -> Result<PoolBuf<u8>> {
            self.check_scale()?;
            let Some((pitch, n)) = self.layout(fmt.comps()) else {
                let (w, ht) = self.output_size();
                return Err(decode_err(
                    CodecName::Jpeg,
                    format!("JPEG: {ht} rows of {} bytes", w.saturating_mul(fmt.comps())),
                ));
            };
            let mut out = bufs.empty::<u8>(n);
            let dst = out.spare_capacity_mut();
            if dst.len() < n {
                return Err(decode_err(CodecName::Jpeg, "JPEG: output buffer too small"));
            }
            // SAFETY: live handle; `dst` has room for the rows of `pitch` bytes of the
            // image this header declares, which libjpeg-turbo decodes from this same stream
            // (`pitch` > 0: rows are not sized by libjpeg-turbo); the stream outlives the
            // call
            let r = unsafe {
                raw::tj3Decompress8(
                    self.handle.0.as_ptr(),
                    self.stream.as_ptr(),
                    self.stream.len() as raw::size_t,
                    dst.as_mut_ptr().cast(),
                    pitch,
                    fmt.raw(),
                )
            };
            if r != 0 {
                return Err(self.handle.err());
            }
            // SAFETY: tj3Decompress8 returned 0: it wrote all the rows (any error or
            // warning returns -1, turbojpeg-mp.c), the `n` bytes reserved above
            unsafe { out.set_len(n) };
            Ok(out)
        }

        /// The pixels of an RGB-coded stream ([`Header::rgb_planes`]) at the scale of the
        /// header, in an [`BufPool::empty`] buffer: its three planes decoded into `planes` (a
        /// buffer the thread keeps), then interleaved.
        ///
        /// libjpeg-turbo's own RGB output only interleaves these planes, a byte at a time in
        /// C (`null_convert`); [`planes_to_rgb8`] writes the same bytes with vector
        /// instructions.
        pub(in crate::codecs::jpeg) fn decompress8_rgb_planes(
            self,
            planes: &mut Vec<u8>,
            bufs: &BufPool,
        ) -> Result<PoolBuf<u8>> {
            let (w, ht) = self.output_size();
            let (Some(n), Ok(stride)) = (
                w.checked_mul(ht).filter(|&n| n > 0),
                std::ffi::c_int::try_from(w),
            ) else {
                return Err(decode_err(
                    CodecName::Jpeg,
                    format!("JPEG: planes of {w}x{ht}"),
                ));
            };
            let Some(all) = n.checked_mul(3) else {
                return Err(decode_err(CodecName::Jpeg, "JPEG: planes too large"));
            };
            if !self.rgb_planes() {
                return Err(decode_err(CodecName::Jpeg, "JPEG: not three RGB planes"));
            }
            // written whole by libjpeg-turbo on success; initialised once (grown with zeros),
            // so a failure leaves no uninitialised bytes behind, and later decodes write over
            // the bytes of earlier ones
            if planes.len() < all {
                planes.resize(all, 0);
            }
            let planes = &mut planes[..all];
            let (r, rest) = planes.split_at_mut(n);
            let (g, b) = rest.split_at_mut(n);
            let mut ptrs = [r.as_mut_ptr(), g.as_mut_ptr(), b.as_mut_ptr()];
            let mut strides = [stride; 3];
            // SAFETY: live handle; each plane has room for the `ht` rows of `stride` (= `w`)
            // samples that libjpeg-turbo writes for a 4:4:4 stream at this scale (the planes
            // of 4:4:4 are the scaled output size, `tj3YUVPlaneWidth/Height`), the subsampling
            // and size read from this same stream by this same header; the stream outlives
            // the call
            let r = unsafe {
                raw::tj3DecompressToYUVPlanes8(
                    self.handle.0.as_ptr(),
                    self.stream.as_ptr(),
                    self.stream.len() as raw::size_t,
                    ptrs.as_mut_ptr(),
                    strides.as_mut_ptr(),
                )
            };
            if r != 0 {
                return Err(self.handle.err());
            }
            let (r, rest) = planes.split_at(n);
            let (g, b) = rest.split_at(n);
            let mut out = bufs.empty::<u8>(all);
            let written = planes_to_rgb8(r, g, b, out.spare_capacity_mut());
            if written != all {
                return Err(decode_err(CodecName::Jpeg, "JPEG: output buffer too small"));
            }
            // SAFETY: `planes_to_rgb8` initialised the first `written` bytes of the spare
            // capacity, all `all` of them (checked above)
            unsafe { out.set_len(written) };
            Ok(out)
        }

        /// The stream's 12-bit (precision up to 12) or 16-bit samples in format `fmt`, at
        /// the scale of the header.
        pub(in crate::codecs::jpeg) fn decompress_wide(self, fmt: Format) -> Result<Vec<u16>> {
            self.check_scale()?;
            let Some((pitch, n)) = self.layout(fmt.comps()) else {
                let (w, _) = self.output_size();
                return Err(decode_err(
                    CodecName::Jpeg,
                    format!("JPEG: rows of {w} pixels"),
                ));
            };
            let mut wide: Vec<u16> = Vec::with_capacity(n);
            let dst = wide.spare_capacity_mut().as_mut_ptr();
            let (h, data, len) = (
                self.handle.0.as_ptr(),
                self.stream.as_ptr(),
                self.stream.len() as raw::size_t,
            );
            let r = if self.precision <= 12 {
                // SAFETY: live handle; `dst` has room for the rows of `pitch` samples of
                // the image this header declares, decoded from this same stream; 12-bit
                // samples are i16 in 0..4096, so u16 has the same layout
                unsafe { raw::tj3Decompress12(h, data, len, dst.cast(), pitch, fmt.raw()) }
            } else {
                // SAFETY: as for 12 bits, of u16 samples
                unsafe { raw::tj3Decompress16(h, data, len, dst.cast(), pitch, fmt.raw()) }
            };
            if r != 0 {
                return Err(self.handle.err());
            }
            // SAFETY: the call returned 0: it wrote all rows (any error or warning returns
            // -1), the `n` samples reserved above
            unsafe { wide.set_len(n) };
            Ok(wide)
        }
    }

    /// A TurboJPEG compression instance, for tests: streams of any precision.
    ///
    /// Invariant as for [`Handle`]: a live instance made by `tj3Init` for compression,
    /// destroyed only by `Drop`.
    #[cfg(test)]
    pub(in crate::codecs::jpeg) struct Compressor(NonNull<c_void>);

    #[cfg(test)]
    impl Drop for Compressor {
        fn drop(&mut self) {
            // SAFETY: made by tj3Init (invariant), destroyed once (here)
            unsafe { raw::tj3Destroy(self.0.as_ptr()) };
        }
    }

    /// The samples a compressor reads: 8-bit, 12-bit (i16) or 16-bit.
    #[cfg(test)]
    #[derive(Clone, Copy)]
    pub(in crate::codecs::jpeg) enum Samples<'a> {
        Bits8(&'a [u8]),
        Bits12(&'a [i16]),
        Bits16(&'a [u16]),
    }

    #[cfg(test)]
    impl Compressor {
        /// A compression instance; panics when libjpeg-turbo cannot make one.
        pub(in crate::codecs::jpeg) fn new() -> Compressor {
            // SAFETY: plain constructor; null on failure
            let p = unsafe { raw::tj3Init(raw::TJINIT_TJINIT_COMPRESS as i32) };
            Compressor(NonNull::new(p).expect("tj3Init"))
        }

        /// Sets a parameter; panics if libjpeg-turbo refuses it.
        pub(in crate::codecs::jpeg) fn set(&mut self, p: raw::TJPARAM, v: i32) {
            // SAFETY: live handle (invariant)
            let r = unsafe { raw::tj3Set(self.0.as_ptr(), p as i32, v) };
            assert_eq!(r, 0, "{}", self.message());
        }

        fn message(&self) -> String {
            // SAFETY: live handle (invariant); the message is a C string owned by it
            let m = unsafe { raw::tj3GetErrorStr(self.0.as_ptr()) };
            // SAFETY: tj3GetErrorStr returns a NUL-terminated string, never null, valid
            // until the next call on the handle (copied out at once)
            let m = unsafe { CStr::from_ptr(m) };
            m.to_string_lossy().into_owned()
        }

        /// `px`, `w` pixels by `h` rows in format `fmt`, compressed; panics on failure.
        pub(in crate::codecs::jpeg) fn compress(
            &mut self,
            px: Samples<'_>,
            w: usize,
            h: usize,
            fmt: Format,
        ) -> Vec<u8> {
            let n = w * h * fmt.comps();
            let have = match px {
                Samples::Bits8(s) => s.len(),
                Samples::Bits12(s) => s.len(),
                Samples::Bits16(s) => s.len(),
            };
            assert!(have >= n, "{have} samples for {w}x{h}");
            let (wi, hi) = (i32::try_from(w).unwrap(), i32::try_from(h).unwrap());
            let (t, f) = (self.0.as_ptr(), fmt.raw());
            let mut out: *mut u8 = std::ptr::null_mut();
            let mut len: raw::size_t = 0;
            let (o, l) = (&raw mut out, &raw mut len);
            // each call: live handle; `px` holds the `h` rows of `w` pixels of `fmt` it reads
            // (pitch 0: packed), asserted above; libjpeg-turbo allocates the output, freed
            // below
            let r = match px {
                // SAFETY: above
                Samples::Bits8(s) => unsafe {
                    raw::tj3Compress8(t, s.as_ptr(), wi, 0, hi, f, o, l)
                },
                // SAFETY: above
                Samples::Bits12(s) => unsafe {
                    raw::tj3Compress12(t, s.as_ptr(), wi, 0, hi, f, o, l)
                },
                // SAFETY: above
                Samples::Bits16(s) => unsafe {
                    raw::tj3Compress16(t, s.as_ptr(), wi, 0, hi, f, o, l)
                },
            };
            assert_eq!(r, 0, "{}", self.message());
            assert!(!out.is_null());
            // SAFETY: the call returned 0: `out` holds the `len` bytes of the stream
            let v = unsafe { std::slice::from_raw_parts(out, len as usize) }.to_vec();
            // SAFETY: allocated by libjpeg-turbo for this call, freed once
            unsafe { raw::tj3Free(out.cast()) };
            v
        }
    }
}

thread_local! {
    /// For 8-bit streams, at any scale.
    static SCALED: RefCell<Option<Handle>> = const { RefCell::new(None) };
    /// For streams of any precision, unscaled.
    static DEEP: RefCell<Option<Handle>> = const { RefCell::new(None) };
    /// This thread's copy of the stream being decoded ([`private`]).
    static INPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// This thread's planes of an RGB-coded stream ([`decode_rgb_planes`]).
    static PLANES: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// `f` on a copy of `stream` that no one else can write. A stream may be a slice of a
/// mapped file another process can write to; libjpeg-turbo reads its header twice (once
/// for the size this side allocates, once to decode): a frame header changed in between
/// would make it write past the buffer. The copy goes into a buffer kept by the thread,
/// a memcpy of a few dozen KiB next to a decode of milliseconds.
fn private<R>(stream: &[u8], f: impl FnOnce(&[u8]) -> Result<R>) -> Result<R> {
    INPUT.with_borrow_mut(|buf| {
        buf.clear();
        buf.extend_from_slice(stream);
        // a stream cut just before its EOI decodes whole: libjpeg-turbo only warns
        // ("premature end"), which TurboJPEG reports as a failure (warnings stay fatal)
        if !buf.ends_with(&[0xff, 0xd9]) {
            buf.extend_from_slice(&[0xff, 0xd9]);
        }
        let r = f(buf);
        // a rare large stream (an associated image) is not kept by every thread
        if buf.capacity() > KEPT_INPUT {
            *buf = Vec::new();
        }
        r
    })
}

/// `f` with this thread's handle in `cell`, made on first use.
///
/// The handle leaves the cell for the call and goes back only when `f` returned `Ok`: on
/// an error (or a panic) it is dropped, i.e. destroyed. libjpeg-turbo (before 3.2.1) leaves
/// a handle mid-stream after a fatal error, and the next stream's header could then
/// "succeed" with the sizes of the failed one or of an earlier one, which sized the buffer
/// libjpeg-turbo then wrote this stream's rows past (reusing a handle after a fatal error
/// is undefined in libjpeg-turbo). The next call makes a fresh one: errors are rare,
/// `tj3Init` a few microseconds.
fn with_handle<R>(
    cell: &'static LocalKey<RefCell<Option<Handle>>>,
    f: impl FnOnce(&mut Handle) -> Result<R>,
) -> Result<R> {
    cell.with_borrow_mut(|kept| {
        let mut handle = match kept.take() {
            Some(handle) => handle,
            None => Handle::new()?,
        };
        let r = f(&mut handle)?;
        *kept = Some(handle);
        Ok(r)
    })
}

/// The frame size of `stream` from its SOF segment, read by this crate: libjpeg-turbo's
/// must match it before anything is sized from libjpeg-turbo's, and it must not be empty.
fn frame_size(stream: &[u8]) -> Result<(usize, usize)> {
    let h = parse_header(stream)?.ok_or_else(|| decode_err(CodecName::Jpeg, "JPEG: no scan"))?;
    Ok((h.width as usize, h.height as usize))
}

/// An 8-bit stream at 1/`denom` scale (1, 2, 4 or 8) to RGB; sizes round up like libjpeg's.
pub(super) fn decode_scaled(
    env: Env<'_>,
    stream: &[u8],
    denom: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    private(stream, |stream| {
        with_handle(&SCALED, |h| {
            decode_scaled_with(env, h, stream, denom, declared)
        })
    })
}

fn decode_scaled_with(
    env: Env<'_>,
    h: &mut Handle,
    stream: &[u8],
    denom: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    let header = h.header(stream, denom)?;
    let (w, ht) = header.size();
    // the size the stream declares, before libjpeg-turbo or this buffer allocates for it
    check_frame(CodecName::Jpeg, w as u64, ht as u64, declared, env.limits)?;
    let (w, ht) = header.output_size();
    if header.rgb_planes() {
        return decode_rgb_planes(env, header);
    }
    let out = header.decompress8(Format::Rgb, env.bufs)?;
    Ok(Tile::new(w as u32, ht as u32, out))
}

/// An RGB-coded stream (Aperio, most TIFF JPEG tiles of RGB photometry): its planes from
/// libjpeg-turbo, interleaved here with vector instructions. libjpeg-turbo's RGB output is the
/// same interleave in a plain C loop (`null_convert`): about 3 % of the cycles of a decode of
/// CMU-2's tiles; this path measured 4.4 % fewer instructions and 1.3 % fewer cycles.
fn decode_rgb_planes(env: Env<'_>, header: ffi::Header<'_, '_>) -> Result<Tile> {
    let (w, ht) = header.output_size();
    PLANES.with_borrow_mut(|planes| {
        let out = header.decompress8_rgb_planes(planes, env.bufs);
        if planes.capacity() > KEPT_INPUT {
            *planes = Vec::new();
        }
        Ok(Tile::new(w as u32, ht as u32, out?))
    })
}

/// A stream of any precision (`super::decode_deep`) to 8-bit RGB.
pub(super) fn decode_deep(
    env: Env<'_>,
    stream: &[u8],
    stored: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    private(stream, |stream| {
        with_handle(&DEEP, |h| decode_with(env, h, stream, stored, declared))
    })
}

fn decode_with(
    env: Env<'_>,
    h: &mut Handle,
    stream: &[u8],
    stored: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    let header = h.header(stream, 1)?;
    let (w, ht) = header.size();
    let precision = header.precision();
    let lossless = header.lossless();
    check_frame(CodecName::Jpeg, w as u64, ht as u64, declared, env.limits)?;
    // lossless decoding converts no colours: grey comes out as grey, YCbCr is refused
    if lossless && header.ycbcr() {
        return Err(decode_err(
            CodecName::Jpeg,
            "unsupported: lossless stream of YCbCr samples",
        ));
    }
    let fmt = if lossless && header.grey() {
        Format::Gray
    } else {
        Format::Rgb
    };
    let out = if precision <= 8 {
        let out = header.decompress8(fmt, env.bufs)?;
        if fmt == Format::Gray {
            grey_to_rgb(env.bufs, &out)
        } else {
            out
        }
    } else {
        // the samples take twice the bytes of the output: the same byte bound as 8-bit
        // streams
        if (w * ht) as u64 > env.limits.decode_pixels / 2 {
            return Err(decode_err(
                CodecName::Jpeg,
                format!("{w}x{ht} pixels of {precision} bits"),
            ));
        }
        let wide = header.decompress_wide(fmt)?;
        let shift = stored.clamp(8, precision) - 8;
        let reduce = |v: u16| (v >> shift).min(255) as u8;
        let mut out = env.bufs.empty::<u8>(w * ht * 3);
        if fmt == Format::Gray {
            out.extend(wide.iter().flat_map(|&v| [reduce(v); 3]));
        } else {
            out.extend(wide.iter().map(|&v| reduce(v)));
        }
        out
    };
    Ok(Tile::new(w as u32, ht as u32, out))
}

fn grey_to_rgb(bufs: &BufPool, g: &[u8]) -> PoolBuf<u8> {
    let mut out = bufs.empty::<u8>(g.len() * 3);
    out.extend(g.iter().flat_map(|&v| [v; 3]));
    out
}

#[cfg(test)]
mod tests {
    use super::{
        ffi::{Compressor, Samples},
        *,
    };
    use crate::codecs::env::TestEnv;
    use turbojpeg::raw;

    /// libjpeg-turbo's own RGB output of `stream` at 1/`denom` (its C interleave).
    fn libjpeg_rgb(stream: &[u8], denom: u32) -> (usize, usize, Vec<u8>) {
        let t = TestEnv::new();
        let mut h = Handle::new().unwrap();
        let header = h.header(stream, denom).unwrap();
        let (w, ht) = header.output_size();
        (
            w,
            ht,
            header.decompress8(Format::Rgb, &t.bufs).unwrap().to_vec(),
        )
    }

    /// RGB-coded streams of odd sizes, at every scale: the planes interleaved here are the
    /// bytes libjpeg-turbo's RGB output gives, and YCbCr or subsampled RGB streams keep
    /// libjpeg-turbo's output.
    #[test]
    fn rgb_planes_interleave_to_libjpeg_turbo_bytes() {
        let t = TestEnv::new();
        for (w, ht) in [(1, 1), (7, 3), (64, 48), (241, 239), (513, 17)] {
            let px: Vec<u8> = (0..w * ht * 3)
                .map(|i| ((i * 37) ^ (i / 3 * 11) ^ (i >> 7)) as u8)
                .collect();
            for (cs, sub) in [
                (raw::TJCS_TJCS_RGB, raw::TJSAMP_TJSAMP_444),
                (raw::TJCS_TJCS_RGB, raw::TJSAMP_TJSAMP_422),
                (raw::TJCS_TJCS_YCbCr, raw::TJSAMP_TJSAMP_444),
                (raw::TJCS_TJCS_YCbCr, raw::TJSAMP_TJSAMP_420),
            ] {
                let mut c = Compressor::new();
                c.set(raw::TJPARAM_TJPARAM_QUALITY, 80);
                c.set(raw::TJPARAM_TJPARAM_SUBSAMP, sub);
                c.set(raw::TJPARAM_TJPARAM_COLORSPACE, cs as i32);
                let j = c.compress(Samples::Bits8(&px), w, ht, Format::Rgb);
                let mut probe = Handle::new().unwrap();
                let planes = probe.header(&j, 1).unwrap().rgb_planes();
                assert_eq!(
                    planes,
                    cs == raw::TJCS_TJCS_RGB && sub == raw::TJSAMP_TJSAMP_444,
                    "{w}x{ht} {cs} {sub}"
                );
                for denom in [1, 2, 4, 8] {
                    let want = libjpeg_rgb(&j, denom);
                    let got = decode_scaled(t.native(), &j, denom, None).unwrap();
                    assert_eq!(
                        (got.width as usize, got.height as usize),
                        (want.0, want.1),
                        "{w}x{ht} 1/{denom}"
                    );
                    assert!(got.data[..] == want.2[..], "{w}x{ht} {cs} {sub} 1/{denom}");
                }
            }
        }
    }

    /// A stream cut in its scan fails through the planes as through the RGB output.
    #[test]
    fn rgb_planes_of_a_cut_stream_fail() {
        let t = TestEnv::new();
        let px = vec![200u8; 64 * 64 * 3];
        let mut c = Compressor::new();
        c.set(raw::TJPARAM_TJPARAM_QUALITY, 80);
        c.set(raw::TJPARAM_TJPARAM_SUBSAMP, raw::TJSAMP_TJSAMP_444);
        c.set(raw::TJPARAM_TJPARAM_COLORSPACE, raw::TJCS_TJCS_RGB as i32);
        let j = c.compress(Samples::Bits8(&px), 64, 64, Format::Rgb);
        assert!(decode_scaled(t.native(), &j[..j.len() / 2], 1, None).is_err());
    }

    /// A handle a call failed with is destroyed, a fresh one made by the next call; a handle
    /// a call succeeded with is kept.
    #[test]
    fn a_handle_that_failed_is_destroyed() {
        std::thread::spawn(|| {
            for cell in [&SCALED, &DEEP] {
                let made = || cell.with_borrow(|h| h.as_ref().map(Handle::addr));
                assert_eq!(made(), None);
                with_handle(cell, |_| Ok(())).unwrap();
                let first = made().expect("made on first use");
                with_handle(cell, |_| Ok(())).unwrap();
                assert_eq!(made(), Some(first), "kept after a success");
                let e = with_handle(cell, |_| Err::<(), _>(decode_err(CodecName::Jpeg, "x")));
                assert!(e.is_err());
                assert_eq!(made(), None, "destroyed after a failure");
                with_handle(cell, |_| Ok(())).unwrap();
                assert!(made().is_some());
            }
        })
        .join()
        .unwrap();
    }
}
