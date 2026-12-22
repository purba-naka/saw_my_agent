//! The command lines of package managers: npm and its relatives, pip and uv,
//! Cargo.

use super::commands::{Requested, Step, program_name, push_registry, without_options};
use super::{Ecosystem, Origin, origins};

/// `uv run python -m pip …` is followed this deep.
const MAX_DEPTH: usize = 3;

/// Command-line words after the program, sorted into what matters here.
#[derive(Default)]
struct Args {
    /// Words that are neither options nor their values.
    plain: Vec<String>,
    flags: Vec<String>,
    values: Vec<(String, String)>,
}

impl Args {
    /// `with_value` lists the options whose value is the next word.
    fn parse(words: &[String], with_value: &[&str]) -> Args {
        let mut args = Args::default();
        let mut words = words.iter();
        while let Some(word) = words.next() {
            if !word.starts_with('-') || word == "-" {
                args.plain.push(word.clone());
            } else if let Some((name, value)) = word.split_once('=') {
                args.values.push((name.to_owned(), value.to_owned()));
            } else if with_value.contains(&word.as_str()) {
                let value = words.next().cloned().unwrap_or_default();
                args.values.push((word.clone(), value));
            } else {
                args.flags.push(word.clone());
            }
        }
        args
    }

    fn has(&self, names: &[&str]) -> bool {
        self.flags.iter().any(|f| names.contains(&f.as_str()))
    }

    fn all(&self, names: &[&str]) -> impl Iterator<Item = &str> {
        let wanted = self.values.iter();
        let wanted = wanted.filter(move |(name, _)| names.contains(&name.as_str()));
        wanted.map(|(_, value)| value.as_str())
    }

    fn registries(&self, names: &[&str], found: &mut Vec<Step>) {
        for value in self.all(names) {
            push_registry(value, found);
        }
        // Packages may also be listed on a page or in a folder.
        for value in self.all(&["-f", "--find-links"]) {
            if value.contains("://") {
                push_registry(value, found);
            }
        }
    }
}

pub(super) fn read(program: &str, words: &[String], depth: usize, found: &mut Vec<Step>) {
    if depth > MAX_DEPTH {
        return;
    }
    match program {
        "npm" | "pnpm" | "yarn" | "bun" => node(program, words, found),
        "npx" | "pnpx" | "bunx" => run_node_package(program, words, found),
        "pip" => pip(words, found),
        "uv" => uv(words, depth, found),
        "uvx" => run_python_package("uvx", words, found),
        "pipx" => pipx(words, found),
        "poetry" | "pdm" | "pipenv" => python_project(words, depth, found),
        "cargo" => cargo(words, found),
        "python" => {
            // `python -m pip install x`; before `-m` stand only options.
            let options = words
                .iter()
                .take_while(|w| w.starts_with('-') && *w != "-m");
            if let [m, module, rest @ ..] = &words[options.count()..]
                && m == "-m"
            {
                read(&program_name(module), rest, depth + 1, found);
            }
        }
        _ => {}
    }
}

fn install<'a>(
    ecosystem: Ecosystem,
    specs: impl IntoIterator<Item = &'a str>,
    global: bool,
    found: &mut Vec<Step>,
) {
    let packages: Vec<Requested> = specs
        .into_iter()
        .filter_map(|spec| {
            let (name, origin) = origins::requested(ecosystem, spec);
            // Which folder a relative path starts from is not known, and it is
            // nearly always the project itself.
            let local = matches!(&origin, Origin::Path(p) if !origins::is_absolute(p));
            (!name.is_empty() && !local).then_some(Requested { name, origin })
        })
        .collect();
    if !packages.is_empty() {
        found.push(Step::Install {
            ecosystem,
            packages,
            global,
        });
    }
}

fn texts(words: &[String]) -> impl Iterator<Item = &str> {
    words.iter().map(String::as_str)
}

fn once(runner: &str, package: &str, found: &mut Vec<Step>) {
    found.push(Step::RunOnce {
        runner: runner.to_owned(),
        package: package.to_owned(),
    });
}

const NODE_VALUES: [&str; 18] = [
    "--prefix",
    "-C",
    "--cwd",
    "--dir",
    "--registry",
    "--cache",
    "--loglevel",
    "--workspace",
    "--filter",
    "-F",
    "--tag",
    "--userconfig",
    "--omit",
    "--include",
    "--location",
    "--before",
    "--install-strategy",
    "--audit-level",
];

fn node(program: &str, words: &[String], found: &mut Vec<Step>) {
    let mut values = NODE_VALUES.to_vec();
    // pnpm's `-w` means the workspace root and has no value.
    if program == "npm" {
        values.push("-w");
    }
    let args = Args::parse(words, &values);
    args.registries(&["--registry"], found);
    let mut plain = args.plain.as_slice();
    let mut global = args.has(&["-g", "--global"]) || args.all(&["--location"]).eq(["global"]);
    match plain {
        [first, rest @ ..] if program == "yarn" && first == "global" => {
            global = true;
            plain = rest;
        }
        [first, _, rest @ ..] if program == "yarn" && first == "workspace" => plain = rest,
        _ => {}
    }
    let Some((verb, rest)) = plain.split_first() else {
        return;
    };
    match verb.as_str() {
        "add" => install(Ecosystem::Npm, texts(rest), global, found),
        // `yarn install x` is not a thing; the others accept names here.
        "install" | "i" | "in" if program != "yarn" => {
            install(Ecosystem::Npm, texts(rest), global, found);
        }
        "a" if program == "bun" => install(Ecosystem::Npm, texts(rest), global, found),
        // `pnpm exec` and `yarn exec` only run what is installed.
        "exec" | "x" | "dlx" if verb == "dlx" || matches!(program, "npm" | "bun") => {
            // Options after the verb belong to the runner, so parse again.
            let at = words.iter().position(|w| w == verb).unwrap_or_default();
            run_node_package(&format!("{program} {verb}"), &words[at + 1..], found);
        }
        // `npm create vite` runs the package `create-vite`.
        "create" | "init" if !rest.is_empty() && !rest[0].starts_with('.') => {
            let name = &rest[0];
            let package = match name.starts_with('@') {
                true => name.clone(),
                false => format!("create-{name}"),
            };
            once(&format!("{program} {verb}"), &package, found);
        }
        "config" | "set" => {
            let words = if verb == "config" {
                rest.get(1..)
            } else {
                Some(rest)
            };
            let setting = match words.unwrap_or_default() {
                [key, value, ..] if !key.contains('=') => Some((key.as_str(), value.as_str())),
                [pair, ..] => pair.split_once('='),
                [] => None,
            };
            let registry = |key: &str| {
                let key = key.to_ascii_lowercase();
                key.ends_with("registry") || key.ends_with("registryserver")
            };
            if let Some((_, value)) = setting.filter(|(key, _)| registry(key)) {
                push_registry(value, found);
            }
        }
        _ => {}
    }
}

fn run_node_package(runner: &str, words: &[String], found: &mut Vec<Step>) {
    let mut packages: Vec<&str> = Vec::new();
    let mut words = words.iter().map(String::as_str);
    while let Some(word) = words.next() {
        match word.split_once('=').unwrap_or((word, "")) {
            ("-p" | "--package", "") => packages.extend(words.next()),
            ("-p" | "--package", value) => packages.push(value),
            ("--registry", "") => push_registry(words.next().unwrap_or_default(), found),
            ("--registry", value) => push_registry(value, found),
            ("-c" | "--call", _) => break,
            _ if word.starts_with('-') => {}
            _ => {
                // Everything after the name belongs to the package. With
                // `-p` this is a command of that package.
                if packages.is_empty() {
                    packages.push(word);
                }
                break;
            }
        }
    }
    for package in packages {
        once(runner, package, found);
    }
}

const PIP_VALUES: [&str; 42] = [
    "-r",
    "--requirement",
    "--requirements",
    "-c",
    "--constraint",
    "--constraints",
    "--override",
    "-t",
    "--target",
    "-i",
    "--index-url",
    "--extra-index-url",
    "--index",
    "--default-index",
    "--index-strategy",
    "-f",
    "--find-links",
    "-p",
    "--python",
    "--python-version",
    "--python-platform",
    "--platform",
    "--implementation",
    "--abi",
    "--only-binary",
    "--no-binary",
    "--prefix",
    "--proxy",
    "--root",
    "--src",
    "--timeout",
    "--retries",
    "--trusted-host",
    "--cert",
    "--client-cert",
    "--cache-dir",
    "--log",
    "--report",
    "--progress-bar",
    "--upgrade-strategy",
    "--config-settings",
    "--link-mode",
];
const PIP_REGISTRIES: [&str; 5] = [
    "-i",
    "--index-url",
    "--extra-index-url",
    "--index",
    "--default-index",
];

fn pip(words: &[String], found: &mut Vec<Step>) {
    let args = Args::parse(words, &PIP_VALUES);
    args.registries(&PIP_REGISTRIES, found);
    match args.plain.split_first() {
        // Whether a virtual environment is active cannot be seen here.
        Some((verb, specs)) if verb == "install" => {
            install(Ecosystem::Python, texts(specs), false, found);
        }
        Some((verb, rest)) if verb == "config" => {
            if let [set, key, value, ..] = rest
                && set == "set"
                && key.ends_with("index-url")
            {
                push_registry(value, found);
            }
        }
        _ => {}
    }
}

/// `add` and `run` of uv, Poetry, PDM and Pipenv.
fn python_project(words: &[String], depth: usize, found: &mut Vec<Step>) {
    let folder = ["-C", "--directory", "--project", "-P"];
    let words = without_options(words, &folder);
    let Some((verb, rest)) = words.split_first() else {
        return;
    };
    match verb.as_str() {
        "add" | "install" => {
            let mut values = PIP_VALUES.to_vec();
            values.extend(["--group", "-G", "--extra", "--extras", "-E", "--optional"]);
            values.extend(["--source", "--package", "--rev", "--tag", "--branch"]);
            values.extend([
                "--bounds",
                "--project",
                "--directory",
                "--script",
                "--marker",
            ]);
            let args = Args::parse(rest, &values);
            args.registries(&PIP_REGISTRIES, found);
            install(Ecosystem::Python, texts(&args.plain), false, found);
        }
        "run" => {
            let args = Args::parse(rest, &["--with", "--python", "-p", "--extra", "--group"]);
            // `uv run --with x` adds a package for one run.
            for package in args.all(&["--with"]).flat_map(|v| v.split(',')) {
                once("uv run --with", package, found);
            }
            let program = rest.iter().position(|w| Some(w) == args.plain.first());
            if let Some(at) = program {
                let name = program_name(&rest[at]);
                if matches!(name.as_str(), "pip" | "python") {
                    read(&name, &rest[at + 1..], depth + 1, found);
                }
            }
        }
        _ => {}
    }
}

fn uv(words: &[String], depth: usize, found: &mut Vec<Step>) {
    let words = without_options(words, &["--directory", "--project", "--config-file"]);
    match words {
        [verb, rest @ ..] if verb == "pip" => pip(rest, found),
        [tool, verb, rest @ ..] if tool == "tool" && verb == "install" => {
            let mut values = PIP_VALUES.to_vec();
            values.push("--with");
            let args = Args::parse(rest, &values);
            args.registries(&PIP_REGISTRIES, found);
            let with = args.all(&["--with"]);
            install(
                Ecosystem::Python,
                texts(&args.plain).chain(with),
                true,
                found,
            );
        }
        [tool, verb, rest @ ..] if tool == "tool" && verb == "run" => {
            run_python_package("uv tool run", rest, found);
        }
        // `uv install` does not exist.
        [verb, ..] if verb != "install" => python_project(words, depth, found),
        _ => {}
    }
}

fn run_python_package(runner: &str, words: &[String], found: &mut Vec<Step>) {
    let mut values = PIP_VALUES.to_vec();
    values.extend(["--from", "--with", "--spec"]);
    // Options after the name belong to the program that is run.
    let options = words.len() - without_options(words, &values).len();
    let args = Args::parse(&words[..options], &values);
    args.registries(&PIP_REGISTRIES, found);
    match args.all(&["--from", "--spec"]).next() {
        Some(package) => once(runner, package, found),
        None => {
            if let Some(package) = words.get(options) {
                once(runner, package, found);
            }
        }
    }
    for package in args.all(&["--with"]).flat_map(|v| v.split(',')) {
        once(runner, package, found);
    }
}

fn pipx(words: &[String], found: &mut Vec<Step>) {
    match words.split_first() {
        Some((verb, rest)) if verb == "install" => {
            let mut values = PIP_VALUES.to_vec();
            values.extend(["--suffix", "--pip-args"]);
            let args = Args::parse(rest, &values);
            args.registries(&PIP_REGISTRIES, found);
            install(Ecosystem::Python, texts(&args.plain), true, found);
        }
        Some((verb, rest)) if verb == "run" => run_python_package("pipx run", rest, found),
        _ => {}
    }
}

const CARGO_VALUES: [&str; 24] = [
    "--git",
    "--branch",
    "--tag",
    "--rev",
    "--path",
    "--features",
    "-F",
    "--version",
    "--vers",
    "--registry",
    "--index",
    "-p",
    "--package",
    "--manifest-path",
    "--rename",
    "--root",
    "--target",
    "--target-dir",
    "--bin",
    "--profile",
    "-j",
    "--jobs",
    "--config",
    "--color",
];

fn cargo(words: &[String], found: &mut Vec<Step>) {
    // `cargo +nightly install x`
    let words = match words.first() {
        Some(toolchain) if toolchain.starts_with('+') => &words[1..],
        _ => words,
    };
    let words = without_options(words, &["--config", "--color", "-C"]);
    let Some((verb, rest)) = words.split_first() else {
        return;
    };
    if !matches!(verb.as_str(), "add" | "install" | "binstall") {
        return;
    }
    let args = Args::parse(rest, &CARGO_VALUES);
    args.registries(&["--registry", "--index"], found);
    let global = verb != "add";
    if let Some(path) = args.all(&["--path"]).next() {
        return install(Ecosystem::Cargo, [path], global, found);
    }
    let Some(url) = args.all(&["--git"]).next() else {
        return install(Ecosystem::Cargo, texts(&args.plain), global, found);
    };
    let name = args.plain.first().map_or(url, String::as_str);
    let requested = Requested {
        name: name.to_owned(),
        origin: Origin::Git(url.to_owned()),
    };
    found.push(Step::Install {
        ecosystem: Ecosystem::Cargo,
        packages: vec![requested],
        global,
    });
}
