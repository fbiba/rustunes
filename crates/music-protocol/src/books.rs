//! Apple Books (`Book` dataclass) USB/Wi-Fi sync over AFC + `com.apple.atc`.

pub mod audiobook;
pub mod epub;
pub mod pdf;
pub mod plist_catalog;
pub mod session;

pub use audiobook::{
    AudiobookChapter, AudiobookListEntry, AudiobookSyncReport, add_audiobooks, list_audiobooks,
    remove_audiobooks,
};
pub use plist_catalog::{BookEntry, BookFormat};
pub use session::{BookSyncReport, add_books, clear_books, list_books, remove_books};
