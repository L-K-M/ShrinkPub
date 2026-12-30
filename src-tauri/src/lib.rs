mod commands;
mod models;
mod opened;
mod system_colors;
mod updates;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let pending = opened::PendingOpen::default();
    pending.push(opened::paths_from_args(std::env::args().skip(1)));

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(pending)
        .invoke_handler(tauri::generate_handler![
            commands::inspect_paths,
            commands::shrink_epub_file,
            commands::get_system_colors,
            opened::take_opened_paths,
            updates::check_self_update,
            updates::open_release_url,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
        if let tauri::RunEvent::Opened { urls } = &event {
            let paths = urls
                .iter()
                .filter_map(|url| url.to_file_path().ok())
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            opened::queue_open(app_handle, paths);
        }
        let _ = (app_handle, &event);
    });
}
