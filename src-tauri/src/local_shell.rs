//! Local shell integration: Ollama + Qwen4 (`qwen4:35b-a3b` / `qwen4-pi`) + Pi launcher.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{
    dirs_home, extract_semver, find_exe_in_path, format_output_tail, format_spawn_error,
    probe_pi_version, resolve_managed_tool, resolve_windows_terminal,
    run_pi_stack_update_blocking, silent_command, validate_open_path, InstallStepResult,
};

pub const BASE_MODEL: &str = "qwen4:35b-a3b";
pub const SHELL_MODEL: &str = "qwen4-pi";
pub const SHELL_MODEL_TAG: &str = "qwen4-pi:latest";
pub const PI_LOCAL_MODEL_ID: &str = "ollama/qwen4-pi";

const OLLAMA_API_BASE: &str = "http://127.0.0.1:11434";
const OLLAMA_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/ollama/ollama/releases/latest";
const OLLAMA_USER_AGENT: &str = "claude-startup-kit";
const OLLAMA_INSTALLER_ASSET: &str = "OllamaSetup.exe";
const OLLAMA_STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(500);
const OLLAMA_STARTUP_MAX_POLLS: usize = 60; // 30s total

const MODELS_SCHEMA_URL: &str = "https://pi.dev/schemas/models.schema.json";
const OLLAMA_PROVIDER_BASE_URL: &str = "http://localhost:11434/v1";

#[derive(Debug, Serialize, Clone)]
pub struct LocalShellStatus {
    pub ollama_installed: bool,
    pub ollama_version: Option<String>,
    pub ollama_latest: Option<String>,
    pub ollama_running: bool,
    pub base_model_present: bool,
    pub shell_model_present: bool,
    pub pi_model_configured: bool,
    pub pi_version: Option<String>,
    pub gentle_shell_version: Option<String>,
}

/// Normalize a version tag like `"v0.40.22"` -> `"0.40.22"`.
pub(crate) fn normalize_version_tag(tag: &str) -> String {
    let trimmed = tag.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
        .to_string()
}

/// Parse a version string into `(numeric_segments, is_prerelease)`.
fn parse_numeric_version(raw: &str) -> (Vec<u64>, bool) {
    let norm = normalize_version_tag(raw);
    if norm.is_empty() {
        return (Vec::new(), false);
    }
    let (core, is_pre) = match norm.split_once('-') {
        Some((head, tail)) => (head, !tail.is_empty()),
        None => (norm.as_str(), false),
    };
    let nums = core
        .split('.')
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<u64>().ok())
        .collect();
    (nums, is_pre)
}

/// Compare two version strings numerically (e.g., `"v0.40.22"` vs `"0.40.16"`).
/// Returns true iff `latest` is strictly newer than `current`.
pub(crate) fn ollama_version_is_newer(latest: &str, current: &str) -> bool {
    let (l_nums, l_pre) = parse_numeric_version(latest);
    let (c_nums, c_pre) = parse_numeric_version(current);
    if l_nums.is_empty() {
        return false;
    }
    if c_nums.is_empty() {
        return true;
    }
    for i in 0..l_nums.len().max(c_nums.len()) {
        let li = l_nums.get(i).copied().unwrap_or(0);
        let ci = c_nums.get(i).copied().unwrap_or(0);
        if li != ci {
            return li > ci;
        }
    }
    // Equal numeric core: stable release is newer than a prerelease.
    !l_pre && c_pre
}

/// Return the Modelfile contents used to create `qwen4-pi`.
pub(crate) fn qwen4_pi_modelfile() -> &'static str {
    "FROM qwen4:35b-a3b\nPARAMETER num_ctx 131072\nPARAMETER draft_num_predict 0\n"
}

fn pi_models_json_path(home: &Path) -> PathBuf {
    home.join(".pi").join("agent").join("models.json")
}

/// Launcher the official Gentle Shell installer puts in its bundle. Checked
/// before PATH because a CSK that was already running when Gentle Shell was
/// installed still holds the old PATH.
pub(crate) fn gentle_shell_bundle_launcher(home: &Path) -> PathBuf {
    home.join(".gentle-shell-bundle")
        .join("bin")
        .join("gentle-shell.cmd")
}

/// Gentle Shell's isolated Pi home keeps its own `models.json`.
pub(crate) fn gentle_shell_models_json_path(home: &Path) -> PathBuf {
    home.join(".gentle-shell").join("agent").join("models.json")
}

/// Whether Windows RedirectionGuard (ProcessRedirectionTrustPolicy) is
/// enforced on this CSK process. Children inherit it, and Gentle Shell's bundle
/// is built from pnpm junctions that an enforced process refuses to follow
/// (Security-Mitigations event 32, "blocked from following an untrusted
/// redirection"). Seen after the auto-updater restarts the app.
#[cfg(windows)]
fn redirection_guard_enforced() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessMitigationPolicy(
            process: isize,
            policy: i32,
            buffer: *mut u32,
            length: usize,
        ) -> i32;
    }
    const PROCESS_REDIRECTION_TRUST_POLICY: i32 = 16;
    let mut flags: u32 = 0;
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing;
    // the buffer is a valid, writable u32 of the size passed.
    let ok = unsafe {
        GetProcessMitigationPolicy(
            GetCurrentProcess(),
            PROCESS_REDIRECTION_TRUST_POLICY,
            &mut flags,
            std::mem::size_of::<u32>(),
        )
    };
    ok != 0 && flags & 1 != 0
}

#[cfg(not(windows))]
fn redirection_guard_enforced() -> bool {
    false
}

/// Relaunch only when the policy is enforced and the previous relaunch (if any)
/// was over a minute ago, so a policy that survives the relaunch cannot loop.
pub(crate) fn should_relaunch_for_redirection_guard(
    enforced: bool,
    secs_since_last_relaunch: Option<u64>,
) -> bool {
    enforced && secs_since_last_relaunch.is_none_or(|s| s >= 60)
}

/// Called first thing at startup. When this process runs under Windows
/// RedirectionGuard (the auto-updater restarts the app that way), every shell
/// it opens inherits it and Gentle Shell cannot start. Explorer launches apps
/// without the policy, so hand our own exe to Explorer and exit.
pub fn relaunch_without_redirection_guard_if_needed() {
    let marker = std::env::temp_dir().join("csk-redirection-guard-relaunch");
    let since_last = fs::metadata(&marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_secs());
    if !should_relaunch_for_redirection_guard(redirection_guard_enforced(), since_last) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = fs::write(&marker, b"relaunch");
    if silent_command("explorer.exe").arg(&exe).spawn().is_ok() {
        std::process::exit(0);
    }
}

/// Resolve the `gentle-shell` launcher: the bundled install, then PATH.
fn resolve_gentle_shell() -> Option<PathBuf> {
    if let Some(home) = dirs_home() {
        let bundled = gentle_shell_bundle_launcher(&home);
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join("gentle-shell.cmd"))
        .find(|candidate| candidate.is_file())
}

/// Check whether `models.json` has an entry with `"id": "qwen4-pi"` inside
/// `providers.ollama.models`.
pub(crate) fn models_json_has_qwen4_pi(json_text: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(json_text) else {
        return false;
    };
    val.get("providers")
        .and_then(|p| p.get("ollama"))
        .and_then(|o| o.get("models"))
        .and_then(|m| m.as_array())
        .is_some_and(|arr| {
            arr.iter()
                .any(|entry| entry.get("id").and_then(|id| id.as_str()) == Some(SHELL_MODEL))
        })
}

fn qwen4_pi_model_entry() -> Value {
    json!({
        "id": SHELL_MODEL,
        "name": "Qwen4 35B-A3B 128K (local)",
        "reasoning": true,
        "input": ["text", "image"],
        "contextWindow": 131072,
        "maxTokens": 8192,
        "cost": {
            "input": 0,
            "output": 0,
            "cacheRead": 0,
            "cacheWrite": 0
        }
    })
}

/// Merge or insert the `qwen4-pi` model entry into `~/.pi/agent/models.json`.
/// When `existing` is `None`, creates a fresh document with `$schema` and the
/// `ollama` provider block. Keeps all other providers, models, and fields.
pub(crate) fn merge_models_json(existing: Option<&str>) -> Result<String, String> {
    let mut root: Value = match existing {
        Some(text) if !text.trim().is_empty() => {
            serde_json::from_str(text).map_err(|e| format!("parse models.json: {e}"))?
        }
        _ => json!({ "$schema": MODELS_SCHEMA_URL }),
    };

    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| "models.json root must be a JSON object".to_string())?;

    let providers_val = root_obj
        .entry("providers")
        .or_insert_with(|| Value::Object(Map::new()));
    let providers_obj = providers_val
        .as_object_mut()
        .ok_or_else(|| "models.json `providers` must be a JSON object".to_string())?;

    let ollama_val = providers_obj.entry("ollama").or_insert_with(|| {
        json!({
            "baseUrl": OLLAMA_PROVIDER_BASE_URL,
            "api": "openai-completions",
            "apiKey": "ollama",
            "models": []
        })
    });
    let ollama_obj = ollama_val
        .as_object_mut()
        .ok_or_else(|| "models.json `providers.ollama` must be a JSON object".to_string())?;

    let models_val = ollama_obj
        .entry("models")
        .or_insert_with(|| Value::Array(Vec::new()));
    let models_arr = models_val
        .as_array_mut()
        .ok_or_else(|| "models.json `providers.ollama.models` must be a JSON array".to_string())?;

    let new_entry = qwen4_pi_model_entry();
    if let Some(slot) = models_arr
        .iter_mut()
        .find(|m| m.get("id").and_then(|id| id.as_str()) == Some(SHELL_MODEL))
    {
        *slot = new_entry;
    } else {
        models_arr.push(new_entry);
    }

    let mut formatted =
        serde_json::to_string_pretty(&root).map_err(|e| format!("serialize models.json: {e}"))?;
    formatted.push('\n');
    Ok(formatted)
}

#[derive(Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaTagModel>,
}

#[derive(Deserialize)]
struct OllamaTagModel {
    name: String,
}

/// Parse Ollama `/api/tags` JSON and report `(base_model_present, shell_model_present)`.
pub(crate) fn parse_ollama_tags(body: &str) -> (bool, bool) {
    let Ok(parsed) = serde_json::from_str::<OllamaTagsResponse>(body) else {
        return (false, false);
    };
    let base = parsed.models.iter().any(|m| m.name == BASE_MODEL);
    let shell = parsed.models.iter().any(|m| m.name == SHELL_MODEL_TAG);
    (base, shell)
}

#[derive(Deserialize)]
struct GithubReleaseResponse {
    tag_name: String,
    #[serde(default)]
    assets: Vec<GithubReleaseAsset>,
}

#[derive(Deserialize)]
struct GithubReleaseAsset {
    name: String,
    browser_download_url: String,
}

/// Extract `(version, installer_url)` from GitHub `/releases/latest` JSON.
pub(crate) fn extract_ollama_release(body: &str) -> Result<(String, Option<String>), String> {
    let parsed: GithubReleaseResponse =
        serde_json::from_str(body).map_err(|e| format!("parse GitHub release JSON: {e}"))?;
    let version = normalize_version_tag(&parsed.tag_name);
    let url = parsed
        .assets
        .into_iter()
        .find(|a| a.name.eq_ignore_ascii_case(OLLAMA_INSTALLER_ASSET))
        .map(|a| a.browser_download_url);
    Ok((version, url))
}

/// Build the `(program, args)` pair to launch `gentle-shell -- --model
/// ollama/qwen4-pi` (the launcher is the `gentle-shell.cmd` shim), preferring
/// Windows Terminal (`wt.exe -d . cmd /k ...`) and falling back to a visible
/// `cmd /k` console window.
///
/// The project directory is deliberately NOT an argument: the caller starts the
/// process with `current_dir(<project>)`, and wt.exe gets `-d .`. Putting the
/// path on the command line would let cmd.exe re-parse `&`, `|`, `%VAR%` and
/// wt.exe split on `;`, all of which are legal in NTFS folder names.
pub(crate) fn build_open_local_shell_launch(
    wt_path: Option<&str>,
    launcher: &str,
) -> (String, Vec<String>) {
    let shell = [
        "/k".to_string(),
        launcher.to_string(),
        "--".to_string(),
        "--model".to_string(),
        PI_LOCAL_MODEL_ID.to_string(),
    ];
    match wt_path {
        Some(wt) => {
            // `-w new`: never add a tab to an already open Terminal window. A
            // window opened earlier by a process under Windows RedirectionGuard
            // passes that policy to every new tab, which then cannot follow the
            // pnpm junctions inside Gentle Shell's bundle.
            let mut args = vec![
                "-w".to_string(),
                "new".to_string(),
                "-d".to_string(),
                ".".to_string(),
                "cmd".to_string(),
            ];
            args.extend(shell);
            (wt.to_string(), args)
        }
        None => ("cmd".to_string(), shell.to_vec()),
    }
}

fn ollama_programs_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|local| PathBuf::from(local).join("Programs").join("Ollama"))
}

fn resolve_ollama_exe() -> Option<PathBuf> {
    if let Some(dir) = ollama_programs_dir() {
        let candidate = dir.join("ollama.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    find_exe_in_path("ollama")
}

fn resolve_ollama_app_exe() -> Option<PathBuf> {
    if let Some(dir) = ollama_programs_dir() {
        let candidate = dir.join("ollama app.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(cli) = resolve_ollama_exe() {
        if let Some(parent) = cli.parent() {
            let candidate = parent.join("ollama app.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn read_ollama_version_cli(ollama_exe: &Path) -> Option<String> {
    let exe_str = ollama_exe.to_string_lossy().into_owned();
    let out = silent_command(&exe_str).arg("--version").output().ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if let Some(ver) = extract_semver(&stdout) {
        return Some(ver);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    extract_semver(&stderr)
}

#[derive(Deserialize)]
struct OllamaVersionResponse {
    version: Option<String>,
}

async fn probe_ollama_api_version(client: &reqwest::Client) -> (bool, Option<String>) {
    let url = format!("{OLLAMA_API_BASE}/api/version");
    let Ok(resp) = client
        .get(&url)
        .timeout(Duration::from_secs(2))
        .send()
        .await
    else {
        return (false, None);
    };
    if !resp.status().is_success() {
        return (false, None);
    }
    let ver = resp
        .json::<OllamaVersionResponse>()
        .await
        .ok()
        .and_then(|v| v.version)
        .map(|s| normalize_version_tag(&s))
        .filter(|s| !s.is_empty());
    (true, ver)
}

async fn probe_ollama_tags(client: &reqwest::Client) -> (bool, bool) {
    let url = format!("{OLLAMA_API_BASE}/api/tags");
    let Ok(resp) = client
        .get(&url)
        .timeout(Duration::from_secs(3))
        .send()
        .await
    else {
        return (false, false);
    };
    if !resp.status().is_success() {
        return (false, false);
    }
    match resp.text().await {
        Ok(body) => parse_ollama_tags(&body),
        Err(_) => (false, false),
    }
}

async fn fetch_latest_ollama_release_raw(client: &reqwest::Client) -> Result<String, String> {
    let resp = client
        .get(OLLAMA_LATEST_RELEASE_URL)
        .header(reqwest::header::USER_AGENT, OLLAMA_USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("GitHub release request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GitHub release HTTP {}", resp.status()));
    }
    resp.text()
        .await
        .map_err(|e| format!("read GitHub release body: {e}"))
}

async fn ensure_ollama_running(client: &reqwest::Client) -> Result<bool, String> {
    let (already_running, _) = probe_ollama_api_version(client).await;
    if already_running {
        return Ok(false);
    }

    tokio::task::spawn_blocking(|| -> Result<(), String> {
        if let Some(app_exe) = resolve_ollama_app_exe() {
            let prog = app_exe.to_string_lossy().into_owned();
            silent_command(&prog)
                .spawn()
                .map_err(|e| format_spawn_error(&prog, &e))?;
            return Ok(());
        }
        if let Some(cli_exe) = resolve_ollama_exe() {
            let prog = cli_exe.to_string_lossy().into_owned();
            silent_command(&prog)
                .arg("serve")
                .spawn()
                .map_err(|e| format_spawn_error(&prog, &e))?;
            return Ok(());
        }
        Err("Ollama is not installed on this machine.".to_string())
    })
    .await
    .map_err(|e| format!("task join: {e}"))??;

    for _ in 0..OLLAMA_STARTUP_MAX_POLLS {
        tokio::time::sleep(OLLAMA_STARTUP_POLL_INTERVAL).await;
        let (running, _) = probe_ollama_api_version(client).await;
        if running {
            return Ok(true);
        }
    }

    Err("Timed out waiting for Ollama server to respond on http://127.0.0.1:11434.".to_string())
}

fn run_ollama_pull_blocking() -> InstallStepResult {
    let Some(ollama_exe) = resolve_ollama_exe() else {
        return InstallStepResult {
            name: format!("ollama pull {BASE_MODEL}"),
            ok: false,
            output_tail: "ollama.exe not found on this machine.".to_string(),
        };
    };
    let prog = ollama_exe.to_string_lossy().into_owned();
    match silent_command(&prog).args(["pull", BASE_MODEL]).output() {
        Ok(out) => InstallStepResult {
            name: format!("ollama pull {BASE_MODEL}"),
            ok: out.status.success(),
            output_tail: format_output_tail(&out),
        },
        Err(e) => InstallStepResult {
            name: format!("ollama pull {BASE_MODEL}"),
            ok: false,
            output_tail: format_spawn_error(&prog, &e),
        },
    }
}

fn run_ollama_create_blocking() -> InstallStepResult {
    let step_name = format!("ollama create {SHELL_MODEL}");
    let Some(ollama_exe) = resolve_ollama_exe() else {
        return InstallStepResult {
            name: step_name,
            ok: false,
            output_tail: "ollama.exe not found on this machine.".to_string(),
        };
    };

    let modelfile_path =
        std::env::temp_dir().join(format!("csk-{SHELL_MODEL}-{}.Modelfile", uuid::Uuid::new_v4()));
    if let Err(e) = fs::write(&modelfile_path, qwen4_pi_modelfile()) {
        return InstallStepResult {
            name: step_name,
            ok: false,
            output_tail: format!("write Modelfile {}: {e}", modelfile_path.display()),
        };
    }

    let prog = ollama_exe.to_string_lossy().into_owned();
    let result = match silent_command(&prog)
        .args(["create", SHELL_MODEL, "-f"])
        .arg(&modelfile_path)
        .output()
    {
        Ok(out) => InstallStepResult {
            name: step_name,
            ok: out.status.success(),
            output_tail: format_output_tail(&out),
        },
        Err(e) => InstallStepResult {
            name: step_name,
            ok: false,
            output_tail: format_spawn_error(&prog, &e),
        },
    };
    let _ = fs::remove_file(&modelfile_path);
    result
}

fn merge_models_json_to_disk_blocking(path: PathBuf) -> InstallStepResult {
    let step_name = format!("Configure qwen4-pi in {}", path.display());
    if let Some(parent) = path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return InstallStepResult {
                name: step_name,
                ok: false,
                output_tail: format!("create {}: {e}", parent.display()),
            };
        }
    }
    let existing = if path.exists() {
        match fs::read_to_string(&path) {
            Ok(s) => Some(s),
            Err(e) => {
                return InstallStepResult {
                    name: step_name,
                    ok: false,
                    output_tail: format!("read {}: {e}", path.display()),
                };
            }
        }
    } else {
        None
    };

    let merged = match merge_models_json(existing.as_deref()) {
        Ok(text) => text,
        Err(e) => {
            return InstallStepResult {
                name: step_name,
                ok: false,
                output_tail: e,
            };
        }
    };

    match fs::write(&path, merged) {
        Ok(()) => InstallStepResult {
            name: step_name,
            ok: true,
            output_tail: path.to_string_lossy().into_owned(),
        },
        Err(e) => InstallStepResult {
            name: step_name,
            ok: false,
            output_tail: format!("write {}: {e}", path.display()),
        },
    }
}

async fn download_to_file(
    client: &reqwest::Client,
    url: &str,
    dest: PathBuf,
) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err(format!("refused non-HTTPS download URL: {url}"));
    }
    let mut resp = client
        .get(url)
        .header(reqwest::header::USER_AGENT, OLLAMA_USER_AGENT)
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .map_err(|e| format!("download {OLLAMA_INSTALLER_ASSET}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "download {OLLAMA_INSTALLER_ASSET} HTTP {}",
            resp.status()
        ));
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    let writer_handle = tokio::task::spawn_blocking(move || -> Result<(), String> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create temp dir {}: {e}", parent.display()))?;
        }
        let file =
            File::create(&dest).map_err(|e| format!("create {}: {e}", dest.display()))?;
        let mut writer = BufWriter::new(file);
        while let Some(chunk) = rx.blocking_recv() {
            writer
                .write_all(&chunk)
                .map_err(|e| format!("write {}: {e}", dest.display()))?;
        }
        writer
            .flush()
            .map_err(|e| format!("flush {}: {e}", dest.display()))?;
        Ok(())
    });

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("read download stream: {e}"))?
    {
        if tx.send(chunk.to_vec()).await.is_err() {
            break;
        }
    }
    drop(tx);

    writer_handle
        .await
        .map_err(|e| format!("task join: {e}"))?
}

fn run_ollama_installer_blocking(installer_path: &Path, expected_version: &str) -> InstallStepResult {
    let step_name = format!("Update Ollama → {expected_version}");
    for proc_name in ["ollama app.exe", "ollama.exe"] {
        let _ = silent_command("taskkill")
            .args(["/F", "/IM", proc_name])
            .output();
    }
    std::thread::sleep(Duration::from_millis(500));

    let prog = installer_path.to_string_lossy().into_owned();
    let out = match silent_command(&prog)
        .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            return InstallStepResult {
                name: step_name,
                ok: false,
                output_tail: format_spawn_error(&prog, &e),
            };
        }
    };

    let tail = format_output_tail(&out);
    if !out.status.success() {
        return InstallStepResult {
            name: step_name,
            ok: false,
            output_tail: if tail.is_empty() {
                format!("installer exited with {}", out.status)
            } else {
                tail
            },
        };
    }

    let after = resolve_ollama_exe().and_then(|p| read_ollama_version_cli(&p));
    match after {
        Some(ver) if !ollama_version_is_newer(expected_version, &ver) => InstallStepResult {
            name: step_name,
            ok: true,
            output_tail: format!("Installed Ollama {ver}"),
        },
        Some(ver) => InstallStepResult {
            name: step_name,
            ok: false,
            output_tail: format!("Expected Ollama {expected_version}, found {ver}"),
        },
        None => InstallStepResult {
            name: step_name,
            ok: false,
            output_tail: "Installer completed, but ollama.exe version could not be verified."
                .to_string(),
        },
    }
}

/// Read local-shell health status (S3).
#[tauri::command]
pub async fn local_shell_status() -> Result<LocalShellStatus, String> {
    let client = reqwest::Client::new();

    let blocking_fut = tokio::task::spawn_blocking(|| {
        let ollama_exe = resolve_ollama_exe();
        let ollama_installed = ollama_exe.is_some();
        let ollama_version = ollama_exe.as_deref().and_then(read_ollama_version_cli);
        let gentle_shell = resolve_gentle_shell();
        // The button launches Gentle Shell, so its isolated models.json is the
        // one that has to know qwen4-pi; without Gentle Shell, plain pi's.
        let pi_model_configured = dirs_home()
            .map(|h| match gentle_shell {
                Some(_) => gentle_shell_models_json_path(&h),
                None => pi_models_json_path(&h),
            })
            .and_then(|path| fs::read_to_string(path).ok())
            .is_some_and(|text| models_json_has_qwen4_pi(&text));
        let pi_version = resolve_managed_tool("pi").and_then(|p| probe_pi_version(&p));
        // `gentle-shell --version` prints "gentle-shell X.Y.Z" first; the same
        // semver scrape as pi's probe returns X.Y.Z.
        let gentle_shell_version = gentle_shell
            .as_deref()
            .and_then(|p| probe_pi_version(&p.to_string_lossy()));
        (
            ollama_installed,
            ollama_version,
            pi_model_configured,
            pi_version,
            gentle_shell_version,
        )
    });

    let version_fut = probe_ollama_api_version(&client);
    let tags_fut = probe_ollama_tags(&client);
    let latest_fut = async {
        fetch_latest_ollama_release_raw(&client)
            .await
            .ok()
            .and_then(|body| extract_ollama_release(&body).ok())
            .map(|(v, _)| v)
    };

    let (blocking_res, (ollama_running, api_version), (base_model_present, shell_model_present), ollama_latest) =
        tokio::join!(blocking_fut, version_fut, tags_fut, latest_fut);

    let (ollama_installed, cli_version, pi_model_configured, pi_version, gentle_shell_version) =
        blocking_res.map_err(|e| format!("task join: {e}"))?;

    Ok(LocalShellStatus {
        ollama_installed,
        ollama_version: cli_version.or(api_version),
        ollama_latest,
        ollama_running,
        base_model_present,
        shell_model_present,
        pi_model_configured,
        pi_version,
        gentle_shell_version,
    })
}

/// Repair local shell setup idempotently (S4):
/// (1) start Ollama if not running,
/// (2) `ollama pull qwen4:35b-a3b` if missing,
/// (3) recreate `qwen4-pi` from the Modelfile,
/// (4) merge `qwen4-pi` into `~/.pi/agent/models.json`.
#[tauri::command]
pub async fn repair_local_shell() -> Result<Vec<InstallStepResult>, String> {
    let client = reqwest::Client::new();
    let mut results: Vec<InstallStepResult> = Vec::with_capacity(4);

    // (1) Start Ollama if not running
    match ensure_ollama_running(&client).await {
        Ok(started) => results.push(InstallStepResult {
            name: if started {
                "Start Ollama server".to_string()
            } else {
                "Ollama server already running".to_string()
            },
            ok: true,
            output_tail: String::new(),
        }),
        Err(e) => {
            results.push(InstallStepResult {
                name: "Start Ollama server".to_string(),
                ok: false,
                output_tail: e,
            });
            return Ok(results);
        }
    }

    // (2) Pull base model if missing
    let (base_present, _) = probe_ollama_tags(&client).await;
    if base_present {
        results.push(InstallStepResult {
            name: format!("Base model {BASE_MODEL} already present"),
            ok: true,
            output_tail: String::new(),
        });
    } else {
        let pull_res = tokio::task::spawn_blocking(run_ollama_pull_blocking)
            .await
            .map_err(|e| format!("task join: {e}"))?;
        let ok = pull_res.ok;
        results.push(pull_res);
        if !ok {
            return Ok(results);
        }
    }

    // (3) Recreate qwen4-pi from Modelfile
    let create_res = tokio::task::spawn_blocking(run_ollama_create_blocking)
        .await
        .map_err(|e| format!("task join: {e}"))?;
    let ok = create_res.ok;
    results.push(create_res);
    if !ok {
        return Ok(results);
    }

    // (4) Merge qwen4-pi into Gentle Shell's isolated models.json (what the
    // button launches) and into ~/.pi/agent/models.json (plain pi).
    let merge_res = tokio::task::spawn_blocking(|| {
        let Some(home) = dirs_home() else {
            return vec![InstallStepResult {
                name: "Configure qwen4-pi in models.json".to_string(),
                ok: false,
                output_tail: "could not resolve user home directory".to_string(),
            }];
        };
        let mut steps = Vec::new();
        if resolve_gentle_shell().is_some() {
            steps.push(merge_models_json_to_disk_blocking(
                gentle_shell_models_json_path(&home),
            ));
        }
        steps.push(merge_models_json_to_disk_blocking(pi_models_json_path(&home)));
        steps
    })
    .await
    .map_err(|e| format!("task join: {e}"))?;
    results.extend(merge_res);

    Ok(results)
}

/// Update local shell stack (S5):
/// (1) update Ollama if GitHub latest is newer,
/// (2) `ollama pull qwen4:35b-a3b`,
/// (3) recreate `qwen4-pi`,
/// (4) run the Pi stack update (`update_pi_stack` logic).
#[tauri::command]
pub async fn update_local_shell() -> Result<Vec<InstallStepResult>, String> {
    let client = reqwest::Client::new();
    let mut results: Vec<InstallStepResult> = Vec::with_capacity(8);

    // (1) Check latest Ollama release and update if newer
    let release_body = match fetch_latest_ollama_release_raw(&client).await {
        Ok(b) => b,
        Err(e) => {
            results.push(InstallStepResult {
                name: "Check latest Ollama release".to_string(),
                ok: false,
                output_tail: e,
            });
            return Ok(results);
        }
    };
    let (latest_ver, asset_url) = match extract_ollama_release(&release_body) {
        Ok(pair) => pair,
        Err(e) => {
            results.push(InstallStepResult {
                name: "Check latest Ollama release".to_string(),
                ok: false,
                output_tail: e,
            });
            return Ok(results);
        }
    };

    let installed_ver = tokio::task::spawn_blocking(|| {
        resolve_ollama_exe().and_then(|p| read_ollama_version_cli(&p))
    })
    .await
    .map_err(|e| format!("task join: {e}"))?;

    let needs_ollama_update = installed_ver
        .as_deref()
        .is_none_or(|cur| ollama_version_is_newer(&latest_ver, cur));

    if !needs_ollama_update {
        results.push(InstallStepResult {
            name: format!(
                "Ollama up to date ({})",
                installed_ver.as_deref().unwrap_or(&latest_ver)
            ),
            ok: true,
            output_tail: String::new(),
        });
    } else {
        let Some(url) = asset_url else {
            results.push(InstallStepResult {
                name: format!("Update Ollama → {latest_ver}"),
                ok: false,
                output_tail: format!(
                    "{OLLAMA_INSTALLER_ASSET} asset not found in release {latest_ver}"
                ),
            });
            return Ok(results);
        };

        let temp_dir = std::env::temp_dir().join(format!("csk-ollama-{}", uuid::Uuid::new_v4()));
        let installer_path = temp_dir.join(OLLAMA_INSTALLER_ASSET);

        if let Err(e) = download_to_file(&client, &url, installer_path.clone()).await {
            let _ = fs::remove_dir_all(&temp_dir);
            results.push(InstallStepResult {
                name: format!("Update Ollama → {latest_ver}"),
                ok: false,
                output_tail: e,
            });
            return Ok(results);
        }

        let install_res = tokio::task::spawn_blocking(move || {
            let res = run_ollama_installer_blocking(&installer_path, &latest_ver);
            let _ = fs::remove_dir_all(&temp_dir);
            res
        })
        .await
        .map_err(|e| format!("task join: {e}"))?;

        let ok = install_res.ok;
        results.push(install_res);
        if !ok {
            return Ok(results);
        }
    }

    // Ensure Ollama server is running before pull/create
    if let Err(e) = ensure_ollama_running(&client).await {
        results.push(InstallStepResult {
            name: "Start Ollama server".to_string(),
            ok: false,
            output_tail: e,
        });
        return Ok(results);
    }

    // (2) Pull base model
    let pull_res = tokio::task::spawn_blocking(run_ollama_pull_blocking)
        .await
        .map_err(|e| format!("task join: {e}"))?;
    let ok = pull_res.ok;
    results.push(pull_res);
    if !ok {
        return Ok(results);
    }

    // (3) Recreate qwen4-pi
    let create_res = tokio::task::spawn_blocking(run_ollama_create_blocking)
        .await
        .map_err(|e| format!("task join: {e}"))?;
    let ok = create_res.ok;
    results.push(create_res);
    if !ok {
        return Ok(results);
    }

    // (4) Update Pi stack
    let pi_res = tokio::task::spawn_blocking(move || {
        let outcome = run_pi_stack_update_blocking(&mut results);
        (outcome, results)
    })
    .await
    .map_err(|e| format!("task join: {e}"))?;

    let (outcome, mut results) = pi_res;
    if let Err(e) = outcome {
        results.push(InstallStepResult {
            name: "Update Pi stack".to_string(),
            ok: false,
            output_tail: e,
        });
    }

    Ok(results)
}

/// Open `pi --model ollama/qwen4-pi` in `path` inside Windows Terminal or a
/// visible `cmd /k` fallback window (S2).
#[tauri::command]
pub async fn open_local_shell(path: String) -> Result<(), String> {
    let canonical = validate_open_path(&path)?;
    let client = reqwest::Client::new();
    ensure_ollama_running(&client).await?;

    tokio::task::spawn_blocking(move || -> Result<(), String> {
        if redirection_guard_enforced() {
            return Err("Windows turned on a protection (RedirectionGuard) for Claude Startup Kit and the automatic restart did not clear it, so Gentle Shell cannot start from it. Quit Claude Startup Kit from the tray icon and open it again.".to_string());
        }
        let launcher = resolve_gentle_shell().ok_or_else(|| {
            "Gentle Shell is not installed. Install it with the official installer from github.com/Gentleman-Programming/gentle-shell/releases, then try again.".to_string()
        })?;
        let launcher = launcher.to_string_lossy().into_owned();
        let wt_path = resolve_windows_terminal();
        let (program, args) = build_open_local_shell_launch(wt_path.as_deref(), &launcher);

        // Deliberately do NOT use silent_command / CREATE_NO_WINDOW so the terminal
        // window is visible for interactive input. CSK is a GUI process, so a
        // console child (cmd/powershell) gets its own new console window. The
        // project folder is passed only as the working directory, never as text.
        let mut cmd = std::process::Command::new(&program);
        cmd.args(&args).current_dir(&canonical);
        cmd.spawn().map_err(|e| format_spawn_error(&program, &e))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("task join: {e}"))?
}

/// Validate a new project folder name: one path segment, legal on Windows.
/// Returns the trimmed name.
pub(crate) fn validate_project_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("Write a name for the project.".to_string());
    }
    if name == "." || name == ".." || name.starts_with('-') {
        return Err(format!("\"{name}\" is not a valid folder name."));
    }
    if name.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control()) {
        return Err(format!("\"{name}\" has characters Windows does not allow in folder names."));
    }
    if name.ends_with('.') || name.chars().count() > 120 {
        return Err(format!("\"{name}\" is not a valid folder name."));
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        return Err(format!("\"{name}\" is a reserved name on Windows."));
    }
    Ok(name.to_string())
}

/// Create `<parent>/<name>` for a new project and return its canonical path.
/// Refuses an existing folder so a typo never lands inside another project.
#[tauri::command]
pub async fn create_project_folder(parent: String, name: String) -> Result<String, String> {
    let parent = validate_open_path(&parent)?;
    let name = validate_project_name(&name)?;
    tokio::task::spawn_blocking(move || -> Result<String, String> {
        if !parent.is_dir() {
            return Err(format!("{} is not a folder.", parent.display()));
        }
        let dir = parent.join(&name);
        if dir.exists() {
            return Err(format!("{} already exists.", dir.display()));
        }
        fs::create_dir(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let canonical = validate_open_path(&dir.to_string_lossy())?;
        Ok(canonical.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("task join: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare_handles_tags_and_numeric_segments() {
        assert_eq!(normalize_version_tag("v0.40.22"), "0.40.22");
        assert_eq!(normalize_version_tag(" 0.40.22 "), "0.40.22");

        assert!(ollama_version_is_newer("v0.40.22", "0.40.16"));
        assert!(ollama_version_is_newer("0.40.22", "0.40.16"));
        assert!(ollama_version_is_newer("0.40.10", "0.40.2"));
        assert!(ollama_version_is_newer("0.41.0", "0.40.99"));
        assert!(ollama_version_is_newer("1.0.0", "0.99.99"));
        assert!(ollama_version_is_newer("0.40.22", ""));

        assert!(!ollama_version_is_newer("0.40.22", "0.40.22"));
        assert!(!ollama_version_is_newer("v0.40.22", "0.40.22"));
        assert!(!ollama_version_is_newer("0.40.16", "0.40.22"));
        assert!(!ollama_version_is_newer("1.0", "1.0.0"));
        assert!(!ollama_version_is_newer("", "0.40.22"));
        assert!(!ollama_version_is_newer("", ""));
        assert!(!ollama_version_is_newer("v0.40.22-rc1", "0.40.22"));
        assert!(ollama_version_is_newer("0.40.22", "0.40.22-rc1"));
    }

    #[test]
    fn modelfile_matches_spec() {
        let mf = qwen4_pi_modelfile();
        let lines: Vec<&str> = mf.lines().collect();
        assert_eq!(
            lines,
            vec![
                "FROM qwen4:35b-a3b",
                "PARAMETER num_ctx 131072",
                "PARAMETER draft_num_predict 0",
            ]
        );
    }

    #[test]
    fn models_json_merge_creates_file_when_missing() {
        let out = merge_models_json(None).expect("create new models.json");
        assert!(models_json_has_qwen4_pi(&out));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["$schema"].as_str(),
            Some("https://pi.dev/schemas/models.schema.json")
        );
        let ollama = &v["providers"]["ollama"];
        assert_eq!(ollama["baseUrl"].as_str(), Some("http://localhost:11434/v1"));
        assert_eq!(ollama["api"].as_str(), Some("openai-completions"));
        assert_eq!(ollama["apiKey"].as_str(), Some("ollama"));
        let models = ollama["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"].as_str(), Some("qwen4-pi"));
        assert_eq!(
            models[0]["name"].as_str(),
            Some("Qwen4 35B-A3B 128K (local)")
        );
        assert_eq!(models[0]["reasoning"].as_bool(), Some(true));
        assert_eq!(models[0]["contextWindow"].as_u64(), Some(131072));
        assert_eq!(models[0]["maxTokens"].as_u64(), Some(8192));
        assert_eq!(models[0]["cost"]["input"].as_u64(), Some(0));
        assert_eq!(models[0]["cost"]["output"].as_u64(), Some(0));
        assert_eq!(models[0]["cost"]["cacheRead"].as_u64(), Some(0));
        assert_eq!(models[0]["cost"]["cacheWrite"].as_u64(), Some(0));
    }

    #[test]
    fn models_json_merge_adds_to_existing_provider_and_keeps_others() {
        let existing = r#"{
  "$schema": "https://pi.dev/schemas/models.schema.json",
  "providers": {
    "anthropic": {
      "apiKey": "secret",
      "models": [{"id": "claude-sonnet"}]
    },
    "ollama": {
      "baseUrl": "http://localhost:11434/v1",
      "api": "openai-completions",
      "apiKey": "ollama",
      "customField": 42,
      "models": [
        {"id": "llama3:8b", "name": "Llama 3"}
      ]
    }
  }
}"#;
        let out = merge_models_json(Some(existing)).expect("merge existing");
        assert!(models_json_has_qwen4_pi(&out));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["providers"]["anthropic"]["apiKey"], "secret");
        assert_eq!(v["providers"]["ollama"]["customField"], 42);
        let models = v["providers"]["ollama"]["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "llama3:8b");
        assert_eq!(models[1]["id"], "qwen4-pi");
    }

    #[test]
    fn models_json_merge_replaces_existing_qwen4_pi_entry() {
        let existing = r#"{
  "providers": {
    "ollama": {
      "baseUrl": "http://127.0.0.1:11434/v1",
      "api": "openai-completions",
      "apiKey": "ollama",
      "models": [
        {"id": "llama3:8b"},
        {"id": "qwen4-pi", "contextWindow": 8192, "name": "stale"},
        {"id": "mistral"}
      ]
    }
  }
}"#;
        let out = merge_models_json(Some(existing)).expect("replace qwen4-pi");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["providers"]["ollama"]["baseUrl"],
            "http://127.0.0.1:11434/v1"
        );
        let models = v["providers"]["ollama"]["models"].as_array().unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0]["id"], "llama3:8b");
        assert_eq!(models[1]["id"], "qwen4-pi");
        assert_eq!(models[1]["contextWindow"], 131072);
        // Without it Pi never sends images to the model, which does see them
        assert_eq!(models[1]["input"], json!(["text", "image"]));
        assert_eq!(models[1]["name"], "Qwen4 35B-A3B 128K (local)");
        assert_eq!(models[2]["id"], "mistral");
    }

    #[test]
    fn models_json_merge_creates_ollama_provider_when_missing() {
        let existing = r#"{
  "providers": {
    "openai": {"apiKey": "sk-test"}
  }
}"#;
        let out = merge_models_json(Some(existing)).expect("create ollama provider");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["providers"]["openai"]["apiKey"], "sk-test");
        assert_eq!(
            v["providers"]["ollama"]["baseUrl"],
            "http://localhost:11434/v1"
        );
        assert_eq!(v["providers"]["ollama"]["api"], "openai-completions");
        assert_eq!(v["providers"]["ollama"]["apiKey"], "ollama");
        assert!(models_json_has_qwen4_pi(&out));
    }

    #[test]
    fn launch_args_wt_and_cmd_fallback() {
        // The button opens Gentle Shell, not bare pi: `gentle-shell -- <pi args>`.
        // The project directory never travels on the command line (a path with
        // `&`, `%` or `;` would be reinterpreted by cmd.exe or wt.exe): the
        // process is started with `current_dir` and wt.exe gets `-d .`.
        let gs = r"C:\Users\me\.gentle-shell-bundle\bin\gentle-shell.cmd";
        let (prog, args) = build_open_local_shell_launch(Some("wt.exe"), gs);
        assert_eq!(prog, "wt.exe");
        assert_eq!(
            args,
            vec!["-w", "new", "-d", ".", "cmd", "/k", gs, "--", "--model", "ollama/qwen4-pi"]
        );

        // Without Windows Terminal: no `cmd /c start` re-parse, the visible
        // console runs Gentle Shell directly.
        let (prog_fallback, args_fallback) = build_open_local_shell_launch(None, gs);
        assert_eq!(prog_fallback, "cmd");
        assert_eq!(
            args_fallback,
            vec!["/k", gs, "--", "--model", "ollama/qwen4-pi"]
        );
    }

    #[test]
    fn relaunch_only_when_enforced_and_not_looping() {
        assert!(!should_relaunch_for_redirection_guard(false, None));
        assert!(should_relaunch_for_redirection_guard(true, None));
        assert!(should_relaunch_for_redirection_guard(true, Some(600)));
        // A relaunch less than a minute ago did not clear the policy: stop.
        assert!(!should_relaunch_for_redirection_guard(true, Some(5)));
    }

    #[test]
    fn project_name_validation() {
        assert_eq!(validate_project_name("  mi-app  ").unwrap(), "mi-app");
        assert_eq!(validate_project_name("Mi App 2").unwrap(), "Mi App 2");
        for bad in ["", "   ", ".", "..", "a/b", r"a\b", "a:b", "a*b", "a?b", "a|b",
                    "a<b", "a>b", "a\"b", "con", "NUL", "com1", "LPT9.txt", "app.", "-rf"] {
            assert!(validate_project_name(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn gentle_shell_paths_follow_the_bundled_install() {
        let home = Path::new(r"C:\Users\me");
        assert_eq!(
            gentle_shell_bundle_launcher(home),
            home.join(".gentle-shell-bundle").join("bin").join("gentle-shell.cmd")
        );
        assert_eq!(
            gentle_shell_models_json_path(home),
            home.join(".gentle-shell").join("agent").join("models.json")
        );
    }

    #[test]
    fn parse_ollama_tags_detects_both_models() {
        let json = r#"{"models":[{"name":"qwen4:35b-a3b"},{"name":"qwen4-pi:latest"}]}"#;
        assert_eq!(parse_ollama_tags(json), (true, true));
        assert_eq!(
            parse_ollama_tags(r#"{"models":[{"name":"qwen4:35b-a3b"}]}"#),
            (true, false)
        );
        assert_eq!(parse_ollama_tags("{}"), (false, false));
        assert_eq!(parse_ollama_tags("not json"), (false, false));
    }

    #[test]
    fn extract_ollama_release_finds_version_and_setup_asset() {
        let json = r#"{
  "tag_name": "v0.40.22",
  "assets": [
    {"name": "ollama-linux-amd64.tgz", "browser_download_url": "https://example.com/linux.tgz"},
    {"name": "OllamaSetup.exe", "browser_download_url": "https://example.com/OllamaSetup.exe"}
  ]
}"#;
        let (ver, url) = extract_ollama_release(json).unwrap();
        assert_eq!(ver, "0.40.22");
        assert_eq!(url.as_deref(), Some("https://example.com/OllamaSetup.exe"));
    }
}
