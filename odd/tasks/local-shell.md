# local-shell — run gentle-shell (Pi + gentle-pi) fully local from CSK
Branch `feat/local-shell` (from `desktopapp`). Delivery: ask-on-risk. Checks: `cargo test --manifest-path src-tauri/Cargo.toml`, `cargo clippy --manifest-path src-tauri/Cargo.toml`, `pnpm typecheck`. Never run `pnpm build` / `cargo build`.

## Specs

- **S1** — User request: "Luego creame un tui para correr sheel con todo local" / "que se conecte a csk para acutalizar, upodatre, repara,etc". Chosen shape: "Botón en CSK" — CSK opens gentle-shell in a terminal already pointed at the local model; the Pi tab checks, updates and repairs Ollama, Qwen 4 and Pi.
- **S2** — Button placement: "En cada proyecto". In the Projects list, next to "Open in TUI", a new action **"Open local shell"** (es: "Abrir shell local") opens the official **Gentle Shell** (`gentle-shell -- --model ollama/qwen4-pi`) in that project folder (rewritten 2026-12-14, see L8: it used to open bare `pi`). It validates the path with `validate_open_path`, starts Ollama if it is not running, resolves the launcher from `~/.gentle-shell-bundle/bin/gentle-shell.cmd` then PATH, reports a clear error when Gentle Shell is not installed, and opens Windows Terminal (`wt.exe -d . cmd /k ...`), falling back to a visible `cmd /k` window when Windows Terminal is missing. The project folder is only the working directory, never an argument.
- **S3** — Pi tab gets a **"Local shell"** card showing status: Ollama installed + version, latest Ollama release (GitHub), Ollama server running, base model `qwen4:35b-a3b` present, shell model `qwen4-pi` present, `qwen4-pi` configured in `~/.pi/agent/models.json`, Pi version, Gentle Shell version (`gentle_shell_version`).
- **S4** — **Repair** button: idempotent steps, each reported as an `InstallStepResult` (same UI as "Install Pi"): (1) start Ollama if not running; (2) `ollama pull qwen4:35b-a3b` if missing; (3) recreate `qwen4-pi` from the Modelfile `FROM qwen4:35b-a3b` / `PARAMETER num_ctx 65536` / `PARAMETER draft_num_predict 0`; (4) merge the `qwen4-pi` entry into `models.json` without touching other providers or models.
- **S5** — **Update** button: (1) if GitHub's latest Ollama release is newer than the installed one, download the official `OllamaSetup.exe` from that release, stop the running Ollama processes, run it with `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`, then verify the new version; (2) `ollama pull qwen4:35b-a3b`; (3) recreate `qwen4-pi`; (4) run the existing Pi stack update (`update_pi_stack` logic).
- **S6** — Confirmations: the frontend asks before a step that downloads the ~35 GB base model (Repair when the base model is missing, and Update) and before Update closes Ollama.
- **S7** — Out of scope: choosing other models (always `qwen4-pi`), a GPU panel, anything ComfyUI.

### Contract (backend ↔ frontend)

Rust Tauri commands (registered in `generate_handler!`):

```rust
#[derive(serde::Serialize)]
struct LocalShellStatus {
    ollama_installed: bool,
    ollama_version: Option<String>,   // e.g. "0.40.22"
    ollama_latest: Option<String>,    // from GitHub releases/latest, None if offline
    ollama_running: bool,             // GET http://127.0.0.1:11434/api/version answers
    base_model_present: bool,         // "qwen4:35b-a3b" in /api/tags
    shell_model_present: bool,        // "qwen4-pi:latest" in /api/tags
    pi_model_configured: bool,        // models.json providers.ollama.models has id "qwen4-pi"
    pi_version: Option<String>,
}
async fn local_shell_status() -> Result<LocalShellStatus, String>
async fn repair_local_shell() -> Result<Vec<InstallStepResult>, String>   // S4
async fn update_local_shell() -> Result<Vec<InstallStepResult>, String>   // S5
async fn open_local_shell(path: String) -> Result<(), String>             // S2
```

Constants: base model `qwen4:35b-a3b`, shell model `qwen4-pi`, Pi model id `ollama/qwen4-pi`, `models.json` entry:
`{"id":"qwen4-pi","name":"Qwen4 35B-A3B 64K (local)","reasoning":true,"contextWindow":65536,"maxTokens":8192,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}}`; when the `ollama` provider is missing, create it with `"baseUrl":"http://localhost:11434/v1","api":"openai-completions","apiKey":"ollama"`.

## Tasks

| ID | Specs | Route | Status | Evidence |
|----|-------|-------|--------|----------|
| T1 | S2-S5, contract | delegated (agy, parallel unit, edit surface: `src-tauri/src/local_shell.rs` new + `src-tauri/src/lib.rs` registration only) | done | 69c3be0 + fix commit; 115 tests, clippy -D warnings clean |
| T2 | S2, S3, S6 | delegated (agy, parallel unit, edit surface: `src/views/v3/PiView.tsx`, `src/views/v3/ProjectsView.tsx`, `src/lib/i18n.ts`, optional new `src/views/v3/LocalShellCard.tsx`) | done | 69c3be0 + fix commit; pnpm typecheck clean |
| T3 | S1-S7 | inline seam check: cargo test + clippy + typecheck, manual smoke | done | seam checks green; smoke in `./dev.ps1` via WebView2 CDP (see L7) |

## Log

- L1 (2026-12-14, user, verbatim): "Luego creame un tui para correr sheel con todo local" / "que se conecte a csk para acutalizar, upodatre, repara,etc"
- L2 (2026-12-14): user picked "Botón en CSK (Recomendado)" and "En cada proyecto (Recomendado)"; approved the design with "dale, hacelo".
- L3: manual baseline proven the same day: Ollama 0.40.16→0.40.22 via silent OllamaSetup, `qwen4-pi` (64K) created, `pi --model ollama/qwen4-pi -p` with the full Gentle prompt answered LOCAL_OK in 92 s on Pi 1.10.0.
- L4: route evidence: two independent units with disjoint edit surfaces launched together (writer trigger a); workers run on agy Gemini per the user's standing rule.
- L5: Risk: item 5 (downloads and runs the Ollama installer). Independent verifier (agy Gemini, read-only): S1-S7 met, contract and update_pi_stack refactor OK; 1 blocker: the project path went unescaped on the `cmd /c start /D <dir>` command line (a folder named with `&` would run a command). Fixed in one correction batch: the path is never an argument any more (`current_dir` + `wt -d .`), which also removes wt's `;` split; plus the card no longer says "up to date" when Ollama is missing. RED (signature test) observed, then 115 tests + clippy + typecheck green. Recheck limited to the blocker: the path only reaches `current_dir`.
- L6: next step: manual smoke in the app (`./dev.ps1`): Pi tab card status, Repair, the per-project button with and without Windows Terminal.
- L7 (2026-12-14): smoke in the running dev app, driven through WebView2 remote debugging: the card shows all 7 rows correctly; Repair ran 4 steps OK with no confirmation (base model present) and left models.json semantically identical; the Update confirmation shows the expected text and Cancel starts nothing; the per-project button spawned `wt.exe -d . cmd /k ...\\pi.cmd --model ollama/qwen4-pi` and the tab opened as "π - chiptune-maker". `wt -d .` with WorkingDirectory `a&b;c` opened in exactly that folder (no injection).
- L8 (2026-12-14, user, verbatim): "y lo peor de todo seguis usando pi cuando te pedi gentle shell" → official Gentle Shell installed (5.3.0, isolated home ~/.gentle-shell/agent); then "dale, seguí con el botón y el release". The button now launches gentle-shell; Repair also writes qwen4-pi into ~/.gentle-shell/agent/models.json; status gains gentle_shell_version. `gentle-shell -- --model ollama/qwen4-pi -p` with the full Gentle prompt answered LOCAL_OK in 113 s. RED (missing gentle-shell path helpers) observed; 116 tests, clippy, typecheck green. The unpublished local v0.1.128 release commit and tag were dropped to re-release with this change.
