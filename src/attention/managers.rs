//! The command lines of package managers: npm and its relatives, pip and uv,
//! Cargo.

use super::commands::{Requested, Step, program_name, push_registry, without_options};
use super::options::{Args, CARGO_VALUES, NODE_VALUES, PIP_REGISTRIES, PIP_VALUES, python_values};
use super::{Ecosystem, Origin, origins};

/// Add a package for one run of uv.
const WITH: [&str; 2] = ["--with", "-w"];

/// `uv run python -m pip …` is followed this deep.
const MAX_DEPTH: usize = 3;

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
        "poetry" | "pdm" | "pipenv" => python_project(program, words, depth, found),
        "cargo" => cargo(words, found),
        "python" => {
            // `python -m pip install x`; before `-m` stand only options.
            let mut words = words;
            while let Some(option) = words.first().filter(|w| w.starts_with('-') && *w != "-m") {
                let taken = 1 + usize::from(matches!(option.as_str(), "-W" | "-X"));
                words = words.get(taken..).unwrap_or_default();
            }
            if let [m, module, rest @ ..] = words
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
    let packages = specs.into_iter().map(|spec| {
        let (name, origin) = origins::requested(ecosystem, spec);
        Requested { name, origin }
    });
    push_install(ecosystem, packages.collect(), global, found);
}

fn push_install(
    ecosystem: Ecosystem,
    mut packages: Vec<Requested>,
    global: bool,
    found: &mut Vec<Step>,
) {
    // Which folder a relative path starts from is not known, and it is nearly
    // always the project itself.
    let local = |o: &Origin| matches!(o, Origin::Path(p) if !origins::is_absolute(p));
    packages.retain(|p| !p.name.is_empty() && !local(&p.origin));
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
        "install" | "i" | "in" | "it" if program != "yarn" => {
            install(Ecosystem::Npm, texts(rest), global, found);
        }
        "a" if program == "bun" => install(Ecosystem::Npm, texts(rest), global, found),
        // `pnpm exec` and `yarn exec` only run what is installed.
        "exec" | "x" | "dlx" if verb == "dlx" || matches!(program, "npm" | "bun") => {
            // Options after the verb belong to the runner, so parse again.
            let at = words.iter().position(|w| w == verb).unwrap_or_default();
            // pnpm takes `--package` before the verb.
            let before = Args::parse(&words[..at], &["--package"]);
            let before = before.all(&["--package"]).map(|p| format!("--package={p}"));
            let words: Vec<String> = before.chain(words[at + 1..].iter().cloned()).collect();
            run_node_package(&format!("{program} {verb}"), &words, found);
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
            ("-w", "") => _ = words.next(),
            (option, "") if NODE_VALUES.contains(&option) => _ = words.next(),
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

/// `-qr file` is `-q -r file`; the other flags do not matter here.
fn without_flags(word: &str) -> String {
    let flags = word.strip_prefix('-').unwrap_or_default();
    let plain = flags.trim_start_matches(['q', 'v', 'U', 'I']);
    if plain.len() < flags.len() && matches!(plain, "r" | "c" | "i" | "f" | "t") {
        format!("-{plain}")
    } else {
        word.to_owned()
    }
}

fn pip(words: &[String], found: &mut Vec<Step>) {
    let words: Vec<String> = words.iter().map(|w| without_flags(w)).collect();
    let args = Args::parse(&words, &python_values(&[]));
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
fn python_project(program: &str, words: &[String], depth: usize, found: &mut Vec<Step>) {
    let folder = ["-C", "--directory", "--project", "-P"];
    let words = without_options(words, &folder);
    let Some((verb, rest)) = words.split_first() else {
        return;
    };
    match verb.as_str() {
        // The others only install what the project lists.
        "install" if program != "pipenv" => {}
        "add" | "install" => {
            let values = python_values(&[
                "-G",
                "--extras",
                "-E",
                "--optional",
                "--source",
                "--rev",
                "--tag",
                "--branch",
                "--bounds",
                "--script",
                "--marker",
            ]);
            let args = Args::parse(rest, &values);
            args.registries(&PIP_REGISTRIES, found);
            install(Ecosystem::Python, texts(&args.plain), false, found);
        }
        "run" => {
            // Options after the program belong to it.
            let program = without_options(rest, &python_values(&WITH));
            let options = &rest[..rest.len() - program.len()];
            let args = Args::parse(options, &python_values(&WITH));
            args.registries(&PIP_REGISTRIES, found);
            // `uv run --with x` adds a package for one run.
            for package in args.all(&WITH).flat_map(|v| v.split(',')) {
                once("uv run --with", package, found);
            }
            if let Some((name, rest)) = program.split_first() {
                let name = program_name(name);
                if matches!(name.as_str(), "pip" | "python") {
                    read(&name, rest, depth + 1, found);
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
            let args = Args::parse(rest, &python_values(&WITH));
            args.registries(&PIP_REGISTRIES, found);
            let with = args.all(&WITH);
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
        [verb, ..] if verb != "install" => python_project("uv", words, depth, found),
        _ => {}
    }
}

fn run_python_package(runner: &str, words: &[String], found: &mut Vec<Step>) {
    let values = python_values(&["--from", "--with", "-w", "--spec"]);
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
    for package in args.all(&WITH).flat_map(|v| v.split(',')) {
        once(runner, package, found);
    }
}

fn pipx(words: &[String], found: &mut Vec<Step>) {
    match words.split_first() {
        Some((verb, rest)) if verb == "install" || verb == "inject" => {
            let mut values = PIP_VALUES.to_vec();
            values.extend(["--suffix", "--pip-args"]);
            let args = Args::parse(rest, &values);
            args.registries(&PIP_REGISTRIES, found);
            // `inject app x` puts `x` next to an installed `app`.
            let known = usize::from(verb == "inject");
            install(
                Ecosystem::Python,
                texts(&args.plain).skip(known),
                true,
                found,
            );
        }
        Some((verb, rest)) if verb == "run" => run_python_package("pipx run", rest, found),
        _ => {}
    }
}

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
        let path = Requested {
            name: path.to_owned(),
            origin: Origin::Path(path.to_owned()),
        };
        return push_install(Ecosystem::Cargo, vec![path], global, found);
    }
    let Some(url) = args.all(&["--git"]).next() else {
        return install(Ecosystem::Cargo, texts(&args.plain), global, found);
    };
    let name = args.plain.first().map_or(url, String::as_str);
    let requested = Requested {
        name: name.to_owned(),
        origin: Origin::Git(url.to_owned()),
    };
    push_install(Ecosystem::Cargo, vec![requested], global, found);
}
