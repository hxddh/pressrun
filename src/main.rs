use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use chrono::{NaiveDate, Utc};
use clap::{Parser, Subcommand};
use notify::{RecursiveMode, Watcher};
use serde_json::json;

use pressrun::audit::build_skeptic_audit_report;
use pressrun::briefing::{
    atomic_write_if_changed, ensure_buckets_pinned, force_redraw_briefing_file,
    hydrate_pending_checked_stories, ingest_briefing_checkboxes_only, is_saved_ledger_path,
    parse_briefing_header_date, previous_date_str, prune_archive_files, reconcile_archive_edits,
    reconcile_briefing_file, reconcile_saved_bookmarks_at, reconcile_saved_bookmarks_file,
    render_briefing_markdown, render_today, SelfWriteGuard,
};
use pressrun::client::ZeliClient;
use pressrun::config::{absolutize_path, expand_tilde, AppConfig, APP_NAME, DEFAULT_LAUNCHD_LABEL};
use pressrun::daemon::{
    ensure_stdio_append_mode, fold_briefing_events, install_shutdown_signal_handlers,
    is_shutdown_requested, probe_active_daemon_pid, rotate_logs_if_needed, touches_archive,
    DaemonLock, SyncScheduler,
};
use pressrun::db::Store;
use pressrun::error::{PressrunError, Result};
use pressrun::launchd::{
    default_launch_agent_plist_path, render_launchd_plist, start_launch_agent, LaunchdSpec,
};
use pressrun::mcp::{build_recent_radar_report, serve_mcp_stdio};

#[derive(Debug, Parser)]
#[command(
    name = "pressrun",
    version,
    about = "Hacker News briefings in Markdown, plus HN field reports for coding agents",
    long_about = None,
    override_usage = "pressrun [OPTIONS] [COMMAND]",
    after_help = "Run `pressrun` without a command to sync today.md and keep responding to ticked boxes.\n\
                  More commands, documented in the README: sync, reconcile, radar, prune."
)]
struct Cli {
    /// Path to optional TOML config file
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Override SQLite data directory
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    /// Override Markdown briefings output directory
    #[arg(long, global = true)]
    briefings_dir: Option<PathBuf>,

    /// Override upstream Zeli base URL
    #[arg(long, global = true)]
    base_url: Option<String>,

    /// Override HTTP User-Agent
    #[arg(long, global = true)]
    user_agent: Option<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Sync bilingual digests, write slot-pinned today.md, and optionally watch for checkbox edits
    #[command(hide = true)]
    Sync {
        /// Sync a specific YYYY-MM-DD archive date instead of rolling latest.md
        #[arg(long, value_parser = parse_iso_date)]
        date: Option<String>,

        /// Backfill the past N UTC days of immutable bilingual digests (rate-limited)
        #[arg(long, default_value_t = 0)]
        backfill_days: u32,

        /// Also sync Show HN and HuggingFace Daily Papers radar feeds
        #[arg(long)]
        with_radar: bool,

        /// Bypass local minimum poll interval cache check
        #[arg(long)]
        force: bool,

        /// Stay running: acquire exclusive lock, watch today.md & saved.md, and refresh with backoff
        #[arg(long)]
        watch: bool,

        /// Poll interval in seconds when `--watch` is enabled (minimum 900s)
        #[arg(long, default_value_t = 3600)]
        interval_secs: u64,
    },

    /// Reconcile `[x]` checkbox edits in today.md (or `--file`) once and hydrate checked stories
    #[command(hide = true)]
    Reconcile {
        /// Optional target Markdown file to reconcile (defaults to `today.md`)
        #[arg(long)]
        file: Option<PathBuf>,

        /// Optional date override (auto-detected from the file's H1 `(YYYY-MM-DD)` header by default)
        #[arg(long, value_parser = parse_iso_date)]
        date: Option<String>,
    },

    /// See what HN commenters said about a library or service
    Audit {
        /// Name, domain, repo slug or CVE; add a word when the name is ambiguous (`"uv python"`)
        subject: String,

        /// Lookback window in days
        #[arg(long, default_value_t = 180)]
        days: u32,

        /// Do not search HN comments online (local archive and cached searches only)
        #[arg(long)]
        offline: bool,
    },

    /// Query recent Show HN / ratioed threads / HuggingFace daily papers (mirrors `hn_recent_radar`)
    #[command(hide = true)]
    Radar {
        /// Optional topic filter
        #[arg(long)]
        topic: Option<String>,

        /// Filter category: all, show, papers, or ratioed
        #[arg(long, default_value = "all")]
        kind: String,

        /// Lookback window in days
        #[arg(long, default_value_t = 14)]
        days: u32,

        /// Disable the on-demand radar / `latest.md` refresh (query the local SQLite archive only)
        #[arg(long)]
        offline: bool,
    },

    /// Check that pressrun is running and what it has archived
    #[command(visible_alias = "doctor")]
    Status {
        /// Output machine-readable JSON diagnostics
        #[arg(long)]
        json: bool,
    },

    /// Prune cold unbookmarked stories, papers, and stale Algolia cache older than `--keep-days`
    #[command(hide = true)]
    Prune {
        /// Retain at least the past N days of unbookmarked archives (minimum 7 days; bookmarked items are kept forever)
        #[arg(long, default_value_t = 90)]
        keep_days: u32,
    },

    /// Serve the two MCP tools to a coding agent over stdio
    Mcp {
        /// Never touch the network inside MCP tools (local archive and cached searches only)
        #[arg(long)]
        offline: bool,
    },

    /// Keep pressrun running in the background on macOS (`launchd`)
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
}

impl Commands {
    /// What a bare `pressrun` does: `sync --watch`.
    fn everyday() -> Self {
        Self::Sync {
            date: None,
            backfill_days: 0,
            with_radar: false,
            force: false,
            watch: true,
            interval_secs: 3600,
        }
    }
}

#[derive(Debug, Subcommand)]
enum ServiceAction {
    /// Print a ready-to-load macOS LaunchAgent `.plist` to stdout
    PrintPlist {
        /// Reverse-DNS launchd label
        #[arg(long, default_value = DEFAULT_LAUNCHD_LABEL)]
        label: String,

        /// Explicit binary path (defaults to current executable path)
        #[arg(long)]
        bin_path: Option<PathBuf>,

        /// Poll interval in seconds (minimum 900s)
        #[arg(long, default_value_t = 3600)]
        interval_secs: u64,

        /// Enable `--with-radar` in the background daemon
        #[arg(long, default_value_t = true)]
        with_radar: bool,
    },

    /// Write the LaunchAgent `.plist` and (re)start it; with `--output`, only write the file
    InstallLaunchd {
        /// Reverse-DNS launchd label
        #[arg(long, default_value = DEFAULT_LAUNCHD_LABEL)]
        label: String,

        /// Explicit binary path (defaults to current executable path)
        #[arg(long)]
        bin_path: Option<PathBuf>,

        /// Custom output `.plist` destination path
        #[arg(long)]
        output: Option<PathBuf>,

        /// Poll interval in seconds (minimum 900s)
        #[arg(long, default_value_t = 3600)]
        interval_secs: u64,

        /// Enable `--with-radar` in the background daemon
        #[arg(long, default_value_t = true)]
        with_radar: bool,
    },
}

/// Accepts only a real calendar date in canonical `YYYY-MM-DD` form.
fn parse_iso_date(raw: &str) -> std::result::Result<String, String> {
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .map(|d| d.format("%Y-%m-%d").to_string())
        .filter(|canonical| canonical == raw)
        .ok_or_else(|| "expected a calendar date as YYYY-MM-DD".to_string())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("{APP_NAME} error: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let cfg_file_opt = cli.config.as_deref().map(expand_tilde);
    let mut cfg = AppConfig::load(cfg_file_opt.as_deref())?;

    if let Some(d) = cli.data_dir {
        cfg.data_dir = expand_tilde(&d);
    }
    if let Some(b) = cli.briefings_dir {
        cfg.briefings_dir = expand_tilde(&b);
    }
    if let Some(u) = cli.base_url {
        cfg.base_url = u.trim_end_matches('/').to_string();
    }
    if let Some(ua) = cli.user_agent {
        cfg.user_agent = ua;
    }
    cfg.validate_user_agent()?;

    let command = match cli.command {
        Some(Commands::Service { action }) => {
            return handle_service_command(action, &cfg, cfg_file_opt);
        }
        Some(command) => command,
        None => {
            if probe_active_daemon_pid(&cfg.daemon_lock_path()).is_some() {
                eprintln!(
                    "[{APP_NAME}] already running; open {}",
                    cfg.today_md_path().display()
                );
                return Ok(());
            }
            Commands::everyday()
        }
    };

    let mut store = Store::open(&cfg.db_path())?;

    match command {
        Commands::Sync {
            date,
            backfill_days,
            with_radar,
            force,
            watch,
            interval_secs,
        } => {
            if watch || backfill_days > 0 {
                install_shutdown_signal_handlers();
            }
            let _daemon_lock = if watch {
                ensure_stdio_append_mode();
                let _ = rotate_logs_if_needed(&cfg.default_log_dir(), cfg.max_log_bytes);
                Some(DaemonLock::acquire(&cfg.daemon_lock_path())?)
            } else {
                None
            };

            let client = ZeliClient::new(&cfg)?;
            let mut guard = SelfWriteGuard::new();

            if backfill_days > 0 {
                run_backfill(&store, &client, &cfg, backfill_days, force, &mut guard)?;
                if is_shutdown_requested() {
                    store.checkpoint_wal();
                    eprintln!("[{APP_NAME}] shutdown signal received during backfill; WAL checkpointed cleanly");
                    return Ok(());
                }
            }

            if watch {
                run_watch_loop(
                    &mut store,
                    &client,
                    &cfg,
                    date.as_deref(),
                    with_radar,
                    force,
                    interval_secs.max(900),
                    &mut guard,
                )?;
            } else {
                let active_date = sync_and_render_once(
                    &mut store,
                    &client,
                    &cfg,
                    date.as_deref(),
                    with_radar,
                    force,
                    &mut guard,
                )?;
                let written = if is_earlier_edition(date.as_deref()) {
                    cfg.archive_md_path(&active_date)
                } else {
                    cfg.today_md_path()
                };
                eprintln!("[{APP_NAME}] synced {active_date} -> {}", written.display());
            }
        }
        Commands::Reconcile { file, date } => {
            let client = ZeliClient::new(&cfg)?;
            let mut guard = SelfWriteGuard::new();
            let target_path = file
                .map(|f| expand_tilde(&f))
                .unwrap_or_else(|| cfg.today_md_path());

            if is_saved_ledger_path(&target_path) {
                // Bookmark ledger: sync bookmarks only (never render a briefing into it), then redraw
                // today.md so stale `★ 已入收藏夹` badges disappear immediately.
                let changed =
                    reconcile_saved_bookmarks_at(&store, &target_path, &cfg.base_url, &mut guard)?;
                if changed {
                    let today_path = cfg.today_md_path();
                    let today_d = fs::read_to_string(&today_path)
                        .ok()
                        .and_then(|s| parse_briefing_header_date(&s))
                        .or_else(|| store.latest_digest_story_date().ok().flatten())
                        .unwrap_or_else(|| Utc::now().format("%Y-%m-%d").to_string());
                    force_redraw_briefing_file(
                        &store,
                        None,
                        &cfg,
                        &today_d,
                        &today_path,
                        &mut guard,
                    )?;
                }
                eprintln!(
                    "[{APP_NAME}] reconciled bookmarks from {}",
                    target_path.display()
                );
                return Ok(());
            }

            let fallback_d = match date {
                Some(explicit) => explicit,
                None => fs::read_to_string(&target_path)
                    .ok()
                    .and_then(|s| parse_briefing_header_date(&s))
                    .or_else(|| store.latest_digest_story_date().ok().flatten())
                    .unwrap_or_else(|| Utc::now().format("%Y-%m-%d").to_string()),
            };
            let hydrated = reconcile_briefing_file(
                &store,
                Some(&client),
                &cfg,
                &fallback_d,
                &target_path,
                &mut guard,
            )?;
            let _ = reconcile_saved_bookmarks_file(&store, &cfg, &mut guard);
            eprintln!(
                "[{APP_NAME}] reconciled {} & saved.md (hydrated {hydrated} stories)",
                target_path.display()
            );
        }
        Commands::Audit {
            subject,
            days,
            offline,
        } => {
            let client = if offline {
                None
            } else {
                Some(ZeliClient::new(&cfg)?)
            };
            let report = build_skeptic_audit_report(&store, client.as_ref(), &cfg, &subject, days)?;
            println!("{report}");
        }
        Commands::Radar {
            topic,
            kind,
            days,
            offline,
        } => {
            let client = if offline {
                None
            } else {
                Some(ZeliClient::new(&cfg)?)
            };
            let report = build_recent_radar_report(
                &store,
                client.as_ref(),
                &cfg,
                topic.as_deref(),
                &kind,
                days,
                cfg.sync_timeout_ms,
            )?;
            println!("{report}");
        }
        Commands::Status { json: as_json } => {
            print_status_report(&store, &cfg, as_json)?;
        }
        Commands::Prune { keep_days } => {
            let stats = store.prune_old_records(keep_days, Utc::now().timestamp())?;
            let archive_files_deleted = prune_archive_files(
                &store,
                &cfg.briefings_dir.join("archive"),
                keep_days,
                Utc::now().date_naive(),
            )?;
            println!(
                "[{APP_NAME} prune] kept last {} days (plus all bookmarked items): deleted {} stories, {} digest flags, {} papers, {} stale Algolia cache entries, {} archive/*.md files",
                keep_days.max(7),
                stats.stories_deleted,
                stats.digests_deleted,
                stats.papers_deleted,
                stats.algolia_cache_deleted,
                archive_files_deleted
            );
        }
        Commands::Mcp { offline } => {
            let client = if offline {
                None
            } else {
                Some(ZeliClient::new(&cfg)?)
            };
            let stdin = io::stdin();
            let stdout = io::stdout();
            serve_mcp_stdio(stdin.lock(), stdout.lock(), &store, client.as_ref(), &cfg)?;
        }
        Commands::Service { .. } => unreachable!(),
    }

    Ok(())
}

fn print_status_report(store: &Store, cfg: &AppConfig, as_json: bool) -> Result<()> {
    let diag = store.collect_diagnostics()?;
    let daemon_state = probe_active_daemon_pid(&cfg.daemon_lock_path());
    let db_bytes = fs::metadata(cfg.db_path()).map(|m| m.len()).unwrap_or(0);
    let today_exists = cfg.today_md_path().exists();
    let saved_exists = cfg.saved_md_path().exists();
    let archive_count = count_files_with_ext(&cfg.briefings_dir.join("archive"), "md");
    let log_dir = cfg.default_log_dir();
    let log_bytes = dir_total_bytes(&log_dir);
    let now_ts = Utc::now().timestamp();
    let waiting = store.count_waiting_stories()?;

    if as_json {
        let payload = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "daemon_running": daemon_state.is_some(),
            "daemon_pid": daemon_state.flatten(),
            "db_path": cfg.db_path(),
            "db_bytes": db_bytes,
            "today_md_path": cfg.today_md_path(),
            "today_md_exists": today_exists,
            "saved_md_path": cfg.saved_md_path(),
            "saved_md_exists": saved_exists,
            "archive_files_count": archive_count,
            "log_dir": log_dir,
            "log_bytes": log_bytes,
            "max_log_bytes": cfg.max_log_bytes,
            "waiting_stories": waiting,
            "store": diag,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    let running = match daemon_state {
        Some(Some(pid)) => format!("yes (PID {pid})"),
        Some(None) => "yes".to_string(),
        None => "no; run `pressrun` to start it".to_string(),
    };
    let last_sync = diag
        .endpoints
        .iter()
        .filter(|ep| ep.last_digest_date.is_some())
        .max_by_key(|ep| ep.last_fetched_at)
        .map_or("never".to_string(), |ep| {
            format!(
                "{} (edition {})",
                format_age(now_ts - ep.last_fetched_at),
                ep.last_digest_date.as_deref().unwrap_or_default()
            )
        });
    let file = |path: PathBuf, exists: bool| {
        let note = if exists { "" } else { " (not written yet)" };
        format!("{}{note}", path.display())
    };
    let size = |bytes: u64| format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0));

    println!("pressrun v{}\n", env!("CARGO_PKG_VERSION"));
    println!("Running:    {running}");
    println!("Last sync:  {last_sync}");
    println!("Today:      {}", file(cfg.today_md_path(), today_exists));
    println!(
        "Saved:      {}, {} stories",
        file(cfg.saved_md_path(), saved_exists),
        diag.bookmarked_stories
    );
    println!("Waiting:    {waiting} ticked stories without a translation yet");
    println!(
        "Archive:    {archive_count} files, {} stories, {} .. {}",
        diag.total_stories,
        diag.oldest_story_date.as_deref().unwrap_or("none"),
        diag.latest_story_date.as_deref().unwrap_or("none")
    );
    println!(
        "Database:   {} ({})",
        cfg.db_path().display(),
        size(db_bytes)
    );
    println!("Logs:       {} ({})", log_dir.display(), size(log_bytes));
    Ok(())
}

fn format_age(secs: i64) -> String {
    match secs.max(0) / 60 {
        0 => "just now".to_string(),
        m @ 1..=119 => format!("{m} min ago"),
        m @ 120..=2879 => format!("{} h ago", m / 60),
        m => format!("{} days ago", m / 1440),
    }
}

fn count_files_with_ext(dir: &Path, ext: &str) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some(ext))
        .count()
}

fn dir_total_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

fn handle_service_command(
    action: ServiceAction,
    cfg: &AppConfig,
    config_path: Option<PathBuf>,
) -> Result<()> {
    match action {
        ServiceAction::PrintPlist {
            label,
            bin_path,
            interval_secs,
            with_radar,
        } => {
            let resolved_bin = match bin_path {
                Some(p) => absolutize_path(&p),
                None => std::env::current_exe()?,
            };
            let spec = LaunchdSpec {
                label,
                bin_path: resolved_bin,
                data_dir: absolutize_path(&cfg.data_dir),
                briefings_dir: absolutize_path(&cfg.briefings_dir),
                log_dir: absolutize_path(&cfg.default_log_dir()),
                config_path: config_path.as_deref().map(absolutize_path),
                interval_secs,
                with_radar,
            };
            print!("{}", render_launchd_plist(&spec));
        }
        ServiceAction::InstallLaunchd {
            label,
            bin_path,
            output,
            interval_secs,
            with_radar,
        } => {
            let resolved_bin = match bin_path {
                Some(p) => absolutize_path(&p),
                None => std::env::current_exe()?,
            };
            let data_dir = absolutize_path(&cfg.data_dir);
            let briefings_dir = absolutize_path(&cfg.briefings_dir);
            let log_dir = absolutize_path(&cfg.default_log_dir());
            fs::create_dir_all(&data_dir)?;
            fs::create_dir_all(&briefings_dir)?;
            fs::create_dir_all(&log_dir)?;

            let only_write = output.is_some() || !cfg!(target_os = "macos");
            let dest = output
                .map(|o| absolutize_path(&o))
                .unwrap_or_else(|| default_launch_agent_plist_path(&label));
            let spec = LaunchdSpec {
                label: label.clone(),
                bin_path: resolved_bin,
                data_dir,
                briefings_dir,
                log_dir,
                config_path: config_path.as_deref().map(absolutize_path),
                interval_secs,
                with_radar,
            };
            let plist_xml = render_launchd_plist(&spec);
            let mut guard = SelfWriteGuard::new();
            atomic_write_if_changed(&dest, &plist_xml, &mut guard)?;

            eprintln!("[{APP_NAME}] wrote LaunchAgent plist to {}", dest.display());
            if only_write {
                eprintln!("Start it on macOS:");
                eprintln!("  launchctl bootstrap gui/$(id -u) \"{}\"", dest.display());
            } else {
                start_launch_agent(&label, &dest, Duration::from_millis(500), |args| {
                    std::process::Command::new("launchctl").args(args).output()
                })?;
                eprintln!(
                    "[{APP_NAME}] running in the background; open {}",
                    cfg.today_md_path().display()
                );
            }
            eprintln!("Stop it:");
            eprintln!("  launchctl bootout gui/$(id -u) \"{}\"", dest.display());
        }
    }
    Ok(())
}

/// Backfills the past `days` UTC dates of immutable bilingual digests into SQLite and `archive/*.md`.
///
/// - Dates already sealed locally (`immutable` for both locales) skip the network AND the polite
///   `backfill_delay_ms` pause.
/// - Existing `archive/*.md` checkbox edits are ingested before the file is re-rendered.
/// - A pending `SIGTERM` / `SIGINT` stops the loop between (or in the middle of) requests without
///   reporting the interruption as an error.
fn run_backfill(
    store: &Store,
    client: &ZeliClient,
    cfg: &AppConfig,
    days: u32,
    force: bool,
    guard: &mut SelfWriteGuard,
) -> Result<()> {
    let today = Utc::now().date_naive();
    for offset in 1..=days {
        if is_shutdown_requested() {
            break;
        }
        let d = (today - chrono::Duration::days(i64::from(offset)))
            .format("%Y-%m-%d")
            .to_string();
        let cached = !force
            && store.is_immutable_digest_synced(&d, "en")?
            && store.is_immutable_digest_synced(&d, "zh")?;
        if !cached {
            if let Err(e) = client.sync_day(store, cfg, Some(&d), force) {
                if is_shutdown_requested() {
                    break;
                }
                return Err(e);
            }
        }
        let archive_path = cfg.archive_md_path(&d);
        // Preserve `[x]` / `[ ]` edits made directly in the archive file before re-rendering it.
        let _ = ingest_briefing_checkboxes_only(store, None, cfg, &archive_path, guard)?;
        let stories = ensure_buckets_pinned(store, &d, &cfg.triage)?;
        if !stories.is_empty() {
            let md = render_briefing_markdown(&d, &stories, &cfg.triage, &cfg.base_url);
            atomic_write_if_changed(&archive_path, &md, guard)?;
        }
        if !cached && cfg.backfill_delay_ms > 0 && offset < days && !is_shutdown_requested() {
            thread::sleep(Duration::from_millis(cfg.backfill_delay_ms));
        }
    }
    Ok(())
}

fn sync_and_render_once(
    store: &mut Store,
    client: &ZeliClient,
    cfg: &AppConfig,
    target_date: Option<&str>,
    with_radar: bool,
    force: bool,
    guard: &mut SelfWriteGuard,
) -> Result<String> {
    let today_path = cfg.today_md_path();
    let before_sync = fs::read_to_string(&today_path).ok();
    let _ = ingest_briefing_checkboxes_only(store, Some(client), cfg, &today_path, guard)?;
    if let Err(e) = reconcile_archive_edits(store, Some(client), cfg, guard) {
        eprintln!("[{APP_NAME}] archive reconcile warning: {e}");
    }

    // Close finished days first, so their stories are archived under their own date before the
    // rolling 24-hour `latest.md` could claim them for today.
    if target_date.is_none() {
        let mut write_error = None;
        for date in client.settle_recent_days(store, cfg)? {
            if let Err(e) = write_archive_file(store, cfg, &date, guard) {
                // Fetch the day again next time; otherwise its file would stay missing for good.
                store.forget_digest_sync(&date)?;
                write_error.get_or_insert(e);
            }
        }
        if let Some(e) = write_error {
            return Err(e);
        }
    }
    let resolved_date = client.sync_day(store, cfg, target_date, force)?;
    if with_radar {
        client.sync_radar_feeds(store, cfg, force)?;
    }

    // Automatically backfill any previously checked `[x]` stories whose Zeli comments just finished generating!
    for date in hydrate_pending_checked_stories(store, client, cfg)? {
        // Earlier editions are not redrawn below. A file the user removed stays removed.
        if cfg.archive_md_path(&date).exists() {
            if let Err(e) = write_archive_file(store, cfg, &date, guard) {
                eprintln!("[{APP_NAME}] archive update warning for {date}: {e}");
            }
        }
    }

    let stories = ensure_buckets_pinned(store, &resolved_date, &cfg.triage)?;

    if stories.is_empty() && target_date.is_some() {
        return Err(PressrunError::Http(format!(
            "no digest available for {resolved_date}; today.md left unchanged"
        )));
    }

    if stories.len() < cfg.morning_min_stories {
        if let Some(prev_d) = previous_date_str(&resolved_date) {
            if store.list_stories_for_date(&prev_d)?.is_empty() {
                if let Err(e) = client.sync_day(store, cfg, Some(&prev_d), false) {
                    eprintln!("[{APP_NAME}] carryover sync warning for {prev_d}: {e}");
                }
            }
        }
    }

    // All network work is done: pick up boxes the user ticked while it ran, then render.
    if fs::read_to_string(&today_path).ok() != before_sync {
        let _ = ingest_briefing_checkboxes_only(store, Some(client), cfg, &today_path, guard)?;
    }
    let _ = reconcile_saved_bookmarks_file(store, cfg, guard);
    let stories = ensure_buckets_pinned(store, &resolved_date, &cfg.triage)?;
    // `--date` fetches an earlier edition into the archive; today.md stays today's.
    if !is_earlier_edition(target_date) {
        let today_md = render_today(store, cfg, &resolved_date, &stories)?;
        atomic_write_if_changed(&today_path, &today_md, guard)?;
    }

    write_archive_file(store, cfg, &resolved_date, guard)?;
    Ok(resolved_date)
}

fn is_earlier_edition(target_date: Option<&str>) -> bool {
    target_date.is_some_and(|d| d < Utc::now().format("%Y-%m-%d").to_string().as_str())
}

fn write_archive_file(
    store: &Store,
    cfg: &AppConfig,
    date: &str,
    guard: &mut SelfWriteGuard,
) -> Result<()> {
    let path = cfg.archive_md_path(date);
    // Keep boxes ticked while the network was busy.
    let _ = ingest_briefing_checkboxes_only(store, None, cfg, &path, guard)?;
    let stories = ensure_buckets_pinned(store, date, &cfg.triage)?;
    if !stories.is_empty() {
        let md = render_briefing_markdown(date, &stories, &cfg.triage, &cfg.base_url);
        atomic_write_if_changed(&path, &md, guard)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_watch_loop(
    store: &mut Store,
    client: &ZeliClient,
    cfg: &AppConfig,
    initial_date: Option<&str>,
    with_radar: bool,
    initial_force: bool,
    interval_secs: u64,
    guard: &mut SelfWriteGuard,
) -> Result<()> {
    fs::create_dir_all(&cfg.briefings_dir).map_err(PressrunError::at(&cfg.briefings_dir))?;

    // Watch before the first sync: today.md can be ticked as soon as that sync has written it.
    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    })
    .map_err(|e| PressrunError::Io(io::Error::other(e.to_string())))?;

    let archive_dir = cfg.briefings_dir.join("archive");
    fs::create_dir_all(&archive_dir)?;
    for dir in [&cfg.briefings_dir, &archive_dir] {
        watcher
            .watch(dir, RecursiveMode::NonRecursive)
            .map_err(|e| PressrunError::Io(io::Error::other(e.to_string())))?;
    }

    let now_wall = Utc::now().timestamp();
    let mut scheduler = SyncScheduler::new(interval_secs, now_wall);
    let mut active_date = store
        .latest_digest_story_date()?
        .unwrap_or_else(|| Utc::now().format("%Y-%m-%d").to_string());

    match sync_and_render_once(
        store,
        client,
        cfg,
        initial_date,
        with_radar,
        initial_force,
        guard,
    ) {
        Ok(d) => {
            let cur_utc = Utc::now().format("%Y-%m-%d").to_string();
            active_date = d.clone();
            scheduler.record_sync_for_day(Utc::now().timestamp(), &cur_utc, &d);
            eprintln!(
                "[{APP_NAME}] synced {active_date} -> {}",
                cfg.today_md_path().display()
            );
        }
        Err(e) => {
            let retry_in = scheduler.record_failure(Utc::now().timestamp());
            if !is_shutdown_requested() {
                eprintln!(
                    "[{APP_NAME} watch] initial sync deferred ({e}); retrying in {retry_in}s"
                );
            }
        }
    }

    let today_path = cfg.today_md_path();
    let saved_path = cfg.saved_md_path();
    let mut invited = false;

    loop {
        if !invited && today_path.exists() {
            invited = true;
            eprintln!(
                "[{APP_NAME} watch] tick a box in {} and save; Ctrl-C stops",
                today_path.display()
            );
        }
        if is_shutdown_requested() {
            store.checkpoint_wal();
            eprintln!("[{APP_NAME} watch] shutdown signal received; WAL checkpointed cleanly");
            break;
        }

        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Ok(event)) => {
                if touches_archive(&event)
                    || fold_briefing_events([&event], &today_path, &saved_path) != (false, false)
                {
                    // Debounce, but classify every queued event: a `saved.md` edit right behind a
                    // `today.md` event must not be drained away unseen.
                    thread::sleep(Duration::from_millis(60));
                    let mut batch = vec![event];
                    while let Ok(res) = rx.try_recv() {
                        batch.extend(res.ok());
                    }
                    let (_, touched_saved) = fold_briefing_events(&batch, &today_path, &saved_path);
                    let mut bookmarks_changed = false;
                    if touched_saved {
                        match reconcile_saved_bookmarks_file(store, cfg, guard) {
                            Ok(changed) => bookmarks_changed = changed,
                            Err(e) => {
                                eprintln!("[{APP_NAME} watch] saved.md reconcile warning: {e}")
                            }
                        }
                    }
                    if batch.iter().any(touches_archive) {
                        match reconcile_archive_edits(store, Some(client), cfg, guard) {
                            // The same story may be in today.md's carryover.
                            Ok(edited) => bookmarks_changed |= edited > 0,
                            Err(e) => {
                                eprintln!("[{APP_NAME} watch] archive reconcile warning: {e}")
                            }
                        }
                    }
                    // After a bookmark edit today.md is usually byte-identical to our own last write,
                    // so bypass the self-write hash guard to drop stale `★ 已入收藏夹` badges at once.
                    let res = if bookmarks_changed {
                        force_redraw_briefing_file(
                            store,
                            Some(client),
                            cfg,
                            &active_date,
                            &today_path,
                            guard,
                        )
                    } else {
                        reconcile_briefing_file(
                            store,
                            Some(client),
                            cfg,
                            &active_date,
                            &today_path,
                            guard,
                        )
                    };
                    if let Err(e) = res {
                        eprintln!("[{APP_NAME} watch] today.md reconcile warning: {e}");
                    }
                }
            }
            Ok(Err(e)) => eprintln!("[{APP_NAME} watch] notify warning: {e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if is_shutdown_requested() {
            store.checkpoint_wal();
            eprintln!("[{APP_NAME} watch] shutdown signal received; WAL checkpointed cleanly");
            break;
        }

        let now_ts = Utc::now().timestamp();
        let current_utc_day = Utc::now().format("%Y-%m-%d").to_string();

        if scheduler.should_sync(now_ts, initial_date, &current_utc_day, &active_date) {
            let _ = rotate_logs_if_needed(&cfg.default_log_dir(), cfg.max_log_bytes);
            match sync_and_render_once(store, client, cfg, initial_date, with_radar, false, guard) {
                Ok(d) => {
                    active_date = d.clone();
                    scheduler.record_sync_for_day(Utc::now().timestamp(), &current_utc_day, &d);
                }
                Err(_) if is_shutdown_requested() => {
                    // Interrupted by SIGTERM/SIGINT: the loop head checkpoints WAL and exits quietly.
                    continue;
                }
                Err(e) => {
                    let retry_in = scheduler.record_failure(Utc::now().timestamp());
                    eprintln!(
                        "[{APP_NAME} watch] sync error (attempt #{}): {e}; retrying in {retry_in}s",
                        scheduler.consecutive_failures()
                    );
                }
            }
        }
    }
    Ok(())
}
