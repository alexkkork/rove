// Links the OpenSSL 3.5 QUIC-TLS shim (csrc/rbx_ossl.c) only when the
// `rbx-rtcio` feature is enabled. With the feature off this is a no-op, so
// ordinary builds of client-core need no C toolchain or OpenSSL.
//
// Two source modes, chosen automatically:
//   * Private tree: `csrc/rbx_ossl.c` is present -> compile it with cc.
//   * Public tree:  the readable C source has been removed and a committed,
//     stripped prebuilt archive is used instead (see `prebuilt/<target>/`).
// Either way the OpenSSL 3.5 static libs and the per-target system libraries
// are linked here. Link details differ per OS, so they are selected from
// CARGO_CFG_TARGET_OS rather than hard-coded for Linux.
use std::env;
use std::path::PathBuf;

fn main() {
    if env::var("CARGO_FEATURE_RBX_RTCIO").is_err() {
        return;
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target = env::var("TARGET").unwrap_or_default();
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let is_msvc = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");

    // ---- the shim: compile from source, or link a committed prebuilt archive ----
    let csrc = manifest.join("csrc").join("rbx_ossl.c");
    // `prebuilt/<target-triple>/` holds the stripped, per-platform archive used
    // when the readable source is absent. Override the root with RBX_SHIM_PREBUILT_DIR.
    let prebuilt_dir = env::var("RBX_SHIM_PREBUILT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| manifest.join("prebuilt").join(&target));
    let prebuilt_lib = prebuilt_dir.join(if is_msvc {
        "rbx_ossl.lib"
    } else {
        "librbx_ossl.a"
    });

    if csrc.exists() {
        let mut build = cc::Build::new();
        build
            .file(&csrc)
            .include(openssl_dir().join("include"))
            .include(manifest.join("csrc"))
            .warnings(false);
        // Diagnostic fprintf()s in the shim (which embed the cleartext protocol
        // name and TLS internals) are compiled in only for debug builds; release
        // artifacts carry none of those strings.
        if env::var("PROFILE").as_deref() == Ok("debug") {
            build.define("RBX_DEBUG", None);
        }
        build.compile("rbx_ossl");
        println!("cargo:rerun-if-changed=csrc/rbx_ossl.c");
        println!("cargo:rerun-if-changed=csrc/rbx_ossl.h");
    } else if prebuilt_lib.exists() {
        println!("cargo:rustc-link-search=native={}", prebuilt_dir.display());
        println!("cargo:rustc-link-lib=static=rbx_ossl");
        println!("cargo:rerun-if-changed={}", prebuilt_lib.display());
    } else {
        panic!(
            "rbx-rtcio: no shim source at {} and no prebuilt archive at {}",
            csrc.display(),
            prebuilt_lib.display()
        );
    }

    // ---- OpenSSL 3.5+ static libs (the shim links against them) ----
    let ossl = openssl_dir();
    for sub in ["lib", "lib64"] {
        let dir = ossl.join(sub);
        if dir.exists() {
            println!("cargo:rustc-link-search=native={}", dir.display());
        }
    }
    // On an MSVC `no-shared` build the archives are libssl.lib / libcrypto.lib;
    // on unix they are libssl.a / libcrypto.a. Allow an override for installs
    // that name them differently (e.g. libssl_static.lib).
    let (ssl_lib, crypto_lib) = openssl_lib_names(is_msvc);
    println!("cargo:rustc-link-lib=static={ssl_lib}");
    println!("cargo:rustc-link-lib=static={crypto_lib}");

    // ---- per-OS system libraries required by static OpenSSL + the shim ----
    match target_os.as_str() {
        "windows" => {
            // Static OpenSSL 3.x on Windows pulls in these system libraries.
            for lib in ["ws2_32", "crypt32", "advapi32", "user32", "gdi32", "bcrypt"] {
                println!("cargo:rustc-link-lib=dylib={lib}");
            }
        }
        "macos" | "ios" => {
            // libSystem provides pthread/dl; no extra link flags are needed.
        }
        "android" => {
            // bionic libc provides pthread and dl; there is no separate
            // libpthread/libdl to link (doing so fails: unable to find -lpthread).
        }
        _ => {
            // Linux and other unixes: OpenSSL needs pthread and dl.
            println!("cargo:rustc-link-lib=dylib=pthread");
            println!("cargo:rustc-link-lib=dylib=dl");
        }
    }

    println!("cargo:rerun-if-env-changed=RBX_OPENSSL_DIR");
    println!("cargo:rerun-if-env-changed=RBX_OPENSSL_LIBS");
    println!("cargo:rerun-if-env-changed=RBX_SHIM_PREBUILT_DIR");
}

// OpenSSL 3.5+ (with the QUIC-TLS callback API) static install root. Set
// RBX_OPENSSL_DIR to a directory holding `lib/libssl.a` + `lib/libcrypto.a`
// (and `include/`), built from OpenSSL 3.5+ with `Configure ... no-shared`.
fn openssl_dir() -> PathBuf {
    match env::var("RBX_OPENSSL_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => panic!(
            "rbx-transport: the `rbx-rtcio` feature needs OpenSSL 3.5+ static libs. \
             Set RBX_OPENSSL_DIR to an install root containing lib/libssl.a + \
             lib/libcrypto.a and include/, or build with --no-default-features to \
             skip the TLS shim and get only the `channels` framing."
        ),
    }
}

// Base names (without the lib prefix / extension) passed to `static=`.
fn openssl_lib_names(is_msvc: bool) -> (String, String) {
    if let Ok(v) = env::var("RBX_OPENSSL_LIBS") {
        // "ssl,crypto" style override.
        let mut it = v.split(',');
        let ssl = it.next().unwrap_or("ssl").trim().to_string();
        let crypto = it.next().unwrap_or("crypto").trim().to_string();
        return (ssl, crypto);
    }
    if is_msvc {
        // `perl Configure VC-WIN64A no-shared` emits libssl.lib / libcrypto.lib,
        // so rustc must look for libssl.lib (static=libssl), not ssl.lib.
        ("libssl".into(), "libcrypto".into())
    } else {
        ("ssl".into(), "crypto".into())
    }
}
