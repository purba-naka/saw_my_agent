//! Line scans for the TOML files package managers write. Not a TOML parser:
//! only the layouts of `Cargo.lock`, `uv.lock` and dependency tables.

use std::collections::BTreeMap;
use std::rc::Rc;

/// One `[[package]]` of `Cargo.lock` or `uv.lock`.
#[derive(Default)]
pub(super) struct Locked {
    pub name: String,
    pub version: Option<String>,
    /// As written, without the quotes of a plain string.
    pub source: Option<String>,
    pub dependencies: Vec<String>,
}

pub(super) fn locked(text: &str) -> Vec<Locked> {
    let mut found: Vec<Locked> = Vec::new();
    let mut table = Table::Other;
    let mut in_dependencies = false;
    for line in text.lines().map(|l| without_comment(l).trim()) {
        if in_dependencies {
            if line.starts_with(']') {
                in_dependencies = false;
            } else if let Some(package) = found.last_mut() {
                let name = inline_value(line, "name").or_else(|| first_string(line));
                package.dependencies.extend(name.map(first_word));
            }
            continue;
        }
        if line.starts_with('[') {
            table = match line {
                "[[package]]" => Table::Package,
                // uv lists what the project itself asks for in groups here.
                "[package.dev-dependencies]" | "[package.optional-dependencies]" => Table::Groups,
                _ => Table::Other,
            };
            if table == Table::Package {
                found.push(Locked::default());
            }
            continue;
        }
        let (Some(package), Some((key, value))) = (found.last_mut(), line.split_once('=')) else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        let list = table == Table::Groups || (table == Table::Package && key == "dependencies");
        if list {
            in_dependencies = value == "[";
            // A short list may stand on one line.
            package
                .dependencies
                .extend(strings(value).iter().map(|s| first_word(s)));
        } else if table == Table::Package {
            match key {
                "name" => package.name = unquote(value).to_owned(),
                "version" => package.version = Some(unquote(value).to_owned()),
                "source" => package.source = Some(unquote(value).to_owned()),
                _ => {}
            }
        }
    }
    found.retain(|p| !p.name.is_empty());
    found
}

#[derive(PartialEq)]
enum Table {
    Package,
    Groups,
    Other,
}

/// `"cfg-if 1.0.0"` when several versions are locked.
fn first_word(text: &str) -> String {
    text.split(' ').next().unwrap_or_default().to_owned()
}

const MAX_TABLE_NAME: usize = 300;
/// Deeper keys belong to no dependency table.
const MAX_DEPTH: usize = 8;

/// `(table, key, value)` for every `key = value` line; the value of an array
/// or inline table that spans lines is joined.
pub(super) fn entries(text: &str) -> Vec<(Rc<str>, String, String)> {
    let mut found = Vec::new();
    let mut table: Rc<str> = "".into();
    let mut lines = text.lines().map(without_comment);
    while let Some(line) = lines.next() {
        let line = line.trim();
        if line.starts_with('[') {
            let name = line.trim_matches(['[', ']']).trim();
            // Callers look at the name for every entry of the table.
            table = if name.len() > MAX_TABLE_NAME {
                ""
            } else {
                name
            }
            .into();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let mut value = value.trim().to_owned();
        let mut open = open_brackets(&value);
        while open > 0 {
            let Some(next) = lines.next() else { break };
            open += open_brackets(next);
            value.push(' ');
            value.push_str(next.trim());
        }
        found.push((Rc::clone(&table), key.trim().to_owned(), value));
    }
    found
}

/// The parts of `target.'cfg(a.b)'.dependencies`, quotes kept.
fn segments(key: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut start = 0;
    scan(key, |at, c, quote| {
        if c == '.' && quote.is_none() {
            found.push(key[start..at].trim());
            start = at + 1;
        }
    });
    found.push(key[start..].trim());
    found.retain(|s| !s.is_empty());
    found
}

/// Like `entries`, but whatever spelling a dependency has, it is one entry of
/// the table that lists it: `[dependencies.x]` with `git = "…"`, `x.git = "…"`
/// and `dependencies.x = { git = "…" }` all give
/// `("dependencies", "x", "{ git = \"…\" }")`.
pub(super) fn dependencies(
    text: &str,
    is_list: impl Fn(&[&str]) -> bool,
) -> Vec<(String, String, String)> {
    let entries = entries(text);
    let mut found = Vec::new();
    let mut spread: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut current: Option<(&Rc<str>, Vec<&str>)> = None;
    for (table, key, value) in &entries {
        let parts = match current.take() {
            Some((known, parts)) if Rc::ptr_eq(known, table) => parts,
            _ => segments(table),
        };
        let path = [parts.as_slice(), &segments(key)].concat();
        current = Some((table, parts));
        let cut = (1..path.len())
            .filter(|_| path.len() <= MAX_DEPTH)
            .find(|&cut| is_list(&path[..cut]));
        let Some(cut) = cut else {
            found.push((table.to_string(), key.clone(), value.clone()));
            continue;
        };
        let (list, name) = (path[..cut].join("."), unquote(path[cut]).to_owned());
        let field = path[cut + 1..].join(".");
        if field.is_empty() {
            found.push((list, name, value.clone()));
        } else {
            let fields = spread.entry((list, name)).or_default();
            fields.push_str(&format!("{field} = {value}, "));
        }
    }
    let spread = spread.into_iter();
    found.extend(spread.map(|((list, name), fields)| (list, name, format!("{{ {fields} }}"))));
    found
}

/// Calls `each` with every character and the quote it is inside of, if any.
fn scan(text: &str, mut each: impl FnMut(usize, char, Option<char>)) {
    let mut quote = None;
    for (at, c) in text.char_indices() {
        match quote {
            Some(q) if q == c => {
                quote = None;
                each(at, c, Some(q));
            }
            None if matches!(c, '"' | '\'') => {
                quote = Some(c);
                each(at, c, quote);
            }
            _ => each(at, c, quote),
        }
    }
}

fn without_comment(line: &str) -> &str {
    let mut end = line.len();
    scan(line, |at, c, quote| {
        if c == '#' && quote.is_none() {
            end = end.min(at);
        }
    });
    &line[..end]
}

fn open_brackets(value: &str) -> i32 {
    let mut open = 0;
    scan(value, |_, c, quote| match c {
        '[' | '{' if quote.is_none() => open += 1,
        ']' | '}' if quote.is_none() => open -= 1,
        _ => {}
    });
    open
}

pub(super) fn unquote(value: &str) -> &str {
    let value = value.trim();
    ['"', '\'']
        .iter()
        .find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(value)
}

/// Every quoted string in an array, but not those in tables inside of it.
pub(super) fn strings(value: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut current: Option<String> = None;
    let mut tables = 0;
    scan(value, |_, c, quote| match (&mut current, quote) {
        (None, None) if c == '{' => tables += 1,
        (None, None) if c == '}' => tables -= 1,
        _ if tables > 0 => {}
        (None, Some(_)) => current = Some(String::new()),
        (Some(_), Some(q)) if c == q => found.extend(current.take()),
        (Some(text), _) => text.push(c),
        (None, None) => {}
    });
    found
}

fn first_string(value: &str) -> Option<&str> {
    let start = value.find(['"', '\''])?;
    let quote = value[start..].chars().next()?;
    let rest = &value[start + 1..];
    Some(&rest[..rest.find(quote)?])
}

/// `{ workspace = true }`
pub(super) fn inherits(table: &str) -> bool {
    table.replace(' ', "").contains("workspace=true")
}

/// The string under `key` in an inline table such as `{ git = "…" }`.
pub(super) fn inline_value<'a>(table: &'a str, key: &str) -> Option<&'a str> {
    if !table.starts_with('{') {
        return None;
    }
    let mut from = 0;
    while let Some(at) = table[from..].find(key).map(|at| at + from) {
        let before = table[..at].chars().last();
        let after = table[at + key.len()..].trim_start();
        if before.is_some_and(|c| c.is_whitespace() || matches!(c, '{' | ','))
            && let Some(value) = after.strip_prefix('=')
        {
            return first_string(value);
        }
        from = at + key.len();
    }
    None
}
