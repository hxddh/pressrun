use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{PressrunError, Result};

pub const APP_NAME: &str = "pressrun";
pub const DEFAULT_BASE_URL: &str = "https://zeli.app";
pub const DEFAULT_ALGOLIA_URL: &str = "https://hn.algolia.com";
pub const DEFAULT_USER_AGENT: &str = "pressrun/1.2.2 (+https://zeli.app/docs)";
pub const DEFAULT_LAUNCHD_LABEL: &str = "local.pressrun.daemon";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TriageRules {
    pub focus_keywords: Vec<String>,
    pub focus_domains: Vec<String>,
    pub fold_keywords: Vec<String>,
    pub controversy_ratio_threshold: f64,
    pub controversy_min_comments: i64,
}

impl Default for TriageRules {
    fn default() -> Self {
        Self {
            focus_keywords: vec![
                "rust".into(),
                "golang".into(),
                "zig".into(),
                "s3".into(),
                "object storage".into(),
                "sqlite".into(),
                "postgres".into(),
                "linux".into(),
                "kernel".into(),
                "ebpf".into(),
                "wasm".into(),
                "agent".into(),
                "mcp".into(),
                "compiler".into(),
                "filesystem".into(),
                "self-hosting".into(),
                "自托管".into(),
                "内核".into(),
                "编译器".into(),
                "存储".into(),
            ],
            focus_domains: vec![
                "github.com".into(),
                "arxiv.org".into(),
                "openwall.com".into(),
                "lwn.net".into(),
            ],
            fold_keywords: vec![
                "happy thanksgiving".into(),
                "thanksgiving 快乐".into(),
                "merry christmas".into(),
            ],
            controversy_ratio_threshold: 0.60,
            controversy_min_comments: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub base_url: String,
    pub algolia_base_url: String,
    pub algolia_fallback: bool,
    pub include_papers_in_briefing: bool,
    pub user_agent: String,
    pub data_dir: PathBuf,
    pub briefings_dir: PathBuf,
    pub mcp_hydration_timeout_ms: u64,
    pub sync_timeout_ms: u64,
    pub mature_hours: i64,
    pub backfill_delay_ms: u64,
    pub morning_min_stories: usize,
    pub max_log_bytes: u64,
    pub triage: TriageRules,
}

/// Settings in a config file that pressrun does not have, usually typos.
fn unknown_keys(raw: &str) -> Vec<String> {
    let (Ok(given), Ok(known)) = (
        raw.parse::<toml::Table>(),
        toml::Table::try_from(AppConfig::default()),
    ) else {
        return Vec::new();
    };
    let mut unknown = Vec::new();
    for (key, value) in &given {
        match (known.get(key), value) {
            (None, _) => unknown.push(key.clone()),
            (Some(toml::Value::Table(known)), toml::Value::Table(given)) => unknown.extend(
                given
                    .keys()
                    .filter(|k| !known.contains_key(*k))
                    .map(|k| format!("{key}.{k}")),
            ),
            _ => {}
        }
    }
    unknown
}

impl Default for AppConfig {
    fn default() -> Self {
        let base_dir = default_home_dir()
            .join(".local")
            .join("share")
            .join(APP_NAME);
        let briefings_dir = default_home_dir().join("Briefings");
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            algolia_base_url: DEFAULT_ALGOLIA_URL.to_string(),
            algolia_fallback: true,
            // Pure HN morning edition by default; papers live in `radar` / MCP unless opted in.
            include_papers_in_briefing: false,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            data_dir: base_dir,
            briefings_dir,
            mcp_hydration_timeout_ms: 2_500,
            sync_timeout_ms: 15_000,
            mature_hours: 36,
            backfill_delay_ms: 650,
            morning_min_stories: 15,
            max_log_bytes: 5 * 1024 * 1024,
            triage: TriageRules::default(),
        }
    }
}

impl AppConfig {
    pub fn load(config_path: Option<&Path>) -> Result<Self> {
        let default_path = default_home_dir()
            .join(".config")
            .join(APP_NAME)
            .join("config.toml");
        let path = match config_path {
            Some(path) => Some(expand_tilde(path)),
            None => Some(default_path).filter(|p| p.exists()),
        };
        let mut cfg = match path {
            Some(path) => {
                let raw = fs::read_to_string(&path).map_err(PressrunError::at(&path))?;
                for key in unknown_keys(&raw) {
                    eprintln!(
                        "[{APP_NAME}] ignoring unknown setting `{key}` in {}",
                        path.display()
                    );
                }
                toml::from_str::<AppConfig>(&raw)
                    .map_err(|e| PressrunError::Config(format!("{}: {e}", path.display())))?
            }
            None => AppConfig::default(),
        };

        if let Ok(env_ua) = std::env::var("PRESSRUN_USER_AGENT") {
            if !env_ua.trim().is_empty() {
                cfg.user_agent = env_ua.trim().to_string();
            }
        }
        if let Ok(env_url) = std::env::var("PRESSRUN_BASE_URL") {
            if !env_url.trim().is_empty() {
                cfg.base_url = env_url.trim().trim_end_matches('/').to_string();
            }
        }
        if let Ok(env_alg) = std::env::var("PRESSRUN_ALGOLIA_URL") {
            if !env_alg.trim().is_empty() {
                cfg.algolia_base_url = env_alg.trim().trim_end_matches('/').to_string();
            }
        }
        cfg.data_dir = expand_tilde(&cfg.data_dir);
        cfg.briefings_dir = expand_tilde(&cfg.briefings_dir);
        cfg.validate_user_agent()?;
        Ok(cfg)
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("pressrun.sqlite3")
    }

    pub fn daemon_lock_path(&self) -> PathBuf {
        self.data_dir.join("pressrun.daemon.lock")
    }

    pub fn today_md_path(&self) -> PathBuf {
        self.briefings_dir.join("today.md")
    }

    pub fn saved_md_path(&self) -> PathBuf {
        self.briefings_dir.join("saved.md")
    }

    pub fn archive_md_path(&self, date: &str) -> PathBuf {
        self.briefings_dir
            .join("archive")
            .join(format!("{date}.md"))
    }

    pub fn default_log_dir(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            default_home_dir()
                .join("Library")
                .join("Logs")
                .join(APP_NAME)
        } else {
            self.data_dir.join("logs")
        }
    }

    pub fn validate_user_agent(&self) -> Result<()> {
        let ua = self.user_agent.trim();
        if ua.is_empty() {
            return Err(PressrunError::Config("User-Agent must not be empty".into()));
        }
        let looks_like_spoofed_browser = ua.starts_with("Mozilla/5.0")
            && !ua.contains("compatible;")
            && !ua.contains("Bot")
            && !ua.contains("Agent")
            && (ua.contains("Chrome/") || ua.contains("Firefox/") || ua.contains("Safari/"));
        if looks_like_spoofed_browser {
            return Err(PressrunError::Config(
                "Refusing spoofed browser User-Agent; specify an honest tool identifier such as 'pressrun/1.2.2'".into(),
            ));
        }
        Ok(())
    }
}

pub fn default_home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Expands a leading `~` / `~/` to `$HOME` (TOML values and `--flag=~/...` arguments are never
/// expanded by the shell). Any other path is returned unchanged.
pub fn expand_tilde(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if raw == "~" {
        return default_home_dir();
    }
    match raw.strip_prefix("~/") {
        Some(rest) => default_home_dir().join(rest),
        None => path.to_path_buf(),
    }
}

/// Expands `~/` and resolves relative paths against the current working directory, so values written
/// into a `launchd` plist stay valid regardless of the daemon's `WorkingDirectory`.
pub fn absolutize_path(path: &Path) -> PathBuf {
    let expanded = expand_tilde(path);
    if expanded.is_absolute() {
        return normalize_lexically(&expanded);
    }
    match std::env::current_dir() {
        Ok(cwd) => normalize_lexically(&cwd.join(expanded)),
        Err(_) => expanded,
    }
}

/// Folds `.` and `..` components without touching the filesystem (no symlink resolution), so
/// `../data` becomes a clean absolute path in the launchd plist. `..` never climbs above the root.
pub fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
