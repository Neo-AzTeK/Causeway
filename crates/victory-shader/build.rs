//! Hashes everything a translation is compiled from into
//! `VICTORY_SHADER_BUILD_HASH` (`victory_shader::BUILD_HASH`): the crate's
//! source, the manifests and the lock file (dependency versions), the
//! compiler, and the target, features and profile it compiles with. Line
//! endings do not count, nor do files only tests compile
//! (`src/build_inputs.rs`).

#[path = "src/build_inputs.rs"]
mod build_inputs;
#[path = "src/line_endings.rs"]
mod line_endings;

use std::path::{Path, PathBuf};

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let mut files = Vec::new();
    build_inputs::list(&root, Path::new("src"), &mut files);
    // Sorted as text, the same on every file system.
    files.sort();
    // The lock file covers every dependency of the workspace, more than the
    // translator's: one that changes only costs translating again.
    files.extend(
        [
            "build.rs",
            "Cargo.toml",
            "../../Cargo.toml",
            "../../Cargo.lock",
        ]
        .map(str::to_owned),
    );
    let mut h = blake3::Hasher::new();
    for file in &files {
        let bytes = std::fs::read(root.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        field(&mut h, file.as_bytes());
        field(&mut h, &line_endings::lf(&bytes));
        println!("cargo:rerun-if-changed={file}");
    }
    // A file added or removed.
    println!("cargo:rerun-if-changed=src");

    let rustc = std::env::var_os("RUSTC").expect("set by cargo");
    let version = std::process::Command::new(rustc)
        .arg("-vV")
        .output()
        .expect("rustc runs");
    assert!(version.status.success(), "rustc -vV failed");
    field(&mut h, &version.stdout);

    let mut vars: Vec<_> = std::env::vars()
        .filter(|(name, _)| {
            name.starts_with("CARGO_CFG_")
                || name.starts_with("CARGO_FEATURE_")
                || matches!(
                    name.as_str(),
                    "CARGO_ENCODED_RUSTFLAGS" | "OPT_LEVEL" | "PROFILE" | "TARGET"
                )
        })
        .collect();
    vars.sort();
    for (name, value) in &vars {
        field(&mut h, name.as_bytes());
        field(&mut h, value.as_bytes());
    }
    println!(
        "cargo:rustc-env=VICTORY_SHADER_BUILD_HASH={}",
        h.finalize().to_hex()
    );
    // The name VIctory's caches use for the same hash.
    println!(
        "cargo:rustc-env=VICTORY_SHADER_SOURCE_HASH={}",
        h.finalize().to_hex()
    );
}

/// Length first, so that no two lists of fields hash alike.
fn field(h: &mut blake3::Hasher, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}
