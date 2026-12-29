#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
mod linux_indicator_dialog;

fn main() {
    #[cfg(target_os = "linux")]
    if let Some(code) = linux_indicator_dialog::run_if_requested() {
        std::process::exit(code);
    }
    if let Some(code) = svode_lib::ssh::askpass_main() {
        std::process::exit(code);
    }
    svode_lib::run()
}
