use std::io::Read;

const MAX_STDIN_BYTES: usize = 8 * 1024 * 1024;

fn main() {
    slim_core::process::install_termination_cleanup();
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.first().map(String::as_str) == Some("mcp") {
        std::process::exit(slim_cli::run_mcp_cli(&args[1..]));
    }
    let inv = slim_cli::classify_cli_invocation(&args);
    if !inv.is_special && !inv.is_headless {
        if let Err(error) = slim_cli::run_tui(args) {
            eprintln!("tui error: {error}");
            std::process::exit(error.code().as_i32());
        }
        return;
    }
    let mut stdin = String::new();
    if inv.needs_stdin {
        let mut input = std::io::stdin().take((MAX_STDIN_BYTES + 1) as u64);
        if let Err(error) = input.read_to_string(&mut stdin) {
            eprintln!("stdin could not be read: {error}");
            std::process::exit(slim_cli::ExitCode::InputRequired.as_i32());
        }
        if stdin.len() > MAX_STDIN_BYTES {
            eprintln!("stdin exceeds the {MAX_STDIN_BYTES}-byte safety limit");
            std::process::exit(slim_cli::ExitCode::InputRequired.as_i32());
        }
    }
    let output = slim_cli::run_cli(args, &stdin);
    print!("{}", output.stdout);
    eprint!("{}", output.stderr);
    if output.code != slim_cli::ExitCode::Success {
        std::process::exit(output.code.as_i32());
    }
}
