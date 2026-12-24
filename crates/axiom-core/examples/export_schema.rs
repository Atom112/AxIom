//! Generates or checks `schema/config.v2.json` and `schema/events.v2.json`.
//! The frozen v1 schema files are never rewritten.

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let check = args.iter().any(|a| a == "--check");
    let root = std::env::var("AXIOM_SCHEMA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("schema"));
    let files = [
        ("config.v2.json", axiom_core::schema::config_schema()),
        ("events.v2.json", axiom_core::schema::events_schema()),
    ];
    for (name, value) in files {
        let mut text = serde_json::to_string_pretty(&value).expect("schema serializes");
        text.push('\n');
        let path = root.join(name);
        if check {
            let existing = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("missing {}: {e}", path.display());
                    return ExitCode::from(1);
                }
            };
            if existing != text {
                eprintln!("schema mismatch: {}", path.display());
                return ExitCode::from(1);
            }
        } else {
            if let Err(e) = std::fs::create_dir_all(&root) {
                eprintln!("failed to create {}: {e}", root.display());
                return ExitCode::from(1);
            }
            if let Err(e) = std::fs::write(&path, &text) {
                eprintln!("failed to write {}: {e}", path.display());
                return ExitCode::from(1);
            }
        }
    }
    ExitCode::SUCCESS
}
