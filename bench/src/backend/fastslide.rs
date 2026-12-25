//! fastslide through its C API (`libfastslide_c.so`, the `fastslide-capi` package), behind the
//! bench feature `fastslide`. A reference for benchmarks only: plain region reads, levels and
//! the slide's mpp. Its tiles go to fastslide's global tile cache, of the process budget
//! ([`cache_bytes`]) like lamelle's shared cache. fastslide reads local files only.

use std::{
    ffi::{CStr, CString, c_char, c_int},
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::Once,
};

use super::{Backend, Library};
use crate::{
    scan::{LevelInfo, Region},
    setup::cache_bytes,
};

#[allow(non_camel_case_types)]
mod ffi {
    use std::{
        ffi::{c_char, c_double, c_int},
        sync::OnceLock,
    };

    #[repr(C)]
    pub struct FastSlideSlideReader {
        _p: [u8; 0],
    }
    #[repr(C)]
    pub struct FastSlideImage {
        _p: [u8; 0],
    }
    #[repr(C)]
    #[derive(Default)]
    pub struct FastSlideImageDimensions {
        pub width: u32,
        pub height: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    pub struct FastSlideLevelInfo {
        pub dimensions: FastSlideImageDimensions,
        pub downsample_factor: c_double,
    }
    #[repr(C)]
    pub struct FastSlideSlideProperties {
        pub mpp_x: c_double,
        pub mpp_y: c_double,
        pub objective_magnification: c_double,
        pub objective_name: *mut c_char,
        pub scanner_model: *mut c_char,
        pub scan_date: *mut c_char,
    }
    /// `FASTSLIDE_DATA_TYPE_UINT8`, `FASTSLIDE_PLANAR_CONFIG_CONTIG`
    pub const DATA_TYPE_UINT8: c_int = 0;
    pub const PLANAR_CONFIG_CONTIG: c_int = 1;

    /// The functions of the C API, looked up in the library when it is loaded, each with a function
    /// of its name that calls it.
    macro_rules! c_api {
        ($($(#[$doc:meta])* fn $name:ident($($arg:ident: $of:ty),* $(,)?) $(-> $out:ty)?;)*) => {
            struct Api {
                $($name: unsafe extern "C" fn($($of),*) $(-> $out)?,)*
            }

            impl Api {
                fn load() -> Result<Api, String> {
                    // SAFETY: a NUL-terminated name
                    let lib = unsafe {
                        libc::dlopen(c"libfastslide_c.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL)
                    };
                    if lib.is_null() {
                        return Err(format!(
                            "cannot load fastslide: {} (add its directory to LD_LIBRARY_PATH)",
                            error()
                        ));
                    }
                    Ok(Api {
                        $($name: {
                            let name = concat!(stringify!($name), "\0");
                            // SAFETY: a library that stays loaded and a NUL-terminated name
                            let f = unsafe { libc::dlsym(lib, name.as_ptr().cast()) };
                            if f.is_null() {
                                return Err(format!("cannot load fastslide: {}", error()));
                            }
                            // SAFETY: the function of that name has this type in the C header
                            unsafe {
                                std::mem::transmute::<
                                    *mut libc::c_void,
                                    unsafe extern "C" fn($($of),*) $(-> $out)?,
                                >(f)
                            }
                        },)*
                    })
                }
            }

            $($(#[$doc])*
            pub unsafe fn $name($($arg: $of),*) $(-> $out)? {
                // SAFETY: the caller's
                unsafe { (api().unwrap_or_else(|e| panic!("{e}")).$name)($($arg),*) }
            })*
        };
    }

    /// Loaded by the first call, not linked, so that only the runs of fastslide load it. The
    /// thread-local data of a library loaded at start sits at the top of each thread's stack and
    /// moves the rest of the stack: with this one, lamelle read NDPI up to 15 % slower.
    static API: OnceLock<Result<Api, String>> = OnceLock::new();

    fn api() -> Result<&'static Api, &'static String> {
        API.get_or_init(Api::load).as_ref()
    }

    /// Loads the library, or says why it cannot.
    pub fn load() -> Result<(), String> {
        api().map(|_| ()).map_err(String::clone)
    }

    /// Whether the library is loaded.
    pub fn loaded() -> bool {
        API.get().is_some_and(Result::is_ok)
    }

    /// What the last `dlopen` or `dlsym` failed on.
    fn error() -> String {
        // SAFETY: a NUL-terminated string or NULL, copied at once
        super::owned(unsafe { libc::dlerror() }).unwrap_or_default()
    }

    c_api! {
        fn fastslide_initialize() -> c_int;
        fn fastslide_get_version() -> *const c_char;
        fn fastslide_get_last_error() -> *const c_char;
        fn fastslide_global_cache_set_capacity_bytes(capacity_bytes: usize) -> c_int;
        fn fastslide_global_cache_clear();
        fn fastslide_create_reader(file_path: *const c_char) -> *mut FastSlideSlideReader;
        fn fastslide_slide_reader_use_global_cache(reader: *mut FastSlideSlideReader) -> c_int;
        fn fastslide_slide_reader_free(reader: *mut FastSlideSlideReader);
        fn fastslide_slide_reader_get_level_count(reader: *const FastSlideSlideReader) -> c_int;
        fn fastslide_slide_reader_get_level_info(
            reader: *const FastSlideSlideReader,
            level: c_int,
            info: *mut FastSlideLevelInfo,
        ) -> c_int;
        fn fastslide_slide_reader_get_properties(
            reader: *const FastSlideSlideReader,
            props: *mut FastSlideSlideProperties,
        ) -> c_int;
        fn fastslide_slide_reader_free_properties(props: *mut FastSlideSlideProperties);
        /// `x`, `y`: coordinates of `level` (not level 0)
        fn fastslide_slide_reader_read_region_coords(
            reader: *const FastSlideSlideReader,
            x: u32,
            y: u32,
            width: u32,
            height: u32,
            level: c_int,
            z: u32,
            t: u32,
        ) -> *mut FastSlideImage;
        fn fastslide_image_free(image: *mut FastSlideImage);
        fn fastslide_image_get_width(image: *const FastSlideImage) -> u32;
        fn fastslide_image_get_height(image: *const FastSlideImage) -> u32;
        fn fastslide_image_get_channels(image: *const FastSlideImage) -> u32;
        fn fastslide_image_get_data_type(image: *const FastSlideImage) -> c_int;
        fn fastslide_image_get_planar_config(image: *const FastSlideImage) -> c_int;
        fn fastslide_image_get_size_bytes(image: *const FastSlideImage) -> usize;
        fn fastslide_image_get_data(image: *const FastSlideImage) -> *const u8;
    }
}

/// A copy of a NUL-terminated string of the C API, or `None` for NULL.
fn owned(p: *const c_char) -> Option<String> {
    // SAFETY: the C API's strings are NUL-terminated and live until the next call on this
    // thread (errors) or for the process (version); copied at once
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

/// fastslide's last error (thread-local in the C API).
fn last_error() -> String {
    // SAFETY: no arguments
    owned(unsafe { ffi::fastslide_get_last_error() }).unwrap_or_else(|| "unknown error".into())
}

/// Loads the library, or says why it cannot.
pub fn load() -> Result<(), String> {
    ffi::load()
}

/// The library's version, `fastslide_get_version`.
pub fn version() -> String {
    // SAFETY: no arguments
    owned(unsafe { ffi::fastslide_get_version() }).unwrap_or_default()
}

/// Initialises the library and sizes its global tile cache to the process budget, once.
fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: no arguments
        unsafe { ffi::fastslide_initialize() };
        // SAFETY: a plain size
        unsafe { ffi::fastslide_global_cache_set_capacity_bytes(cache_bytes()) };
    });
}

/// Empties fastslide's global tile cache, in a process that uses it.
pub fn clear_cache() {
    if ffi::loaded() {
        // SAFETY: no arguments; the cache locks itself
        unsafe { ffi::fastslide_global_cache_clear() }
    }
}

/// A region read by fastslide, freed on drop.
struct Image(*mut ffi::FastSlideImage);

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: an image the C API returned, freed once
        unsafe { ffi::fastslide_image_free(self.0) }
    }
}

impl Image {
    /// The interleaved 8-bit samples and the channel count, checked against the size asked.
    fn pixels(&self, w: u32, h: u32) -> Result<(&[u8], usize), String> {
        let p = self.0.cast_const();
        // SAFETY: `p` is a live image, read only (and the same for each call below)
        let iw = unsafe { ffi::fastslide_image_get_width(p) };
        // SAFETY: as above
        let ih = unsafe { ffi::fastslide_image_get_height(p) };
        // SAFETY: as above
        let ch = unsafe { ffi::fastslide_image_get_channels(p) } as usize;
        if (iw, ih) != (w, h) {
            return Err(format!("fastslide returned {iw}x{ih} for {w}x{h}"));
        }
        // SAFETY: as above
        if unsafe { ffi::fastslide_image_get_data_type(p) } != ffi::DATA_TYPE_UINT8 {
            return Err("fastslide returned samples other than 8-bit".into());
        }
        // SAFETY: as above
        let planar = unsafe { ffi::fastslide_image_get_planar_config(p) };
        if ch > 1 && planar != ffi::PLANAR_CONFIG_CONTIG {
            return Err("fastslide returned planar samples".into());
        }
        // SAFETY: as above
        let len = unsafe { ffi::fastslide_image_get_size_bytes(p) };
        let want = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(ch))
            .ok_or("region size overflows")?;
        // SAFETY: as above
        let data = unsafe { ffi::fastslide_image_get_data(p) };
        if data.is_null() || len < want {
            return Err(format!("fastslide returned {len} bytes, {want} expected"));
        }
        // SAFETY: the data covers `len` >= `want` bytes while the image lives, which the slice
        // borrows
        Ok((unsafe { std::slice::from_raw_parts(data, want) }, ch))
    }
}

pub struct FastSlide(*mut ffi::FastSlideSlideReader);

// SAFETY: fastslide's readers are read from many threads at once through the `const` reader
// calls (region reads, level info); the reader is freed once, on drop, when no read is left
unsafe impl Send for FastSlide {}
// SAFETY: as for `Send`
unsafe impl Sync for FastSlide {}

impl Drop for FastSlide {
    fn drop(&mut self) {
        // SAFETY: a reader the C API returned, freed once
        unsafe { ffi::fastslide_slide_reader_free(self.0) }
    }
}

impl FastSlide {
    /// Opens `path` on the global tile cache; `None` when fastslide cannot read it.
    pub fn open(path: &Path) -> Option<FastSlide> {
        init();
        let c = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: a NUL-terminated path, read during the call
        let reader = unsafe { ffi::fastslide_create_reader(c.as_ptr()) };
        if reader.is_null() {
            return None;
        }
        let slide = FastSlide(reader);
        // SAFETY: a live reader
        if unsafe { ffi::fastslide_slide_reader_use_global_cache(slide.0) } == 0 {
            return None;
        }
        Some(slide)
    }

    fn read_image(&self, r: &Region) -> Result<Image, String> {
        let (x, y) = (
            u32::try_from(r.x).map_err(|_| format!("x {} out of range", r.x))?,
            u32::try_from(r.y).map_err(|_| format!("y {} out of range", r.y))?,
        );
        let level = c_int::try_from(r.level).map_err(|_| "level out of range")?;
        // SAFETY: a live reader; plain arguments
        let p = unsafe {
            ffi::fastslide_slide_reader_read_region_coords(self.0, x, y, r.w, r.h, level, 0, 0)
        };
        if p.is_null() {
            Err(last_error())
        } else {
            Ok(Image(p))
        }
    }
}

impl Backend for FastSlide {
    fn library(&self) -> Library {
        Library::FastSlide
    }

    fn levels(&self) -> Vec<LevelInfo> {
        // SAFETY: a live reader
        let n = unsafe { ffi::fastslide_slide_reader_get_level_count(self.0) };
        (0..n.max(0))
            .map_while(|l| {
                let mut info = ffi::FastSlideLevelInfo::default();
                // SAFETY: a live reader, and a level info written by the call
                let ok =
                    unsafe { ffi::fastslide_slide_reader_get_level_info(self.0, l, &raw mut info) };
                (ok != 0).then(|| LevelInfo {
                    width: u64::from(info.dimensions.width),
                    height: u64::from(info.dimensions.height),
                    downsample: info.downsample_factor,
                })
            })
            .collect()
    }

    fn mpp(&self) -> Option<f64> {
        let mut props = ffi::FastSlideSlideProperties {
            mpp_x: 0.0,
            mpp_y: 0.0,
            objective_magnification: 0.0,
            objective_name: std::ptr::null_mut(),
            scanner_model: std::ptr::null_mut(),
            scan_date: std::ptr::null_mut(),
        };
        // SAFETY: a live reader, and properties written by the call
        if unsafe { ffi::fastslide_slide_reader_get_properties(self.0, &raw mut props) } == 0 {
            return None;
        }
        let mpp = props.mpp_x;
        // SAFETY: the strings the call allocated, freed by the C API's own call, once
        unsafe { ffi::fastslide_slide_reader_free_properties(&raw mut props) };
        (mpp.is_finite() && mpp > 0.0).then_some(mpp)
    }

    fn try_read(&self, r: &Region) -> Result<usize, String> {
        // the library's native output (RGB, or RGBA where the format has transparent areas)
        let image = self.read_image(r)?;
        image.pixels(r.w, r.h).map(|(px, _)| px.len())
    }

    fn try_read_rgb(&self, r: &Region) -> Result<Vec<u8>, String> {
        let image = self.read_image(r)?;
        let (px, ch) = image.pixels(r.w, r.h)?;
        Ok(match ch {
            3 => px.to_vec(),
            // straight alpha over white, as OpenSlide's RGB over the usual background
            4 => px
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| {
                    let a = u32::from(p[3]);
                    let over = |c: u8| ((u32::from(c) * a + 255 * (255 - a) + 127) / 255) as u8;
                    [over(p[0]), over(p[1]), over(p[2])]
                })
                .collect(),
            1 => px.iter().flat_map(|&g| [g, g, g]).collect(),
            n => return Err(format!("fastslide returned {n} channels")),
        })
    }
}
