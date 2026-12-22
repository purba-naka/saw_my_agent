use crate::common::TempRepo;
use saw_my_agent::error::Error;
use saw_my_agent::restore;
use saw_my_agent::snapshot;
use saw_my_agent::store::Repo;

fn names(repo: &Repo, tree: &str) -> Vec<String> {
    repo.git()
        .run(&["ls-tree", "-r", "--name-only", tree])
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn snapshot_captures_dirty_tree_and_leaves_user_state_untouched() {
    let t = TempRepo::new();
    t.write(".gitignore", "target/\n");
    t.write("a.txt", "one\n");
    t.commit_all("init");

    t.write("a.txt", "one\nchanged\n");
    t.write("staged.txt", "staged\n");
    t.git(&["add", "staged.txt"]);
    t.write("untracked.txt", "u\n");
    t.write("target/big.bin", "ignored");

    let before = t.user_state();
    let repo = Repo::open(t.path()).unwrap();
    let c = snapshot::create(&repo, Some("test")).unwrap();
    assert_eq!(
        before,
        t.user_state(),
        "snapshot must not change user git state"
    );

    let files = names(&repo, &c.snapshot.tree);
    assert!(files.contains(&"a.txt".to_string()));
    assert!(files.contains(&"staged.txt".to_string()));
    assert!(files.contains(&"untracked.txt".to_string()));
    assert!(
        !files.iter().any(|f| f.starts_with("target/")),
        "ignored files excluded"
    );
    assert_eq!(c.vs_head.modified, 1);
    assert_eq!(c.vs_head.added, 2);

    let leftovers: Vec<_> = std::fs::read_dir(repo.saw_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("tmp-index-"))
        .collect();
    assert!(leftovers.is_empty(), "temp index must be cleaned up");
    assert_eq!(snapshot::list(&repo).unwrap().len(), 1);
}

#[test]
fn snapshot_is_byte_exact_even_with_autocrlf_enabled() {
    let t = TempRepo::new();
    t.git(&["config", "core.autocrlf", "true"]);
    t.write("crlf.txt", b"a\r\nb\r\n");
    t.write("lf.txt", b"a\nb\n");
    let repo = Repo::open(t.path()).unwrap();
    let c = snapshot::create(&repo, None).unwrap();
    for (name, expected) in [("crlf.txt", &b"a\r\nb\r\n"[..]), ("lf.txt", &b"a\nb\n"[..])] {
        let blob = repo
            .git()
            .run_bytes(&["cat-file", "blob", &format!("{}:{name}", c.snapshot.tree)])
            .unwrap();
        assert_eq!(blob, expected, "{name} must be stored byte for byte");
    }
}

#[test]
fn snapshot_works_in_repo_without_commits() {
    let t = TempRepo::new();
    t.write("first.txt", "hi");
    let repo = Repo::open(t.path()).unwrap();
    let c = snapshot::create(&repo, None).unwrap();
    assert_eq!(c.files, 1);
    assert_eq!(c.vs_head.added, 1);
}

#[test]
fn resolve_supports_prefix_latest_and_reports_missing() {
    let t = TempRepo::new();
    t.write("a", "1");
    let repo = Repo::open(t.path()).unwrap();
    let s = snapshot::create(&repo, None).unwrap().snapshot;
    assert_eq!(snapshot::resolve(&repo, &s.id[..8]).unwrap().id, s.id);
    assert_eq!(snapshot::resolve(&repo, "latest").unwrap().id, s.id);
    assert!(matches!(
        snapshot::resolve(&repo, "deadbeef"),
        Err(Error::SnapshotNotFound(_))
    ));
}

#[test]
fn non_repository_is_reported_clearly() {
    let dir = tempfile::tempdir().unwrap();
    let err = Repo::open(dir.path()).unwrap_err();
    assert!(matches!(err, Error::NotARepo(_)), "got {err:?}");
}

#[test]
fn raw_capture_excludes_sensitive_files_before_writing_objects() {
    let t = TempRepo::new();
    t.write(".env", "synthetic-only-unique");
    t.write("dir/key.pem", "private");
    t.write(".gitattributes", "*.txt text eol=lf\n");
    t.write("a.txt", b"raw\r\n");
    let repo = Repo::open(t.path()).unwrap();
    let s = snapshot::create(&repo, None).unwrap().snapshot;
    let hash = t.git(&["hash-object", "--no-filters", ".env"]);
    assert!(
        !repo
            .git()
            .succeeds(&["cat-file", "-e", hash.trim()])
            .unwrap()
    );
    assert!(!names(&repo, &s.tree).contains(&"dir/key.pem".into()));
    assert_eq!(
        repo.git()
            .run_bytes(&["cat-file", "blob", &format!("{}:a.txt", s.tree)])
            .unwrap(),
        b"raw\r\n"
    );
    t.write(".env", "new");
    t.write("a.txt", "edited");
    let p = restore::plan(&repo, &s).unwrap();
    restore::apply(&repo, &p, true).unwrap();
    assert_eq!(t.read(".env"), b"new");
    assert_eq!(t.read("a.txt"), b"raw\r\n");
}

#[test]
fn capture_batches_preserve_order_and_frame_arbitrary_bytes() {
    let t = TempRepo::new();
    let payload = b"\nblob\nmark :2\ndata 0\n\ndone\n\0\xff";
    t.write("a", payload);
    t.write("b", []);
    t.write("c", vec![0x80; 4 * 1024 * 1024]);
    t.write("d", vec![0xff; 4 * 1024 * 1024 + 1]);
    t.write("e", payload);
    let repo = Repo::open(t.path()).unwrap();
    let before = t.user_state();
    let tree = snapshot::capture_tree(&repo).unwrap();
    for name in ["a", "b", "c", "d", "e"] {
        assert_eq!(
            repo.git()
                .run_bytes(&["cat-file", "blob", &format!("{tree}:{name}")])
                .unwrap(),
            t.read(name)
        );
    }
    assert_eq!(t.user_state(), before);
    assert!(t.git(&["for-each-ref"]).is_empty());
}

#[test]
fn capture_preserves_binary_bytes_without_filters() {
    let t = TempRepo::new();
    t.write(".gitattributes", "*.bin text\n");
    let data = b"\0\xff\r\n".repeat(512 * 1024);
    std::fs::write(t.file("large file.bin"), &data).unwrap();
    let repo = Repo::open(t.path()).unwrap();
    let tree = snapshot::capture_tree(&repo).unwrap();
    let expected = repo
        .git()
        .pipe(&["hash-object", "--stdin"], &[], &data)
        .unwrap();
    assert_eq!(
        t.git(&["rev-parse", &format!("{tree}:large file.bin")])
            .trim(),
        expected.trim()
    );
}

#[test]
fn pipe_with_stdin_data_completes_promptly() {
    let t = TempRepo::new();
    t.write("a.txt", "hello");
    let repo = Repo::open(t.path()).unwrap();
    let start = std::time::Instant::now();
    let out = repo
        .git()
        .pipe(
            &["hash-object", "-w", "--no-filters", "--stdin-paths"],
            &[],
            b"a.txt\n",
        )
        .unwrap();
    let expected = std::process::Command::new("git")
        .args(["hash-object", "--no-filters", "a.txt"])
        .current_dir(t.path())
        .output()
        .unwrap();
    assert!(expected.status.success());
    assert_eq!(
        out.trim(),
        String::from_utf8(expected.stdout).unwrap().trim()
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "took {:?}",
        start.elapsed()
    );
}
