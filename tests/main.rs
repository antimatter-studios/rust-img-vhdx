//! Every integration test, built as one test program (rust-fs-core#544).
//!
//! Each `tests/*.rs` file used to be its own program: its own link, its own
//! copy of the crate and its dependencies. They are modules here instead, so
//! `cargo test` links one. Two targets stay apart in Cargo.toml, because a job
//! runs each on its own: `qemu_validation` (the `qemu-validation` feature's
//! cross-validation job) and `header_names_the_built_library` (the first step
//! of the staticlib task, before any release build).
//!
//! A new `tests/*.rs` file must be named below or in Cargo.toml's `[[test]]`
//! list; `every_test_file_is_compiled` refuses one that is in neither, which
//! with `autotests = false` would never be built.

mod common;

mod changelog;
mod ci_profile;
#[cfg(feature = "cli")]
mod cli_read;
#[cfg(feature = "cli")]
mod cli_write;
mod corruption;
mod feature_gated_targets;
mod ffi_is_opt_in;
mod fuzz_decoders;
mod log_replay_bounds;
mod release_attestation;
mod salvage;
mod save_order;
mod synthetic;

/// With `autotests = false`, a `tests/*.rs` file that is neither a module
/// here nor a `[[test]]` target is never compiled, and its tests pass by not
/// existing.
#[test]
fn every_test_file_is_compiled() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let main = std::fs::read_to_string(root.join("tests/main.rs")).unwrap();
    let manifest: toml::Table = std::fs::read_to_string(root.join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        manifest["package"]
            .get("autotests")
            .and_then(toml::Value::as_bool),
        Some(false),
        "Cargo.toml must set autotests = false, or every tests/*.rs is also its own program"
    );
    let targets: Vec<String> = manifest["test"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t.get("path").and_then(toml::Value::as_str))
        .map(str::to_string)
        .collect();
    assert!(targets.iter().any(|p| p == "tests/main.rs"), "{targets:?}");
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(root.join("tests")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let declared = main.lines().any(|l| l.trim() == format!("mod {stem};"));
        if !declared && !targets.contains(&format!("tests/{stem}.rs")) {
            missing.push(stem);
        }
    }
    assert!(
        missing.is_empty(),
        "tests/{{{}}}.rs: add `mod <name>;` to tests/main.rs",
        missing.join(",")
    );
}
