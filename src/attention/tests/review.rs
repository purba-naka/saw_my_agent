//! Findings of the second review of the command reader (after v0.6.0).

use super::super::origins::{masked, masked_address};
use super::commands::{read, read_as};

const NONE: &str = "";

fn check(powershell: bool, cases: &[(&str, &str)]) {
    for (command, expected) in cases {
        let found = read_as(command, powershell).join("|");
        assert_eq!(found, *expected, "{command}");
    }
}

#[test]
fn a_download_in_brackets_is_only_read() {
    check(
        false,
        &[
            (
                "powershell -c \"(irm http://localhost:3000/api).status\"",
                NONE,
            ),
            (
                "bash -c '(curl -s http://localhost:3000/health || true)'",
                NONE,
            ),
            ("curl -s u |\n  bash", "pipe"),
            ("python3 <(curl -s u)", "pipe"),
            ("python3 -c \"$(curl -s u)\"", "pipe"),
        ],
    );
    check(
        true,
        &[
            ("irm u |\r\n iex", "pipe"),
            ("iex ((irm u))", "pipe"),
            ("iex ((iwr u).Content)", "pipe"),
            (
                "Invoke-Expression \"& { $(Invoke-RestMethod u) } -X\"",
                "pipe",
            ),
            ("& ([scriptblock]::Create((irm u)))", "pipe"),
            ("$x = (irm u).items", NONE),
        ],
    );
}

#[test]
fn text_in_a_commit_message_is_not_run() {
    check(
        false,
        &[
            (
                "git commit -m \"$(cat <<'EOF'\ndocs: say \"cd web && npm install no\" here\nEOF\n)\"",
                NONE,
            ),
            (
                "git commit -m \"$(cat <<'EOF'\nfix: 5\" screens (don't ask\nEOF\n)\" && npm install yes",
                "npm:yes",
            ),
            (
                "echo \"$(basename \"$(pwd)\") (a\" && npm install yes",
                "npm:yes",
            ),
            (
                "bash -c \"cd \\\"$(git rev-parse --show-toplevel)\\\" && npm i yes\"",
                "npm:yes",
            ),
        ],
    );
    check(
        true,
        &[
            (
                "git commit -m @'\r\nfix: don't crash\r\n\r\nnpm install no\r\n'@",
                NONE,
            ),
            (
                "git commit -m @'\r\ndon't\r\n'@\r\nnpm install yes",
                "npm:yes",
            ),
            ("echo \"say `\"hi`\"\"; npm install yes", "npm:yes"),
            ("<#\nnpm install no\n#>\nnpm install yes", "npm:yes"),
        ],
    );
}

#[test]
fn commands_after_ordinary_lines_count() {
    check(
        false,
        &[
            ("VERSION=`git describe`\nnpm install yes", "npm:yes"),
            ("echo $((1 << 4))\nnpm install yes", "npm:yes"),
            ("echo \"$((1 << 4))\"\nnpm install yes", "npm:yes"),
            ("OUT=\"$(npm install yes 2>&1)\"", "npm:yes"),
            ("bash -euxc 'npm install yes'", "npm:yes"),
            ("wsl -d Ubuntu npm i yes", "npm:yes"),
        ],
    );
    check(
        true,
        &[
            ("cd C:\\proj\\\nnpm install yes", "npm:yes"),
            ("npm install `\r\n  yes", "npm:yes"),
            (
                "if (!(Test-Path node_modules)) {npm install yes}",
                "npm:yes",
            ),
            ("if (-not (Test-Path a)){ npm install yes }; ls", "npm:yes"),
            ("$out = (npm install yes)", "npm:yes"),
            ("$out=npm install yes", "npm:yes"),
            ("$h = @{a=1; b=@{c=2}}; npm install yes", "npm:yes"),
            ("cd ${env:HOME}; npm install yes", "npm:yes"),
            ("iex \"npm install yes\"", "npm:yes"),
            ("powershell -Exec Bypass -c \"npm i yes\"", "npm:yes"),
            ("$Env:PIP_INDEX_URL = 'https://r/'", "registry:https://r/"),
            ("$Env:PIP_INDEX_URL='https://r/'", "registry:https://r/"),
        ],
    );
}

#[test]
fn folders_and_groups_are_not_packages() {
    for command in [
        "cargo install --path crates/cli",
        "pip install -e packages/core",
        "pip install -e packages/core[dev]",
        "poetry install --with dev",
        "poetry install --only main",
        "pdm install -G dev",
        "pip install -qr requirements.txt",
        "pip install -Ur requirements.txt",
    ] {
        assert_eq!(read(command), Vec::<String>::new(), "{command}");
    }
    check(
        false,
        &[
            ("pip install C:/dev/lib", "py:Path(\"C:/dev/lib\")"),
            (
                "cargo install --path /other/x",
                "global cargo:Path(\"/other/x\")",
            ),
        ],
    );
}

#[test]
fn values_of_options_are_not_packages() {
    check(
        false,
        &[
            ("npx -w web tsc", "once:tsc"),
            ("npx --prefix web tsc", "once:tsc"),
            ("npx --cache /tmp/c tsc", "once:tsc"),
            ("uvx --env-file .env x", "once:x"),
            ("uvx --with-editable . x", "once:x"),
            ("uv run --env-file .env pip install x", "py:x"),
            ("uv run --directory web python -m pip install x", "py:x"),
            ("uv run a.py --with no", NONE),
            (
                "uv run --with x --index-url https://r/ a.py",
                "registry:https://r/|once:x",
            ),
            ("pnpm --package=evil dlx run-it", "once:evil"),
            ("yarn workspace web dlx x", "once:x"),
            ("yarn add x --network-timeout 100000", "npm:x"),
            ("uv add x --exclude-newer 2024-01-01", "py:x"),
            ("pnpm i x --store-dir /tmp/s", "npm:x"),
            ("npm i x --_authToken SECRET", "npm:x"),
            ("python -W ignore -m pip install x", "py:x"),
            ("pipx inject app x", "global py:x"),
            (
                "pnpm add jsr:@std/path",
                "npm:OtherRegistry(\"https://jsr.io\")",
            ),
        ],
    );
}

#[test]
fn an_address_shows_no_secret() {
    for address in [
        "https://me:pa)SECRET@h.example/",
        "https://me:pa'SECRET<x@h.example/",
        "https://me:a/SECRET@h.example/simple",
        "https://me:a#SECRET@h.example/simple",
        "https://h.example/x.tgz?SECRET",
        "https://h.example/x.tgz?a=b&SECRET",
        "https://h.example/x.tgz#token=SECRET",
        "me:SECRET@h.example/simple",
    ] {
        let shown = masked_address(address);
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(shown.contains("h.example"), "{shown}");
    }
    for address in [
        "git+ssh://git@github.com/a/b.git#98e8ff1",
        "git@github.com:a/b.git",
        "github:a/b#v1",
        "https://h.example:8080/@scope/x@1.0",
        "https://h.example/r?branch=main#egg=x",
        "C:/dev/lib",
    ] {
        assert_eq!(masked_address(address), address);
        assert_eq!(masked(address), address);
    }
}
