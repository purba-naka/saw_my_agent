use super::*;
fn setup() -> (common::TempRepo, Repo, PathBuf) {
    let tmp = common::TempRepo::new();
    let repo = Repo::open(tmp.path()).unwrap();
    let dir = repo.saw_dir().join("activity");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.owner"), "a").unwrap();
    fs::write(
        dir.join("a.jsonl"),
        concat!(
            r#"{"v":2,"session_id":"a","event":"SessionStart","ts_ms":1}"#,
            "\n",
            r#"{"v":2,"session_id":"a","event":"SessionEnd","ts_ms":2}"#,
            "\n"
        ),
    )
    .unwrap();
    (tmp, repo, dir)
}
fn preview(repo: &Repo) -> Value {
    run(repo, Some(1), false, false, None).unwrap()
}
#[test]
fn reject_unproven() {
    let (_tmp, r, d) = setup();
    let p = d.join("a.jsonl");
    let data = fs::read_to_string(&p).unwrap();
    for bad in [
        data.replace("SessionEnd", "PreToolUse"),
        data.replace("SessionEnd", "Future"),
        data.replace("\"v\":2", "\"v\":1"),
        data.replace("\"a\"", "\"b\""),
        format!("{data}bad\n"),
        data.repeat(2),
    ] {
        assert_eq!(closed(bad.as_bytes(), "a"), None);
    }
    // A reload or resume starts again before the end.
    let start = data.lines().next().unwrap();
    assert_eq!(closed(format!("{start}\n{data}").as_bytes(), "a"), Some(2));
    fs::write(d.join("a.owner"), "a\n").unwrap();
    assert!(preview(&r)["preview_token"].is_null());
    fs::write(d.join("a.owner"), "a").unwrap();
    fs::hard_link(p, d.join("other")).unwrap();
    assert!(preview(&r)["preview_token"].is_null());
}
#[test]
fn append_replacement_and_repeat() {
    let (_tmp, r, d) = setup();
    let p = d.join("a.jsonl");
    let data = fs::read(&p).unwrap();
    let v = preview(&r);
    let token = Some(v["preview_token"].as_str().unwrap());
    let apply = || run(&r, Some(1), true, false, token);
    File::options()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(b"bad")
        .unwrap();
    assert!(apply().is_err());
    fs::rename(&p, d.join("old")).unwrap();
    fs::write(&p, data).unwrap();
    assert!(apply().is_err());
    let v = preview(&r);
    let token = v["preview_token"].as_str();
    let result = run(&r, Some(1), true, false, token).unwrap();
    assert!(result["quarantined_bytes"].as_u64().unwrap() > 0);
    assert!(!p.exists());
    assert!(run(&r, Some(1), true, false, token).is_err());
}
#[test]
fn batch_preflight_and_retry_ignore_age() {
    let (_tmp, r, d) = setup();
    let data = fs::read_to_string(d.join("a.jsonl")).unwrap();
    fs::write(d.join("b.jsonl"), data.replace("\"a\"", "\"b\"")).unwrap();
    fs::write(d.join("b.owner"), "b").unwrap();
    let v = preview(&r);
    let key = v["preview_token"].as_str().unwrap();
    let report = run(&r, Some(1), true, false, Some(key)).unwrap();
    assert_eq!(report["bytes"], 0);
    assert_eq!(report["quarantined_bytes"], 2 * (data.len() + 1));
    ensure_no_pending(&d).unwrap();
    let old = d.join("quarantine").join(key);
    fs::remove_file(old.join("done")).unwrap();
    let manifest = old.join("manifest");
    let mut plan: Plan = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    plan.days = u64::MAX;
    let bytes = serde_json::to_vec(&plan).unwrap();
    fs::write(manifest, &bytes).unwrap();
    let b = old.with_file_name(hash(&r, &bytes).unwrap());
    fs::rename(old, &b).unwrap();
    let recover = || run(&r, None, false, true, None);
    fs::write(d.join("a.owner"), "conflict").unwrap();
    assert!(recover().is_err());
    assert!(b.join("b.jsonl").exists() && b.join("b.owner").exists());
    fs::remove_file(d.join("a.owner")).unwrap();
    for name in ["b.owner", "b.jsonl", "a.owner"] {
        transfer(&b.join(name), &d.join(name)).unwrap();
    }
    assert!(ensure_no_pending(&d).is_err());
    assert_eq!(recover().unwrap()["recovered_files"], 1);
    ensure_no_pending(&d).unwrap();
    assert_eq!(fs::read_to_string(d.join("a.jsonl")).unwrap(), data);
}
#[test]
fn interrupted_and_partial_recovery() {
    let (_tmp, r, d) = setup();
    let v = preview(&r);
    let key = v["preview_token"].as_str().unwrap();
    run(&r, Some(1), true, false, Some(key)).unwrap();
    let b = d.join("quarantine").join(key);
    fs::remove_file(b.join("done")).unwrap();
    let recover = || run(&r, None, false, true, None);
    let log = d.join("a.jsonl");
    fs::write(&log, "new").unwrap();
    assert!(recover().is_err());
    assert_eq!(fs::read(&log).unwrap(), b"new");
    fs::remove_file(&log).unwrap();
    fs::rename(b.join("a.owner"), d.join("a.owner")).unwrap();
    assert!(run(&r, Some(1), true, false, Some(key)).is_err());
    recover().unwrap();
    assert!(log.exists());
    assert!(recover().is_err());
}
