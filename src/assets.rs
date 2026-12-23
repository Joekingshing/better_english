pub const PROTOCOL_VERSION: u32 = 1;
pub const MIN_HERDR_VERSION: &str = "0.1.21";
pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const COACH_COMPOSER_MOD_JSON: &[u8] = include_bytes!("../mods/coach-composer/mod.json");
pub const COACH_COMPOSER_MAIN_JS: &[u8] = include_bytes!("../mods/dist/coach-composer/main.js");

pub const COACH_LOOKUP_MOD_JSON: &[u8] = include_bytes!("../mods/coach-lookup/mod.json");
pub const COACH_LOOKUP_MAIN_JS: &[u8] = include_bytes!("../mods/dist/coach-lookup/main.js");
