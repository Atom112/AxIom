//! Runs the repository contract vectors against the Rust runtime and writes normalized results.
//!
//! Usage: `cargo run -p axiom-agent-runtime --example contract_runner -- <contracts_dir> <out_dir>`

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 2 {
        eprintln!("usage: contract_runner <contracts_dir> <out_dir>");
        return ExitCode::from(2);
    }
    let contracts = PathBuf::from(&args[0]);
    let out = PathBuf::from(&args[1]);
    match axiom_runtime::contract::run_directory(&contracts, &out) {
        Ok(results) => {
            let mut failed = false;
            for (name, ok) in &results {
                println!("{name}: {}", if *ok { "ok" } else { "failed" });
                if !ok {
                    failed = true;
                }
            }
            if failed {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(e) => {
            eprintln!("contract runner failed: {e}");
            ExitCode::from(1)
        }
    }
}
