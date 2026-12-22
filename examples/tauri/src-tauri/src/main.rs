//! Tauri v2 example entry point; all setup lives in the example library crate.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    axiom_tauri_example::run();
}
