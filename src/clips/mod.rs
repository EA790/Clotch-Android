pub mod library;
pub mod metadata;

pub use library::*;
pub use metadata::*;

pub fn is_non_game_app_label(label: &str) -> bool {
    crate::stats::models::is_non_game_or_desktop_app(label)
}
