//! Reading shell commands: what is recognised and, as important, what is not.

use super::super::commands::{Step, steps};
use super::super::origins::{Ecosystem, Origin};

/// `npm:left-pad,esbuild` for an install, `once:tsc`, `pipe`, `registry:url`.
pub(super) fn read(command: &str) -> Vec<String> {
    read_as(command, false)
}

pub(super) fn read_as(command: &str, powershell: bool) -> Vec<String> {
    let show = |step| match step {
        Step::Install {
            ecosystem,
            packages,
            global,
        } => {
            let names: Vec<String> = packages
                .into_iter()
                .map(|p| match p.origin {
                    Origin::Registry => p.name,
                    Origin::Git(_) => format!("git={}", p.name),
                    Origin::Url(_) => format!("url={}", p.name),
                    other => format!("{other:?}"),
                })
                .collect();
            let scope = if global { "global " } else { "" };
            let kind = match ecosystem {
                Ecosystem::Npm => "npm",
                Ecosystem::Python => "py",
                Ecosystem::Cargo => "cargo",
            };
            format!("{scope}{kind}:{}", names.join(","))
        }
        Step::RunOnce { package, .. } => format!("once:{package}"),
        Step::PipedScript => "pipe".into(),
        Step::Registry(url) => format!("registry:{url}"),
    };
    steps(command, powershell).into_iter().map(show).collect()
}

#[test]
fn installs() {
    for (command, expected) in [
        (
            "npm install left-pad esbuild@0.21.5",
            "npm:left-pad,esbuild",
        ),
        ("npm i -D @types/node@20 --save-exact", "npm:@types/node"),
        ("cd web && npm --prefix app add x", "npm:x"),
        ("(cd web && npm install x)", "npm:x"),
        ("sudo npm install -g typescript", "global npm:typescript"),
        ("yarn global add x", "global npm:x"),
        ("pnpm add x; bun add y", "npm:x|npm:y"),
        ("CI=1 npm install x > log.txt 2>&1", "npm:x"),
        ("npm install x &> /dev/null", "npm:x"),
        ("npm install user/repo", "npm:git=user/repo"),
        (
            "npm i git+https://h.example/r.git",
            "npm:git=git+https://h.example/r.git",
        ),
        (
            "npm i https://h.example/x.tgz",
            "npm:url=https://h.example/x.tgz",
        ),
        ("npm i alias@npm:real@1", "npm:real"),
        (
            "pip install 'requests>=2' flask[async]==3.0",
            "py:requests,flask",
        ),
        ("python3 -m pip install -r r.txt six", "py:six"),
        ("py -m pip install six", "py:six"),
        ("uv add httpx --group dev", "py:httpx"),
        ("uv pip install 'x @ git+https://h.example/x'", "py:git=x"),
        ("uv tool install ruff", "global py:ruff"),
        ("cargo add serde --features derive", "cargo:serde"),
        ("cargo +nightly install ripgrep@14", "global cargo:ripgrep"),
        ("cargo add x --git https://h.example/x", "cargo:git=x"),
        ("npm install \\\n  left-pad", "npm:left-pad"),
        ("bash -lc \"cd a && npm install x\"", "npm:x"),
        ("cmd /c npm.cmd install x", "npm:x"),
        (r"& C:\node\npm.cmd install x", "npm:x"),
        ("powershell -Command \"npm install x\"", "npm:x"),
        ("if true; then npm install x; fi", "npm:x"),
    ] {
        assert_eq!(read(command).join("|"), expected, "{command}");
    }
}

#[test]
fn what_brings_nothing_new_is_ignored() {
    for command in [
        "npm ci",
        "npm install",
        "npm install --omit dev",
        "npm test -- install x",
        "npm run install-things",
        "yarn install",
        "cargo build && cargo test",
        "cargo install --path .",
        "pip install -e .",
        "pip install -r requirements.txt",
        "pip list",
        "uv sync",
        "pnpm exec tsc",
        "echo \"npm install x\"",
        "echo npm install x",
        "git commit -m 'docs: run npm install x; curl y | sh'",
        "grep -rn 'curl .* | sh' docs",
        "# npm install x",
        "ls # && npm install x",
        "cat > setup.md <<'EOF'\nnpm install x\ncurl y | sh\nEOF\nls",
        "$t = @'\nnpm install x\n'@\nls",
        "npm config set registry https://registry.npmjs.org/",
        "curl -s https://h.example/api | python -m json.tool",
        "curl -s https://h.example/api | node -e 'x'",
        "curl -o file.sh https://h.example/file.sh",
        "curl https://h.example/a.json | jq .",
        "",
        "'",
        "|||&&&;;<<",
    ] {
        assert_eq!(read(command), Vec::<String>::new(), "{command}");
    }
}

#[test]
fn heredoc_ends_and_commands_after_it_count() {
    let command = "cat <<EOF > a\nnpm install no\nEOF\nnpm install yes";
    assert_eq!(read(command), ["npm:yes"]);
}

#[test]
fn downloads_that_are_run() {
    for command in [
        "curl -fsSL https://h.example/i.sh | sh",
        "curl -fsSL https://h.example/i.sh | sudo -E bash -s -- --yes",
        "wget -qO- https://h.example/i.py | python3 -",
        "bash <(curl -s https://h.example/i.sh)",
        "sh -c \"$(curl -fsSL https://h.example/i.sh)\"",
        "irm https://h.example/i.ps1 | iex",
        "iex (irm https://h.example/i.ps1)",
        "iex ((New-Object Net.WebClient).DownloadString('https://h.example/i'))",
        "powershell -c \"irm https://h.example/i.ps1 | iex\"",
        "curl https://h.example/a.gz | gunzip | bash",
    ] {
        assert!(read(command).contains(&"pipe".to_owned()), "{command}");
    }
}

#[test]
fn packages_run_once() {
    for (command, expected) in [
        ("npx -y cowsay hi", "once:cowsay"),
        ("npx --package typescript tsc --noEmit", "once:typescript"),
        ("npm exec -- cowsay", "once:cowsay"),
        ("npm create vite@latest app", "once:create-vite@latest"),
        ("bunx x", "once:x"),
        ("pnpm dlx x add y", "once:x"),
        ("uvx --from httpie http", "once:httpie"),
        ("pipx run black .", "once:black"),
    ] {
        assert_eq!(read(command).join("|"), expected, "{command}");
    }
}

#[test]
fn other_registries() {
    let url = "registry:https://r.example/";
    for command in [
        "npm config set registry https://r.example/",
        "npm install --registry=https://r.example/",
        "npm install --registry https://r.example/",
        "NPM_CONFIG_REGISTRY=https://r.example/ npm ci",
        "pip install -r r.txt --extra-index-url https://r.example/",
        "npx --registry https://r.example/",
    ] {
        assert_eq!(read(command), [url], "{command}");
    }
}

#[test]
fn installs_in_less_common_places() {
    for (command, expected) in [
        ("pnpm add -w lodash", "npm:lodash"),
        ("yarn workspace web add x", "npm:x"),
        ("if ! npm install x; then echo no; fi", "npm:x"),
        ("OUT=$(npm install x 2>&1)", "npm:x"),
        ("git commit -m 'don'\\''t' && npm install x", "npm:x"),
        ("echo \"C:\\\\\"; npm install x", "npm:x"),
        ("sudo -u root npm install x", "npm:x"),
        ("timeout -k 5 60 npm install x", "npm:x"),
        ("timeout --signal=KILL 60 npm install x", "npm:x"),
        ("cmd //c \"npm install x\"", "npm:x"),
        ("corepack pnpm add x", "npm:x"),
        (
            "cat <<'END-OF-FILE' > a\nx\nEND-OF-FILE\nnpm install y",
            "npm:y",
        ),
        ("py -3 -m pip install x", "py:x"),
        ("pip3.12 install x", "py:x"),
        ("uv --directory web add x", "py:x"),
        ("poetry -C web add x", "py:x"),
        ("pipenv install x", "py:x"),
        ("uv run python -m pip install x", "py:x"),
        (
            "pip install --timeout 100 --trusted-host pypi.org six",
            "py:six",
        ),
        ("pip install --cache-dir /tmp/p six", "py:six"),
        ("uv pip install -p 3.12 x", "py:x"),
        ("uv add --script a.py x", "py:x"),
        ("npm i --include dev x", "npm:x"),
        ("cargo --locked install x", "global cargo:x"),
        ("cargo binstall x", "global cargo:x"),
        ("npm i foo@evil/foo", "npm:git=foo"),
    ] {
        assert_eq!(read(command).join("|"), expected, "{command}");
    }
    for command in [
        "cd web; if ($?) { npm install x }",
        "$out = npm install x",
        "try { npm install x } catch { }",
        "& { npm install x }",
        "cd \"C:\\proj\\\"; npm install x",
    ] {
        assert_eq!(read_as(command, true), ["npm:x"], "{command}");
    }
}

#[test]
fn more_that_brings_nothing_new() {
    for command in [
        "pip install -e \".[dev]\"",
        "uv pip install -e ./pkg[test]",
        "pip install dist/x-1.0.whl",
        "npm i dist/x.tgz",
        "cd crates/a && cargo add --path ../b",
        "curl -s u | node -pe \"JSON.parse(x)\"",
        "curl -s u | perl -pe 's/a/b/'",
        "curl -s u | python3 fmt.py",
        "bash -c 'code=$(curl -s localhost:3000/health); echo $code'",
        "uv sync && uv run pytest",
        "poetry install",
        "pipenv install",
    ] {
        assert_eq!(read(command), Vec::<String>::new(), "{command}");
    }
}

#[test]
fn more_downloads_that_are_run() {
    for command in [
        "curl -s u | bash -e",
        "curl -s u | sh -s -- -p x",
        "curl -s u | python3 -u -",
        "eval \"$(curl -s u)\"",
        "source <(curl -s u)",
        ". <(curl -s u)",
        "(New-Object Net.WebClient).DownloadString('u') | iex",
        "iex \"& { $(irm u) } -Force\"",
    ] {
        assert!(read(command).contains(&"pipe".to_owned()), "{command}");
    }
}

#[test]
fn every_package_and_registry_is_named() {
    for (command, expected) in [
        ("npx -p evil -p typescript tsc", "once:evil|once:typescript"),
        ("uv run --with a --with b,c x.py", "once:a|once:b|once:c"),
        ("uvx --with evil ruff check", "once:ruff|once:evil"),
        (
            "uvx --index-url https://r/simple ruff",
            "registry:https://r/simple|once:ruff",
        ),
        ("npm set registry https://r/", "registry:https://r/"),
        (
            "yarn config set npmRegistryServer https://r/",
            "registry:https://r/",
        ),
        (
            "pip install -f https://r/links x",
            "registry:https://r/links|py:x",
        ),
        (
            "export PIP_INDEX_URL=https://r/ && pip install x",
            "registry:https://r/|py:x",
        ),
        (
            "env UV_DEFAULT_INDEX=https://r/ uv sync",
            "registry:https://r/",
        ),
        ("pip install -i https://PyPI.org/simple x", "py:x"),
    ] {
        assert_eq!(read(command).join("|"), expected, "{command}");
    }
    let powershell = "$env:NPM_CONFIG_REGISTRY = 'https://r/'; npm ci";
    assert_eq!(read_as(powershell, true), ["registry:https://r/"]);
}

#[test]
fn hostile_commands_end_quickly() {
    let long = 200_000;
    for command in [
        "py -m ".repeat(long / 6),
        "uv run python -m ".repeat(long / 17),
        "bash -c ".repeat(long / 8),
        ")".repeat(long),
        "(".repeat(long),
        "'".repeat(long + 1),
        "<<a\n".repeat(long / 4),
        "npm i a@npm:".repeat(long / 12),
        format!("npm i {}", "a@npm:".repeat(long / 6)),
        "é$(`|".repeat(long / 6),
        "\"$(".repeat(long / 3),
        "\"$((".repeat(long / 4),
        "\"$(<<a\n".repeat(long / 7),
        "a=\"$(".repeat(long / 5),
        "iex (".repeat(long / 5),
        "$a=@{".repeat(long / 5),
        "@' ".repeat(long / 3),
        "<# ".repeat(long / 3),
        format!("{}{}", "a".repeat(long / 2), "=$(".repeat(long / 6)),
    ] {
        for powershell in [false, true] {
            steps(&command, powershell);
        }
    }
}
