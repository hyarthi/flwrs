//! The `compat` feature (glibc Linux only): libstdc++ and libgcc linked
//! statically, and glibc 2.38's C23 `strto*` symbols from
//! `compat/glibc_c23.c`, so the binaries run on glibc 2.35. The C file is
//! linked as an object (an archive member would be dropped before the static
//! libstdc++ asks for its symbols).
//!
//! The GStreamer helper (`gstreamer-helper`, Linux): release builds link it
//! against GStreamer's libraries taken from a distribution, not their
//! dependencies, for an older glibc; the host's libraries resolve the rest,
//! so their undefined symbols aren't checked at link time.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=compat/glibc_c23.c");
    println!("cargo:rerun-if-env-changed=ORT_CXX_STDLIB");
    let target = env::var("TARGET").unwrap_or_default();
    if env::var_os("CARGO_FEATURE_GSTREAMER_HELPER").is_some() && target.contains("linux") {
        println!("cargo:rustc-link-arg-bin=flwrs-cv-gst=-Wl,--allow-shlib-undefined");
    }
    if env::var_os("CARGO_FEATURE_COMPAT").is_none() || !target.contains("linux-gnu") {
        return;
    }
    // ort-sys links libstdc++ dynamically unless this is empty.
    if env::var("ORT_CXX_STDLIB").as_deref() != Ok("") {
        panic!(
            "the compat feature needs ORT_CXX_STDLIB set to an empty string \
             (libstdc++ is linked statically instead)"
        );
    }
    let objects = cc::Build::new()
        .file("compat/glibc_c23.c")
        .std("c11")
        .compile_intermediates();
    for object in objects {
        println!("cargo:rustc-link-arg-bins={}", object.display());
    }
    println!("cargo:rustc-link-arg-bins=-Wl,-Bstatic");
    println!("cargo:rustc-link-arg-bins=-lstdc++");
    println!("cargo:rustc-link-arg-bins=-lgcc");
    println!("cargo:rustc-link-arg-bins=-Wl,-Bdynamic");
}
