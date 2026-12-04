//! Hashes the replay's source (`src/replay`) into
//! `VICTORY_REPLAY_SOURCE_HASH`: what a capture's saved measurements are
//! keyed by (`replay::play::picked`), so that a changed replay makes them
//! again. Line endings do not count, nor do files only tests compile
//! (`*_tests.rs`).

use std::path::{Path, PathBuf};

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let mut files = Vec::new();
    list(&root, Path::new("src/replay"), &mut files);
    // Sorted as text, the same on every file system.
    files.sort();
    let mut h = blake3::Hasher::new();
    for file in &files {
        let bytes = std::fs::read(root.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        let text: Vec<u8> = bytes.iter().copied().filter(|&b| b != b'\r').collect();
        field(&mut h, file.as_bytes());
        field(&mut h, &text);
        println!("cargo:rerun-if-changed={file}");
    }
    // A file added or removed.
    println!("cargo:rerun-if-changed=src/replay");
    println!("cargo:rerun-if-changed=src/replay/play");
    println!("cargo:rustc-env=VICTORY_REPLAY_SOURCE_HASH={}", h.finalize().to_hex());
}

/// The files under `dir` that are not only tests', relative to `root`, with
/// `/` between folders.
fn list(root: &Path, dir: &Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(root.join(dir)).expect("source folder") {
        let path = dir.join(entry.expect("source entry").file_name());
        if root.join(&path).is_dir() {
            list(root, &path, out);
        } else {
            let file = path.to_str().expect("UTF-8 path").replace('\\', "/");
            if !file.ends_with("_tests.rs") {
                out.push(file);
            }
        }
    }
}

/// Length first, so that no two lists of fields hash alike.
fn field(h: &mut blake3::Hasher, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}
