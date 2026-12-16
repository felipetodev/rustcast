fn main() {
    // Listing the commands makes every one of them require an explicit
    // permission (see `capabilities/`): the app's interface gets all of them,
    // web pages in the embedded browser only `browser_report`.
    let commands = &[
        "get_state",
        "rescan_devices",
        "navigate",
        "browser_back",
        "browser_forward",
        "browser_reload",
        "go_home",
        "set_browser_bounds",
        "add_favorite",
        "remove_favorite",
        "clear_media",
        "cast",
        "playback_control",
        "reconnect",
        "browser_report",
    ];
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(commands)),
    )
    .expect("failed to run tauri-build");
}
