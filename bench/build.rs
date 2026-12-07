//! With the feature `fastslide`: `libfastslide_c.so` is linked from FASTSLIDE_PREFIX/lib/fastslide,
//! where the fastslide-capi package installs it (FASTSLIDE_PREFIX default /usr; for the package
//! unpacked, its `root/usr`).
//!
//! On Linux every binary and test of this crate is linked with `--exclude-libs,ALL`: the C
//! libraries lamelle builds in statically (libjpeg-turbo, OpenJPEG, zstd) stay private to the
//! executable. Without it, GNU ld exports each of their symbols that a shared library on the link
//! line references (OpenSlide's libjpeg calls), and the dynamic linker then sends every library's
//! calls to lamelle's copy: OpenSlide decoded with lamelle's libjpeg-turbo instead of its own,
//! and fastslide, built against another libjpeg API version, failed in `jpeg_CreateDecompress`,
//! exited and hung in its thread pool's destructor.

fn main() {
    println!("cargo::rerun-if-env-changed=FASTSLIDE_PREFIX");
    if std::env::var_os("CARGO_FEATURE_FASTSLIDE").is_some() {
        let prefix = std::env::var("FASTSLIDE_PREFIX").unwrap_or_else(|_| "/usr".into());
        println!("cargo::rustc-link-search=native={prefix}/lib/fastslide");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo::rustc-link-arg=-Wl,--exclude-libs,ALL");
    }
}
