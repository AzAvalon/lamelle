//! On Linux every binary and test of this crate is linked with `--exclude-libs,ALL`: the C
//! libraries linked in statically stay private to the executable. Without it, GNU ld exports
//! each of their symbols that a shared library on the link line references, and the dynamic
//! linker then sends that library's calls to the executable's copy.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo::rustc-link-arg=-Wl,--exclude-libs,ALL");
    }
}
