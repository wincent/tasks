#![deny(unsafe_code)]

#[path = "policy/cargo_deps.rs"]
mod cargo_deps;
#[path = "policy/cfg_test.rs"]
mod cfg_test;
#[path = "policy/ffi_rules.rs"]
mod ffi_rules;
#[path = "policy/fs_rules.rs"]
mod fs_rules;
#[path = "policy/lexer.rs"]
mod lexer;
#[path = "policy/structure.rs"]
mod structure;
#[path = "policy/test_hygiene.rs"]
mod test_hygiene;
#[path = "policy/toolchain.rs"]
mod toolchain;
#[path = "policy/unsafe_rules.rs"]
mod unsafe_rules;
