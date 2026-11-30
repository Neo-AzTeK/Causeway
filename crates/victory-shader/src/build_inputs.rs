//! Shared with `build.rs`, which includes this file: which source files the
//! build hash covers. Files only tests compile are left out, or a changed
//! test finds every shader cache cold.

use std::path::Path;

/// Whether `file` (its path, with `/`) is compiled only for tests. Such a
/// file is declared under `#[cfg(test)]` or `#[cfg(all(test, windows))]`
/// alone (checked by the tests below).
pub(crate) fn test_only(file: &str) -> bool {
    file.ends_with("_tests.rs")
}

/// The files under `dir` that are not [`test_only`], relative to `root`,
/// with `/` between folders.
pub(crate) fn list(root: &Path, dir: &Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(root.join(dir)).expect("source folder") {
        let path = dir.join(entry.expect("source entry").file_name());
        if root.join(&path).is_dir() {
            list(root, &path, out);
        } else {
            let file = path.to_str().expect("UTF-8 path").replace('\\', "/");
            if !test_only(&file) {
                out.push(file);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{list, test_only};
    use std::path::{Path, PathBuf};

    /// Whether `text` declares the module `name` nowhere but for tests: each
    /// declaration is a line of its own under one of the attributes
    /// [`test_only`] names. Also how many declarations there are.
    fn declared_for_tests(text: &str, name: &str) -> (bool, usize) {
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        let declaration = format!("mod {name};");
        let guarded = (0..lines.len())
            .filter(|&n| lines[n] == declaration)
            .filter(|&n| {
                lines[..n]
                    .iter()
                    .rev()
                    .take_while(|l| l.starts_with("#[") || l.starts_with("//"))
                    .any(|l| ["#[cfg(test)]", "#[cfg(all(test, windows))]"].contains(l))
            })
            .count();
        let all = text.matches(&declaration).count();
        (guarded == all, all)
    }

    #[test]
    fn only_declarations_for_tests_pass() {
        let of = |text: &str| declared_for_tests(text, "a_tests");
        assert_eq!(of("#[cfg(test)]\nmod a_tests;\n"), (true, 1));
        assert_eq!(of("mod b;\n#[cfg(all(test, windows))]\n// why\nmod a_tests;\nmod c;\n"), (true, 1));
        assert_eq!(of("mod b;\n"), (true, 0));
        for text in [
            "mod a_tests;\n",
            "pub mod a_tests;\n",
            "#[cfg(test)]\npub mod a_tests;\n",
            "#[cfg(windows)]\nmod a_tests;\n",
            "#[cfg(any(test, feature = \"host\"))]\nmod a_tests;\n",
            "#[cfg(not(test))]\nmod a_tests;\n",
            "#[cfg(test)]\nmod b;\nmod a_tests;\n",
        ] {
            assert_eq!(of(text), (false, 1), "{text}");
        }
        assert_eq!(of("#[cfg(test)]\nmod a_tests;\n#[cfg(windows)] mod a_tests;\n"), (false, 2));
    }

    /// Every file under `dir`, the test-only ones too.
    fn every(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("source folder") {
            let path = entry.expect("source entry").path();
            if path.is_dir() {
                every(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    /// No file left out of the hash is compiled into anything but tests:
    /// each is declared, for tests only, and no source names its path
    /// (`#[path]`, `include!`).
    #[test]
    fn files_left_out_are_compiled_only_for_tests() {
        let mut files = Vec::new();
        every(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        let texts: Vec<String> = files.iter().map(|f| std::fs::read_to_string(f).expect("a text")).collect();
        let mut left_out = 0;
        for file in &files {
            let file_name = file.file_name().and_then(|n| n.to_str()).expect("UTF-8 name");
            if !test_only(file_name) {
                continue;
            }
            left_out += 1;
            let name = file_name.strip_suffix(".rs").expect("a Rust file");
            let mut declared = 0;
            for (other, text) in files.iter().zip(&texts) {
                let (for_tests, n) = declared_for_tests(text, name);
                assert!(for_tests, "{} declares `{name}` outside of tests", other.display());
                declared += n;
                for path in [format!("{file_name}\""), format!("{file_name}\\\"")] {
                    assert!(!text.contains(&path), "{} includes {file_name}", other.display());
                }
            }
            assert_eq!(declared, 1, "declarations of {name}");
        }
        assert!(left_out > 0, "none: the rule no longer fits the names");
    }

    /// The hash covers every source but the test-only ones: those may
    /// change without new translations, no other may.
    #[test]
    fn every_other_source_is_hashed() {
        for file in ["src/emit/a_tests.rs", "a_tests.rs"] {
            assert!(test_only(file), "{file}");
        }
        for file in ["src/emit/mod.rs", "src/tests.rs", "src/contests.rs", "src/a_tests/b.rs", "src/a_tests.bin"] {
            assert!(!test_only(file), "{file}");
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (mut hashed, mut files) = (Vec::new(), Vec::new());
        list(root, Path::new("src"), &mut hashed);
        every(&root.join("src"), &mut files);
        let mut expected: Vec<String> = files
            .iter()
            .map(|f| f.strip_prefix(root).expect("inside").to_str().expect("UTF-8 path").replace('\\', "/"))
            .filter(|f| !f.ends_with("_tests.rs"))
            .collect();
        hashed.sort();
        expected.sort();
        assert_eq!(hashed, expected);
    }
}
