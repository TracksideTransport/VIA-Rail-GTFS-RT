//! Generates the GTFS-Realtime protobuf types with `prost-build`.
//!
//! `proto/gtfs-realtime.proto` is the official schema, vendored verbatim (Apache-2.0, license
//! header kept) from
//! <https://github.com/google/transit/blob/474750a163088673df718838d4a1bb093391f9af/gtfs-realtime/proto/gtfs-realtime.proto>
//! (SHA-256 `8feff2c5499e0ff08777e203e49ef702e07be0a8376b8bb2126add311a709299`). `protoc` comes
//! from `protoc-bin-vendored`, so the build needs no system protobuf compiler.

use std::error::Error;

const PROTO: &str = "proto/gtfs-realtime.proto";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed={PROTO}");
    println!("cargo:rerun-if-changed=build.rs");
    prost_build::Config::new()
        .protoc_executable(protoc_bin_vendored::protoc_bin_path()?)
        // The schema's comments are written for protoc, not rustdoc: their indented blocks would
        // run as doctests. `crate::gtfs_rt` points to the reference instead.
        .disable_comments(["."])
        .compile_protos(&[PROTO], &["proto"])?;
    Ok(())
}
