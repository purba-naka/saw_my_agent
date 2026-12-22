use super::*;
use std::fs;

#[test]
fn discovery_preserves_metadata_errors() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(Git::discover(dir.path()), Err(Error::NotARepo(_))));
    fs::write(dir.path().join(".git"), "broken").unwrap();
    assert!(
        matches!(Git::discover(dir.path()), Err(Error::Git { code: 128, stderr, .. }) if !stderr.is_empty())
    );
}

#[test]
fn missing_object_and_broken_branch_are_not_unborn() {
    let dir = tempfile::tempdir().unwrap();
    let git = Git {
        root: dir.path().into(),
    };
    git.run(&["init", "-b", "main"]).unwrap();
    assert_eq!(git.head_commit().unwrap(), None);
    let branch = git.git_path("refs/heads/main").unwrap();
    fs::write(&branch, "broken\n").unwrap();
    assert!(git.head_commit().is_err());
    fs::write(branch, "1".repeat(git.empty_tree().unwrap().len())).unwrap();
    assert!(git.head_commit().is_err());
}

#[test]
fn pathspec_and_repository_env_is_removed() {
    let mut cmd = Command::new("git");
    for key in ISOLATED_ENV {
        cmd.env(key, "1");
    }
    isolate_repository(&mut cmd);
    let removed: Vec<_> = cmd.get_envs().filter(|(_, v)| v.is_none()).collect();
    for key in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
        "GIT_DIR",
    ] {
        assert!(
            removed.iter().any(|(k, _)| *k == OsStr::new(key)),
            "{key} not removed"
        );
    }
    let git = Git {
        root: PathBuf::from("."),
    };
    let built = git.command(&["status"], &[]);
    assert!(
        built
            .get_envs()
            .any(|(k, v)| k == OsStr::new("GIT_LITERAL_PATHSPECS") && v.is_none())
    );
}

#[test]
fn ref_target_tells_missing_from_present() {
    let dir = tempfile::tempdir().unwrap();
    let git = Git {
        root: dir.path().into(),
    };
    git.run(&["init", "-b", "main"]).unwrap();
    assert_eq!(git.ref_target("refs/saw/x").unwrap(), None);
    let tree = git.empty_tree().unwrap();
    let who = OsStr::new("t");
    let ident = [
        ("GIT_AUTHOR_NAME", who),
        ("GIT_AUTHOR_EMAIL", who),
        ("GIT_COMMITTER_NAME", who),
        ("GIT_COMMITTER_EMAIL", who),
    ];
    let commit = git
        .run_env(&["commit-tree", &tree, "-m", "m"], &ident)
        .unwrap();
    git.run(&["update-ref", "refs/saw/x", commit.trim()])
        .unwrap();
    assert_eq!(
        git.ref_target("refs/saw/x").unwrap().as_deref(),
        Some(commit.trim())
    );
    let outside = tempfile::tempdir().unwrap();
    let broken = Git {
        root: outside.path().into(),
    };
    assert!(
        broken.ref_target("refs/saw/x").is_err(),
        "a Git failure is not a missing ref"
    );
}

#[test]
fn empty_args_are_rejected_without_panicking() {
    let dir = tempfile::tempdir().unwrap();
    let git = Git {
        root: dir.path().into(),
    };
    assert!(matches!(
        git.pipe(&[], &[], b"x"),
        Err(Error::Operational(_))
    ));
    assert!(matches!(git.run(&[]), Err(Error::Operational(_))));
    assert!(matches!(git.succeeds(&[]), Err(Error::Operational(_))));
}

#[test]
fn git_error_diagnostics_are_sanitized_and_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let git = Git {
        root: dir.path().into(),
    };
    git.run(&["init", "-b", "main"]).unwrap();
    let bad = format!("MARKER\x1b[31m\x07{}", "z".repeat(20_000));
    let err = git.run(&["rev-parse", "--verify", &bad]).unwrap_err();
    let Error::Git { args, stderr, .. } = &err else {
        panic!("{err:?}");
    };
    let text = err.to_string();
    assert!(text.contains("MARKER"), "{text}");
    assert!(
        !text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    );
    assert!(args.len() <= 1024 + 32);
    assert!(stderr.len() <= MAX_DIAGNOSTIC_BYTES + 32);
}
