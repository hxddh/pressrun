use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::thread;
use std::time::Duration;

use crate::config::default_home_dir;
use crate::error::{PressrunError, Result};

#[derive(Debug, Clone)]
pub struct LaunchdSpec {
    pub label: String,
    pub bin_path: PathBuf,
    pub data_dir: PathBuf,
    pub briefings_dir: PathBuf,
    pub log_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub interval_secs: u64,
    pub with_radar: bool,
}

pub fn default_launch_agent_plist_path(label: &str) -> PathBuf {
    default_home_dir()
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{label}.plist"))
}

/// Renders a valid Apple Property List 1.0 XML LaunchAgent definition with fully resolved paths,
/// explicit `EnvironmentVariables.HOME`, Efficiency-core `Background` scheduling, `LowPriorityIO`,
/// and crash-loop `ThrottleInterval` protection.
pub fn render_launchd_plist(spec: &LaunchdSpec) -> String {
    let mut args: Vec<String> = vec![
        spec.bin_path.to_string_lossy().to_string(),
        "--data-dir".into(),
        spec.data_dir.to_string_lossy().to_string(),
        "--briefings-dir".into(),
        spec.briefings_dir.to_string_lossy().to_string(),
    ];
    if let Some(ref cfg_path) = spec.config_path {
        args.push("--config".into());
        args.push(cfg_path.to_string_lossy().to_string());
    }
    args.push("sync".into());
    if spec.with_radar {
        args.push("--with-radar".into());
    }
    args.push("--watch".into());
    args.push("--interval-secs".into());
    args.push(spec.interval_secs.max(900).to_string());

    let args_xml = args
        .iter()
        .map(|a| format!("        <string>{}</string>", xml_escape(a)))
        .collect::<Vec<_>>()
        .join("\n");

    let stdout_log = spec.log_dir.join("pressrun.out.log");
    let stderr_log = spec.log_dir.join("pressrun.err.log");
    let work_dir = spec
        .briefings_dir
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"));
    let home_dir = default_home_dir();

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args_xml}
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>HOME</key>
        <string>{home_dir}</string>
    </dict>
    <key>WorkingDirectory</key>
    <string>{work_dir}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>30</integer>
    <key>ProcessType</key>
    <string>Background</string>
    <key>LowPriorityIO</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{stdout_log}</string>
    <key>StandardErrorPath</key>
    <string>{stderr_log}</string>
</dict>
</plist>
"#,
        label = xml_escape(&spec.label),
        args_xml = args_xml,
        home_dir = xml_escape(&home_dir.to_string_lossy()),
        work_dir = xml_escape(&work_dir.to_string_lossy()),
        stdout_log = xml_escape(&stdout_log.to_string_lossy()),
        stderr_log = xml_escape(&stderr_log.to_string_lossy()),
    )
}

/// Loads the LaunchAgent, replacing a loaded one with the same label. `launchctl` runs the command.
///
/// `bootout` returns before the old daemon is gone, and `bootstrap` fails until then, so it is
/// retried. `RunAtLoad` starts the daemon.
pub fn start_launch_agent(
    label: &str,
    plist_path: &Path,
    pause: Duration,
    mut launchctl: impl FnMut(&[&str]) -> io::Result<Output>,
) -> Result<()> {
    const ATTEMPTS: u32 = 20;
    let domain = format!("gui/{}", unsafe { libc::getuid() });
    let plist = plist_path.to_string_lossy();
    // Fails when the agent is not loaded yet, which is fine.
    launchctl(&["bootout", &format!("{domain}/{label}")])?;
    let mut reason = String::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            thread::sleep(pause);
        }
        let out = launchctl(&["bootstrap", &domain, &plist])?;
        if out.status.success() {
            return Ok(());
        }
        reason = String::from_utf8_lossy(&out.stderr).trim().to_string();
    }
    Err(PressrunError::Config(format!(
        "wrote {plist}, but launchctl could not start it: {reason}"
    )))
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}
