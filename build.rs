#[path = "src/build_version.rs"]
mod build_version;

use std::env;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set by Cargo"),
    );
    let pkg_version =
        env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION must be set by Cargo");
    let release_version = env::var("TASKS_RELEASE_VERSION").ok();

    for directive in
        build_version::cargo_directives(&manifest_dir, release_version.as_deref(), &pkg_version)
    {
        println!("{directive}");
    }
}
