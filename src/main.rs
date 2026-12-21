use clap::Parser;
use saw_my_agent::cli::Cli;

fn main() {
    let cli = Cli::parse();
    match saw_my_agent::commands::run(&cli) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            // Errors can embed external text (paths, git output); never let it
            // drive the terminal.
            let message = saw_my_agent::error::sanitize_diagnostic(&e.to_string(), 16 * 1024);
            eprintln!("error: {message}");
            std::process::exit(e.exit_code());
        }
    }
}
