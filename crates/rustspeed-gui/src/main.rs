mod app;

use eframe::egui;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("rustspeed — Proton & Linux Speed Controller")
            .with_inner_size([470.0, 660.0])
            .with_min_inner_size([410.0, 500.0]),
        ..Default::default()
    };

    eframe::run_native(
        "rustspeed",
        options,
        Box::new(|cc| match app::RustSpeedApp::new(cc) {
            Ok(app) => Ok(Box::new(app)),
            Err(e) => Err(e),
        }),
    )
}
