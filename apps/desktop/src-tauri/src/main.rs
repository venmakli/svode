#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Some(code) = svode_lib::ssh::askpass_main() {
        std::process::exit(code);
    }
    svode_lib::run()
}
