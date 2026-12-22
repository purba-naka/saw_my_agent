//! Tool names and inputs of the supported agents.

use serde_json::json;

use super::super::*;
use super::entry;

#[test]
fn only_file_tools_treat_path_as_a_file() {
    let input = json!({"path": "src", "pattern": "x"});
    assert_eq!(file_path("read", &input), Some("src"));
    assert_eq!(file_path("edit_lines", &input), Some("src"));
    assert_eq!(file_path("grep", &input), None);
    assert_eq!(file_path("memory", &input), None);
    assert_eq!(canonical("unknown_tool"), "unknown_tool");
}

#[test]
fn mcp_tools_of_both_agents_are_split() {
    let github = Some(("github", "create_issue"));
    assert_eq!(mcp_parts("mcp__github__create_issue"), github);
    assert_eq!(mcp_parts("github__create_issue"), github);
    assert_eq!(mcp_parts("github.create_issue"), github);
    assert_eq!(mcp_parts("mcp__a.b__c.d"), Some(("a.b", "c.d")));
    let double = Some(("github", "create__issue"));
    assert_eq!(mcp_parts("github.create__issue"), double);
    assert_eq!(mcp_parts("github__create__issue"), double);
    for other in ["read", "edit_lines", "mcp__", "__x", "x__"] {
        assert_eq!(mcp_parts(other), None, "{other}");
    }
}

#[test]
fn maki_calls_are_described_like_claude_ones() {
    let say = |tool: &str, input| describe(&entry(tool, input));
    assert_eq!(say("read", json!({"path": "a.rs", "limit": 0})), "a.rs");
    assert_eq!(
        say("bash", json!({"command": "ls", "description": "d"})),
        "ls"
    );
    assert_eq!(say("grep", json!({"path": "src", "pattern": "x"})), "x");
    assert_eq!(
        say("task", json!({"description": "look", "prompt": "p"})),
        "look"
    );
    let batch = json!({"tool_calls": [{"tool": "read", "parameters": {}}, {"tool": "bash"}]});
    assert_eq!(say("batch", batch), "batch of read, bash");
}

#[test]
fn subagents_are_counted_inside_a_batch() {
    let batch = json!({"tool_calls": [{"tool": "task"}, {"tool": "task"}, {"tool": "read"}]});
    assert_eq!(launches("batch", &batch), 2);
    assert_eq!(hidden_calls("batch", &batch), 2);
    assert_eq!(launches("Agent", &json!({})), 1);
    assert_eq!(launches("read", &json!({})), 0);
}

#[test]
fn a_large_maki_write_keeps_its_path() {
    let input = json!({"path": "big.rs", "content": "x".repeat(MAX_INPUT_BYTES)});
    let capped = cap_input("write", input);
    assert_eq!(file_path("write", &capped), Some("big.rs"));
}
