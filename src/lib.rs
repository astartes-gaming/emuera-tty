//! The engine as a shared library for the Android app (android/build.sh builds it as a cdylib).
//! The whole of main.rs is included so its modules and `run` stay at the crate root, exactly as in
//! the terminal program. Elsewhere the library is empty, so a build compiles the engine only once.
//!
//! NOTE: `cargo test --lib` must NOT be used in the main project — this crate is built only for
//! Android. All tests live in `#[cfg(test)]` modules in `src/` and `tests/`; run `cargo test
//! --release` instead. `--lib` compiles nothing relevant to the main binary and runs zero tests.
#![cfg(target_os = "android")]
#![allow(dead_code, unused_imports, unused_macros)]

include!("main.rs");

mod android;
