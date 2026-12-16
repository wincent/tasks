#![deny(unsafe_code)]

#[path = "src/build_version.rs"]
mod build_version;

use std::env;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set by Cargo"),
    );
    let release_version = env::var("TASKS_RELEASE_VERSION").ok();

    for directive in build_version::cargo_directives(&manifest_dir, release_version.as_deref()) {
        println!("{directive}");
    }
}
