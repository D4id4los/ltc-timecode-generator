#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clap_anim;
mod ids;
mod shadows;
mod text;
mod theme;
mod widgets;

fn main() {
    let cli = gui_engine::cli::parse_args();

    match gui_engine::cli::process_cli(cli) {
        gui_engine::cli::CliOutcome::Done => {}
        gui_engine::cli::CliOutcome::RunGui {
            cmd_tx,
            state,
            event_rx,
        } => {
            let log_buffer =
                gui_engine::log_buffer::init_logger(gui_engine::log_buffer::DEFAULT_LOG_FILTER)
                    .expect("Failed to initialize logger");
            // After the logger, so the hook can `error!` into the log buffer.
            gui_engine::crash_report::install_panic_hook();

            let app = app::AppState::new(cmd_tx, event_rx, state, log_buffer);

            let options = eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default()
                    .with_inner_size([500.0, 400.0])
                    .with_min_inner_size([300.0, 300.0])
                    .with_title("LTC Timecode Generator"),
                glow_options: eframe::egui_glow::GlowConfiguration {
                    vsync: true,
                    ..Default::default()
                },
                ..Default::default()
            };

            eframe::run_native(
                "LTC Timecode Generator",
                options,
                Box::new(move |cc| {
                    crate::theme::install_fonts(&cc.egui_ctx);
                    Ok(Box::new(app))
                }),
            )
            .expect("eframe error");
        }
    }
}
