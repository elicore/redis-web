use std::env;
use std::path::PathBuf;

#[path = "build_source.rs"]
mod build_source;

use build_source::{existing_candidate_source_dirs, resolve_hiredis_source, source_digest};

fn main() {
    println!("cargo:rerun-if-env-changed=REDIS_WEB_HIREDIS_SRC_DIR");
    println!("cargo:rerun-if-changed=build_source.rs");
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    for candidate in existing_candidate_source_dirs(&manifest_dir) {
        println!("cargo:rerun-if-changed={}", candidate.display());
    }
    let override_dir = env::var_os("REDIS_WEB_HIREDIS_SRC_DIR").map(PathBuf::from);
    if let Some(override_path) = &override_dir {
        if override_path.exists() {
            println!("cargo:rerun-if-changed={}", override_path.display());
        }
    }
    let resolved = resolve_hiredis_source(&manifest_dir, override_dir.as_deref())
        .unwrap_or_else(|error| panic!("{error}"));
    let upstream = resolved.path;
    let digest = source_digest(&upstream)
        .unwrap_or_else(|error| panic!("failed to hash {}: {error}", upstream.display()));
    println!(
        "cargo:warning=redis-web-hiredis-compat using hiredis source from {}: {} (digest {})",
        resolved.origin,
        upstream.display(),
        digest
    );

    let sources = [
        "alloc.c",
        "dict.c",
        "hiredis.c",
        "net.c",
        "read.c",
        "sds.c",
        "sockcompat.c",
        "async.c",
    ];

    for src in &sources {
        println!("cargo:rerun-if-changed={}", upstream.join(src).display());
    }
    for hdr in [
        "alloc.h",
        "dict.h",
        "fmacros.h",
        "hiredis.h",
        "net.h",
        "read.h",
        "sds.h",
        "sdsalloc.h",
        "sockcompat.h",
        "async.h",
        "async_private.h",
        "win32.h",
    ] {
        println!("cargo:rerun-if-changed={}", upstream.join(hdr).display());
    }

    let mut build = cc::Build::new();
    build
        .include(&upstream)
        .define("_DEFAULT_SOURCE", None)
        .warnings(false)
        .files(sources.iter().map(|s| upstream.join(s)));

    if cfg!(target_os = "linux") {
        build.define("_GNU_SOURCE", None);
    }

    build.compile("hiredis_upstream");
}
