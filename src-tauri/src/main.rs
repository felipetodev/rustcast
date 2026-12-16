// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cast;
mod devices;
mod discovery;
mod dlna;
mod hls;
mod playback;
mod proxy;

use tauri::{webview::WebviewBuilder, window::WindowBuilder, LogicalPosition, LogicalSize, WebviewUrl};

const WINDOW_WIDTH: f64 = 1280.0;
const WINDOW_HEIGHT: f64 = 820.0;

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let window = WindowBuilder::new(app, "main")
                .title("RustCast")
                .inner_size(WINDOW_WIDTH, WINDOW_HEIGHT)
                .min_inner_size(900.0, 560.0)
                .build()?;

            // The app's own interface fills the window; the embedded browser is
            // added later as a second webview stacked on top of it.
            window.add_child(
                WebviewBuilder::new("ui", WebviewUrl::App("index.html".into())).auto_resize(),
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(WINDOW_WIDTH, WINDOW_HEIGHT),
            )?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running RustCast");
}
