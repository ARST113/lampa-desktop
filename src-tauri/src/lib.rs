mod app;
mod cloud;
mod commands;
mod error;
mod player;
mod settings;
mod state;
mod store;
mod subtitles;
mod system;
mod torrserver;

pub use error::AppError;

#[cfg_attr(target_os = "android", tauri::mobile_entry_point)]
pub fn run() {
    if let Err(error) = app::run() {
        eprintln!("Ошибка запуска Lampa: {error}");
        #[cfg(not(target_os = "android"))]
        std::process::exit(1);
    }
}
