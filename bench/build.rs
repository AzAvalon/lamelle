//! With the feature `fastslide`: `libfastslide_c.so` is linked from FASTSLIDE_PREFIX/lib/fastslide,
//! where the fastslide-capi package installs it (FASTSLIDE_PREFIX default /usr; for the package
//! unpacked, its `root/usr`).
//!
//! On Linux every binary and test of this crate is linked with `--exclude-libs,ALL`: the C
//! libraries linked in statically stay private to the executable. Without it, GNU ld exports
//! each of their symbols that a shared library on the link line references, and the dynamic
//! linker then sends that library's calls to the executable's copy (when lamelle still built
//! libjpeg-turbo, OpenSlide decoded with it instead of its own libjpeg, and fastslide failed in
//! `jpeg_CreateDecompress`).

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
