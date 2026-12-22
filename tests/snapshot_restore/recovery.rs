use crate::common::TempRepo;
use saw_my_agent::error::Error;
use saw_my_agent::restore;
use saw_my_agent::snapshot;
use saw_my_agent::store::Repo;

#[test]
fn pending_restore_prevents_second_apply() {
    let t = TempRepo::new();
    t.write("a", "v1");
    let repo = Repo::open(t.path()).unwrap();
    let s = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("a", "v2");
    let plan = restore::plan(&repo, &s).unwrap();
    let marker = repo.saw_dir().join("restore.pending");
    std::fs::write(&marker, &s.id).unwrap();
    assert!(restore::apply(&repo, &plan, true).is_err());
    assert_eq!(t.read("a"), b"v2");
    assert_eq!(std::fs::read_to_string(marker).unwrap(), s.id);
}

#[test]
fn recover_interrupted_restore_refuses_conflicts_and_handles_torn_completion() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    t.write("a", "original");
    t.write("b", "untouched");
    let safety = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("a", "restored");
    t.write("b", "pending");
    let target = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("b", "untouched");
    let header = serde_json::json!({"version":1,"safety":safety.id,"target":target.id,"root":repo.root(),"delete_new":false});
    let journal = repo.saw_dir().join("restore.pending");
    std::fs::write(
        &journal,
        format!("{header}\n{{\"index\":0,\"done\":false}}\n{{\"index\":"),
    )
    .unwrap();
    assert_eq!(restore::recover(&repo, false).unwrap().actions.len(), 1);
    assert_eq!(t.read("a"), b"restored");
    t.write("a", "later edit");
    assert!(restore::recover(&repo, true).is_err());
    assert_eq!(t.read("a"), b"later edit");
    assert!(journal.exists());
    t.write("a", "restored");
    restore::recover(&repo, true).unwrap();
    assert_eq!(t.read("a"), b"original");
    assert_eq!(t.read("b"), b"untouched");
    assert!(!journal.exists());
}

#[test]
fn recovery_checks_hidden_files_without_overwriting_edits() {
    for delete_new in [false, true] {
        let t = TempRepo::new();
        let repo = Repo::open(t.path()).unwrap();
        t.write(".gitignore", "");
        t.write("local.log", "original");
        let safety = snapshot::create(&repo, None).unwrap().snapshot;
        t.write(".gitignore", "*.log\n");
        let target = snapshot::create(&repo, None).unwrap().snapshot;
        let header = serde_json::json!({"version":1,"safety":safety.id,"target":target.id,"root":repo.root(),"delete_new":delete_new});
        let journal = repo.saw_dir().join("restore.pending");
        std::fs::write(
            &journal,
            format!("{header}\n{{\"index\":0,\"done\":false}}\n{{\"index\":0,\"done\":true}}\n"),
        )
        .unwrap();
        t.write("local.log", "edited");
        assert!(matches!(
            restore::recover(&repo, true),
            Err(Error::Operational(_))
        ));
        assert_eq!(t.read("local.log"), b"edited");
        assert_eq!(t.read(".gitignore"), b"*.log\n");
        t.write("local.log", "original");
        assert_eq!(restore::recover(&repo, false).unwrap().actions.len(), 1);
        restore::recover(&repo, true).unwrap();
        assert_eq!(t.read("local.log"), b"original");
        assert!(!journal.exists());
    }
}

#[cfg(windows)]
#[test]
fn failed_replace_cleans_staging_and_preserves_foreign_temp() {
    use std::os::windows::fs::OpenOptionsExt;
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    t.write("a", "target");
    let target = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("a", "original");
    t.write(".saw-tmp-foreign", "mine");
    let plan = restore::plan(&repo, &target).unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(t.path().join("a"))
        .unwrap();
    let err = restore::apply(&repo, &plan, false).unwrap_err();
    assert!(err.to_string().contains("restoring a"), "{err}");
    drop(lock);
    assert!(
        !std::fs::read_dir(repo.saw_dir()).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp"))
    );
    assert_eq!(t.read("a"), b"original");
    assert_eq!(t.read(".saw-tmp-foreign"), b"mine");
    restore::recover(&repo, true).unwrap();
}
