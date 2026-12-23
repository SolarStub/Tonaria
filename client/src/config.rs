//! Persistent user configuration (`%APPDATA%\Tonaria\config.toml`) and
//! invite-string codec (`tonaria://<host:port>/<ROOM>/<hex-secret>`).
//!
//! Pure logic + safe file I/O (no WinAPI); unit-tested. Machine contract
//! keys (`nick`, `server`, `room`, `secret`, `channel`) are English-only.

use std::path::{Path, PathBuf};

use tonaria_protocol::aead::{parse_secret_hex, ROOM_SECRET_LEN};
use tonaria_protocol::types::{NICK_MAX_LEN, ROOM_CODE_LEN};

use crate::net::{validate_server_addr, NetConfig};

/// Default Tonaria relay server address (DNS-only A record, UDP 9000).
pub const DEFAULT_SERVER: &str = "tonaria.fluffyboy.online:9000";

/// Invite URI scheme.
pub const INVITE_SCHEME: &str = "tonaria://";

/// Release update channel persisted in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    pub fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("beta") {
            Self::Beta
        } else {
            Self::Stable
        }
    }
}

/// User configuration stored in `%APPDATA%\Tonaria\config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub nick: String,
    pub server: String,
    pub room: String,
    pub secret: String,
    pub channel: UpdateChannel,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            nick: String::new(),
            server: DEFAULT_SERVER.to_string(),
            room: String::new(),
            secret: String::new(),
            channel: UpdateChannel::Stable,
        }
    }
}

impl AppConfig {
    /// True when nick, server, room, and secret are all present and valid.
    pub fn to_net_config(&self) -> Option<NetConfig> {
        let nick = self.nick.trim();
        if nick.is_empty() || nick.len() > NICK_MAX_LEN {
            return None;
        }
        let server = validate_server_addr(&self.server).ok()?;
        let room_upper = self.room.trim().to_ascii_uppercase();
        let room_bytes = room_upper.as_bytes();
        if room_bytes.len() != ROOM_CODE_LEN
            || !room_bytes.iter().all(|b| b.is_ascii_alphanumeric())
        {
            return None;
        }
        let mut room = [0u8; ROOM_CODE_LEN];
        room.copy_from_slice(room_bytes);
        let room_secret = parse_secret_hex(self.secret.trim()).ok()?;
        Some(NetConfig {
            server,
            room,
            nick: nick.to_string(),
            room_secret,
        })
    }

    /// Format the current room connection as a shareable `tonaria://` invite.
    pub fn invite_string(&self) -> Option<String> {
        let net = self.to_net_config()?;
        Some(format_invite(&Invite {
            server: net.server,
            room: net.room,
            secret: net.room_secret,
        }))
    }
}

/// Parsed invite payload (`tonaria://<host:port>/<ROOM>/<hex-secret>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invite {
    pub server: String,
    pub room: [u8; ROOM_CODE_LEN],
    pub secret: [u8; ROOM_SECRET_LEN],
}

/// Format an invite as `tonaria://<host:port>/<ROOM>/<hex-secret>`.
pub fn format_invite(invite: &Invite) -> String {
    let room = std::str::from_utf8(&invite.room).unwrap_or("000000");
    format!(
        "{INVITE_SCHEME}{}/{}/{}",
        invite.server,
        room.to_ascii_uppercase(),
        encode_hex(&invite.secret)
    )
}

/// Parse an invite string (`tonaria://<host:port>/<ROOM>/<hex-secret>`).
/// Returns an English machine-readable error on invalid input.
pub fn parse_invite(raw: &str) -> Result<Invite, String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix(INVITE_SCHEME)
        .ok_or_else(|| format!("invite must start with {INVITE_SCHEME}"))?;
    let mut parts = rest.split('/');
    let server_str = parts.next().ok_or("missing server address in invite")?;
    let room_str = parts.next().ok_or("missing room code in invite")?;
    let secret_str = parts.next().ok_or("missing room secret in invite")?;
    if parts.next().is_some() {
        return Err("unexpected extra path segments in invite".to_string());
    }

    let server =
        validate_server_addr(server_str).map_err(|err| format!("invalid server address: {err}"))?;

    let room_upper = room_str.to_ascii_uppercase();
    let room_bytes = room_upper.as_bytes();
    if room_bytes.len() != ROOM_CODE_LEN || !room_bytes.iter().all(|b| b.is_ascii_alphanumeric()) {
        return Err(format!(
            "room code must be {} ASCII alphanumeric characters",
            ROOM_CODE_LEN
        ));
    }
    let mut room = [0u8; ROOM_CODE_LEN];
    room.copy_from_slice(room_bytes);

    let secret = parse_secret_hex(secret_str).map_err(|err| format!("invalid secret: {err}"))?;
    Ok(Invite {
        server,
        room,
        secret,
    })
}

/// Encode 32 secret bytes as lowercase 64-character hex.
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Generate a fresh room code (6 chars, unambiguous uppercase alnum) and a
/// cryptographically secure 256-bit room secret.
pub fn generate_room_and_secret() -> Result<([u8; ROOM_CODE_LEN], [u8; ROOM_SECRET_LEN]), String> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut room_rand = [0u8; ROOM_CODE_LEN];
    let mut secret = [0u8; ROOM_SECRET_LEN];
    getrandom::getrandom(&mut room_rand).map_err(|err| format!("csprng room: {err}"))?;
    getrandom::getrandom(&mut secret).map_err(|err| format!("csprng secret: {err}"))?;
    let mut room = [0u8; ROOM_CODE_LEN];
    for (dst, &byte) in room.iter_mut().zip(room_rand.iter()) {
        *dst = ALPHABET[(byte as usize) % ALPHABET.len()];
    }
    Ok((room, secret))
}

/// Serialize `AppConfig` to flat TOML (`key = "value"`).
pub fn serialize_toml(cfg: &AppConfig) -> String {
    format!(
        "# Tonaria user configuration\n\
         nick = \"{}\"\n\
         server = \"{}\"\n\
         room = \"{}\"\n\
         secret = \"{}\"\n\
         channel = \"{}\"\n",
        escape_toml(&cfg.nick),
        escape_toml(&cfg.server),
        escape_toml(&cfg.room),
        escape_toml(&cfg.secret),
        cfg.channel.as_str(),
    )
}

/// Parse flat TOML (`key = "value"`) into `AppConfig`. Unknown keys and
/// comments are ignored; missing keys fall back to defaults.
pub fn parse_toml(raw: &str) -> AppConfig {
    let mut cfg = AppConfig::default();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, val_raw)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = unquote_toml(val_raw.trim());
        match key {
            "nick" => cfg.nick = val,
            "server" => {
                if !val.is_empty() {
                    cfg.server = val;
                }
            }
            "room" => cfg.room = val.to_ascii_uppercase(),
            "secret" => cfg.secret = val,
            "channel" => cfg.channel = UpdateChannel::parse(&val),
            _ => {}
        }
    }
    cfg
}

fn escape_toml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn unquote_toml(raw: &str) -> String {
    let inner = match raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Some(s) => s,
        None => return raw.split('#').next().unwrap_or("").trim().to_string(),
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Resolve the user config directory (`%APPDATA%\Tonaria`).
pub fn config_dir() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    if appdata.is_empty() {
        return None;
    }
    Some(PathBuf::from(appdata).join("Tonaria"))
}

/// Load config from `%APPDATA%\Tonaria\config.toml`, returning defaults when
/// absent or unreadable.
pub fn load() -> AppConfig {
    let Some(dir) = config_dir() else {
        return AppConfig::default();
    };
    load_from(&dir, "config.toml").unwrap_or_default()
}

/// Save config to `%APPDATA%\Tonaria\config.toml` with path-traversal guard.
pub fn save(cfg: &AppConfig) -> Result<(), String> {
    let dir = config_dir().ok_or("APPDATA environment variable is not set")?;
    save_to(&dir, "config.toml", cfg)
}

/// Safe config read strictly inside `base_dir` (enforces `canonicalize` +
/// `starts_with(base)`).
pub fn load_from(base_dir: &Path, file_name: &str) -> Option<AppConfig> {
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
        return None;
    }
    let canonical_base = base_dir.canonicalize().ok()?;
    let target = canonical_base.join(file_name);
    let canonical_target = target.canonicalize().ok()?;
    if !canonical_target.starts_with(&canonical_base) {
        return None;
    }
    let content = std::fs::read_to_string(canonical_target).ok()?;
    Some(parse_toml(&content))
}

/// Safe config write strictly inside `base_dir` (creates `base_dir` if needed,
/// enforces `canonicalize` + `starts_with(base)`).
pub fn save_to(base_dir: &Path, file_name: &str, cfg: &AppConfig) -> Result<(), String> {
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
        return Err("invalid config file name".to_string());
    }
    std::fs::create_dir_all(base_dir).map_err(|err| format!("create config dir: {err}"))?;
    let canonical_base = base_dir
        .canonicalize()
        .map_err(|err| format!("canonicalize config dir: {err}"))?;
    let target = canonical_base.join(file_name);
    if !target.starts_with(&canonical_base) {
        return Err("config path escapes base directory".to_string());
    }
    let content = serialize_toml(cfg);
    std::fs::write(&target, content).map_err(|err| format!("write config: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_round_trip_and_escaping() {
        let cfg = AppConfig {
            nick: "Алиса \"A\"".to_string(),
            server: "203.0.113.10:9000".to_string(),
            room: "AB12CD".to_string(),
            secret: "aa".repeat(32),
            channel: UpdateChannel::Beta,
        };
        let encoded = serialize_toml(&cfg);
        let decoded = parse_toml(&encoded);
        assert_eq!(decoded, cfg);
    }

    #[test]
    fn toml_ignores_comments_and_unknown_keys() {
        let raw = "\
            # comment\n\
            unknown = \"ignored\"\n\
            nick = \"Bob\"\n\
            room = \"ab12cd\"\n\
            channel = \"invalid\"\n";
        let cfg = parse_toml(raw);
        assert_eq!(cfg.nick, "Bob");
        assert_eq!(cfg.room, "AB12CD");
        assert_eq!(cfg.server, DEFAULT_SERVER);
        assert_eq!(cfg.channel, UpdateChannel::Stable);
    }

    #[test]
    fn invite_round_trip_and_validation() {
        let (room, secret) = generate_room_and_secret().expect("csprng");
        let invite = Invite {
            server: "tonaria.fluffyboy.online:9000".to_string(),
            room,
            secret,
        };
        let uri = format_invite(&invite);
        assert!(uri.starts_with(INVITE_SCHEME));
        let parsed = parse_invite(&format!("  {uri}  ")).expect("parses");
        assert_eq!(parsed, invite);

        // IP literal also accepted.
        let ip_invite = Invite {
            server: "198.51.100.5:9000".to_string(),
            room,
            secret,
        };
        assert_eq!(
            parse_invite(&format_invite(&ip_invite)).expect("ip parses"),
            ip_invite
        );

        // Negative cases.
        assert!(parse_invite("http://127.0.0.1:9000/ABCDEF/00").is_err());
        assert!(parse_invite("tonaria://bad-addr/ABCDEF/00").is_err());
        assert!(parse_invite("tonaria://host:0/ABCDEF/00").is_err());
        assert!(parse_invite("tonaria://bad host:9000/ABCDEF/00").is_err());
        assert!(parse_invite(&format!(
            "tonaria://127.0.0.1:9000/SHORT/{}",
            "aa".repeat(32)
        ))
        .is_err());
        assert!(parse_invite("tonaria://127.0.0.1:9000/ABCDEF/shorthex").is_err());
        assert!(parse_invite(&format!(
            "tonaria://127.0.0.1:9000/ABCDEF/{}/extra",
            "aa".repeat(32)
        ))
        .is_err());
    }

    #[test]
    fn save_to_and_load_from_reject_traversal() {
        let tmp = std::env::temp_dir().join(format!("tonaria_cfg_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let cfg = AppConfig {
            nick: "Tester".to_string(),
            server: "127.0.0.1:9000".to_string(),
            room: "XYZ789".to_string(),
            secret: "11".repeat(32),
            channel: UpdateChannel::Stable,
        };
        assert!(save_to(&tmp, "../escape.toml", &cfg).is_err());
        assert!(load_from(&tmp, "../escape.toml").is_none());

        save_to(&tmp, "config.toml", &cfg).expect("saves");
        let loaded = load_from(&tmp, "config.toml").expect("loads");
        assert_eq!(loaded, cfg);
        assert!(loaded.to_net_config().is_some());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
