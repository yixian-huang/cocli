//! Two-layer CLI compatibility check for cocli's adapted Agent Harness runtimes.
//!
//! Ported from Docket's `cli_check.py`:
//! 1. Static layer (zero-cost): verifies each runtime binary exists and that
//!    every CLI flag produced by the real driver argument builder is listed in
//!    the CLI's `--help` output.
//! 2. Smoke layer (version-cached): runs a minimal "reply OK only" turn in an
//!    isolated temporary directory whenever the CLI version changes (or when
//!    `force` is requested). Results are persisted in `<data_dir>/cli-check.json`
//!    so restarts do not re-spend tokens.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use chrono::Utc;
use cocli_api::{CliCheckEntry, CliSmokeRecord};
use cocli_driver_core::types::PermissionMode;
use cocli_driver_core::DriverEvent;
use cocli_runtime_pool::{RuntimeProbe, SystemRuntimeProbe};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use uuid::Uuid;

/// Adapted Agent Harness runtimes checked by the two-layer CLI checker.
pub const CLI_CHECK_RUNTIMES: [&str; 3] = ["claude", "codex", "grok"];

/// Prompt used for the Layer-2 real smoke turn.
pub const SMOKE_PROMPT: &str =
    "这是 cocli doctor 对 CLI 的自检。只回复 OK，不要读写任何文件，不要调用任何工具。";

const STATIC_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_SMOKE_TIMEOUT: Duration = Duration::from_secs(120);

/// Options controlling one two-layer CLI check run.
#[derive(Clone, Debug)]
pub struct CliCheckOptions {
    /// Runtimes to check (defaults to `claude`, `codex`, `grok`).
    pub runtimes: Vec<String>,
    /// Optional binary overrides keyed by runtime name (for catalog / tests).
    pub binaries: BTreeMap<String, PathBuf>,
    /// Path to the persistent smoke cache JSON (`<data_dir>/cli-check.json`).
    pub record_path: PathBuf,
    /// Re-run the Layer-2 smoke turn even when the cached version matches.
    pub force: bool,
    /// Whether to execute Layer-2 smoke checks when needed (`false` = static only).
    pub run_smoke: bool,
    /// Timeout for each Layer-2 smoke turn.
    pub smoke_timeout: Duration,
}

impl CliCheckOptions {
    pub fn new(record_path: PathBuf) -> Self {
        Self {
            runtimes: CLI_CHECK_RUNTIMES.iter().map(|s| (*s).to_owned()).collect(),
            binaries: BTreeMap::new(),
            record_path,
            force: false,
            run_smoke: true,
            smoke_timeout: DEFAULT_SMOKE_TIMEOUT,
        }
    }
}

struct TempCheckDir {
    path: PathBuf,
}

impl TempCheckDir {
    fn create(prefix: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempCheckDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Extract command + subcommands before the first flag and append `--help`.
pub fn help_command(argv: &[String]) -> Vec<String> {
    let mut head = Vec::new();
    for token in argv {
        if token.starts_with('-') {
            break;
        }
        head.push(token.clone());
    }
    head.push("--help".to_owned());
    head
}

/// Collect unique `-*` / `--*` flag tokens from `argv[1..]`, stripping `=value`.
pub fn used_flags(argv: &[String]) -> Vec<String> {
    let mut flags = Vec::new();
    for token in argv.iter().skip(1) {
        if token.starts_with('-') && token != "-" {
            let flag = token.split('=').next().unwrap_or(token).to_owned();
            if !flags.contains(&flag) {
                flags.push(flag);
            }
        }
    }
    flags
}

fn is_flag_boundary_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

/// True when `flag` appears in `help_text` delimited by non-word/non-hyphen boundaries.
///
/// Mirrors Docket's `(?<![\w-])flag(?![\w-])` so `-p` does not match `--print`.
pub fn flag_listed(help_text: &str, flag: &str) -> bool {
    if flag.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(offset) = help_text[start..].find(flag) {
        let idx = start + offset;
        let end = idx + flag.len();
        let before_ok = help_text[..idx]
            .chars()
            .next_back()
            .map_or(true, |ch| !is_flag_boundary_char(ch));
        let after_ok = help_text[end..]
            .chars()
            .next()
            .map_or(true, |ch| !is_flag_boundary_char(ch));
        if before_ok && after_ok {
            return true;
        }
        start = end;
    }
    false
}

/// Extract concise, deduplicated error lines from CLI output (or tail up to 300 chars).
pub fn failure_detail(output: &str) -> String {
    let mut errors: Vec<String> = Vec::new();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if contains_word_error(line) && !errors.iter().any(|existing| existing == line) {
            errors.push(line.to_owned());
        }
    }
    if !errors.is_empty() {
        let tail_start = errors.len().saturating_sub(3);
        let joined = errors[tail_start..].join(" ");
        return truncate_chars(&joined, 300);
    }
    tail_chars(output.trim(), 300)
}

fn contains_word_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let mut start = 0;
    while let Some(offset) = lower[start..].find("error") {
        let idx = start + offset;
        let end = idx + "error".len();
        let before_ok = lower[..idx]
            .chars()
            .next_back()
            .map_or(true, |ch| !ch.is_ascii_alphanumeric() && ch != '_');
        let after_ok = lower[end..]
            .chars()
            .next()
            .map_or(true, |ch| !ch.is_ascii_alphanumeric() && ch != '_');
        if before_ok && after_ok {
            return true;
        }
        start = end;
    }
    false
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        text.to_owned()
    } else {
        chars[chars.len() - max_chars..].iter().collect()
    }
}

/// Build the representative CLI argv(s) directly from each real driver's
/// `build_spawn_args` so static checks never drift from actual execution flags.
pub fn probe_argvs_for_runtime(
    runtime: &str,
    binary: &Path,
    work_dir: &Path,
    private_dir: &Path,
) -> Option<Vec<Vec<String>>> {
    let bin = binary.to_string_lossy().into_owned();
    match runtime {
        "claude" => {
            let settings = private_dir.join(".claude").join("settings.dispatch.json");
            let mcp = private_dir.join(".mcp-config.json");
            let ctx = cocli_driver_claude::SpawnContext {
                claude_binary: binary,
                working_dir: work_dir,
                private_dir,
                settings_file: Some(&settings),
                model: "sonnet",
                mcp_config: Some(&mcp),
                resume_session: Some("probe-session"),
                system_prompt: "probe system prompt",
                initial_prompt: "probe",
                env_vars: &[],
                permission_mode: PermissionMode::AcceptEdits,
            };
            let mut argv = vec![bin];
            argv.extend(cocli_driver_claude::spawn::build_spawn_args(&ctx));
            Some(vec![argv])
        }
        "codex" => {
            let ctx = cocli_driver_codex::SpawnContext {
                codex_binary: binary,
                bridge_binary: Path::new("cocli-bridge"),
                working_dir: work_dir,
                model: "",
                agent_id: "probe",
                server_url: "http://127.0.0.1:8090",
                auth_token: "probe",
                no_bridge: false,
                system_prompt: "probe",
                env_vars: &[],
            };
            let mut argv = vec![bin];
            argv.extend(cocli_driver_codex::build_spawn_args(&ctx));
            Some(vec![argv])
        }
        "grok" => {
            let fresh_ctx = cocli_driver_grok::SpawnContext {
                grok_binary: binary,
                working_dir: work_dir,
                model: "grok-probe",
                resume_session: None,
                system_prompt: "probe system prompt",
                initial_prompt: "probe",
                permission_mode: PermissionMode::AcceptEdits,
            };
            let resume_ctx = cocli_driver_grok::SpawnContext {
                grok_binary: binary,
                working_dir: work_dir,
                model: "",
                resume_session: Some("probe-session"),
                system_prompt: "probe system prompt",
                initial_prompt: "probe",
                permission_mode: PermissionMode::AcceptEdits,
            };
            let mut fresh = vec![bin.clone()];
            fresh.extend(cocli_driver_grok::build_spawn_args(&fresh_ctx));
            let mut resume = vec![bin];
            resume.extend(cocli_driver_grok::build_spawn_args(&resume_ctx));
            Some(vec![fresh, resume])
        }
        _ => None,
    }
}

/// Run the two-layer CLI check for the requested runtimes.
pub async fn run_cli_checks(options: CliCheckOptions) -> Vec<CliCheckEntry> {
    let probe = SystemRuntimeProbe::from_environment();
    let mut records = load_records(&options.record_path);
    let mut entries = Vec::with_capacity(options.runtimes.len());
    let mut records_dirty = false;

    for runtime in &options.runtimes {
        let binary = options
            .binaries
            .get(runtime)
            .cloned()
            .or_else(|| probe.resolve_binary(Path::new(runtime)));

        let mut entry = run_static_check(runtime, binary.as_deref()).await;
        let cached = records.get(runtime).cloned().unwrap_or_else(|| CliSmokeRecord {
            status: "not_run".to_owned(),
            version: String::new(),
            checked_at: String::new(),
            detail: String::new(),
        });
        entry.smoke = cached;

        if entry.static_ok && options.run_smoke {
            let stale = entry.smoke.version != entry.version
                || !matches!(entry.smoke.status.as_str(), "ok" | "failed");
            if options.force || stale {
                if let Some(bin) = binary.as_deref() {
                    let outcome =
                        run_smoke_check(runtime, bin, &entry.version, options.smoke_timeout).await;
                    entry.smoke = outcome.clone();
                    records.insert(runtime.clone(), outcome);
                    records_dirty = true;
                }
            }
        } else if !entry.static_ok && entry.smoke.status == "not_run" {
            entry.smoke.status = "skipped".to_owned();
        }

        entry.blocking_reason = compute_blocking_reason(&entry);
        entries.push(entry);
    }

    if records_dirty {
        if let Err(error) = save_records(&options.record_path, &records) {
            tracing::warn!(
                path = %options.record_path.display(),
                %error,
                "failed to persist CLI smoke check cache"
            );
        }
    }

    entries
}

fn compute_blocking_reason(entry: &CliCheckEntry) -> Option<String> {
    if let Some(problem) = &entry.static_problem {
        return Some(problem.clone());
    }
    if entry.smoke.status == "failed" && entry.smoke.version == entry.version {
        let detail = entry
            .smoke
            .detail
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let detail = truncate_chars(&detail, 200);
        let detail = detail.trim_end_matches(['.', '。']);
        return Some(format!(
            "{} CLI smoke check failed: {detail}. Fix CLI config/auth or driver flags, then re-run cocli doctor --force.",
            entry.runtime
        ));
    }
    None
}

async fn run_static_check(runtime: &str, binary: Option<&Path>) -> CliCheckEntry {
    let Some(binary) = binary else {
        return CliCheckEntry {
            runtime: runtime.to_owned(),
            installed: false,
            binary: None,
            version: String::new(),
            static_ok: false,
            missing_flags: Vec::new(),
            static_problem: Some(format!("{runtime} binary not found in PATH")),
            smoke: CliSmokeRecord::default(),
            blocking_reason: None,
        };
    };

    let binary_str = binary.to_string_lossy().into_owned();
    let probe_work = Path::new("/tmp/cocli-probe-work");
    let probe_private = Path::new("/tmp/cocli-probe-private");
    let Some(argvs) = probe_argvs_for_runtime(runtime, binary, probe_work, probe_private) else {
        return CliCheckEntry {
            runtime: runtime.to_owned(),
            installed: true,
            binary: Some(binary_str),
            version: String::new(),
            static_ok: false,
            missing_flags: Vec::new(),
            static_problem: Some(format!("no CLI flag probe defined for runtime `{runtime}`")),
            smoke: CliSmokeRecord::default(),
            blocking_reason: None,
        };
    };

    let help_cmd = help_command(&argvs[0]);
    let help_out = run_captured(&help_cmd, STATIC_TIMEOUT).await;
    let version_cmd = vec![binary_str.clone(), "--version".to_owned()];
    let version_out = run_captured(&version_cmd, STATIC_TIMEOUT).await;

    let help_text = match help_out {
        Ok(text) => text,
        Err(problem) => {
            return CliCheckEntry {
                runtime: runtime.to_owned(),
                installed: true,
                binary: Some(binary_str),
                version: String::new(),
                static_ok: false,
                missing_flags: Vec::new(),
                static_problem: Some(format!("{} failed: {problem}", help_cmd.join(" "))),
                smoke: CliSmokeRecord::default(),
                blocking_reason: None,
            };
        }
    };

    let version = version_out
        .ok()
        .and_then(|text| {
            text.lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();

    let mut flags = Vec::new();
    for argv in &argvs {
        for flag in used_flags(argv) {
            if !flags.contains(&flag) {
                flags.push(flag);
            }
        }
    }
    let missing_flags: Vec<String> = flags
        .into_iter()
        .filter(|flag| !flag_listed(&help_text, flag))
        .collect();

    let static_ok = missing_flags.is_empty();
    let static_problem = if static_ok {
        None
    } else {
        let cmd_label = help_cmd[..help_cmd.len().saturating_sub(1)].join(" ");
        Some(format!(
            "{cmd_label} --help is missing expected driver flag(s): {}",
            missing_flags.join(", ")
        ))
    };

    CliCheckEntry {
        runtime: runtime.to_owned(),
        installed: true,
        binary: Some(binary_str),
        version,
        static_ok,
        missing_flags,
        static_problem,
        smoke: CliSmokeRecord::default(),
        blocking_reason: None,
    }
}

async fn run_captured(argv: &[String], timeout: Duration) -> Result<String, String> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| format!("timed out after {}s", timeout.as_secs()))?
        .map_err(|error| error.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(format!("{stdout}\n{stderr}"))
}

async fn run_smoke_check(
    runtime: &str,
    binary: &Path,
    version: &str,
    timeout: Duration,
) -> CliSmokeRecord {
    let checked_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let temp = match TempCheckDir::create("cocli-cli-smoke") {
        Ok(dir) => dir,
        Err(error) => {
            return CliSmokeRecord {
                status: "failed".to_owned(),
                version: version.to_owned(),
                checked_at,
                detail: format!("create temp dir: {error}"),
            };
        }
    };

    let result = match runtime {
        "claude" => smoke_claude(binary, temp.path(), timeout).await,
        "codex" => smoke_codex(binary, temp.path(), timeout).await,
        "grok" => smoke_grok(binary, temp.path(), timeout).await,
        other => Err(format!("unsupported runtime for smoke check: {other}")),
    };

    match result {
        Ok(detail) => CliSmokeRecord {
            status: "ok".to_owned(),
            version: version.to_owned(),
            checked_at,
            detail: truncate_chars(detail.trim(), 80),
        },
        Err(detail) => CliSmokeRecord {
            status: "failed".to_owned(),
            version: version.to_owned(),
            checked_at,
            detail: truncate_chars(detail.trim(), 300),
        },
    }
}

async fn smoke_claude(binary: &Path, work_dir: &Path, timeout: Duration) -> Result<String, String> {
    let ctx = cocli_driver_claude::SpawnContext {
        claude_binary: binary,
        working_dir: work_dir,
        private_dir: work_dir,
        settings_file: None,
        model: "",
        mcp_config: None,
        resume_session: None,
        system_prompt: "",
        initial_prompt: "",
        env_vars: &[],
        permission_mode: PermissionMode::AcceptEdits,
    };
    let args = cocli_driver_claude::spawn::build_spawn_args(&ctx);
    let mut child = Command::new(binary)
        .current_dir(work_dir)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("spawn claude: {error}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let payload = serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": SMOKE_PROMPT }]
            }
        })
        .to_string();
        stdin
            .write_all(format!("{payload}\n").as_bytes())
            .await
            .map_err(|error| format!("write claude smoke stdin: {error}"))?;
        let _ = stdin.shutdown().await;
    }

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("timed out after {}s", timeout.as_secs()))?
        .map_err(|error| format!("wait claude smoke: {error}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut text = String::new();
    let mut parsed_error: Option<String> = None;
    for line in stdout.lines() {
        let ev: DriverEvent = cocli_driver_claude::parse_line(line).into();
        match ev {
            DriverEvent::TextDelta { text: delta } => text.push_str(&delta),
            DriverEvent::Error { message, .. } => parsed_error = Some(message),
            _ => {}
        }
    }

    if output.status.success() && parsed_error.is_none() {
        Ok(if text.trim().is_empty() {
            "OK".to_owned()
        } else {
            text.trim().to_owned()
        })
    } else {
        let combined = format!("{stdout}\n{stderr}");
        Err(parsed_error.unwrap_or_else(|| {
            let detail = failure_detail(&combined);
            if detail.is_empty() {
                format!("exit status {}", output.status)
            } else {
                detail
            }
        }))
    }
}

async fn smoke_codex(binary: &Path, work_dir: &Path, timeout: Duration) -> Result<String, String> {
    let ctx = cocli_driver_codex::SpawnContext {
        codex_binary: binary,
        bridge_binary: Path::new("cocli-bridge"),
        working_dir: work_dir,
        model: "",
        agent_id: "cocli-doctor",
        server_url: "http://127.0.0.1:8090",
        auth_token: "",
        no_bridge: true,
        system_prompt: "",
        env_vars: &[],
    };
    let args = cocli_driver_codex::build_spawn_args(&ctx);
    let mut child = Command::new(binary)
        .current_dir(work_dir)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("spawn codex: {error}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "codex stdin unavailable".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "codex stdout unavailable".to_owned())?;
    let stderr = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(err) = stderr {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !buf.is_empty() {
                    buf.push('\n');
                }
                buf.push_str(&line);
            }
        }
        buf
    });

    let init_line = cocli_driver_codex::encode_initialize(1);
    stdin
        .write_all(format!("{init_line}\n").as_bytes())
        .await
        .map_err(|error| format!("write codex initialize: {error}"))?;
    stdin
        .flush()
        .await
        .map_err(|error| format!("flush codex initialize: {error}"))?;

    let work_dir_str = work_dir.to_string_lossy().into_owned();
    let run_result = tokio::time::timeout(timeout, async {
        let mut lines = BufReader::new(stdout).lines();
        let mut text = String::new();
        let mut last_error: Option<String> = None;

        while let Some(line) = lines
            .next_line()
            .await
            .map_err(|error| format!("read codex stdout: {error}"))?
        {
            if let Ok(raw) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                if let Some(id) = raw.get("id").and_then(|v| v.as_u64()) {
                    if raw.get("method").is_none() {
                        if let Some(err) = raw.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown codex rpc error");
                            return Err(msg.to_owned());
                        }
                        if id == 1 {
                            let req =
                                cocli_driver_codex::stdin::encode_thread_start_with_permission(
                                    &work_dir_str,
                                    "",
                                    "",
                                    PermissionMode::AcceptEdits,
                                    2,
                                );
                            stdin
                                .write_all(format!("{req}\n").as_bytes())
                                .await
                                .map_err(|error| format!("write codex thread/start: {error}"))?;
                            stdin
                                .flush()
                                .await
                                .map_err(|error| format!("flush codex thread/start: {error}"))?;
                            continue;
                        }
                        if id == 2 {
                            let thread_id = raw
                                .pointer("/result/thread/id")
                                .or_else(|| raw.pointer("/result/threadId"))
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_owned();
                            if thread_id.is_empty() {
                                return Err("codex thread/start response missing thread id".to_owned());
                            }
                            let req = cocli_driver_codex::stdin::encode_turn_start(
                                SMOKE_PROMPT,
                                &thread_id,
                                3,
                            );
                            stdin
                                .write_all(format!("{req}\n").as_bytes())
                                .await
                                .map_err(|error| format!("write codex turn/start: {error}"))?;
                            stdin
                                .flush()
                                .await
                                .map_err(|error| format!("flush codex turn/start: {error}"))?;
                            continue;
                        }
                    }
                }
            }

            for ev in cocli_driver_codex::events::parse_line(&line) {
                match ev {
                    cocli_driver_codex::events::CodexEvent::Text { text: delta } => {
                        text.push_str(&delta);
                    }
                    cocli_driver_codex::events::CodexEvent::Error {
                        message,
                        will_retry,
                        ..
                    } => {
                        if !will_retry {
                            last_error = Some(message);
                        }
                    }
                    cocli_driver_codex::events::CodexEvent::TurnEnd { status, .. } => {
                        let norm = cocli_driver_core::types::normalize_turn_status(&status);
                        if matches!(norm, cocli_driver_core::types::TurnStatus::Completed)
                            && last_error.is_none()
                        {
                            return Ok(if text.trim().is_empty() {
                                "OK".to_owned()
                            } else {
                                text.trim().to_owned()
                            });
                        }
                        return Err(last_error
                            .unwrap_or_else(|| format!("codex turn ended with status `{status}`")));
                    }
                    _ => {}
                }
            }
        }

        if let Some(err) = last_error {
            Err(err)
        } else {
            Err("codex app-server exited before turn completed".to_owned())
        }
    })
    .await;

    let _ = child.kill().await;
    let stderr_text = stderr_task.await.unwrap_or_default();

    match run_result {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(err)) => {
            if err.contains("exited before turn completed") && !stderr_text.trim().is_empty() {
                Err(failure_detail(&stderr_text))
            } else {
                Err(err)
            }
        }
        Err(_) => Err(format!("timed out after {}s", timeout.as_secs())),
    }
}

async fn smoke_grok(binary: &Path, work_dir: &Path, timeout: Duration) -> Result<String, String> {
    let ctx = cocli_driver_grok::SpawnContext {
        grok_binary: binary,
        working_dir: work_dir,
        model: "",
        resume_session: None,
        system_prompt: "",
        initial_prompt: SMOKE_PROMPT,
        permission_mode: PermissionMode::AcceptEdits,
    };
    let args = cocli_driver_grok::build_spawn_args(&ctx);
    let child = Command::new(binary)
        .current_dir(work_dir)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("spawn grok: {error}"))?;

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("timed out after {}s", timeout.as_secs()))?
        .map_err(|error| format!("wait grok smoke: {error}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut text = String::new();
    let mut parsed_error: Option<String> = None;
    for line in stdout.lines() {
        for ev in cocli_driver_grok::parse_line(line) {
            match ev {
                cocli_driver_grok::GrokEvent::TextDelta { text: delta } => text.push_str(&delta),
                cocli_driver_grok::GrokEvent::Error { message, .. } => {
                    parsed_error = Some(message);
                }
                _ => {}
            }
        }
    }

    if output.status.success() && parsed_error.is_none() {
        Ok(if text.trim().is_empty() {
            "OK".to_owned()
        } else {
            text.trim().to_owned()
        })
    } else {
        let combined = format!("{stdout}\n{stderr}");
        Err(parsed_error.unwrap_or_else(|| {
            let detail = failure_detail(&combined);
            if detail.is_empty() {
                format!("exit status {}", output.status)
            } else {
                detail
            }
        }))
    }
}

fn load_records(path: &Path) -> BTreeMap<String, CliSmokeRecord> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_records(path: &Path, records: &BTreeMap<String, CliSmokeRecord>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(records)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_command_extracts_subcommands_before_first_flag() {
        let argv: Vec<String> = ["codex", "app-server", "--listen", "stdio://", "-c", "a=1"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(help_command(&argv), vec!["codex", "app-server", "--help"]);
    }

    #[test]
    fn used_flags_deduplicates_and_strips_equals_values() {
        let argv: Vec<String> = [
            "claude",
            "--print",
            "--permission-mode=acceptEdits",
            "--verbose",
            "--permission-mode",
            "plan",
            "-",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            used_flags(&argv),
            vec!["--print", "--permission-mode", "--verbose"]
        );
    }

    #[test]
    fn flag_listed_respects_word_and_hyphen_boundaries() {
        let help = "  --print       Print response\n  --prompt-file <PATH>\n  -p, --single [PROMPT]";
        assert!(flag_listed(help, "--print"));
        assert!(flag_listed(help, "-p"));
        assert!(!flag_listed("--print --prompt-file", "-p"));
        assert!(!flag_listed("--permission-mode-extra", "--permission-mode"));
    }

    #[test]
    fn failure_detail_picks_deduplicated_error_lines_or_tail() {
        let log = "hook: started\nERROR: bad model\nERROR: bad model\nerror: auth expired\n";
        assert_eq!(failure_detail(log), "ERROR: bad model error: auth expired");
        assert_eq!(failure_detail("just plain output"), "just plain output");
    }

    #[cfg(unix)]
    fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn static_layer_flags_missing_cli_option_and_skips_smoke() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let fake_grok = write_exec_script(
            tmp.path(),
            "fake-grok",
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "grok 1.0.0"
  exit 0
fi
if [ "$1" = "--help" ]; then
  echo "Usage: grok -p --output-format --cwd --permission-mode --no-alt-screen -m --resume"
  exit 0
fi
exit 99
"#,
        );
        let mut opts = CliCheckOptions::new(tmp.path().join("cli-check.json"));
        opts.runtimes = vec!["grok".to_owned()];
        opts.binaries.insert("grok".to_owned(), fake_grok);

        let results = run_cli_checks(opts).await;
        assert_eq!(results.len(), 1);
        assert!(!results[0].static_ok);
        assert_eq!(results[0].missing_flags, vec!["--rules"]);
        assert_eq!(results[0].smoke.status, "skipped");
        assert!(results[0]
            .blocking_reason
            .as_deref()
            .is_some_and(|r| r.contains("--rules")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn smoke_layer_caches_by_version_and_reruns_on_version_change_or_force() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let counter = tmp.path().join("smoke-count");
        let version_file = tmp.path().join("version");
        std::fs::write(&version_file, "grok 1.0.0\n").expect("write version");
        let fake_grok = write_exec_script(
            tmp.path(),
            "fake-grok",
            &format!(
                r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  cat "{}"
  exit 0
fi
if [ "$1" = "--help" ]; then
  echo "Usage: grok -p --output-format --cwd --permission-mode --no-alt-screen --rules -m --resume"
  exit 0
fi
echo x >> "{}"
echo '{{"type":"text","data":"OK"}}'
echo '{{"type":"end","stopReason":"end_turn","sessionId":"s-1","requestId":"r-1"}}'
"#,
                version_file.display(),
                counter.display(),
            ),
        );

        let record_path = tmp.path().join("cli-check.json");
        let make_opts = |force: bool| {
            let mut opts = CliCheckOptions::new(record_path.clone());
            opts.runtimes = vec!["grok".to_owned()];
            opts.binaries.insert("grok".to_owned(), fake_grok.clone());
            opts.force = force;
            opts
        };

        // 1st run: version uncached -> runs smoke once.
        let r1 = run_cli_checks(make_opts(false)).await;
        assert!(r1[0].static_ok);
        assert_eq!(r1[0].smoke.status, "ok");
        assert_eq!(r1[0].smoke.detail, "OK");
        assert!(r1[0].blocking_reason.is_none());
        assert_eq!(std::fs::read_to_string(&counter).unwrap().lines().count(), 1);

        // 2nd run: same version -> uses cache, does NOT re-run smoke.
        let r2 = run_cli_checks(make_opts(false)).await;
        assert_eq!(r2[0].smoke.status, "ok");
        assert_eq!(std::fs::read_to_string(&counter).unwrap().lines().count(), 1);

        // 3rd run: version bumps -> automatically re-runs smoke.
        std::fs::write(&version_file, "grok 1.1.0\n").expect("bump version");
        let r3 = run_cli_checks(make_opts(false)).await;
        assert_eq!(r3[0].version, "grok 1.1.0");
        assert_eq!(r3[0].smoke.version, "grok 1.1.0");
        assert_eq!(std::fs::read_to_string(&counter).unwrap().lines().count(), 2);

        // 4th run: force=true -> re-runs smoke even with same version.
        let r4 = run_cli_checks(make_opts(true)).await;
        assert_eq!(r4[0].smoke.status, "ok");
        assert_eq!(std::fs::read_to_string(&counter).unwrap().lines().count(), 3);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn smoke_failure_sets_blocking_reason() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let fake_claude = write_exec_script(
            tmp.path(),
            "fake-claude",
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "2.1.0 (Claude Code)"
  exit 0
fi
if [ "$1" = "--help" ]; then
  echo "Usage: claude --print --verbose --permission-mode --output-format --input-format --include-partial-messages --append-system-prompt --add-dir --settings --model --mcp-config --resume"
  exit 0
fi
echo "ERROR: OAuth token expired" >&2
exit 1
"#,
        );

        let mut opts = CliCheckOptions::new(tmp.path().join("cli-check.json"));
        opts.runtimes = vec!["claude".to_owned()];
        opts.binaries.insert("claude".to_owned(), fake_claude);

        let res = run_cli_checks(opts).await;
        assert!(res[0].static_ok);
        assert_eq!(res[0].smoke.status, "failed");
        assert!(res[0].smoke.detail.contains("OAuth token expired"));
        assert!(res[0]
            .blocking_reason
            .as_deref()
            .is_some_and(|r| r.contains("OAuth token expired")));
    }
}
