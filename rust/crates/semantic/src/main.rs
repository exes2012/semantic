use std::process::ExitCode;

use semantic::cli::{
    is_cli_invocation, parse_global_options, print_result, run_cli, try_run_cli_sync,
    try_run_meta_command,
};
use semantic::hub::Hub;
use semantic::mcp::serve_stdio;
use semantic::types::AgentResult;

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();

    // Fast path for detached shared Rust Named Pipe daemon: `semantic --rust-daemon <path>`.
    if raw_args.first().map(String::as_str) == Some("--rust-daemon") {
        let Some(entry) = raw_args.get(1) else {
            eprintln!("[error] --rust-daemon requires a Cargo.toml or workspace root path.");
            return ExitCode::from(1);
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build tokio multi_thread runtime");
        let code = rt.block_on(semantic::rust_daemon::run_rust_daemon(
            std::path::Path::new(entry),
        ));
        return ExitCode::from(code as u8);
    }

    let opts = match parse_global_options(&raw_args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("[error] {e}");
            return ExitCode::from(1);
        }
    };

    // Zero-overhead fast-path for --help / --version (no filesystem walk, no Tokio runtime).
    if let Some(code) = try_run_meta_command(&opts) {
        return ExitCode::from(code as u8);
    }

    if is_cli_invocation(&opts.remaining) {
        let hub = match Hub::discover(opts.dir.as_deref(), opts.sln.as_deref()) {
            Ok(h) => h,
            Err(e) => {
                print_result(&AgentResult::error(e), &opts);
                return ExitCode::from(1);
            }
        };
        // Zero-Tokio fast path for instant compiler-free commands.
        if let Some(code) = try_run_cli_sync(&hub, &opts) {
            return ExitCode::from(code as u8);
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio current_thread runtime");
        let code = rt.block_on(run_cli(&hub, &opts));
        ExitCode::from(code as u8)
    } else if !opts.remaining.is_empty() {
        eprintln!(
            "[error] Unknown command '{}'. Run 'semantic --help' for usage.",
            opts.remaining[0]
        );
        ExitCode::from(1)
    } else {
        let hub = match Hub::discover(opts.dir.as_deref(), opts.sln.as_deref()) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[error] {e}");
                return ExitCode::from(1);
            }
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build tokio multi_thread runtime");
        let code = rt.block_on(serve_stdio(hub));
        ExitCode::from(code as u8)
    }
}
