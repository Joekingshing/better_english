use crate::config::state::PersistedState;
use crate::daemon::runtime::now_unix_secs;
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

pub const BADGE_SYNC_NEEDED: &str = "Herdr updated — sync needed";
pub const BADGE_UPDATE_AVAILABLE: &str = "herdr-coach update available";
pub const UPDATE_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
pub const DEFAULT_UPDATE_POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);
pub const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/Joekingshing/better_english/releases/latest";

#[derive(Debug, Clone)]
pub struct UpdateCheckSchedule {
    pub poll_interval: Duration,
    pub min_interval_secs: u64,
    pub releases_api_url: Option<String>,
}

impl Default for UpdateCheckSchedule {
    fn default() -> Self {
        Self {
            poll_interval: DEFAULT_UPDATE_POLL_INTERVAL,
            min_interval_secs: UPDATE_CHECK_INTERVAL_SECS,
            releases_api_url: None,
        }
    }
}

/// Parses a semver version string such as `"0.1.21"`, `"v0.2.0"`, or `"0.1.21-rc.1"`.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let cleaned = raw
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()?;
    let mut parts = cleaned.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// Normalizes a semver tag like `"v0.2.0"` into `"0.2.0"`.
pub fn normalize_semver(raw: &str) -> Option<String> {
    let (maj, min, pat) = parse_semver(raw)?;
    Some(format!("{maj}.{min}.{pat}"))
}

/// Returns true iff `candidate` is strictly newer than `current`.
pub fn is_version_newer(candidate: &str, current: &str) -> bool {
    match (parse_semver(candidate), parse_semver(current)) {
        (Some(c), Some(cur)) => c > cur,
        _ => false,
    }
}

/// Returns true iff `current` is strictly older than `minimum`.
pub fn is_version_older(current: &str, minimum: &str) -> bool {
    match (parse_semver(current), parse_semver(minimum)) {
        (Some(cur), Some(min)) => cur < min,
        _ => false,
    }
}

/// Computes the daemon-owned rail maintenance badges from persisted lifecycle state.
pub fn compute_lifecycle_badges(state: &PersistedState, daemon_version: &str) -> Vec<String> {
    let mut badges = Vec::new();
    if state.sync_needed {
        badges.push(BADGE_SYNC_NEEDED.to_string());
    }
    if let Some(ref latest) = state.available_update_version {
        if is_version_newer(latest, daemon_version) {
            badges.push(BADGE_UPDATE_AVAILABLE.to_string());
        }
    }
    badges
}

pub fn releases_api_url() -> String {
    std::env::var("HERDR_COACH_RELEASES_API_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASES_API_URL.to_string())
}

pub fn should_check_updates_with_interval(
    state: &PersistedState,
    now_secs: u64,
    interval_secs: u64,
) -> bool {
    match state.last_update_check_at {
        None => true,
        Some(prev) => now_secs.saturating_sub(prev) >= interval_secs,
    }
}

pub fn should_check_updates(state: &PersistedState, now_secs: u64) -> bool {
    should_check_updates_with_interval(state, now_secs, UPDATE_CHECK_INTERVAL_SECS)
}

#[derive(Debug, Deserialize)]
struct LatestReleaseSummary {
    tag_name: String,
}

/// Passive daily (`<= 1 / 24h`) check against GitHub Releases.
/// Records `last_update_check_at` in `state.json` and stores `available_update_version`
/// when a newer release exists. Completely non-blocking and silent on network errors.
pub async fn check_latest_release_if_due(
    coach_home: &Path,
    daemon_version: &str,
) -> Option<PersistedState> {
    check_latest_release_if_due_with_interval(
        coach_home,
        daemon_version,
        UPDATE_CHECK_INTERVAL_SECS,
    )
    .await
}

pub async fn check_latest_release_if_due_with_interval(
    coach_home: &Path,
    daemon_version: &str,
    interval_secs: u64,
) -> Option<PersistedState> {
    check_latest_release_if_due_with_options(coach_home, daemon_version, interval_secs, None).await
}

pub async fn check_latest_release_if_due_with_options(
    coach_home: &Path,
    daemon_version: &str,
    interval_secs: u64,
    api_url_override: Option<&str>,
) -> Option<PersistedState> {
    if api_url_override.is_none()
        && std::env::var("HERDR_COACH_DISABLE_UPDATE_CHECK").as_deref() == Ok("1")
    {
        return None;
    }

    let now_secs = now_unix_secs();
    let initial = PersistedState::load(coach_home);
    if !should_check_updates_with_interval(&initial, now_secs, interval_secs) {
        return None;
    }

    let url = api_url_override
        .map(str::to_string)
        .unwrap_or_else(releases_api_url);
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .user_agent(format!("herdr-coach/{daemon_version}"));
    if crate::config::coach_config::is_loopback_base_url(&url) {
        builder = builder.no_proxy();
    }
    let client = builder.build().ok()?;

    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .ok()?;

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        let mut latest_state = PersistedState::load(coach_home);
        latest_state.last_update_check_at = Some(now_secs);
        let _ = latest_state.save(coach_home);
        return Some(latest_state);
    }

    if !status.is_success() {
        return None;
    }

    let parsed: LatestReleaseSummary = resp.json().await.ok()?;
    let normalized = normalize_semver(&parsed.tag_name)?;

    // Reload fresh state.json before persisting so concurrent UI/sync fields are preserved.
    let mut latest_state = PersistedState::load(coach_home);
    latest_state.last_update_check_at = Some(now_secs);
    if is_version_newer(&normalized, daemon_version) {
        latest_state.available_update_version = Some(normalized);
    } else {
        latest_state.available_update_version = None;
    }
    let _ = latest_state.save(coach_home);
    Some(latest_state)
}
