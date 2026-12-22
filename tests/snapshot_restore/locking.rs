use crate::common::TempRepo;
use saw_my_agent::error::Error;
use saw_my_agent::lock::Lock;
use saw_my_agent::snapshot;
use saw_my_agent::store::Repo;

#[test]
fn second_lock_is_refused_until_first_is_dropped() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let first = Lock::acquire(repo.saw_dir()).unwrap();
    assert!(matches!(
        Lock::acquire(repo.saw_dir()),
        Err(Error::LockHeld(_))
    ));
    drop(first);
    assert!(Lock::acquire(repo.saw_dir()).is_ok());
}

#[test]
fn guard_does_not_record_arguments() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let args = [
        "git".into(),
        "check-ref-format".into(),
        "refs/heads/private-token".into(),
    ];
    saw_my_agent::guard::run(&repo, t.path(), &args).unwrap();
    assert!(
        snapshot::list(&repo)
            .unwrap()
            .iter()
            .all(|s| !s.message.contains("private-token"))
    );
}

#[test]
fn linked_worktree_contends_for_common_lock() {
    let t = TempRepo::new();
    t.write("a", "v1");
    t.commit_all("base");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("linked");
    t.git(&[
        "worktree",
        "add",
        "--detach",
        path.to_str().unwrap(),
        "HEAD",
    ]);
    let repo = Repo::open(t.path()).unwrap();
    let linked = Repo::open(&path).unwrap();
    let held = Lock::acquire(repo.saw_dir()).unwrap();
    assert!(matches!(
        Lock::acquire(linked.saw_dir()),
        Err(Error::LockHeld(_))
    ));
    drop(held);
    assert!(Lock::acquire(linked.saw_dir()).is_ok());
}
