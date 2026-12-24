//! Runs the shared repository contract vectors against the Rust runtime.

use std::path::PathBuf;

use serde_json::Value;

fn contracts_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts")
}

#[test]
fn all_contract_vectors_match() {
    let dir = contracts_dir();
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("contracts dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "approval",
            "cancel",
            "hook-cancel",
            "hooks",
            "image",
            "subagent",
            "text",
            "tool",
            "tool-error"
        ],
        "expected contract scenarios"
    );
    let event_schema = axiom_core::schema::single_event_schema();
    let validator = jsonschema::validator_for(&event_schema).expect("event schema compiles");
    for name in names {
        let text = std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap();
        let scenario: Value = serde_json::from_str(&text).unwrap();
        let actual = axiom_runtime::contract::run_scenario(&scenario)
            .unwrap_or_else(|e| panic!("scenario {name} failed: {e}"));
        let expected_events = scenario["expected_events"].clone();
        let expected_messages = scenario["expected_messages"].clone();
        for (_alias, list) in expected_events.as_object().expect("events map") {
            for event in list.as_array().expect("event list") {
                assert!(
                    validator.is_valid(event),
                    "scenario {name} expected event invalid: {event}"
                );
            }
        }
        assert_eq!(
            actual["events"], expected_events,
            "scenario {name}: normalized events differ"
        );
        assert_eq!(
            actual["messages"], expected_messages,
            "scenario {name}: exported messages differ"
        );
    }
}
