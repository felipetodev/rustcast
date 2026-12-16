// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod browser;
mod cast;
mod commands;
mod devices;
mod discovery;
mod dlna;
mod favorites;
mod hls;
mod media;
mod playback;
mod proxy;

use std::sync::Arc;

use tauri::{webview::WebviewBuilder, window::WindowBuilder, LogicalPosition, LogicalSize, Manager, WebviewUrl};

use crate::{
    browser::BrowserEvent,
    commands::AppState,
    devices::DeviceRegistry,
    discovery::Discovery,
    favorites::Favorites,
    proxy::Proxy,
};

const WINDOW_WIDTH: f64 = 1280.0;
const WINDOW_HEIGHT: f64 = 820.0;

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let handle = app.handle().clone();

            // Background services: TV discovery and the stream relay.
            let devices = Arc::new(DeviceRegistry::default());
            let (discovery, proxy) = tauri::async_runtime::block_on(async {
                let on_change = {
                    let handle = handle.clone();
                    Arc::new(move || commands::emit_devices(&handle))
                };
                (Discovery::start(devices.clone(), on_change), Proxy::start().await)
            });
            let favorites = Favorites::load(app.path().app_data_dir()?.join("favorites.json"));
            app.manage(AppState::new(devices, discovery, proxy?, favorites));

            let window = WindowBuilder::new(app, "main")
                .title("RustCast")
                .inner_size(WINDOW_WIDTH, WINDOW_HEIGHT)
                .min_inner_size(900.0, 560.0)
                .build()?;

            // The app's own interface fills the window; the embedded browser is
            // a second webview stacked on top of the area the interface leaves for it.
            window.add_child(
                WebviewBuilder::new(commands::UI_LABEL, WebviewUrl::App("index.html".into())).auto_resize(),
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(WINDOW_WIDTH, WINDOW_HEIGHT),
            )?;

            let handle = app.handle().clone();
            browser::create(&window, move |event| match event {
                BrowserEvent::Loading(url) => {
                    // A new page: the videos found on the previous one are stale.
                    let state = handle.state::<AppState>();
                    state.media.set_page(url.as_str());
                    if state.media.clear() {
                        commands::emit_media(&handle);
                    }
                    commands::update_page(&handle, |page| {
                        if page.open {
                            page.url = url.to_string();
                            page.loading = true;
                        }
                    });
                }
                BrowserEvent::Loaded(url) => commands::update_page(&handle, |page| {
                    if page.open {
                        page.url = url.to_string();
                        page.loading = false;
                    }
                }),
                BrowserEvent::Title(title) => commands::update_page(&handle, |page| {
                    if page.open {
                        page.title = title;
                    }
                }),
            })?;

            // `rustcast <address>` opens that page (or direct video link) right away.
            if let Some(address) = std::env::args().nth(1) {
                if let Err(err) = commands::open(app.handle(), &address) {
                    eprintln!("[rustcast] cannot open {address}: {err}");
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_state,
            commands::rescan_devices,
            commands::navigate,
            commands::browser_back,
            commands::browser_forward,
            commands::browser_reload,
            commands::go_home,
            commands::set_browser_bounds,
            commands::add_favorite,
            commands::remove_favorite,
            commands::clear_media,
            commands::cast,
            commands::playback_control,
            commands::browser_report,
        ])
        .run(tauri::generate_context!())
        .expect("error while running RustCast");
}
