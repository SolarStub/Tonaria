//! Portable self-updater targeting `SolarStub/Tonaria` GitHub Releases.
//!
//! Pure manifest/semver/SHA-256/swap logic lives here (unit-tested); network
//! I/O goes through [`crate::win::http::https_get`]. Runs strictly in a
//! background thread — never blocks startup, never touches `config.toml`,
//! and degrades silently when offline.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use sha2::{Digest, Sha256};

use crate::config::UpdateChannel;

/// Public release repository (`owner/repo`).
pub const PUBLIC_REPO: &str = "SolarStub/Tonaria";
/// Current compiled version from `Cargo.toml`.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const STABLE_MANIFEST_URL: &str =
    "https://github.com/SolarStub/Tonaria/releases/latest/download/latest.json";
const RELEASES_API_URL: &str =
    "https://api.github.com/repos/SolarStub/Tonaria/releases?per_page=10";
const ALLOWED_URL_PREFIX: &str = "https://github.com/SolarStub/Tonaria/releases/download/";

const MAX_JSON_BYTES: usize = 256 * 1024;
const MAX_EXE_BYTES: usize = 16 * 1024 * 1024;

/// Set when a downloaded update has been swapped in place and the process
/// should release its mutex, spawn the new exe, and exit.
pub static RESTART_FOR_UPDATE: AtomicBool = AtomicBool::new(false);

/// Prevents overlapping background update checks.
static CHECK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Auto-dismiss durations (ms) for transient toast outcomes.
const UP_TO_DATE_TOAST_MS: u64 = 3_000;
const ERROR_TOAST_MS: u64 = 4_000;

/// Background updater status rendered as a compact bottom-right overlay toast.
#[derive(Debug, Clone, PartialEq)]
pub enum UpdateUiState {
    Checking,
    Downloading {
        version: String,
        /// `0.0..=1.0` when `Content-Length` is known, or `None` if unknown.
        progress: Option<f32>,
    },
    Installing {
        version: String,
    },
    UpToDate,
    Error,
}

/// Formatted toast snapshot ready for `SceneToast`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToastView {
    pub text: String,
    pub progress: Option<f32>,
    pub accent: (f32, f32, f32),
}

struct ToastSlot {
    state: UpdateUiState,
    updated_at: Instant,
}

static TOAST_STATE: Mutex<Option<ToastSlot>> = Mutex::new(None);

fn set_toast(state: Option<UpdateUiState>) {
    if let Ok(mut guard) = TOAST_STATE.lock() {
        *guard = state.map(|s| ToastSlot {
            state: s,
            updated_at: Instant::now(),
        });
    }
}

/// Pure formatting + auto-dismiss check for [`UpdateUiState`].
pub fn format_toast(state: &UpdateUiState, age_ms: u64) -> Option<ToastView> {
    match state {
        UpdateUiState::Checking => Some(ToastView {
            text: "Проверка обновлений…".to_string(),
            progress: None,
            accent: (0.76, 0.88, 1.0),
        }),
        UpdateUiState::Downloading { version, progress } => {
            let pct = progress
                .map(|p| format!(" {}%", (p.clamp(0.0, 1.0) * 100.0).round() as u32))
                .unwrap_or_default();
            Some(ToastView {
                text: format!("Загрузка {version}…{pct}"),
                progress: Some(progress.unwrap_or(0.0).clamp(0.0, 1.0)),
                accent: (0.45, 0.85, 1.0),
            })
        }
        UpdateUiState::Installing { version } => Some(ToastView {
            text: format!("Установка {version}…"),
            progress: Some(1.0),
            accent: (0.55, 0.96, 0.72),
        }),
        UpdateUiState::UpToDate => (age_ms < UP_TO_DATE_TOAST_MS).then(|| ToastView {
            text: "У вас последняя версия".to_string(),
            progress: None,
            accent: (0.55, 0.96, 0.72),
        }),
        UpdateUiState::Error => (age_ms < ERROR_TOAST_MS).then(|| ToastView {
            text: "Не удалось проверить обновления".to_string(),
            progress: None,
            accent: (1.0, 0.62, 0.45),
        }),
    }
}

/// Snapshot the currently visible update toast (returns `None` when idle or
/// after a transient toast expires).
pub fn active_toast() -> Option<ToastView> {
    let mut guard = TOAST_STATE.lock().ok()?;
    let slot = guard.as_ref()?;
    let age_ms = slot.updated_at.elapsed().as_millis() as u64;
    match format_toast(&slot.state, age_ms) {
        Some(view) => Some(view),
        None => {
            *guard = None;
            None
        }
    }
}

/// Parsed `latest.json` release manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateManifest {
    pub version: String,
    pub tag: String,
    pub channel: String,
    pub asset: String,
    pub sha256: String,
    pub url: String,
}

/// Remove a leftover `*.old.exe` from a previous self-update swap. Safe no-op
/// when absent or locked.
pub fn cleanup_old_exe() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old = sibling_exe(&exe, "old.exe");
    let _ = std::fs::remove_file(old);
}

/// Spawn a non-blocking background check (and apply if a newer version exists).
/// When `manual` is `true` (user clicked "Проверить обновления"), progress and
/// up-to-date/error outcomes are surfaced as a bottom-right overlay toast;
/// startup checks (`manual == false`) stay silent unless an update downloads.
pub fn spawn_check(channel: UpdateChannel, manual: bool) {
    if CHECK_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return;
    }
    if manual {
        set_toast(Some(UpdateUiState::Checking));
    }
    std::thread::spawn(move || {
        match check_and_apply(channel) {
            Ok(true) => {} // RESTART_FOR_UPDATE set; keep Installing toast until exit
            Ok(false) => {
                if manual {
                    set_toast(Some(UpdateUiState::UpToDate));
                } else {
                    set_toast(None);
                }
            }
            Err(_) => {
                if manual {
                    set_toast(Some(UpdateUiState::Error));
                } else {
                    set_toast(None);
                }
            }
        }
        CHECK_IN_FLIGHT.store(false, Ordering::Release);
    });
}

fn check_and_apply(channel: UpdateChannel) -> Result<bool, String> {
    let manifest_url = match channel {
        UpdateChannel::Stable => STABLE_MANIFEST_URL.to_string(),
        UpdateChannel::Beta => {
            let api_bytes = crate::win::http::https_get(RELEASES_API_URL, MAX_JSON_BYTES)?;
            let api_json =
                std::str::from_utf8(&api_bytes).map_err(|_| "releases API invalid utf-8")?;
            extract_latest_json_url(api_json)
                .ok_or_else(|| "no latest.json asset in recent releases".to_string())?
        }
    };

    let manifest_bytes = crate::win::http::https_get(&manifest_url, MAX_JSON_BYTES)?;
    let manifest_text =
        std::str::from_utf8(&manifest_bytes).map_err(|_| "manifest invalid utf-8")?;
    let manifest = parse_manifest(manifest_text)?;

    if !is_newer_version(CURRENT_VERSION, &manifest.version) {
        return Ok(false);
    }

    let ver = manifest.version.clone();
    set_toast(Some(UpdateUiState::Downloading {
        version: ver.clone(),
        progress: Some(0.0),
    }));
    let exe_bytes =
        crate::win::http::https_get_with_progress(&manifest.url, MAX_EXE_BYTES, |got, total| {
            let progress = total.map(|t| (got as f32 / t.max(1) as f32).clamp(0.0, 1.0));
            set_toast(Some(UpdateUiState::Downloading {
                version: ver.clone(),
                progress,
            }));
        })?;
    set_toast(Some(UpdateUiState::Installing {
        version: manifest.version.clone(),
    }));
    let current_exe =
        std::env::current_exe().map_err(|err| format!("resolve current exe: {err}"))?;
    apply_downloaded_exe(&current_exe, &exe_bytes, &manifest.sha256)?;
    RESTART_FOR_UPDATE.store(true, Ordering::Release);
    Ok(true)
}

/// Compute lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Parse `latest.json` and enforce URL + SHA-256 integrity constraints.
pub fn parse_manifest(json: &str) -> Result<UpdateManifest, String> {
    let version = json_string_field(json, "version").ok_or("missing version")?;
    let tag = json_string_field(json, "tag").ok_or("missing tag")?;
    let channel = json_string_field(json, "channel").unwrap_or_else(|| "main".to_string());
    let asset = json_string_field(json, "asset").unwrap_or_else(|| "Tonaria.exe".to_string());
    let sha256 = json_string_field(json, "sha256")
        .ok_or("missing sha256")?
        .to_ascii_lowercase();
    let url = json_string_field(json, "url").ok_or("missing url")?;

    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid sha256 format".to_string());
    }
    if !url.starts_with(ALLOWED_URL_PREFIX) {
        return Err(format!("untrusted download url (expected {PUBLIC_REPO})"));
    }
    Ok(UpdateManifest {
        version,
        tag,
        channel,
        asset,
        sha256,
        url,
    })
}

/// Extract the first `browser_download_url` pointing to `latest.json` from the
/// GitHub Releases API JSON array (ordered newest-first, including prereleases).
pub fn extract_latest_json_url(releases_json: &str) -> Option<String> {
    let mut cursor = releases_json;
    while let Some(pos) = cursor.find("\"browser_download_url\"") {
        cursor = &cursor[pos + "\"browser_download_url\"".len()..];
        if let Some(url) = parse_json_value_after_colon(cursor) {
            if url.starts_with(ALLOWED_URL_PREFIX) && url.ends_with("/latest.json") {
                return Some(url);
            }
        }
    }
    None
}

/// Compare two semver strings (`X.Y.Z` with optional `-pre`). Returns `true`
/// strictly when `candidate > current`.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    if cand.0 != cur.0 {
        return cand.0 > cur.0;
    }
    // Same core version: stable (None) > prerelease (Some).
    match (&cur.1, &cand.1) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(a), Some(b)) => compare_prerelease(b, a) == std::cmp::Ordering::Greater,
    }
}

fn parse_semver(raw: &str) -> Option<((u64, u64, u64), Option<String>)> {
    let s = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) => (c, Some(p.to_string())),
        None => (s, None),
    };
    let mut nums = core.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next()?.parse::<u64>().ok()?;
    let patch = nums.next()?.parse::<u64>().ok()?;
    if nums.next().is_some() {
        return None;
    }
    Some(((major, minor, patch), pre))
}

fn compare_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    for (pa, pb) in a.split('.').zip(b.split('.')) {
        let ord = match (pa.parse::<u64>(), pb.parse::<u64>()) {
            (Ok(na), Ok(nb)) => na.cmp(&nb),
            _ => pa.cmp(pb),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.split('.').count().cmp(&b.split('.').count())
}

/// Verify SHA-256 and atomically swap `exe_path` via `.new.exe` / `.old.exe`.
/// Rolls back `.old.exe -> exe_path` if the final rename fails.
pub fn apply_downloaded_exe(
    exe_path: &Path,
    bytes: &[u8],
    expected_sha256: &str,
) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("downloaded binary is empty".to_string());
    }
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(format!(
            "sha256 mismatch: expected {expected_sha256}, got {actual}"
        ));
    }

    let new_path = sibling_exe(exe_path, "new.exe");
    let old_path = sibling_exe(exe_path, "old.exe");

    std::fs::write(&new_path, bytes).map_err(|err| format!("write new exe: {err}"))?;
    let _ = std::fs::remove_file(&old_path);

    if let Err(err) = std::fs::rename(exe_path, &old_path) {
        let _ = std::fs::remove_file(&new_path);
        return Err(format!("rename running exe to old: {err}"));
    }

    if let Err(err) = std::fs::rename(&new_path, exe_path) {
        let _ = std::fs::rename(&old_path, exe_path);
        let _ = std::fs::remove_file(&new_path);
        return Err(format!("promote new exe: {err}"));
    }
    Ok(())
}

fn sibling_exe(exe_path: &Path, suffix: &str) -> PathBuf {
    let stem = exe_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Tonaria");
    exe_path.with_file_name(format!("{stem}.{suffix}"))
}

fn json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    parse_json_value_after_colon(&json[pos + needle.len()..])
}

fn parse_json_value_after_colon(rest: &str) -> Option<String> {
    let after_colon = rest.trim_start().strip_prefix(':')?.trim_start();
    let inner = after_colon.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_covers_stable_and_beta() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.0", "0.2.0-beta.1"));
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0-beta.2"));
        assert!(is_newer_version("0.2.0-beta.2", "0.2.0-beta.10"));
        assert!(is_newer_version("0.2.0-beta.10", "0.2.0"));

        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0-beta.9"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.1.0", "invalid"));
    }

    #[test]
    fn manifest_parses_valid_and_rejects_untrusted_or_bad_sha() {
        let valid_sha = "a".repeat(64);
        let json = format!(
            r#"{{
                "version": "0.2.0",
                "tag": "v0.2.0",
                "channel": "main",
                "asset": "Tonaria.exe",
                "sha256": "{valid_sha}",
                "url": "https://github.com/SolarStub/Tonaria/releases/download/v0.2.0/Tonaria.exe"
            }}"#
        );
        let m = parse_manifest(&json).expect("valid manifest");
        assert_eq!(m.version, "0.2.0");
        assert_eq!(m.sha256, valid_sha);

        // Untrusted host or legacy owner must fail.
        let evil = json.replace("SolarStub/Tonaria", "evil/Tonaria");
        assert!(parse_manifest(&evil).is_err());
        let legacy = json.replace("SolarStub/Tonaria", "potato2236/Tonaria");
        assert!(parse_manifest(&legacy).is_err());

        // Short sha256 must fail.
        let bad_sha = json.replace(&valid_sha, "1234");
        assert!(parse_manifest(&bad_sha).is_err());
    }

    #[test]
    fn extracts_latest_json_url_from_github_releases_array() {
        let api = r#"[
          {"tag_name":"v0.2.0-beta.1","assets":[
            {"browser_download_url":"https://github.com/SolarStub/Tonaria/releases/download/v0.2.0-beta.1/Tonaria.exe"},
            {"browser_download_url":"https://github.com/SolarStub/Tonaria/releases/download/v0.2.0-beta.1/latest.json"}
          ]}
        ]"#;
        assert_eq!(
            extract_latest_json_url(api).as_deref(),
            Some(
                "https://github.com/SolarStub/Tonaria/releases/download/v0.2.0-beta.1/latest.json"
            )
        );
    }

    #[test]
    fn apply_downloaded_exe_verifies_sha_and_swaps() {
        let tmp = std::env::temp_dir().join(format!("tonaria_upd_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let exe = tmp.join("Tonaria.exe");
        std::fs::write(&exe, b"old-binary").unwrap();

        let new_bytes = b"new-binary-payload";
        let good_sha = sha256_hex(new_bytes);
        let bad_sha = "0".repeat(64);

        // Wrong SHA-256 leaves the running binary untouched.
        assert!(apply_downloaded_exe(&exe, new_bytes, &bad_sha).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");

        // Matching SHA-256 swaps old -> Tonaria.old.exe and installs new.
        apply_downloaded_exe(&exe, new_bytes, &good_sha).expect("swap succeeds");
        assert_eq!(std::fs::read(&exe).unwrap(), new_bytes);
        assert_eq!(
            std::fs::read(tmp.join("Tonaria.old.exe")).unwrap(),
            b"old-binary"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn format_toast_renders_progress_and_auto_dismisses_transient_outcomes() {
        let dl = format_toast(
            &UpdateUiState::Downloading {
                version: "0.1.1-beta.2".into(),
                progress: Some(0.42),
            },
            500,
        )
        .expect("downloading toast");
        assert!(dl.text.contains("0.1.1-beta.2"));
        assert!(dl.text.contains("42%"));
        assert_eq!(dl.progress, Some(0.42));

        let inst = format_toast(
            &UpdateUiState::Installing {
                version: "0.1.1-beta.2".into(),
            },
            0,
        )
        .expect("installing toast");
        assert_eq!(inst.progress, Some(1.0));

        assert!(format_toast(&UpdateUiState::UpToDate, 1000).is_some());
        assert!(format_toast(&UpdateUiState::UpToDate, UP_TO_DATE_TOAST_MS).is_none());
        assert!(format_toast(&UpdateUiState::Error, 1000).is_some());
        assert!(format_toast(&UpdateUiState::Error, ERROR_TOAST_MS).is_none());
    }
}
