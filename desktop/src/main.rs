#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod app;
mod player;

use eframe::egui;

fn main() -> eframe::Result {
    eframe::run_native(
        "Резка Плеер",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([940.0, 690.0])
                .with_min_inner_size([510.0, 410.0]),
            ..Default::default()
        },
        Box::new(|cc| Ok(Box::new(app::App::new(&cc.egui_ctx)))),
    )
}
