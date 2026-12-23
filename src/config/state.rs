use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const DEFAULT_EXPANDED_HEIGHT_PX: u32 = 216;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedState {
    #[serde(default)]
    pub lookup_paused: bool,
    #[serde(default = "default_expanded_height_px")]
    pub expanded_height_px: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_herdr_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_coach_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_check_at: Option<u64>,
}

fn default_expanded_height_px() -> u32 {
    DEFAULT_EXPANDED_HEIGHT_PX
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            lookup_paused: false,
            expanded_height_px: DEFAULT_EXPANDED_HEIGHT_PX,
            synced_herdr_version: None,
            main_coach_hash: None,
            last_update_check_at: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiState {
    pub lookup_paused: bool,
    pub expanded_height_px: u32,
}

impl From<&PersistedState> for UiState {
    fn from(value: &PersistedState) -> Self {
        Self {
            lookup_paused: value.lookup_paused,
            expanded_height_px: value.expanded_height_px,
        }
    }
}

impl PersistedState {
    pub fn load(coach_home: &Path) -> Self {
        let path = coach_home.join("state.json");
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, coach_home: &Path) -> Result<()> {
        std::fs::create_dir_all(coach_home)?;
        let path = coach_home.join("state.json");
        let tmp = coach_home.join(format!("state.json.tmp.{}", std::process::id()));
        let bytes = serde_json::to_vec_pretty(self)?;
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }
}
