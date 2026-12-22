//! What a recorded tool name and input mean, for the agents whose calls are
//! recorded. Claude Code names are the reference.

use serde_json::Value;

/// The Claude Code name of a tool Maki spells differently, so code matching on
/// names covers both agents. Other names come back unchanged. For comparing
/// only: the recorded name is what is stored and shown.
pub fn canonical(tool: &str) -> &str {
    match tool {
        "bash" => "Bash",
        "read" => "Read",
        "write" => "Write",
        "edit" | "edit_lines" | "insert_lines" => "Edit",
        "multiedit" => "MultiEdit",
        "grep" => "Grep",
        "glob" => "Glob",
        "webfetch" => "WebFetch",
        "websearch" => "WebSearch",
        "task" => "Task",
        _ => tool,
    }
}

fn is_file_tool(tool: &str) -> bool {
    matches!(
        canonical(tool),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit"
    )
}

/// The file a call names. `path` only counts for file tools: in a search it is
/// the folder searched.
pub fn file_path<'a>(tool: &str, input: &'a Value) -> Option<&'a str> {
    let keys = ["file_path", "notebook_path", "path"];
    let known = if is_file_tool(tool) { 3 } else { 2 };
    keys[..known]
        .iter()
        .find_map(|key| input[*key].as_str())
        .filter(|path| !path.is_empty())
}

/// The calls inside Maki's `batch`, as `(tool, input)`. `None` for any other
/// tool, and when the list was not recorded.
pub fn batched<'a>(tool: &str, input: &'a Value) -> Option<Vec<(&'a str, &'a Value)>> {
    let calls = input["tool_calls"].as_array().filter(|_| tool == "batch")?;
    let inner = |call: &'a Value| {
        // Parameters may also sit next to the tool name.
        let input = Some(&call["parameters"]).filter(|p| p.is_object());
        let tool = call["tool"].as_str()?;
        // Maki also runs names written the way GPT models do.
        let tool = tool.strip_prefix("functions.").unwrap_or(tool);
        Some((tool, input.unwrap_or(call)))
    };
    Some(calls.iter().filter_map(inner).collect())
}

/// The file-tool calls a recorded call stands for, as `(tool, path)`: itself,
/// or those inside a `batch`. The path is `None` when it was not recorded.
pub fn file_calls<'a>(tool: &'a str, input: &'a Value) -> Vec<(&'a str, Option<&'a str>)> {
    if is_file_tool(tool) {
        return vec![(tool, file_path(tool, input))];
    }
    match batched(tool, input) {
        Some(calls) => calls
            .into_iter()
            .filter(|(tool, _)| is_file_tool(tool))
            .map(|(tool, input)| (tool, file_path(tool, input)))
            .collect(),
        // What a cut or unrecorded batch did is unknown.
        None if tool == "batch" => vec![(tool, None)],
        None => Vec::new(),
    }
}

/// How many Maki calls this one stands for that run other tools without
/// reporting them: itself, or those inside a `batch`.
pub fn hidden_calls(tool: &str, input: &Value) -> usize {
    let hides = |tool: &str| matches!(tool, "task" | "code_execution");
    match batched(tool, input) {
        Some(calls) => calls.iter().filter(|(tool, _)| hides(tool)).count(),
        None => usize::from(hides(tool)),
    }
}

/// How many subagents this call launches, counting inside a `batch`.
pub fn launches(tool: &str, input: &Value) -> usize {
    let agent = |tool: &str| matches!(canonical(tool), "Agent" | "Task");
    match batched(tool, input) {
        Some(calls) => calls.iter().filter(|(tool, _)| agent(tool)).count(),
        None => usize::from(agent(tool)),
    }
}

/// Server and method of an MCP tool: `mcp__github__create_issue` in Claude
/// Code; `github__create_issue` or, in its events, `github.create_issue` in
/// Maki. No built-in tool of either has `__` or a dot in its name.
pub fn mcp_parts(tool: &str) -> Option<(&str, &str)> {
    let parts = match tool.strip_prefix("mcp__") {
        Some(name) => name.split_once("__"),
        // Whichever comes first: a method may contain the other.
        None => match (tool.find('.'), tool.find("__")) {
            (Some(dot), Some(line)) if line < dot => tool.split_once("__"),
            (Some(_), _) => tool.split_once('.'),
            _ => tool.split_once("__"),
        },
    };
    parts.filter(|(server, method)| !server.is_empty() && !method.is_empty())
}

pub fn is_mcp(tool: &str) -> bool {
    mcp_parts(tool).is_some()
}

pub fn mcp_server(tool: &str) -> Option<&str> {
    mcp_parts(tool).map(|(server, _)| server)
}
