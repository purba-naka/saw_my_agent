use crate::common::TempRepo;
use crate::helpers::{run, run_with_stdin, stdout};
use serde_json::Value;

const EXE: &str = env!("CARGO_BIN_EXE_saw-my-agent");
const READ_ENV: &[u8] = br#"{"session_id":"seen","hook_event_name":"PostToolUse","tool_name":"Read","tool_use_id":"c1","tool_input":{"file_path":".env"}}"#;

fn ok(t: &TempRepo, args: &[&str]) -> String {
    let out = run(t.path(), args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout(&out)
}

fn json(t: &TempRepo, args: &[&str]) -> Value {
    serde_json::from_str(&ok(t, args)).unwrap()
}

fn guarded_hook(t: &TempRepo, payload: &[u8]) {
    let out = run_with_stdin(t.path(), &["guard", "--", EXE, "hook"], payload);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn insights_add_observations_and_change_nothing_without_the_flag() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    guarded_hook(&t, READ_ENV);

    let plain = ok(&t, &["activity", "--text"]);
    assert!(!plain.contains("Insights"), "{plain}");
    let text = ok(&t, &["activity", "--text", "--insights"]);
    assert!(text.starts_with(&plain), "calls come first: {text}");
    assert!(
        text.contains("Observations to review")
            && text.contains("Sensitive file name, 1 read call(s): .env"),
        "{text}"
    );
    assert!(!text.contains("Changes ("), "{text}");
    let both = ok(&t, &["activity", "--text", "--changes", "--insights"]);
    let (changes, insights) = (both.find("Changes (guard g"), both.find("Insights"));
    assert!(changes.is_some() && changes < insights, "{both}");

    let plain = json(&t, &["--json", "activity"]);
    assert!(plain[0].get("insights").is_none() && plain[0].get("changes").is_none());
    let mut found = json(&t, &["--json", "activity", "--insights"]);
    assert!(found[0].get("changes").is_none());
    let insights = found[0].as_object_mut().unwrap().remove("insights");
    let insights = insights.unwrap();
    assert_eq!(insights["calls"], 1);
    assert_eq!(insights["observations"][0]["kind"], "sensitive");
    assert_eq!(found, plain, "the rest of the shape is unchanged");
    let both = json(&t, &["--json", "activity", "--changes", "--insights"]);
    assert!(both[0]["changes"].is_array() && both[0]["insights"].is_object());

    for flag in [
        &["--storage"][..],
        &["--recover-prune"],
        &["--prune-days=1"],
    ] {
        let args = [&["activity", "--insights"][..], flag].concat();
        assert!(!run(t.path(), &args).status.success(), "{args:?}");
    }
}

#[test]
fn insights_read_change_sets_without_the_changes_flag() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    ok(
        &t,
        &[
            "guard",
            "--",
            "git",
            "config",
            "--file=Cargo.toml",
            "a.b",
            "c",
        ],
    );
    let text = ok(&t, &["activity", "--text", "--insights"]);
    assert!(
        text.contains("A        Cargo.toml") && !text.contains("Observations"),
        "{text}"
    );
    let found = json(&t, &["--json", "activity", "--insights"]);
    assert_eq!(found[0]["insights"]["files"][0]["changed"], "A");
}

#[test]
fn insights_say_when_inputs_were_not_recorded() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    t.write(".git/saw/recording-mode", "metadata");
    guarded_hook(&t, READ_ENV);
    let note = "input recorded for 0 of 1 calls";
    let text = ok(&t, &["activity", "--text", "--insights"]);
    assert!(text.contains(note) && !text.contains(".env"), "{text}");
    let found = json(&t, &["--json", "activity", "--insights"]);
    assert_eq!(found[0]["insights"]["with_input"], 0);
    let notes = found[0]["insights"]["notes"].to_string();
    assert!(notes.contains(note), "{notes}");
}
