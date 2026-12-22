//! What a shell command line does that deserves attention: installing
//! packages, running a package once, running a downloaded script, or using
//! another registry. Text only: variables, aliases and script files are not
//! followed, so this shows what was asked for, not what happened.

use super::{Ecosystem, Origin, managers, origins};

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Step {
    Install {
        ecosystem: Ecosystem,
        packages: Vec<Requested>,
        /// For the whole machine or user, not the project.
        global: bool,
    },
    /// `npx`, `uvx` and the like: fetch a package and run it.
    RunOnce { runner: String, package: String },
    /// A download handed straight to an interpreter.
    PipedScript,
    /// A registry other than the usual one.
    Registry(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Requested {
    pub name: String,
    pub origin: Origin,
}

/// `bash -c "bash -c …"` is followed this deep.
const MAX_NESTING: usize = 3;

const SHELLS: [&str; 7] = ["sh", "bash", "zsh", "dash", "cmd", "powershell", "pwsh"];
/// Run the text they are given.
const EVALUATORS: [&str; 4] = ["iex", "eval", "source", "."];
const INTERPRETERS: [&str; 4] = ["python", "node", "perl", "ruby"];
const DOWNLOADERS: [&str; 4] = ["curl", "wget", "irm", "iwr"];

/// `powershell`: a backslash is an ordinary character there.
pub(super) fn steps(command: &str, powershell: bool) -> Vec<Step> {
    let mut found = Vec::new();
    collect(command, powershell, 0, &mut found);
    found
}

fn collect(command: &str, powershell: bool, depth: usize, found: &mut Vec<Step>) {
    for pipeline in super::shell::pipelines(command, powershell) {
        if runs_a_download(&pipeline) {
            found.push(Step::PipedScript);
        }
        for words in &pipeline {
            environment_registries(words, found);
            for script in words.iter().filter_map(|w| assigned_output(w)) {
                if depth < MAX_NESTING {
                    collect(script, powershell, depth + 1, found);
                }
            }
            let words = without_wrappers(words);
            let Some((program, args)) = words.split_first() else {
                continue;
            };
            let program = program_name(program);
            if SHELLS.contains(&program.as_str()) {
                if let (Some(script), true) = (inline_script(args), depth < MAX_NESTING) {
                    let windows = matches!(program.as_str(), "powershell" | "pwsh" | "cmd");
                    collect(&script, windows, depth + 1, found);
                }
            } else if matches!(program.as_str(), "iex" | "eval") {
                if depth < MAX_NESTING {
                    collect(&args.join(" "), program == "iex", depth + 1, found);
                }
            } else {
                managers::read(&program, args, 0, found);
            }
        }
    }
}

/// `C:\tools\npm.cmd` -> `npm`; PowerShell's long names become their aliases.
pub(super) fn program_name(word: &str) -> String {
    // `$out = (npm install x)`
    let word = word.trim_start_matches('(');
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let name = name.to_ascii_lowercase();
    let name = [".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .find_map(|ext| name.strip_suffix(ext))
        .unwrap_or(&name);
    // `pip3.12`, `python3`
    let unversioned = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    match (name, unversioned) {
        ("invoke-expression", _) => "iex",
        ("invoke-restmethod", _) => "irm",
        ("invoke-webrequest", _) => "iwr",
        ("py", _) | (_, "python") => "python",
        (_, "pip") => "pip",
        _ => name,
    }
    .to_owned()
}

/// The command in `OUT="$(npm install x)"`.
fn assigned_output(word: &str) -> Option<&str> {
    let (_, value) = assignment(word)?;
    value.strip_prefix("$(")?.strip_suffix(')')
}

/// PowerShell does not care about case here.
fn environment_name(name: &str) -> Option<&str> {
    let prefix = name.get(..5)?;
    prefix.eq_ignore_ascii_case("$env:").then(|| &name[5..])
}

/// `NAME=value` or PowerShell's `$env:NAME=value`.
fn assignment(word: &str) -> Option<(&str, &str)> {
    let (name, value) = word.split_once('=')?;
    let name = environment_name(name).unwrap_or(name);
    let valid = |c: char| c.is_ascii_alphanumeric() || c == '_';
    (!name.is_empty() && name.chars().all(valid)).then_some((name, value))
}

/// Drops leading options; those in `with_value` take the next word along.
pub(super) fn without_options<'a>(words: &'a [String], with_value: &[&str]) -> &'a [String] {
    let mut rest = words;
    while let Some(first) = rest.first().filter(|w| w.starts_with('-')) {
        let taken = if with_value.contains(&first.as_str()) {
            2
        } else {
            1
        };
        rest = rest.get(taken..).unwrap_or_default();
    }
    rest
}

/// Drops what may stand before the program itself.
fn without_wrappers(words: &[String]) -> &[String] {
    let mut rest = words;
    while let Some(first) = rest.first() {
        // `$out = npm install x`
        if first.starts_with('$') && rest.get(1).is_some_and(|w| w == "=") {
            rest = &rest[2..];
            continue;
        }
        if assignment(first).is_some() {
            rest = &rest[1..];
            continue;
        }
        rest = match program_name(first).as_str() {
            "sudo" => without_options(&rest[1..], &["-u", "-g", "-h", "-p", "-D"]),
            "timeout" => {
                let after = without_options(&rest[1..], &["-k", "-s"]);
                after.get(1..).unwrap_or_default()
            }
            "wsl" => without_options(
                &rest[1..],
                &["-d", "--distribution", "-u", "--user", "--cd"],
            ),
            "env" | "time" | "command" | "nohup" | "exec" | "corepack" | "winpty" => {
                without_options(&rest[1..], &["-u"])
            }
            "then" | "do" | "else" | "if" | "elif" | "while" | "until" | "!" | "try" => &rest[1..],
            _ => break,
        };
    }
    rest
}

/// The script in `bash -lc "…"`, `cmd /c …` or `pwsh -Command …`.
fn inline_script(args: &[String]) -> Option<String> {
    let at = args.iter().position(|a| {
        let a = a.to_ascii_lowercase();
        let flags = a.strip_prefix('-').and_then(|a| a.strip_suffix('c'));
        // `-lc`, `-euxc`, but not PowerShell's `-exec`.
        let short =
            flags.is_some_and(|f| f.chars().all(|c| "abefhiklmnpuvx".contains(c)) && f != "exe");
        short || matches!(a.as_str(), "/c" | "//c" | "-command")
    })?;
    let script = args[at + 1..].join(" ");
    (!script.is_empty()).then_some(script)
}

fn is_downloader(word: Option<&str>) -> bool {
    word.is_some_and(|w| DOWNLOADERS.contains(&program_name(w).as_str()))
}

/// Whether `text` starts by running a downloader in a substitution, so that
/// its output is what runs. In `(curl …)` it is not.
fn starts_with_download(text: &str) -> bool {
    let text = text.trim_start();
    let inner = ["$(", "<(", "`"].iter().find_map(|p| text.strip_prefix(p));
    is_downloader(inner.and_then(|t| t.split_whitespace().next()))
}

/// Whether PowerShell code (in lower case) downloads something in brackets:
/// `((irm …).content)`, `"& { $(irm …) }"`.
fn downloads_in_brackets(text: &str) -> bool {
    let mut inner = text.split('(').skip(1);
    text.contains(".downloadstring(") || inner.any(|t| is_downloader(t.split_whitespace().next()))
}

/// Whether an interpreter behind a pipe runs what comes through it, and not
/// code or a file named in `args`.
fn reads_script_from_pipe(program: &str, args: &[String]) -> bool {
    if program == "iex" {
        return true;
    }
    for arg in args {
        match arg.as_str() {
            "-" | "-s" | "/dev/stdin" => return true,
            _ if !arg.starts_with('-') => return false,
            _ if SHELLS.contains(&program) => {
                if inline_script(std::slice::from_ref(arg)).is_some() || arg == "-c" {
                    return false;
                }
            }
            // `-c`, `-m`, `-e`, `-ne`, `-pe`, `--eval`
            _ if arg == "--eval" || arg == "--print" => return false,
            _ if !arg.starts_with("--") && arg.contains(['c', 'm', 'e', 'p']) => return false,
            _ => {}
        }
    }
    true
}

/// `curl … | sh`, `bash <(curl …)`, `sh -c "$(curl …)"`, `iex (irm …)`.
fn runs_a_download(pipeline: &[Vec<String>]) -> bool {
    let mut downloaded = false;
    for words in pipeline {
        let words = without_wrappers(words);
        let Some((program, args)) = words.split_first() else {
            continue;
        };
        let text = words.join(" ").to_ascii_lowercase();
        let program = program_name(program);
        let program = program.as_str();
        let runs = SHELLS.contains(&program) || INTERPRETERS.contains(&program);
        if (runs || program == "iex") && downloaded && reads_script_from_pipe(program, args) {
            return true;
        }
        let nested = if program == "iex" || text.contains("[scriptblock]::create(") {
            downloads_in_brackets(&text)
        } else if runs || EVALUATORS.contains(&program) {
            starts_with_download(&without_options(args, &[]).join(" "))
                || (runs && inline_script(args).is_some_and(|s| starts_with_download(&s)))
        } else {
            false
        };
        if nested {
            return true;
        }
        downloaded |= DOWNLOADERS.contains(&program) || text.contains(".downloadstring(");
    }
    false
}

pub(super) fn push_registry(value: &str, found: &mut Vec<Step>) {
    if !value.is_empty() && !origins::is_default_registry(value) {
        found.push(Step::Registry(value.to_owned()));
    }
}

fn environment_registries(words: &[String], found: &mut Vec<Step>) {
    let sets = |w: &&String| matches!(w.as_str(), "export" | "env" | "set" | "setx" | "sudo");
    let words = &words[words.iter().take_while(sets).count()..];
    let mut push = |name: &str, value: &str| {
        if matches!(
            name.to_ascii_uppercase().as_str(),
            "NPM_CONFIG_REGISTRY"
                | "PIP_INDEX_URL"
                | "PIP_EXTRA_INDEX_URL"
                | "UV_INDEX_URL"
                | "UV_EXTRA_INDEX_URL"
                | "UV_DEFAULT_INDEX"
                | "UV_INDEX"
        ) {
            push_registry(value, found);
        }
    };
    // `$env:NAME = "value"`
    if let [name, equals, value, ..] = words
        && equals == "="
        && let Some(name) = environment_name(name)
    {
        push(name, value);
    }
    for (name, value) in words.iter().map_while(|w| assignment(w)) {
        push(name, value);
    }
}
