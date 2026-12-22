//! Subagent calls drawn as a tree under the call that launched them.

use super::*;

#[test]
fn subagent_calls_nest_under_the_agent_call_that_launched_them() {
    let call = |tool: &str, id: &str| Entry {
        tool: tool.into(),
        call_id: Some(id.into()),
        ok: Some(true),
        ts_ms: 1_700_000_000_000,
        input: serde_json::json!({}),
        ..Entry::default()
    };
    let sub = |tool: &str, id: &str, agent: &str| Entry {
        agent_id: Some(agent.into()),
        subagent: true,
        ..call(tool, id)
    };
    let launcher = |id: &str, agent: &str, how: &str| Entry {
        launched_agent: Some(agent.into()),
        launch: Some(how.into()),
        ..call("Agent", id)
    };
    let race_child = Entry {
        parent_call: Some("c9".into()),
        subagent: true,
        ..call("Edit", "c10")
    };
    let mut sessions = fixture();
    sessions[0].entries = vec![
        launcher("c1", "a1", "completed"),
        launcher("c2", "a2", "async_launched"),
        sub("Read", "c3", "a1"),
        sub("Glob", "c4", "a2"),
        sub("Grep", "c5", "a3"),
        sub("Write", "c6", "a1"),
        call("Agent", "c9"),
        race_child,
    ];
    let app = App::new(sessions);
    let t: Vec<String> = texts(&app)
        .iter()
        .filter(|l| l.contains('│'))
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    let tool = |i: usize| t[i].split('│').nth(3).unwrap().trim().to_owned();
    let shown: Vec<String> = (0..t.len()).map(tool).collect();
    assert_eq!(
        shown,
        [
            "Agent",
            "├ Read",
            "└ Write",
            "Agent",
            "└ Glob",
            "↳ Grep",
            "Agent",
            "└ Edit"
        ],
        "{t:?}"
    );
    assert!(t[3].contains("background"), "{t:?}");
    let detail = detail_lines(&app.sessions[0].entries[1], 80);
    assert!(
        detail.contains(&"launched: subagent a2 (background)".to_string()),
        "{detail:?}"
    );
}

fn agent_call(id: usize, parent: Option<usize>) -> Entry {
    Entry {
        tool: "Agent".into(),
        call_id: Some(format!("c{id}")),
        launched_agent: Some(format!("a{id}")),
        agent_id: parent.map(|p| format!("a{p}")),
        subagent: parent.is_some(),
        ok: Some(true),
        ts_ms: 1_700_000_000_000,
        input: json!({}),
        ..Entry::default()
    }
}

fn drawn_calls(app: &App) -> Vec<usize> {
    app.rows()
        .iter()
        .filter(|r| r.kind == RowKind::Entry && r.session == 0)
        .map(|r| r.entry)
        .collect()
}

/// V03-10: an ID cycle has no root, and calls below the depth cap had
/// no row; both are now drawn flat after the tree.
#[test]
fn tree_never_hides_cycles_or_deep_chains() {
    let mut sessions = fixture();
    sessions[0].entries = vec![agent_call(0, Some(1)), agent_call(1, Some(0))];
    let app = App::new(sessions.clone());
    assert_eq!(drawn_calls(&app), [0, 1]);
    let t = texts(&app);
    assert!(
        t[2].contains("↳ Agent") && t[3].contains("└ Agent"),
        "{t:?}"
    );

    sessions[0].entries = (0..12).map(|k| agent_call(k, k.checked_sub(1))).collect();
    let app = App::new(sessions);
    assert_eq!(drawn_calls(&app), (0..12).collect::<Vec<_>>());
    let t = texts(&app);
    assert!(t[12].contains("↳ Agent"), "first call below the cap: {t:?}");
}

#[test]
fn link_children_lists_children_in_order() {
    let entries = vec![
        agent_call(0, None),
        agent_call(1, Some(0)),
        agent_call(2, None),
        agent_call(3, Some(0)),
    ];
    let (parents, children) = link_children(&entries, &[0, 1, 2, 3]);
    assert_eq!(parents.get(&3), Some(&0));
    assert_eq!(children.get(&0), Some(&vec![1, 3]));
    assert!(!children.contains_key(&2));
}

#[test]
fn maki_subagent_calls_nest_under_their_task_call() {
    let call = |tool: &str, id: &str, parent: Option<&str>| Entry {
        tool: tool.into(),
        call_id: Some(id.into()),
        parent_call: parent.map(str::to_owned),
        subagent: parent.is_some(),
        ..Entry::default()
    };
    let entries = [call("task", "t1", None), call("read", "t2", Some("t1"))];
    let (parents, _) = entry_view::link_children(&entries, &[0, 1]);
    assert_eq!(parents.get(&1), Some(&0));
}
