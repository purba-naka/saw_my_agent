//! Keeps every Rust source and test file small enough to read in one sitting.

use std::path::Path;

const MAX_LINES: usize = 500;

fn oversized(dir: &Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            oversized(&path, found);
        } else if path.extension().is_some_and(|x| x == "rs") {
            let lines = std::fs::read_to_string(&path).unwrap().lines().count();
            if lines > MAX_LINES {
                found.push(format!("{}: {lines} lines", path.display()));
            }
        }
    }
}

#[test]
fn no_rust_file_exceeds_the_line_limit() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut found = Vec::new();
    for dir in ["src", "tests"] {
        oversized(&root.join(dir), &mut found);
    }
    assert!(
        found.is_empty(),
        "split these files (limit {MAX_LINES}): {found:#?}"
    );
}
