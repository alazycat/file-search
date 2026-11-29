//! GUI entry point. Built with `windows_subsystem = "windows"` in release so no
//! console window appears next to the app.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> eframe::Result {
    file_search::gui::run()
}
