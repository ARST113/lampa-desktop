#[cfg(target_os = "android")]
mod android;
mod discovery;
mod external;
mod folders;
mod models;
mod paths;
mod players;
mod process;
mod storage;
mod validation;
#[cfg(target_os = "windows")]
mod windows_players;

pub use external::external_player_launch;
pub use folders::{folder_open, fs_exists_sync};
pub use players::{
    player_find, player_find_all, player_get_all, player_get_all_with_details,
    player_get_available, player_get_default, player_save_path, player_select_manual,
    player_set_default, player_set_default_and_save,
};
pub use process::child_process_spawn;
