//! Monolith Remote: the narrow, authenticated API for the machine.
//!
//! This is the recovery path: it wakes nothing but it can suspend, reboot, power off,
//! switch between Gaming and Desktop Mode, and hold or release the manual suspend block
//! when everything else is broken. It therefore runs as its own process and unit, apart
//! from the lighting stack and the controller, and accepts only a fixed allow-list of
//! actions behind a bearer token. It listens on loopback only; Tailscale Serve exposes it.
//!
//! It is a drop-in replacement for the Python server it folded in: the same routes, JSON,
//! and status codes, so the Android shortcuts and the `monolith-remote` script (renamed 2026-09-21 from `monolithctl`, kept as a symlink alias) are unchanged.
//! `/status` keeps its original keys and adds a `lighting` summary.
//!
//! Since 2026-12-13 (owner's go, appliance remote): every device has its own token, so a lost
//! device is revoked alone, and requests log which device made them. The old single token file
//! still works, as the device `legacy`. `POST /key/{name}` and `POST /pointer` drive a virtual
//! keyboard and pointer, with their own allow-list (`remote_input`). `POST /text` types up to
//! 200 characters, without Ctrl/Alt/Super (owner, 2026-12-13: search in YouTube and Jellyfin).
//!
//! `GET /monitor` (2026-12-16, Pharos's Server tab): jobs, faults, machine, storage tiers, drives
//! and Uptime Kuma in one read-only reply (`monitor.rs`); `/status` is unchanged.

use crate::remote_input::{self, Sink};
use crate::{controller, gateway, monitor, sleep_policy};
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

const DEFAULT_PORT: u16 = 8787;
const MANUAL_BLOCK_UNIT: &str = "monolith-suspend-block.service";
const MANUAL_BLOCK_RUNTIME_SECONDS: f64 = 12.0 * 60.0 * 60.0;
/// An accepted action runs this long after the reply, so the caller receives its 202 first.
const ACTION_DELAY: Duration = Duration::from_millis(500);
/// `/status` must never hang on the lighting stack, which is exactly what may be broken.
const LIGHTING_TIMEOUT: Duration = Duration::from_secs(2);

/// The allow-list, in the order `/status` reports it.
const ACTIONS: [(&str, &[&str]); 7] = [
    ("/suspend", &["systemctl", "suspend"]),
    ("/reboot", &["systemctl", "reboot"]),
    ("/shutdown", &["systemctl", "poweroff"]),
    ("/desktop", &["steamosctl", "switch-to-desktop-mode"]),
    ("/gaming", &["steamosctl", "switch-to-game-mode"]),
    ("/suspend-block", &["systemctl", "--user", "start", MANUAL_BLOCK_UNIT]),
    ("/suspend-unblock", &["systemctl", "--user", "stop", MANUAL_BLOCK_UNIT]),
];

struct AppState {
    /// (device, token) pairs.
    tokens: Vec<(String, String)>,
    input: Arc<dyn Sink>,
    /// Whether to type for US-International; a function so tests can fix it.
    layout: Probe<bool>,
    /// The media app in front, for per-app keys (seek, chapters).
    app: Probe<remote_input::App>,
    /// Toggle the system mute.
    mute: Probe<Result<(), String>>,
    /// Active block-mode sleep inhibitors, as (who, why).
    sleep_blocks: Probe<Result<Vec<(String, String)>, String>>,
    /// Suspend over the watchdog's job block for the named device (the sleep policy's yield).
    suspend_over_job: fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>,
    /// Seek the playing media player by microseconds; returns its bus name.
    seek: fn(i64) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>,
    actions: Vec<(String, Vec<String>)>,
    action_delay: Duration,
}

type Shared = Arc<AppState>;
type Probe<T> = fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

impl AppState {
    fn production(tokens: Vec<(String, String)>) -> Self {
        let actions = ACTIONS.iter().map(|(path, argv)| ((*path).to_owned(), argv.iter().map(|word| (*word).to_owned()).collect())).collect();
        Self { tokens, input: Arc::new(remote_input::Uinput::new()), layout: || Box::pin(layout_is_international()), app: || Box::pin(media_app()), mute: || Box::pin(toggle_mute()), seek: |offset| Box::pin(mpris_seek(offset)), sleep_blocks: || Box::pin(async { sleep_policy::list_inhibitors().await.and_then(|text| sleep_policy::sleep_blocks(&text)) }), suspend_over_job: |device| Box::pin(suspend_over_job(device)), actions, action_delay: ACTION_DELAY }
    }
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

async fn not_found() -> Response {
    reply(StatusCode::NOT_FOUND, json!({ "error": "not found" }))
}

fn unauthorized() -> Response {
    reply(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }))
}

/// Compare two byte strings without stopping at the first difference.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut difference = a.len() ^ b.len();
    for index in 0..a.len().max(b.len()) {
        difference |= usize::from(a.get(index).copied().unwrap_or(0) ^ b.get(index).copied().unwrap_or(0));
    }
    difference == 0
}

/// The device whose token the request carries. Every token is compared, so the time taken
/// does not tell which one nearly matched.
fn authenticated(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let given = headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok()).unwrap_or("");
    let mut found = None;
    for (device, token) in &state.tokens {
        if constant_time_eq(given.as_bytes(), format!("Bearer {token}").as_bytes()) && found.is_none() {
            found = Some(device.clone());
        }
    }
    found
}

async fn status(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if authenticated(&state, &headers).is_none() {
        return unauthorized();
    }
    let (block, lighting) = tokio::join!(manual_block_status(), lighting_status());
    let actions: Vec<&str> = state.actions.iter().map(|(path, _)| path.as_str()).collect();
    let mut keys: Vec<&str> = remote_input::KEYS.iter().map(|(name, _)| *name).collect();
    keys.push("mute");
    keys.extend(remote_input::combo_names());
    reply(StatusCode::OK, json!({ "status": "ok", "actions": actions, "manual_suspend_block": block, "lighting": lighting, "sleep_policy": sleep_policy_status(), "input": { "keys": keys, "pointer": "/pointer", "text": "/text" } }))
}

/// Everything Pharos's Server tab shows (`monitor.rs`). Read-only: any device token may ask.
async fn monitor_status(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if authenticated(&state, &headers).is_none() {
        return unauthorized();
    }
    let request = json!({ "op": "status" });
    let (block, controller, slow) = tokio::join!(manual_block_status(), ask(controller::call(&request)), monitor::slow_parts());
    reply(
        StatusCode::OK,
        json!({
            "status": "ok",
            "sleep_policy": sleep_policy_status(),
            "manual_suspend_block": block,
            "controller": monitor::controller(controller),
            "machine": monitor::machine(),
            "storage": slow["storage"],
            "drives": slow["drives"],
            "kuma": slow["kuma"],
        }),
    )
}

async fn action(State(state): State<Shared>, Path(name): Path<String>, RawQuery(query): RawQuery, headers: HeaderMap) -> Response {
    let path = format!("/{name}");
    // An unknown path is a 404 before authentication is even considered.
    let Some((_, argv)) = state.actions.iter().find(|(known, _)| *known == path) else { return not_found().await };
    let Some(device) = authenticated(&state, &headers) else { return unauthorized() };
    // Sleep blocks (owner's tests from Pharos, 2026-12-14). A suspend that logind would refuse is
    // refused here with who and why, instead of a 202 and a refusal that only reaches the log.
    // One exception: when the watchdog's job block is the only block and the caller asks with
    // `?over_job=1` (Pharos's hold-to-sleep), the Sleep wins over the job block as Steam's menu
    // Sleep does (owner decision 2026-12-07, extended to Pharos 2026-12-14), through the sleep
    // policy's yield: the job is frozen across the sleep, not ended. Any other holder (the manual
    // block, a compute job, Jellyfin's daily tasks, the SMART test) still refuses. Unreadable
    // inhibitors: no yield, plain systemctl, and logind decides.
    let mut over_job = false;
    if path == "/suspend" {
        match (state.sleep_blocks)().await {
            Err(error) => eprintln!("Action {path} requested by {device}: sleep inhibitors unreadable ({error}); logind decides"),
            Ok(blocks) if !blocks.is_empty() => {
                let only_job = blocks.iter().all(|(who, _)| who == sleep_policy::WATCHDOG_WHO);
                over_job = only_job && asks_over_job(query.as_deref());
                if !over_job {
                    eprintln!("Action {path} requested by {device}: refused, sleep is blocked ({blocks:?})");
                    let blocked_by: Vec<Value> = blocks.iter().map(|(who, why)| json!({ "who": who, "why": why })).collect();
                    return reply(StatusCode::CONFLICT, json!({ "error": "sleep is blocked", "blocked_by": blocked_by }));
                }
            }
            Ok(_) => {}
        }
    }
    let argv = argv.clone();
    let delay = state.action_delay;
    let over = state.suspend_over_job;
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        if over_job {
            eprintln!("Action {path} requested by {device}, over the job block");
            if let Err(error) = over(device).await {
                eprintln!("{path}: could not suspend over the job block: {error}");
            }
        } else {
            eprintln!("Action {path} requested by {device}");
            execute(&path, &argv).await;
        }
    });
    let mut body = json!({ "accepted": true, "action": name });
    if over_job {
        body["over_job"] = json!(true);
    }
    reply(StatusCode::ACCEPTED, body)
}

/// Whether the query string asks a Sleep to win over the job block (`over_job=1`).
fn asks_over_job(query: Option<&str>) -> bool {
    query.is_some_and(|query| query.split('&').any(|pair| pair == "over_job=1"))
}

async fn suspend_over_job(device: String) -> Result<(), String> {
    sleep_policy::suspend_over_job_block("remote", "for Monolith Remote's Sleep", &format!("Sleep from Monolith Remote ({device}) over the job block")).await
}

async fn execute(action: &str, argv: &[String]) {
    eprintln!("Executing action: {action}");
    match Command::new(&argv[0]).args(&argv[1..]).stdin(Stdio::null()).output().await {
        Ok(output) => {
            let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            eprintln!("{action}: exit={} output={}", output.status.code().map_or_else(|| "signal".to_owned(), |code| code.to_string()), text.trim());
        }
        Err(error) => eprintln!("{action}: could not run {}: {error}", argv[0]),
    }
}

async fn send_input(state: &AppState, events: Vec<remote_input::Event>) -> Result<(), String> {
    if events.is_empty() {
        return Ok(());
    }
    let input = state.input.clone();
    tokio::task::spawn_blocking(move || input.send(&events)).await.map_err(|error| format!("input task: {error}"))?
}

/// The media app from the running Flatpaks and a `decktube` process; `Any` when that can't be told.
async fn media_app() -> remote_input::App {
    let flatpaks = Command::new("flatpak").args(["ps", "--columns=application"]).stdin(Stdio::null()).output();
    let listing = match timeout(Duration::from_secs(3), flatpaks).await {
        Ok(Ok(output)) if output.status.success() => String::from_utf8_lossy(&output.stdout).into_owned(),
        _ => return remote_input::App::Any,
    };
    let decktube = Command::new("pgrep").args(["-x", "decktube"]).stdin(Stdio::null()).output();
    let decktube = matches!(timeout(Duration::from_secs(3), decktube).await, Ok(Ok(output)) if output.status.success());
    remote_input::app_from(&listing, decktube)
}

/// Toggle mute on the default output (the TV in Gaming Mode).
async fn toggle_mute() -> Result<(), String> {
    let run = Command::new("wpctl").args(["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"]).stdin(Stdio::null()).output();
    match timeout(Duration::from_secs(3), run).await {
        Ok(Ok(output)) if output.status.success() => Ok(()),
        Ok(Ok(output)) => Err(format!("wpctl: {}", String::from_utf8_lossy(&output.stderr).trim())),
        Ok(Err(error)) => Err(format!("wpctl: {error}")),
        Err(_) => Err("wpctl: timed out".to_owned()),
    }
}

/// How far the skip buttons seek where there are no seek keys.
const SEEK_STEP_US: i64 = 10_000_000;

async fn busctl<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Result<String, String> {
    let run = Command::new("busctl").arg("--user").args(args).stdin(Stdio::null()).output();
    match timeout(Duration::from_secs(3), run).await {
        Ok(Ok(output)) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
        Ok(Ok(output)) => Err(format!("busctl: {}", String::from_utf8_lossy(&output.stderr).trim())),
        Ok(Err(error)) => Err(format!("busctl: {error}")),
        Err(_) => Err("busctl: timed out".to_owned()),
    }
}

/// MPRIS player names in `busctl --user list --no-legend` output.
fn mpris_names(listing: &str) -> Vec<String> {
    listing.lines().filter_map(|line| line.split_whitespace().next()).filter(|name| name.starts_with("org.mpris.MediaPlayer2.")).map(str::to_owned).collect()
}

/// The player to seek: the first one playing, else the first one paused.
fn pick_player(players: &[(String, String)]) -> Option<String> {
    let first = |wanted: &str| players.iter().find(|(_, status)| status.contains(wanted)).map(|(name, _)| name.clone());
    first("\"Playing\"").or_else(|| first("\"Paused\""))
}

/// Seek the playing media player through MPRIS (the system media-player interface), for apps
/// with no seek keys. Not for YouTube: there it only moved the video element and YouTube's
/// player put playback back (owner, 2026-12-13); YouTube gets its own L/J keys instead.
async fn mpris_seek(offset_us: i64) -> Result<String, String> {
    let mut players = Vec::new();
    for name in mpris_names(&busctl(&["list", "--no-pager", "--no-legend"]).await?) {
        let status = busctl(&["get-property", &name, "/org/mpris/MediaPlayer2", "org.mpris.MediaPlayer2.Player", "PlaybackStatus"]).await.unwrap_or_default();
        players.push((name, status));
    }
    let Some(name) = pick_player(&players) else { return Err("no media player is playing".to_owned()) };
    busctl(&seek_args(&name, offset_us)).await?;
    Ok(name)
}

/// busctl's arguments for an MPRIS seek. The `--` matters: without it busctl reads a negative
/// offset ("-10000000") as an option and refuses, which broke skip back (owner, 2026-12-13).
fn seek_args(name: &str, offset_us: i64) -> Vec<String> {
    ["call", "--", name, "/org/mpris/MediaPlayer2", "org.mpris.MediaPlayer2.Player", "Seek", "x"].iter().map(|arg| (*arg).to_owned()).chain([offset_us.to_string()]).collect()
}

async fn key(State(state): State<Shared>, Path(name): Path<String>, headers: HeaderMap) -> Response {
    // Like an unknown action, an unknown key is a 404 before authentication.
    let code = remote_input::key_code(&name);
    let is_combo = remote_input::combo(&name, remote_input::App::Any).is_some();
    if code.is_none() && !is_combo && name != "mute" {
        return not_found().await;
    }
    if authenticated(&state, &headers).is_none() {
        return unauthorized();
    }
    if name == "mute" {
        return match (state.mute)().await {
            Ok(()) => reply(StatusCode::OK, json!({ "ok": true, "key": name })),
            Err(error) => input_unavailable(error),
        };
    }
    if let Some(code) = code {
        return match send_input(&state, vec![remote_input::Event::Tap(code)]).await {
            Ok(()) => reply(StatusCode::OK, json!({ "ok": true, "key": name })),
            Err(error) => input_unavailable(error),
        };
    }
    let app = if remote_input::combo_is_per_app(&name) { (state.app)().await } else { remote_input::App::Any };
    match remote_input::combo(&name, app).flatten() {
        Some(combo) => match send_input(&state, vec![remote_input::Event::Chord(combo)]).await {
            Ok(()) => reply(StatusCode::OK, json!({ "ok": true, "key": name, "app": app.name() })),
            Err(error) => input_unavailable(error),
        },
        None if name == "seekforward" || name == "seekback" => {
            let offset = if name == "seekforward" { SEEK_STEP_US } else { -SEEK_STEP_US };
            match (state.seek)(offset).await {
                Ok(player) => reply(StatusCode::OK, json!({ "ok": true, "key": name, "app": app.name(), "player": player })),
                Err(error) => reply(StatusCode::OK, json!({ "ok": true, "key": name, "app": app.name(), "sent": false, "error": error })),
            }
        }
        None => reply(StatusCode::OK, json!({ "ok": true, "key": name, "app": app.name(), "sent": false })),
    }
}

async fn pointer(State(state): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    if authenticated(&state, &headers).is_none() {
        return unauthorized();
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => return reply(StatusCode::BAD_REQUEST, json!({ "error": format!("invalid JSON: {error}") })),
    };
    let events = match remote_input::pointer_events(&parsed) {
        Ok(events) => events,
        Err(error) => return reply(StatusCode::BAD_REQUEST, json!({ "error": error })),
    };
    match send_input(&state, events).await {
        Ok(()) => reply(StatusCode::OK, json!({ "ok": true })),
        Err(error) => input_unavailable(error),
    }
}

/// Gaming Mode runs gamescope, taken to be plain US; the desktop is US-International.
async fn layout_is_international() -> bool {
    match Command::new("pgrep").args(["-x", "gamescope-wl"]).stdin(Stdio::null()).output().await {
        Ok(output) => !output.status.success(),
        Err(_) => true,
    }
}

async fn text(State(state): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(device) = authenticated(&state, &headers) else { return unauthorized() };
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => return reply(StatusCode::BAD_REQUEST, json!({ "error": format!("invalid JSON: {error}") })),
    };
    let Some(fields) = parsed.as_object() else { return reply(StatusCode::BAD_REQUEST, json!({ "error": "body must be a JSON object" })) };
    if fields.keys().any(|key| key != "text") {
        return reply(StatusCode::BAD_REQUEST, json!({ "error": "only the field \"text\" is allowed" }));
    }
    let Some(typed) = fields.get("text").and_then(Value::as_str) else { return reply(StatusCode::BAD_REQUEST, json!({ "error": "text must be a string" })) };
    if typed.chars().count() > remote_input::MAX_TEXT {
        return reply(StatusCode::BAD_REQUEST, json!({ "error": format!("text is longer than {} characters", remote_input::MAX_TEXT) }));
    }
    let intl = (state.layout)().await;
    let (events, skipped) = remote_input::text_events(typed, intl);
    eprintln!("Text from {device}: {} characters, {skipped} skipped, layout {}", typed.chars().count(), if intl { "us-intl" } else { "us" });
    match send_input(&state, events).await {
        Ok(()) => reply(StatusCode::OK, json!({ "ok": true, "typed": typed.chars().count() - skipped, "skipped": skipped })),
        Err(error) => input_unavailable(error),
    }
}

fn input_unavailable(error: String) -> Response {
    eprintln!("Monolith Remote input: {error}");
    reply(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": format!("input unavailable: {error}") }))
}

fn property<'a>(output: &'a str, name: &str) -> &'a str {
    let prefix = format!("{name}=");
    output.lines().find_map(|line| line.strip_prefix(prefix.as_str())).unwrap_or("")
}

fn monotonic_seconds() -> f64 {
    let mut spec = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime only writes into the timespec we pass it.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut spec) };
    spec.tv_sec as f64 + spec.tv_nsec as f64 / 1e9
}

/// Whether the manual suspend block is held, and how long until it expires on its own.
async fn manual_block_status() -> Value {
    let output = Command::new("systemctl")
        .args(["--user", "show", MANUAL_BLOCK_UNIT, "-p", "ActiveState", "-p", "ActiveEnterTimestampMonotonic"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await;
    let text = output.map(|output| String::from_utf8_lossy(&output.stdout).into_owned()).unwrap_or_default();
    let active = property(&text, "ActiveState") == "active";
    let started = property(&text, "ActiveEnterTimestampMonotonic").parse::<u64>().ok();
    let expires_in_seconds = match (active, started) {
        (true, Some(microseconds)) => Some((MANUAL_BLOCK_RUNTIME_SECONDS - (monotonic_seconds() - microseconds as f64 / 1e6)).max(0.0).round() as u64),
        _ => None,
    };
    json!({ "active": active, "reason": active.then_some("Manual remote suspend block"), "expires_in_seconds": expires_in_seconds })
}

// ---------------------------------------------------------------- the watchdog heartbeat

/// A heartbeat this stale (well over the watchdog's own 10 s health interval) means the
/// watchdog itself has stopped ticking, not merely that nothing has happened recently.
const WATCHDOG_STALE_AFTER: u64 = 30;

fn heartbeat_file_path() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(runtime).join("monolith-events/watchdog-status.json"))
}

fn watchdog_status() -> Value {
    match heartbeat_file_path() {
        Ok(path) => watchdog_status_at(&path),
        Err(error) => unreachable(error),
    }
}

fn watchdog_status_at(path: &std::path::Path) -> Value {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return unreachable(format!("{} does not exist; the watchdog may not have run yet", path.display())),
        Err(error) => return unreachable(format!("read {}: {error}", path.display())),
    };
    let body: Value = match serde_json::from_str(&text) {
        Ok(body) => body,
        Err(error) => return unreachable(format!("{}: invalid JSON: {error}", path.display())),
    };
    let Some(updated_at) = body["updated_at"].as_u64() else { return unreachable("heartbeat file has no updated_at".to_owned()) };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|duration| duration.as_secs()).unwrap_or(updated_at);
    let age_seconds = now.saturating_sub(updated_at);
    if age_seconds > WATCHDOG_STALE_AFTER {
        return unreachable(format!("heartbeat is {age_seconds} s old (stale after {WATCHDOG_STALE_AFTER} s)"));
    }
    json!({
        "reachable": true,
        "age_seconds": age_seconds,
        "suspended": body["suspended"],
        "controller_fault_active": body["controller_fault_active"],
        "last_error": body["last_error"],
        "jobs_blocking_sleep": body["jobs_blocking_sleep"],
    })
}

// ---------------------------------------------------------------- the sleep policy

/// `monolithd sleep-policy` rewrites its status every 5 s; older than this, it has stopped.
const SLEEP_POLICY_STALE_AFTER: u64 = 30;

fn sleep_policy_status() -> Value {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(runtime) => sleep_policy_status_at(&PathBuf::from(runtime).join("monolith-events/sleep-policy.json")),
        None => unreachable("XDG_RUNTIME_DIR is not set".to_owned()),
    }
}

/// The observer's verdict: its state, a one-line summary, and when it would suspend.
fn sleep_policy_status_at(path: &std::path::Path) -> Value {
    let body: Value = match std::fs::read_to_string(path).map_err(|error| error.to_string()).and_then(|text| serde_json::from_str(&text).map_err(|error| format!("invalid JSON: {error}"))) {
        Ok(body) => body,
        Err(error) => return unreachable(format!("{}: {error}", path.display())),
    };
    let Some(updated) = body["updated_unix"].as_u64() else { return unreachable("sleep policy status has no updated_unix".to_owned()) };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|duration| duration.as_secs()).unwrap_or(updated);
    let age_seconds = now.saturating_sub(updated);
    if age_seconds > SLEEP_POLICY_STALE_AFTER {
        return unreachable(format!("sleep policy status is {age_seconds} s old (stale after {SLEEP_POLICY_STALE_AFTER} s)"));
    }
    json!({
        "reachable": true,
        "age_seconds": age_seconds,
        "mode": body["mode"],
        "state": body["state"],
        "summary": body["summary"],
        "quiet_minutes": body["quiet_minutes"],
        "would_suspend_at_unix": if body["state"] == "counting" { body["detail"].clone() } else { Value::Null },
        "restarted_by": body["restarted_by"],
    })
}

// ---------------------------------------------------------------- the lighting summary


async fn ask<F: std::future::Future<Output = Result<Value, String>>>(request: F) -> Result<Value, String> {
    timeout(LIGHTING_TIMEOUT, request).await.unwrap_or_else(|_| Err("no answer in time".to_owned()))
}

/// A compact view of the lighting stack and the controller. Either may be down, and that
/// is exactly when this API is needed, so each is reported as unreachable, never as an error.
async fn lighting_status() -> Value {
    let request = json!({ "op": "status" });
    let (gateway, controller) = tokio::join!(ask(gateway::call(&request)), ask(controller::call(&request)));
    json!({ "gateway": summarize_gateway(gateway), "controller": summarize_controller(controller), "watchdog": watchdog_status() })
}

fn unreachable(error: String) -> Value {
    json!({ "reachable": false, "error": error })
}

fn summarize_gateway(status: Result<Value, String>) -> Value {
    let status = match status {
        Ok(status) if status["ok"] == Value::Bool(true) => status,
        Ok(status) => return unreachable(status["error"].as_str().unwrap_or("status failed").to_owned()),
        Err(error) => return unreachable(error),
    };
    let zones: Map<String, Value> = status["zones"].as_object().map(|zones| zones.iter().map(|(zone, entry)| (zone.clone(), entry["owner"].clone())).collect()).unwrap_or_default();
    let sets: Map<String, Value> = status["ambient_sets"]
        .as_object()
        .map(|sets| sets.iter().map(|(name, entry)| (name.clone(), json!({ "members": entry["members"], "period_ms": entry["period_ms"] }))).collect())
        .unwrap_or_default();
    json!({
        "reachable": true,
        "mode": status["mode"],
        "qlc_reachable": status["qlc_reachable"],
        "output": { "state": status["output"]["state"], "reconnects": status["output"]["reconnects"], "failures_in_a_row": status["output"]["failures_in_a_row"], "last_error": status["output"]["last_error"] },
        "calibration": status["calibration"]["state"],
        "zones": zones,
        "ambient_sets": sets,
    })
}

fn summarize_controller(status: Result<Value, String>) -> Value {
    let status = match status {
        Ok(status) if status["ok"] == Value::Bool(true) => status,
        Ok(status) => return unreachable(status["error"].as_str().unwrap_or("status failed").to_owned()),
        Err(error) => return unreachable(error),
    };
    json!({
        "reachable": true,
        "ambient": status["ambient"],
        "paused": status["paused"],
        "waiting": status["waiting"],
        "zones": status["zones"],
        "jobs": status["jobs"],
        "failed_jobs": status["failures"].as_array().map_or(0, Vec::len),
    })
}

// ---------------------------------------------------------------- serving

fn router(state: Shared) -> Router {
    Router::new()
        .route("/status", get(status))
        .route("/monitor", get(monitor_status))
        .route("/{action}", post(action))
        .route("/key/{name}", post(key))
        .route("/pointer", post(pointer))
        .route("/text", post(text))
        .fallback(not_found)
        .method_not_allowed_fallback(not_found)
        .with_state(state)
}

fn config_dir() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".config/monolith-remote"))
}

/// The tokens in `directory`: the old single `token` file as the device `legacy`, then one
/// file per device in `tokens/`, named after the device (lowercase letters, digits, `-`).
/// Empty files, hidden files and badly named files are skipped with a note. At least one
/// token must exist.
fn load_tokens(directory: &std::path::Path) -> Result<Vec<(String, String)>, String> {
    let read = |path: &std::path::Path| std::fs::read_to_string(path).map(|text| text.trim().to_owned());
    let mut tokens = Vec::new();
    match read(&directory.join("token")) {
        Ok(token) if !token.is_empty() => tokens.push(("legacy".to_owned(), token)),
        Ok(_) => eprintln!("Monolith Remote: {} is empty, skipped", directory.join("token").display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("read {}: {error}", directory.join("token").display())),
    }
    let devices = directory.join("tokens");
    let mut names: Vec<String> = match std::fs::read_dir(&devices) {
        Ok(entries) => entries.filter_map(|entry| entry.ok()).filter_map(|entry| entry.file_name().into_string().ok()).collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(format!("read {}: {error}", devices.display())),
    };
    names.sort();
    for name in names {
        if name.starts_with('.') {
            continue;
        }
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') || name == "legacy" {
            eprintln!("Monolith Remote: token file {name:?} skipped: device names are lowercase letters, digits and '-', and not 'legacy'");
            continue;
        }
        let token = read(&devices.join(&name)).map_err(|error| format!("read {}: {error}", devices.join(&name).display()))?;
        if token.is_empty() {
            eprintln!("Monolith Remote: token file {name:?} is empty, skipped");
            continue;
        }
        if tokens.iter().any(|(_, known)| *known == token) {
            return Err(format!("token file {name:?} repeats another device's token; give each device its own"));
        }
        tokens.push((name, token));
    }
    if tokens.is_empty() {
        return Err(format!("no tokens: neither {} nor any file in {}", directory.join("token").display(), devices.display()));
    }
    Ok(tokens)
}

/// `monolithd remote [PORT]`: serve the API on loopback until stopped.
pub async fn run(port: Option<String>) -> Result<(), String> {
    let port = match port {
        None => DEFAULT_PORT,
        Some(text) => text.parse::<u16>().map_err(|_| format!("{text:?} is not a port number"))?,
    };
    let tokens = load_tokens(&config_dir()?)?;
    eprintln!("Monolith Remote devices: {}", tokens.iter().map(|(device, _)| device.as_str()).collect::<Vec<_>>().join(", "));
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(address).await.map_err(|error| format!("bind {address}: {error}"))?;
    eprintln!("Monolith Remote listening on {address}");
    axum::serve(listener, router(Arc::new(AppState::production(tokens)))).await.map_err(|error| format!("serve: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    const TOKEN: &str = "test-token-value";
    const PAD_TOKEN: &str = "pad-token-value";

    /// Records input events instead of creating a device; `fail` makes it refuse.
    #[derive(Default)]
    struct Recorder {
        events: std::sync::Mutex<Vec<remote_input::Event>>,
        fail: bool,
    }
    impl Sink for Recorder {
        fn send(&self, events: &[remote_input::Event]) -> Result<(), String> {
            if self.fail {
                return Err("no device".to_owned());
            }
            self.events.lock().unwrap().extend_from_slice(events);
            Ok(())
        }
    }

    /// A server whose actions only append their name to a file, so nothing real is ever suspended.
    async fn serve(directory: &std::path::Path, delay: Duration) -> SocketAddr {
        serve_with(directory, delay, Arc::new(Recorder::default())).await
    }

    async fn serve_with(directory: &std::path::Path, delay: Duration, input: Arc<dyn Sink>) -> SocketAddr {
        let actions = ACTIONS
            .iter()
            .map(|(path, _)| ((*path).to_owned(), vec!["sh".to_owned(), "-c".to_owned(), format!("echo {path} >> {}", directory.join("ran").display())]))
            .collect();
        let tokens = vec![("legacy".to_owned(), TOKEN.to_owned()), ("pad".to_owned(), PAD_TOKEN.to_owned())];
        let state = Arc::new(AppState { tokens, input, layout: || Box::pin(async { true }), app: || Box::pin(async { remote_input::App::Jellyfin }), mute: || Box::pin(async { Ok(()) }), seek: |_| Box::pin(async { Ok("org.mpris.MediaPlayer2.test".to_owned()) }), sleep_blocks: || Box::pin(async { Ok(Vec::new()) }), suspend_over_job: |_| Box::pin(async { Ok(()) }), actions, action_delay: delay });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
        address
    }

    fn scratch(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("monolithd-remote-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    async fn http(address: SocketAddr, method: &str, path: &str, authorization: Option<&str>) -> (u16, Value) {
        http_body(address, method, path, authorization, "").await
    }

    async fn http_body(address: SocketAddr, method: &str, path: &str, authorization: Option<&str>, body: &str) -> (u16, Value) {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let header = authorization.map(|value| format!("Authorization: {value}\r\n")).unwrap_or_default();
        stream.write_all(format!("{method} {path} HTTP/1.1\r\nHost: test\r\n{header}Connection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        let status = raw.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = raw.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(raw.to_ascii_lowercase().contains("content-type: application/json"), "{raw}");
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    fn bearer() -> String {
        format!("Bearer {TOKEN}")
    }

    fn ran(directory: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(directory.join("ran")).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    #[tokio::test]
    async fn monitor_needs_a_token_and_answers_with_every_part() {
        let address = serve(&scratch("monitor"), Duration::ZERO).await;
        for authorization in [None, Some("Bearer wrong")] {
            assert_eq!(http(address, "GET", "/monitor", authorization).await, (401, json!({ "error": "unauthorized" })), "{authorization:?}");
        }
        assert_eq!(http(address, "POST", "/monitor", Some(&bearer())).await.0, 404, "read-only");
        let (code, body) = http(address, "GET", "/monitor", Some(&format!("Bearer {PAD_TOKEN}"))).await;
        assert_eq!(code, 200);
        for part in ["sleep_policy", "manual_suspend_block", "controller", "machine", "storage", "drives", "kuma"] {
            assert!(body[part].is_object(), "{part}: {body}");
        }
    }

    #[tokio::test]
    async fn status_needs_the_right_token_and_keeps_its_original_keys() {
        let address = serve(&scratch("status"), Duration::ZERO).await;
        for authorization in [None, Some("Bearer wrong"), Some("Bearer"), Some(TOKEN), Some("bearer test-token-value")] {
            assert_eq!(http(address, "GET", "/status", authorization).await, (401, json!({ "error": "unauthorized" })), "{authorization:?}");
        }
        let (code, body) = http(address, "GET", "/status", Some(&bearer())).await;
        assert_eq!(code, 200);
        assert_eq!(body["status"], "ok");
        assert_eq!(
            body["actions"],
            json!(["/suspend", "/reboot", "/shutdown", "/desktop", "/gaming", "/suspend-block", "/suspend-unblock"]),
            "the allow-list, in its original order"
        );
        assert!(body["manual_suspend_block"]["active"].is_boolean());
        assert!(body["manual_suspend_block"].get("reason").is_some() && body["manual_suspend_block"].get("expires_in_seconds").is_some());
        assert!(body["lighting"]["gateway"]["reachable"].is_boolean() && body["lighting"]["controller"]["reachable"].is_boolean() && body["lighting"]["watchdog"]["reachable"].is_boolean());
    }

    #[tokio::test]
    async fn unknown_paths_and_wrong_methods_are_404_before_authentication() {
        let address = serve(&scratch("notfound"), Duration::ZERO).await;
        for (method, path) in [("GET", "/"), ("GET", "/nope"), ("GET", "/suspend"), ("GET", "/health"), ("POST", "/nope"), ("POST", "/status"), ("POST", "/"), ("GET", "/key/up"), ("GET", "/pointer"), ("POST", "/key/sysrq"), ("POST", "/key/"), ("POST", "/key/up/down")] {
            assert_eq!(http(address, method, path, None).await, (404, json!({ "error": "not found" })), "{method} {path}");
        }
    }

    #[tokio::test]
    async fn an_unauthenticated_action_is_refused_and_never_runs() {
        let directory = scratch("refused");
        let address = serve(&directory, Duration::ZERO).await;
        for authorization in [None, Some("Bearer wrong")] {
            assert_eq!(http(address, "POST", "/suspend", authorization).await, (401, json!({ "error": "unauthorized" })));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(ran(&directory).is_empty());
    }

    #[tokio::test]
    async fn an_accepted_action_replies_first_and_runs_afterwards() {
        let directory = scratch("accepted");
        let address = serve(&directory, Duration::from_millis(300)).await;
        assert_eq!(http(address, "POST", "/reboot", Some(&bearer())).await, (202, json!({ "accepted": true, "action": "reboot" })));
        assert!(ran(&directory).is_empty(), "the action must not have run when the reply arrives");
        for _ in 0..40 {
            if !ran(&directory).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(ran(&directory), vec!["/reboot"]);
    }

    #[tokio::test]
    async fn every_allow_listed_action_is_accepted_and_only_those() {
        let directory = scratch("all");
        let address = serve(&directory, Duration::ZERO).await;
        for (path, _) in ACTIONS {
            let (code, body) = http(address, "POST", path, Some(&bearer())).await;
            assert_eq!((code, body["action"].clone()), (202, json!(path.trim_start_matches('/'))), "{path}");
        }
        assert_eq!(http(address, "POST", "/poweroff", Some(&bearer())).await.0, 404, "anything else is refused");
        tokio::time::sleep(Duration::from_millis(400)).await;
        let mut done = ran(&directory);
        done.sort();
        let mut expected: Vec<String> = ACTIONS.iter().map(|(path, _)| (*path).to_owned()).collect();
        expected.sort();
        assert_eq!(done, expected);
    }

    #[test]
    fn token_comparison_is_exact() {
        assert!(constant_time_eq(b"Bearer abc", b"Bearer abc"));
        assert!(!constant_time_eq(b"Bearer abc", b"Bearer abd"));
        assert!(!constant_time_eq(b"Bearer abc", b"Bearer abcd"));
        assert!(!constant_time_eq(b"Bearer abcd", b"Bearer abc"));
        assert!(!constant_time_eq(b"", b"Bearer abc"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn the_production_allow_list_is_exactly_the_seven_original_actions() {
        let state = AppState::production(vec![("legacy".to_owned(), "t".to_owned())]);
        let commands: Vec<String> = state.actions.iter().map(|(path, argv)| format!("{path}: {}", argv.join(" "))).collect();
        assert_eq!(
            commands,
            vec![
                "/suspend: systemctl suspend",
                "/reboot: systemctl reboot",
                "/shutdown: systemctl poweroff",
                "/desktop: steamosctl switch-to-desktop-mode",
                "/gaming: steamosctl switch-to-game-mode",
                "/suspend-block: systemctl --user start monolith-suspend-block.service",
                "/suspend-unblock: systemctl --user stop monolith-suspend-block.service",
            ]
        );
        assert_eq!(state.action_delay, Duration::from_millis(500));
    }

    #[tokio::test]
    async fn each_device_token_works_and_the_request_names_the_device() {
        let address = serve(&scratch("devices"), Duration::ZERO).await;
        assert_eq!(http(address, "GET", "/status", Some(&format!("Bearer {PAD_TOKEN}"))).await.0, 200);
        assert_eq!(http(address, "GET", "/status", Some(&bearer())).await.0, 200, "the old token still works");
        assert_eq!(http(address, "GET", "/status", Some("Bearer pad-token-valu")).await.0, 401);
        let state = AppState { tokens: vec![("legacy".into(), "a".into()), ("pad".into(), "b".into())], input: Arc::new(Recorder::default()), layout: || Box::pin(async { true }), app: || Box::pin(async { remote_input::App::Jellyfin }), mute: || Box::pin(async { Ok(()) }), seek: |_| Box::pin(async { Ok("org.mpris.MediaPlayer2.test".to_owned()) }), sleep_blocks: || Box::pin(async { Ok(Vec::new()) }), suspend_over_job: |_| Box::pin(async { Ok(()) }), actions: vec![], action_delay: Duration::ZERO };
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer b".parse().unwrap());
        assert_eq!(authenticated(&state, &headers).as_deref(), Some("pad"));
        headers.insert(header::AUTHORIZATION, "Bearer c".parse().unwrap());
        assert_eq!(authenticated(&state, &headers), None);
    }

    #[tokio::test]
    async fn keys_are_allow_listed_and_need_a_token() {
        let recorder = Arc::new(Recorder::default());
        let address = serve_with(&scratch("keys"), Duration::ZERO, recorder.clone()).await;
        assert_eq!(http(address, "POST", "/key/up", None).await, (401, json!({ "error": "unauthorized" })));
        assert_eq!(http(address, "POST", "/key/sysrq", Some(&bearer())).await.0, 404);
        assert!(recorder.events.lock().unwrap().is_empty(), "nothing pressed yet");
        assert_eq!(http(address, "POST", "/key/up", Some(&format!("Bearer {PAD_TOKEN}"))).await, (200, json!({ "ok": true, "key": "up" })));
        assert_eq!(http(address, "POST", "/key/playpause", Some(&bearer())).await.0, 200);
        assert_eq!(*recorder.events.lock().unwrap(), vec![remote_input::Event::Tap(103), remote_input::Event::Tap(164)]);
        // The test state's app is Jellyfin: "next" is Shift+N there, chapters are PageUp/PageDown.
        recorder.events.lock().unwrap().clear();
        assert_eq!(http(address, "POST", "/key/next", Some(&bearer())).await, (200, json!({ "ok": true, "key": "next", "app": "jellyfin" })));
        assert_eq!(http(address, "POST", "/key/chapternext", Some(&bearer())).await.0, 200);
        let expected: Vec<_> = ["next", "chapternext"].iter().map(|name| remote_input::Event::Chord(remote_input::combo(name, remote_input::App::Jellyfin).flatten().unwrap())).collect();
        assert_eq!(*recorder.events.lock().unwrap(), expected);
        let (code, body) = http(address, "GET", "/status", Some(&bearer())).await;
        assert_eq!((code, body["input"]["keys"].as_array().map(Vec::len)), (200, Some(remote_input::KEYS.len() + 1 + remote_input::combo_names().len())));
        assert_eq!(body["input"]["text"], "/text");
    }

    #[tokio::test]
    async fn pointer_moves_are_checked_clamped_and_need_a_token() {
        let recorder = Arc::new(Recorder::default());
        let address = serve_with(&scratch("pointer"), Duration::ZERO, recorder.clone()).await;
        let pad = format!("Bearer {PAD_TOKEN}");
        assert_eq!(http_body(address, "POST", "/pointer", None, r#"{"dx":5}"#).await.0, 401);
        assert_eq!(http_body(address, "POST", "/pointer", Some(&pad), "not json").await.0, 400);
        assert_eq!(http_body(address, "POST", "/pointer", Some(&pad), r#"{"click":"middle"}"#).await.0, 400);
        assert!(recorder.events.lock().unwrap().is_empty());
        assert_eq!(http_body(address, "POST", "/pointer", Some(&pad), r#"{"dx":9000,"dy":-3,"click":"left"}"#).await, (200, json!({ "ok": true })));
        assert_eq!(*recorder.events.lock().unwrap(), vec![remote_input::Event::Move { dx: 400, dy: -3 }, remote_input::Event::Tap(remote_input::BTN_LEFT)]);
    }

    #[tokio::test]
    async fn mute_and_combos_need_a_token_and_send_their_chord() {
        let recorder = Arc::new(Recorder::default());
        let address = serve_with(&scratch("combos"), Duration::ZERO, recorder.clone()).await;
        let pad = format!("Bearer {PAD_TOKEN}");
        assert_eq!(http(address, "POST", "/key/steam", None).await.0, 401);
        assert_eq!(http(address, "POST", "/key/mute", None).await.0, 401);
        assert_eq!(http(address, "POST", "/key/mute", Some(&pad)).await, (200, json!({ "ok": true, "key": "mute" })));
        assert!(recorder.events.lock().unwrap().is_empty(), "mute is a system mute, not a key press");
        assert_eq!(http(address, "POST", "/key/quickaccess", Some(&pad)).await, (200, json!({ "ok": true, "key": "quickaccess", "app": "this app" })));
        let expected = remote_input::combo("quickaccess", remote_input::App::Any).flatten().unwrap();
        assert_eq!(*recorder.events.lock().unwrap(), vec![remote_input::Event::Chord(expected)]);
    }

    type Blocks = Probe<Result<Vec<(String, String)>, String>>;
    type Over = fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

    /// A server whose `/suspend` writes a file instead of suspending, with the given blocks and yield.
    async fn suspend_server(name: &str, sleep_blocks: Blocks, suspend_over_job: Over) -> (SocketAddr, PathBuf) {
        let directory = scratch(name);
        let actions = vec![("/suspend".to_owned(), vec!["sh".to_owned(), "-c".to_owned(), format!("echo ran >> {}", directory.join("ran").display())])];
        let state = Arc::new(AppState {
            tokens: vec![("pad".to_owned(), PAD_TOKEN.to_owned())],
            input: Arc::new(Recorder::default()),
            layout: || Box::pin(async { true }),
            app: || Box::pin(async { remote_input::App::Any }),
            mute: || Box::pin(async { Ok(()) }),
            seek: |_| Box::pin(async { Ok(String::new()) }),
            sleep_blocks,
            suspend_over_job,
            actions,
            action_delay: Duration::ZERO,
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
        (address, directory)
    }

    fn job_block() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<(String, String)>, String>> + Send>> {
        Box::pin(async { Ok(vec![(sleep_policy::WATCHDOG_WHO.to_owned(), "a job is actively running".to_owned())]) })
    }

    static YIELDED_FOR: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    static FOREIGN_YIELDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static PLAIN_YIELDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    #[tokio::test]
    async fn a_blocked_suspend_is_refused_with_the_reason_and_not_run() {
        let (address, directory) = suspend_server("blocked-suspend", job_block, |_| {
            PLAIN_YIELDED.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        })
        .await;
        let (code, body) = http(address, "POST", "/suspend", Some(&format!("Bearer {PAD_TOKEN}"))).await;
        assert_eq!(code, 409);
        assert_eq!(body["blocked_by"][0]["why"], "a job is actively running");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!directory.join("ran").exists(), "the suspend command never ran");
        assert!(!PLAIN_YIELDED.load(std::sync::atomic::Ordering::SeqCst), "a plain /suspend never yields the job block");
    }

    #[tokio::test]
    async fn a_suspend_asked_over_the_job_block_yields_it_instead_of_running_the_command() {
        let (address, directory) = suspend_server("over-job", job_block, |device| {
            YIELDED_FOR.lock().unwrap().push(device);
            Box::pin(async { Ok(()) })
        })
        .await;
        let (code, body) = http(address, "POST", "/suspend?over_job=1", Some(&format!("Bearer {PAD_TOKEN}"))).await;
        assert_eq!((code, body), (202, json!({ "accepted": true, "action": "suspend", "over_job": true })));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(*YIELDED_FOR.lock().unwrap(), ["pad"], "the sleep policy's yield ran once, for pad");
        assert!(!directory.join("ran").exists(), "the plain suspend command did not run");
    }

    #[tokio::test]
    async fn another_block_refuses_even_a_suspend_asked_over_the_job_block() {
        let (address, directory) = suspend_server(
            "foreign-block",
            || Box::pin(async { Ok(vec![(sleep_policy::WATCHDOG_WHO.to_owned(), "a job is actively running".to_owned()), ("monolith-compute".to_owned(), "a compute job runs".to_owned())]) }),
            |_| {
                FOREIGN_YIELDED.store(true, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            },
        )
        .await;
        let (code, body) = http(address, "POST", "/suspend?over_job=1", Some(&format!("Bearer {PAD_TOKEN}"))).await;
        assert_eq!(code, 409);
        assert_eq!(body["blocked_by"][1]["who"], "monolith-compute");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!FOREIGN_YIELDED.load(std::sync::atomic::Ordering::SeqCst), "nothing yielded");
        assert!(!directory.join("ran").exists(), "nothing ran");
    }

    #[test]
    fn only_an_exact_over_job_pair_asks_for_it() {
        assert!(asks_over_job(Some("over_job=1")) && asks_over_job(Some("x=2&over_job=1")));
        assert!(!asks_over_job(None) && !asks_over_job(Some("over_job=0")) && !asks_over_job(Some("over_job=10")));
    }

    #[test]
    fn a_backward_seek_is_not_read_as_an_option() {
        let args = seek_args("org.mpris.MediaPlayer2.x", -10_000_000);
        let dashes = args.iter().position(|arg| arg == "--").expect("-- present");
        let offset = args.iter().position(|arg| arg == "-10000000").expect("offset present");
        assert!(dashes < offset && args[0] == "call");
    }

    #[test]
    fn the_seek_goes_to_the_playing_player() {
        let listing = ":1.2 2478 mpris-proxy\norg.mpris.MediaPlayer2.chromium.instance2183760 2183760 decktube\norg.freedesktop.Notifications 99 x\n";
        assert_eq!(mpris_names(listing), ["org.mpris.MediaPlayer2.chromium.instance2183760"]);
        let players = vec![("a".to_owned(), "s \"Paused\"".to_owned()), ("b".to_owned(), "s \"Playing\"".to_owned()), ("c".to_owned(), String::new())];
        assert_eq!(pick_player(&players).as_deref(), Some("b"));
        assert_eq!(pick_player(&players[..1]).as_deref(), Some("a"));
        assert_eq!(pick_player(&players[2..]), None, "stopped or unknown players are left alone");
    }

    #[tokio::test]
    async fn text_is_typed_capped_and_needs_a_token() {
        let recorder = Arc::new(Recorder::default());
        let address = serve_with(&scratch("text"), Duration::ZERO, recorder.clone()).await;
        let pad = format!("Bearer {PAD_TOKEN}");
        assert_eq!(http_body(address, "POST", "/text", None, r#"{"text":"hi"}"#).await.0, 401);
        assert_eq!(http_body(address, "POST", "/text", Some(&pad), r#"{"text":"hi","enter":true}"#).await.0, 400, "unknown fields are refused");
        assert_eq!(http_body(address, "POST", "/text", Some(&pad), r#"{"text":5}"#).await.0, 400);
        let long = format!(r#"{{"text":"{}"}}"#, "a".repeat(remote_input::MAX_TEXT + 1));
        assert_eq!(http_body(address, "POST", "/text", Some(&pad), &long).await.0, 400);
        assert!(recorder.events.lock().unwrap().is_empty());
        assert_eq!(http_body(address, "POST", "/text", Some(&pad), r#"{"text":"canción 日"}"#).await, (200, json!({ "ok": true, "typed": 8, "skipped": 1 })));
        assert_eq!(recorder.events.lock().unwrap().len(), 9, "the test layout is US-International: ó is two presses");
    }

    #[tokio::test]
    async fn a_missing_input_device_is_a_503_not_a_crash() {
        let address = serve_with(&scratch("noinput"), Duration::ZERO, Arc::new(Recorder { fail: true, ..Default::default() })).await;
        let (code, body) = http(address, "POST", "/key/enter", Some(&bearer())).await;
        assert_eq!(code, 503);
        assert!(body["error"].as_str().unwrap().contains("no device"), "{body}");
        assert_eq!(http(address, "GET", "/status", Some(&bearer())).await.0, 200, "the rest of the API still works");
    }

    #[test]
    fn tokens_load_from_the_old_file_and_one_file_per_device() {
        let directory = scratch("tokens");
        assert!(load_tokens(&directory).unwrap_err().contains("no tokens"));
        std::fs::write(directory.join("token"), "old\n").unwrap();
        std::fs::create_dir(directory.join("tokens")).unwrap();
        for (name, token) in [("pw4", "k1\n"), ("tablet-2", " k2 "), (".hidden", "k3"), ("Bad Name", "k4"), ("legacy", "k5"), ("empty", "")] {
            std::fs::write(directory.join("tokens").join(name), token).unwrap();
        }
        assert_eq!(load_tokens(&directory).unwrap(), vec![("legacy".to_owned(), "old".to_owned()), ("pw4".to_owned(), "k1".to_owned()), ("tablet-2".to_owned(), "k2".to_owned())]);
        std::fs::write(directory.join("tokens").join("copy"), "k1").unwrap();
        assert!(load_tokens(&directory).unwrap_err().contains("repeats"), "a shared token is refused");
        std::fs::remove_file(directory.join("tokens").join("copy")).unwrap();
        std::fs::remove_file(directory.join("token")).unwrap();
        assert_eq!(load_tokens(&directory).unwrap().len(), 2, "device files alone are enough");
    }

    #[test]
    fn systemd_properties_are_parsed() {
        let output = "ActiveState=active\nActiveEnterTimestampMonotonic=123456\n";
        assert_eq!(property(output, "ActiveState"), "active");
        assert_eq!(property(output, "ActiveEnterTimestampMonotonic"), "123456");
        assert_eq!(property(output, "Missing"), "");
        assert_eq!(property("ActiveState=inactive\n", "ActiveState"), "inactive");
    }

    #[test]
    fn sleep_policy_status_reports_fresh_stale_and_missing() {
        let directory = std::env::temp_dir().join(format!("monolithd-remote-sleep-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("sleep-policy.json");
        assert_eq!(sleep_policy_status_at(&path)["reachable"], false);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        std::fs::write(&path, format!(r#"{{"mode":"observe","state":"counting","detail":{},"summary":"would suspend at 18:00","quiet_minutes":120,"restarted_by":"wake","updated_unix":{now}}}"#, now + 7200)).unwrap();
        let fresh = sleep_policy_status_at(&path);
        assert_eq!((fresh["reachable"].clone(), fresh["state"].clone(), fresh["would_suspend_at_unix"].clone()), (json!(true), json!("counting"), json!(now + 7200)));
        std::fs::write(&path, format!(r#"{{"mode":"observe","state":"busy","detail":["music (Firefox)"],"summary":"awake","quiet_minutes":120,"restarted_by":"music","updated_unix":{now}}}"#)).unwrap();
        assert_eq!(sleep_policy_status_at(&path)["would_suspend_at_unix"], Value::Null, "no time while busy");
        std::fs::write(&path, format!(r#"{{"state":"busy","updated_unix":{}}}"#, now - 60)).unwrap();
        assert!(sleep_policy_status_at(&path)["error"].as_str().unwrap().contains("stale"));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn watchdog_heartbeat_reports_fresh_stale_missing_and_corrupt_correctly() {
        let directory = std::env::temp_dir().join(format!("monolithd-remote-watchdog-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("watchdog-status.json");

        let missing = watchdog_status_at(&path);
        assert_eq!(missing["reachable"], false);
        assert!(missing["error"].as_str().unwrap().contains("does not exist"), "{missing}");

        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        std::fs::write(&path, format!(r#"{{"updated_at":{now},"suspended":false,"controller_fault_active":true,"last_error":"boom"}}"#)).unwrap();
        let fresh = watchdog_status_at(&path);
        assert_eq!((fresh["reachable"].clone(), fresh["controller_fault_active"].clone(), fresh["last_error"].clone()), (json!(true), json!(true), json!("boom")));
        assert!(fresh["age_seconds"].as_u64().unwrap() < 5);

        std::fs::write(&path, format!(r#"{{"updated_at":{},"suspended":false,"controller_fault_active":false,"last_error":null}}"#, now - 60)).unwrap();
        let stale = watchdog_status_at(&path);
        assert_eq!(stale["reachable"], false);
        assert!(stale["error"].as_str().unwrap().contains("stale"), "{stale}");

        std::fs::write(&path, "not json").unwrap();
        assert_eq!(watchdog_status_at(&path)["reachable"], false);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_lighting_summary_is_compact_and_reports_a_down_component_as_unreachable() {
        let gateway = json!({
            "ok": true, "mode": "control", "qlc_reachable": true,
            "output": { "state": "ok", "reconnects": 2, "failures_in_a_row": 0, "last_error": "Operation has timed out" },
            "calibration": { "state": "loaded", "zones": { "strip": { "gain": [0.18, 0.18, 1.0] } } },
            "zones": { "ram": { "owner": "ambient_ram", "qlc": "Running" }, "strip": { "owner": null } },
            "ambient_sets": { "deep_violet": { "members": ["ambient_ram"], "period_ms": 3600, "phase_ms": 5 } },
        });
        let summary = summarize_gateway(Ok(gateway));
        assert_eq!(summary["reachable"], true);
        assert_eq!(summary["calibration"], "loaded", "only the state, not the gains");
        assert_eq!(summary["zones"], json!({ "ram": "ambient_ram", "strip": null }));
        assert_eq!(summary["output"]["reconnects"], 2);
        assert_eq!(summary["ambient_sets"]["deep_violet"], json!({ "members": ["ambient_ram"], "period_ms": 3600 }));
        assert_eq!(summarize_gateway(Err("connect: refused".to_owned())), json!({ "reachable": false, "error": "connect: refused" }));
        assert_eq!(summarize_gateway(Ok(json!({ "ok": false, "error": "read only" }))), json!({ "reachable": false, "error": "read only" }));

        let controller = json!({ "ok": true, "ambient": "deep_violet", "paused": false, "waiting": null, "zones": {}, "jobs": [{ "id": "a" }], "failures": [{ "id": "x" }, { "id": "y" }], "recent_actions": ["long"] });
        let summary = summarize_controller(Ok(controller));
        assert_eq!((summary["reachable"].clone(), summary["failed_jobs"].clone(), summary["jobs"].clone()), (json!(true), json!(2), json!([{ "id": "a" }])));
        assert!(summary.get("recent_actions").is_none());
        assert_eq!(summarize_controller(Err("down".to_owned()))["reachable"], false);
    }
}
