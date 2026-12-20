//! Automatic suspend policy. With `suspend = true` in `config/sleep.toml` (phase 3, owner
//! decision 2026-09-26: monolithd is the machine's only suspend authority) it shows the
//! pre-sleep cue for the last `cue_minutes` and then suspends; with `suspend = false` it only
//! observes and reports when it would.
//!
//! Owner decisions, 2026-09-25: White Monolith suspends after a tunable quiet period (default
//! two hours) whose clock restarts whenever any activity ends, so the machine can be used
//! several times without batching and changes state rarely (thermal cycling wears silicon).
//!
//! Activity, each restarting the clock when it ends: a controller job; input from keyboards,
//! mice and gamepads, including Moonlight's virtual devices (the input service, `monolithd
//! input-activity`, which reads the kernel's input devices; see `input_activity.rs`); local
//! music (a playing audio stream
//! that does not belong to a running game, so an idle game on its menu music still sleeps);
//! a wake; an ssh login; agent work on this machine (owner decision 2026-11-24, after a
//! suspend at 22:52 on 2026-11-23 cut off an agent working over ssh and every Remote Control
//! server); Jellyfin playback that is not paused (owner decision 2026-09-25: remote playback
//! counts, like music; see `jellyfin.rs`); a Punktfunk client streaming (owner decision
//! 2026-12-20, after the policy suspended the machine at 16:36 under someone playing over a
//! managed Punktfunk session: those sessions put the client's keyboard and mouse into
//! gamescope through its libei socket, which the input service cannot see, and Punktfunk
//! lifts its own sleep inhibitor while that input flows, so nothing held the clock). It reads
//! `punktfunk-host ctl status --json`; a host that is not installed or not running reads
//! idle, since nobody can stream. Logins and agent work are momentary: each restarts the clock, and the source reads
//! active for `MOMENTARY_ACTIVE` afterwards so the log shows the burst. Logins are read from
//! sshd's `Accepted` lines in the journal (agents on the laptop run one-shot ssh commands,
//! which last about a second); agent work is a Claude Code hook on this machine touching
//! `$XDG_RUNTIME_DIR/monolith-events/agent-activity` (`docs/runbook.md`), so an idle Remote
//! Control server, which runs no hooks, never counts. Remote desktop (KRDP, TCP 3389) and Sunshine streaming sessions are informational
//! only (owner decision 2026-09-25): a connected but untouched session must not keep the
//! machine awake, and real remote use already arrives as input (RDP through KWin, Sunshine
//! through uinput). Hard
//! blocks: any `block`-mode sleep inhibitor other than the watchdog's own job block (the
//! manual suspend block is one). A source that cannot be read is unknown, and unknown counts
//! as busy: the machine stays awake rather than sleeping on a guess.
//!
//! Acting: in the last `cue_minutes` it asks the controller for the pre-sleep cue, renewing
//! it every minute (the request expires on its own, so a dead policy cannot leave it up);
//! any activity withdraws it. At zero it re-reads the sleep inhibitors and runs plain
//! `systemctl suspend`, as Monolith Remote does: never ignoring inhibitors, so the manual
//! block and every other program's block still hold. A failed suspend is logged, raised as
//! a warning, and retried after ten minutes, never in a loop.
//!
//! Steam's Sleep wins over the job block (owner decision 2026-12-07). Steam's Gaming Mode
//! plays its suspend animation and blacks the picture before it asks logind to suspend; when
//! logind refuses, Steam waits for a resume that never comes, with a black picture, and
//! ignores every later Sleep until it resumes or restarts (ValveSoftware/SteamOS#2619;
//! server-config `runbooks/steam-suspend.md`). So when Steam logs that logind refused its
//! suspend (`BlockedByInhibitorLock`), and Steam's power log shows it was not its own idle
//! timer (that writes a "ComputeNextPowerState" sleep line first; a menu Sleep writes none),
//! and the watchdog's job block is the only block-mode sleep inhibitor at that moment, and
//! suspending is switched on: the policy asks the watchdog to yield its block
//! (`watchdog::sleep_request_path`, expiring on its own), waits for it to go, and suspends.
//! Jobs are frozen across the sleep, not ended. Anything else is logged and left alone: an
//! idle-timer sleep, other blocks (the manual block, a service's own lock), no block at all,
//! an unreadable power log. Those still leave Steam stuck until a resume.
//!
//! The quiet clock uses `Instant`, which does not advance during suspend, so a missed wake
//! signal can never cause an immediate second suspend. The period comes from
//! `config/sleep.toml`, re-read every minute. The verdict is logged on change, summarised
//! every 15 minutes, and written to `$XDG_RUNTIME_DIR/monolith-events/sleep-policy.json`.

use crate::{controller, input_activity, jellyfin, paths, watchdog};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::{interval, MissedTickBehavior};

/// Input within this long counts as someone using the machine right now.
const INPUT_ACTIVE: f64 = 60.0;
/// Punktfunk's host program, its user service, and how long one status call may take.
const PUNKTFUNK_HOST: &str = "punktfunk-host";
const PUNKTFUNK_UNIT: &str = "punktfunk-host.service";
const PUNKTFUNK_LIMIT: Duration = Duration::from_secs(3);
/// Jobs older than this are ignored, as the watchdog does, so a stuck one cannot pin the machine awake.
const JOB_CAP: Duration = Duration::from_secs(6 * 3600);
const SUMMARY_EVERY: Duration = Duration::from_secs(15 * 60);
const RDP_PORT: u16 = 3389;
const SUNSHINE_TCP: [u16; 3] = [47984, 47989, 48010];
const SUNSHINE_UDP: std::ops::RangeInclusive<u16> = 47998..=48010;
pub(crate) const WATCHDOG_WHO: &str = "Monolith-Event-Watchdog";
/// How often the pre-sleep cue request is renewed while it shows.
const CUE_RENEW: Duration = Duration::from_secs(60);
/// After a suspend request succeeds, wait this long before another (the suspend itself
/// happens a moment later).
const AFTER_SUSPEND: Duration = Duration::from_secs(120);
/// After a suspend request fails, wait this long before trying again.
const RETRY_FAILED_SUSPEND: Duration = Duration::from_secs(600);
const SUSPEND_WARNING: &str = "sleep-policy:suspend-failed";
/// A login or agent work reads as active this long after it happened.
const MOMENTARY_ACTIVE: f64 = 300.0;
/// Touched by the Claude Code hook (UserPromptSubmit, PreToolUse, Stop) on this machine.
const AGENT_MARKER: &str = "agent-activity";
/// What Steam's main process logs when logind refuses its suspend (seen 2026-12-07 for both
/// its idle timer and the menu's Sleep).
const STEAM_REFUSAL: &str = "org.freedesktop.login1.BlockedByInhibitorLock";
/// Steam's power log, rotated by size; relative to the home directory.
const STEAM_POWER_LOGS: [&str; 2] = [".local/share/Steam/logs/steamui_system.previous.txt", ".local/share/Steam/logs/steamui_system.txt"];
/// Only the end of each power log is read.
const STEAM_POWER_LOG_TAIL: u64 = 256 * 1024;
/// Steam's idle timer writes its sleep line 2 to 3 s before the refusal (02:25:43 → 02:25:45,
/// 10:05:02 → 10:05:05 on 2026-12-07); a line this close before it marks the sleep as the timer's.
const IDLE_SLEEP_WINDOW: u64 = 15;
/// A refusal older than this when it arrives is not acted on.
const REFUSAL_MAX_AGE: u64 = 60;
/// How long the watchdog is asked to yield (`watchdog::SLEEP_REQUEST_MAX` caps it).
const SLEEP_REQUEST_FOR: u64 = 90;
/// How long to wait for the job block to go before giving up.
const YIELD_WAIT: Duration = Duration::from_secs(15);

/// What the actor should do on this evaluation.
#[derive(Debug, Clone, PartialEq)]
enum Step {
    Wait,
    /// Show or renew the pre-sleep cue for this many seconds.
    Cue(u64),
    ClearCue,
    Suspend,
}

/// Phase 3's memory between evaluations.
#[derive(Debug, Default)]
struct Actor {
    /// When the cue was last requested; `None` while it is not shown.
    cue_sent: Option<Instant>,
    /// No suspend request before this.
    hold_until: Option<Instant>,
}

impl Actor {
    fn plan(&self, state: &State, enabled: bool, cue: Duration, now: Instant) -> Step {
        let clear = if self.cue_sent.is_some() { Step::ClearCue } else { Step::Wait };
        match state {
            State::Counting(left) if enabled => {
                if left.is_zero() {
                    if self.hold_until.is_some_and(|until| now < until) { Step::Wait } else { Step::Suspend }
                } else if *left <= cue {
                    if self.cue_sent.is_none_or(|sent| now.duration_since(sent) >= CUE_RENEW) { Step::Cue(left.as_secs() + 120) } else { Step::Wait }
                } else {
                    clear
                }
            }
            _ => clear,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Jobs,
    Input,
    Audio,
    Jellyfin,
    Punktfunk,
    Ssh,
    Agents,
    RemoteDesktop,
    Streaming,
}

impl Source {
    const ALL: [Source; 9] = [Source::Jobs, Source::Input, Source::Audio, Source::Jellyfin, Source::Punktfunk, Source::Ssh, Source::Agents, Source::RemoteDesktop, Source::Streaming];

    /// Whether this source can hold the machine awake or restart the quiet clock. Remote
    /// sessions are logged for evidence but count only through the input they produce.
    fn counts(self) -> bool {
        !matches!(self, Source::RemoteDesktop | Source::Streaming)
    }

    fn name(self) -> &'static str {
        match self {
            Source::Jobs => "jobs",
            Source::Input => "input",
            Source::Audio => "music",
            Source::Jellyfin => "jellyfin",
            Source::Punktfunk => "punktfunk",
            Source::Ssh => "ssh",
            Source::Agents => "agents",
            Source::RemoteDesktop => "remote desktop",
            Source::Streaming => "streaming",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Reading {
    Active(String),
    Idle,
    Unknown(String),
}

#[derive(Debug)]
struct Tracked {
    reading: Reading,
    last_active: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq)]
enum State {
    /// Something is in use (or cannot be read): the clock is held.
    Busy(Vec<String>),
    /// Quiet, but a sleep inhibitor would refuse the suspend.
    Blocked(Vec<String>),
    /// Quiet: would suspend this long from now.
    Counting(Duration),
}

#[derive(Debug, Clone, PartialEq)]
struct Verdict {
    state: State,
    quiet_since: Instant,
    restarted_by: String,
}

/// The pure decision core: readings in, verdict out.
struct Policy {
    sources: BTreeMap<Source, Tracked>,
    /// Service start or the latest wake; the quiet clock never starts earlier.
    epoch: Instant,
    epoch_reason: String,
    blocks: Vec<String>,
    /// When the last sleep block lifted. A block lifting after the quiet period has already
    /// run out must not suspend on the spot: the countdown resumes with at least `grace` left,
    /// so the pre-sleep cue always shows first (found live 2026-09-26: lifting the manual
    /// block at 20:47 suspended 12 s later with no warning).
    unblocked_at: Option<Instant>,
    /// The pre-sleep cue's length; set from the config at every evaluation.
    grace: Duration,
}

impl Policy {
    fn new(now: Instant) -> Self {
        let sources = Source::ALL.into_iter().map(|source| (source, Tracked { reading: Reading::Unknown("not read yet".into()), last_active: None })).collect();
        Self { sources, epoch: now, epoch_reason: "service start".into(), blocks: Vec::new(), unblocked_at: None, grace: Duration::ZERO }
    }

    fn wake(&mut self, now: Instant) {
        self.epoch = now;
        self.epoch_reason = "wake".into();
        self.unblocked_at = None;
    }

    /// Replace the sleep blockers; returns whether they changed.
    fn set_blocks(&mut self, blocks: Vec<String>, now: Instant) -> bool {
        if blocks == self.blocks {
            return false;
        }
        if blocks.is_empty() {
            self.unblocked_at = Some(now);
        }
        self.blocks = blocks;
        true
    }

    /// Record a reading; returns a log line when it changed.
    fn set(&mut self, source: Source, reading: Reading, now: Instant) -> Option<String> {
        let tracked = self.sources.get_mut(&source).expect("every source is tracked");
        if tracked.reading == reading {
            return None;
        }
        if matches!(tracked.reading, Reading::Active(_)) || matches!(reading, Reading::Active(_)) {
            tracked.last_active = Some(now);
        }
        let line = match &reading {
            Reading::Active(detail) => format!("{}: active ({detail})", source.name()),
            Reading::Idle => format!("{}: idle", source.name()),
            Reading::Unknown(reason) => format!("{}: unknown ({reason})", source.name()),
        };
        tracked.reading = reading;
        Some(line)
    }

    /// A momentary activity (an input event) at `at`.
    fn activity(&mut self, source: Source, at: Instant) {
        let tracked = self.sources.get_mut(&source).expect("every source is tracked");
        tracked.last_active = Some(tracked.last_active.map_or(at, |last| last.max(at)));
    }

    fn verdict(&self, now: Instant, quiet: Duration) -> Verdict {
        let mut busy = Vec::new();
        let (mut quiet_since, mut restarted_by) = (self.epoch, self.epoch_reason.clone());
        for (source, tracked) in self.sources.iter().filter(|(source, _)| source.counts()) {
            let last = match &tracked.reading {
                Reading::Active(detail) => {
                    busy.push(format!("{} ({detail})", source.name()));
                    Some(now)
                }
                Reading::Unknown(reason) => {
                    busy.push(format!("{} unknown ({reason})", source.name()));
                    Some(now)
                }
                Reading::Idle => tracked.last_active,
            };
            if let Some(last) = last.filter(|last| *last > quiet_since) {
                quiet_since = last;
                restarted_by = source.name().to_owned();
            }
        }
        let state = if !busy.is_empty() {
            State::Busy(busy)
        } else if !self.blocks.is_empty() {
            State::Blocked(self.blocks.clone())
        } else {
            let left = (quiet_since + quiet).saturating_duration_since(now);
            let grace = self.unblocked_at.map_or(Duration::ZERO, |at| (at + self.grace).saturating_duration_since(now));
            State::Counting(left.max(grace))
        };
        Verdict { state, quiet_since, restarted_by }
    }
}

// ---------------------------------------------------------------- reading the sources

/// Playing local streams that are not part of a running game.
fn audio_reading(pactl_json: &str, is_game: impl Fn(u32) -> bool) -> Result<Reading, String> {
    let streams: Value = serde_json::from_str(pactl_json).map_err(|error| format!("pactl output: {error}"))?;
    let playing: Vec<String> = streams
        .as_array()
        .ok_or("pactl output is not a list")?
        .iter()
        .filter(|stream| stream["corked"] == false && stream["mute"] == false)
        .filter(|stream| !stream["properties"]["application.process.id"].as_str().and_then(|pid| pid.parse().ok()).is_some_and(&is_game))
        .map(|stream| stream["properties"]["application.name"].as_str().unwrap_or("an app").to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(if playing.is_empty() { Reading::Idle } else { Reading::Active(playing.join(", ")) })
}

/// Is this `/proc/<pid>/cmdline` Steam's game launcher, `reaper SteamLaunch AppId=… -- …`?
/// Arguments are separated by NUL bytes there, not spaces.
fn is_steam_launch(cmdline: &[u8]) -> bool {
    let mut arguments = cmdline.split(|byte| *byte == 0);
    arguments.any(|argument| argument == b"SteamLaunch") && cmdline.split(|byte| *byte == 0).any(|argument| argument.starts_with(b"AppId="))
}

/// Does `pid` descend from a Steam game launcher (`reaper SteamLaunch AppId=…`)? Proton and
/// its wine processes do. Flatpak apps report PIDs from their own namespace; those resolve to
/// unrelated host processes (Firefox's `2` is kthreadd), which is simply "not a game".
fn is_game(pid: u32) -> bool {
    let mut current = pid;
    for _ in 0..64 {
        if current <= 1 {
            return false;
        }
        if std::fs::read(format!("/proc/{current}/cmdline")).is_ok_and(|cmdline| is_steam_launch(&cmdline)) {
            return true;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{current}/stat")) else { return false };
        let Some(parent) = stat.rsplit_once(") ").and_then(|(_, rest)| rest.split_whitespace().nth(1)).and_then(|parent| parent.parse().ok()) else { return false };
        current = parent;
    }
    false
}

/// Local TCP ports with established connections, from `/proc/net/tcp` and `tcp6`.
fn established_ports(table: &str) -> Vec<u16> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let port = u16::from_str_radix(fields.get(1)?.rsplit_once(':')?.1, 16).ok()?;
            (*fields.get(3)? == "01").then_some(port)
        })
        .collect()
}

/// Local UDP ports with a socket bound, from `/proc/net/udp` and `udp6`.
fn bound_udp_ports(table: &str) -> Vec<u16> {
    table.lines().skip(1).filter_map(|line| u16::from_str_radix(line.split_whitespace().nth(1)?.rsplit_once(':')?.1, 16).ok()).collect()
}

/// sshd's accepted logins in `journalctl -o json` output newer than `after` (microseconds since
/// the epoch): `(when, source address)`, oldest first.
fn ssh_logins(journal_json: &str, after: u64) -> Vec<(u64, String)> {
    journal_json
        .lines()
        .filter_map(|line| {
            let entry: Value = serde_json::from_str(line).ok()?;
            let at: u64 = entry["__REALTIME_TIMESTAMP"].as_str()?.parse().ok()?;
            let message = entry["MESSAGE"].as_str()?;
            if at <= after || !message.starts_with("Accepted ") {
                return None;
            }
            let from = message.split_whitespace().skip_while(|word| *word != "from").nth(1).unwrap_or("unknown address");
            Some((at, from.to_owned()))
        })
        .collect()
}

/// A Punktfunk client streaming, from `punktfunk-host ctl status --json`.
fn punktfunk_reading(status_json: &str) -> Result<Reading, String> {
    let status: Value = serde_json::from_str(status_json).map_err(|error| format!("punktfunk status: {error}"))?;
    let data = &status["data"];
    let sessions = data["active_sessions"].as_u64().ok_or("punktfunk status has no active_sessions")?;
    let video = data["video_streaming"].as_bool().unwrap_or(false);
    Ok(match (sessions, video) {
        (0, false) => Reading::Idle,
        (0, true) => Reading::Active("streaming".into()),
        (n, _) => Reading::Active(format!("{n} client(s) streaming")),
    })
}

/// A momentary source's reading from the age of its latest event, in seconds.
fn momentary(age: Option<f64>, detail: &str) -> Reading {
    match age {
        Some(age) if age < MOMENTARY_ACTIVE => Reading::Active(detail.to_owned()),
        _ => Reading::Idle,
    }
}

fn wall_now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

/// The `Instant` that was `age` ago (wall-clock ages survive a suspend; the instant may not).
fn instant_ago(age: Duration) -> Instant {
    Instant::now().checked_sub(age).unwrap_or_else(Instant::now)
}

/// `block`-mode sleep inhibitors, except the watchdog's own job block.
fn blocks(list_inhibitors_json: &str) -> Result<Vec<String>, String> {
    Ok(sleep_blocks(list_inhibitors_json)?.into_iter().filter(|(who, _)| who != WATCHDOG_WHO).map(|(who, why)| format!("{who}: {why}")).collect())
}

/// Every `block`-mode sleep inhibitor as (who, why), the watchdog's included.
pub(crate) fn sleep_blocks(list_inhibitors_json: &str) -> Result<Vec<(String, String)>, String> {
    let reply: Value = serde_json::from_str(list_inhibitors_json).map_err(|error| format!("inhibitor list: {error}"))?;
    let entries = reply["data"][0].as_array().ok_or("inhibitor list has no entries")?;
    Ok(entries
        .iter()
        .filter_map(|entry| {
            let (what, who, why, mode) = (entry[0].as_str()?, entry[1].as_str()?, entry[2].as_str()?, entry[3].as_str()?);
            (mode == "block" && what.split(':').any(|kind| kind == "sleep")).then(|| (who.to_owned(), why.to_owned()))
        })
        .collect())
}

pub(crate) async fn list_inhibitors() -> Result<String, String> {
    output("busctl", &["--json=short", "call", "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager", "ListInhibitors"]).await
}

// ---------------------------------------------------------------- Steam's refused Sleep

/// The wall time (microseconds) of a Steam journal entry, in `journalctl -o json` form, that
/// reports logind refusing its suspend.
fn steam_refusal(journal_json_line: &str) -> Option<u64> {
    let entry: Value = serde_json::from_str(journal_json_line).ok()?;
    if entry["SYSLOG_IDENTIFIER"].as_str()? != "steam" || !entry["MESSAGE"].as_str()?.contains(STEAM_REFUSAL) {
        return None;
    }
    entry["__REALTIME_TIMESTAMP"].as_str()?.parse().ok()
}

/// Local timestamps ("YYYY-MM-DD HH:MM:SS") of the sleeps Steam's own idle timer started,
/// from its power log: `[stamp] Switching to power state: [ k_ESystemPowerState_Sleep ]
/// reason: 'ComputeNextPowerState: …'`. A Sleep chosen in the menu writes no such line.
fn steam_idle_sleeps(power_log: &str) -> Vec<&str> {
    power_log
        .lines()
        .filter(|line| line.contains("Switching to power state: [ k_ESystemPowerState_Sleep ]") && line.contains("ComputeNextPowerState"))
        .filter_map(|line| line.strip_prefix('[')?.get(..19))
        .collect()
}

/// Steam's local "YYYY-MM-DD HH:MM:SS" as Unix seconds (this machine's time zone).
fn local_unix(stamp: &str) -> Option<u64> {
    let number = |range: std::ops::Range<usize>| stamp.get(range)?.parse::<i32>().ok();
    let bytes = stamp.as_bytes();
    if bytes.len() != 19 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b' ' || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    // SAFETY: an all-zero `tm` is valid; mktime reads the fields set below and normalises it.
    let mut time: libc::tm = unsafe { std::mem::zeroed() };
    time.tm_year = number(0..4)? - 1900;
    time.tm_mon = number(5..7)? - 1;
    time.tm_mday = number(8..10)?;
    time.tm_hour = number(11..13)?;
    time.tm_min = number(14..16)?;
    time.tm_sec = number(17..19)?;
    time.tm_isdst = -1;
    // SAFETY: mktime reads and normalises `time` in place.
    let seconds = unsafe { libc::mktime(&mut time) };
    u64::try_from(seconds).ok()
}

/// Whether Steam's idle timer started the sleep refused at `refused_unix`, from the ends of
/// its power logs.
fn idle_timer_sleep(power_logs: &[String], refused_unix: u64) -> bool {
    power_logs.iter().flat_map(|log| steam_idle_sleeps(log)).filter_map(local_unix).any(|at| at <= refused_unix + 1 && refused_unix.saturating_sub(at) <= IDLE_SLEEP_WINDOW)
}

fn read_tail(path: &std::path::Path, bytes: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(bytes)))?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

/// The ends of Steam's power logs that exist; an error if none can be read.
fn steam_power_logs() -> Result<Vec<String>, String> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let logs: Vec<String> = STEAM_POWER_LOGS.iter().filter_map(|relative| read_tail(&PathBuf::from(&home).join(relative), STEAM_POWER_LOG_TAIL).ok()).collect();
    if logs.is_empty() { Err("Steam's power log (steamui_system.txt) cannot be read".to_owned()) } else { Ok(logs) }
}

/// Pure: whether Steam's refused Sleep may win over the job block, or why not.
fn sleep_wins(suspend_enabled: bool, idle_timer: Result<bool, String>, blocks: Result<Vec<(String, String)>, String>) -> Result<(), String> {
    if !suspend_enabled {
        return Err("the sleep policy only observes (suspend = false)".to_owned());
    }
    match idle_timer {
        Err(error) => return Err(format!("cannot tell a menu Sleep from Steam's idle timer: {error}")),
        Ok(true) => return Err("it was Steam's own idle timer, not a Sleep chosen in the menu".to_owned()),
        Ok(false) => {}
    }
    let blocks = blocks.map_err(|error| format!("sleep inhibitors unreadable: {error}"))?;
    let others: Vec<String> = blocks.iter().filter(|(who, _)| who != WATCHDOG_WHO).map(|(who, why)| format!("{who}: {why}")).collect();
    if !others.is_empty() {
        return Err(format!("other sleep blocks: {}", others.join("; ")));
    }
    if blocks.is_empty() {
        return Err("no sleep block is held now, so this was not the job block".to_owned());
    }
    Ok(())
}

/// Follow Steam's journal for logind refusing its suspend. Restarted if journalctl exits.
async fn follow_steam_refusals(updates: mpsc::Sender<Update>) {
    loop {
        let spawned = Command::new("journalctl")
            .args(["--follow", "--lines=0", "--output=json", "--no-pager", "--quiet", "--grep=BlockedByInhibitorLock", "SYSLOG_IDENTIFIER=steam"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        match spawned {
            Ok(mut child) => {
                if let Some(stdout) = child.stdout.take() {
                    let mut lines = BufReader::new(stdout).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if let Some(at) = steam_refusal(&line) {
                            let _ = updates.send(Update::SteamRefused(at)).await;
                        }
                    }
                }
                let _ = child.kill().await;
                let _ = updates.send(Update::Note("the watch on Steam's refused suspends stopped; restarting it in 10 s".to_owned())).await;
            }
            Err(error) => {
                let _ = updates.send(Update::Note(format!("cannot watch Steam's refused suspends: journalctl: {error}"))).await;
            }
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

fn clear_sleep_request() {
    if let Ok(path) = watchdog::sleep_request_path() {
        match std::fs::remove_file(&path) {
            Ok(()) => eprintln!("monolithd sleep-policy: sleep request withdrawn"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("monolithd sleep-policy: remove {}: {error}", path.display()),
        }
    }
}

fn write_sleep_request(until_unix: u64, reason: &str) -> Result<(), String> {
    let path = watchdog::sleep_request_path()?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temporary, watchdog::sleep_request_body(until_unix, reason)).and_then(|()| std::fs::rename(&temporary, &path)).map_err(|error| format!("write {}: {error}", path.display()))
}

/// Ask the watchdog to yield, wait until no sleep block is left, and suspend. Gives up if
/// another block appears or the job block stays. Every way out but a suspend withdraws the
/// request; after a suspend, the wake (or the request's own expiry) does. Used for Steam's
/// refused Sleep and for Monolith Remote's Sleep over the job block (owner 2026-12-14);
/// `component` and `what` only shape the log line.
pub(crate) async fn suspend_over_job_block(component: &str, what: &str, reason: &str) -> Result<(), String> {
    write_sleep_request(wall_now().as_secs() + SLEEP_REQUEST_FOR, reason)?;
    let started = Instant::now();
    let outcome = loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let blocks = match list_inhibitors().await.and_then(|text| sleep_blocks(&text)) {
            Ok(blocks) => blocks,
            Err(error) => break Err(format!("sleep inhibitors unreadable: {error}")),
        };
        let others: Vec<String> = blocks.iter().filter(|(who, _)| who != WATCHDOG_WHO).map(|(who, why)| format!("{who}: {why}")).collect();
        if !others.is_empty() {
            break Err(format!("another sleep block appeared: {}", others.join("; ")));
        }
        if blocks.is_empty() {
            break Ok(());
        }
        if started.elapsed() >= YIELD_WAIT {
            break Err(format!("the job block was still held after {} s", YIELD_WAIT.as_secs()));
        }
    };
    if let Err(error) = outcome {
        clear_sleep_request();
        return Err(error);
    }
    eprintln!("monolithd {component}: SUSPENDING {what} ({reason}; the job block yielded after {} ms)", started.elapsed().as_millis());
    output("systemctl", &["suspend"]).await.map(|_| ()).inspect_err(|_| clear_sleep_request())
}

async fn output(program: &str, arguments: &[&str]) -> Result<String, String> {
    let result = Command::new(program).args(arguments).output().await.map_err(|error| format!("run {program}: {error}"))?;
    if !result.status.success() {
        return Err(format!("{program} failed: {}", String::from_utf8_lossy(&result.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

/// `output`, given up after `limit`; the child is killed then.
async fn output_within(program: &str, arguments: &[&str], limit: Duration) -> Result<String, String> {
    let result = tokio::time::timeout(limit, Command::new(program).args(arguments).kill_on_drop(true).output())
        .await
        .map_err(|_| format!("{program}: no answer within {} s", limit.as_secs()))?
        .map_err(|error| format!("run {program}: {error}"))?;
    if !result.status.success() {
        return Err(format!("{program} failed: {}", String::from_utf8_lossy(&result.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SleepConfig {
    version: u32,
    quiet_minutes: u64,
    cue_minutes: u64,
    /// Phase 3: act (cue, then suspend) instead of only observing. Hot-reloaded.
    #[serde(default)]
    suspend: bool,
}

fn load_config() -> Result<SleepConfig, String> {
    let path = paths::config_dir().join("sleep.toml");
    let text = std::fs::read_to_string(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let config: SleepConfig = toml::from_str(&text).map_err(|error| format!("parse {}: {error}", path.display()))?;
    if config.version != 1 {
        return Err(format!("{}: unsupported version {}", path.display(), config.version));
    }
    if config.quiet_minutes == 0 || config.cue_minutes >= config.quiet_minutes {
        return Err(format!("{}: need 0 < cue_minutes < quiet_minutes", path.display()));
    }
    Ok(config)
}

/// Monotonic time excludes suspend and boot time includes it; their gap grows across a suspend.
fn suspended_so_far() -> Duration {
    let read = |clock| {
        let mut spec = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime writes one timespec.
        unsafe { libc::clock_gettime(clock, &mut spec) };
        Duration::new(spec.tv_sec as u64, spec.tv_nsec as u32)
    };
    read(libc::CLOCK_BOOTTIME).saturating_sub(read(libc::CLOCK_MONOTONIC))
}

enum Update {
    Reading(Source, Reading),
    Activity(Source, Instant),
    Blocks(Vec<String>),
    Wake,
    Note(String),
    /// logind refused Steam's suspend at this wall time (microseconds).
    SteamRefused(u64),
}

/// Follow the input service's activity file. Missing or stale means the service is not
/// running, which is unknown, and unknown counts as busy.
async fn follow_input(updates: mpsc::Sender<Update>) {
    let mut tick = interval(Duration::from_secs(2));
    let (mut last_input, mut devices, mut last_problem) = (None::<i64>, None::<u64>, String::new());
    loop {
        tick.tick().await;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
        let reading = std::fs::read_to_string(input_activity::ACTIVITY_FILE)
            .map_err(|error| format!("{}: {error} (is monolith-input.service installed and running?)", input_activity::ACTIVITY_FILE))
            .and_then(|text| input_activity::read_activity(&text, now));
        match reading {
            Err(problem) => {
                let _ = updates.send(Update::Reading(Source::Input, Reading::Unknown(problem.clone()))).await;
                if problem != last_problem {
                    let _ = updates.send(Update::Note(format!("input unavailable: {problem}"))).await;
                    last_problem = problem;
                }
            }
            Ok(activity) => {
                last_problem.clear();
                if devices != Some(activity.devices) {
                    let _ = updates.send(Update::Note(format!("input: watching {} devices", activity.devices))).await;
                    devices = Some(activity.devices);
                }
                let active = activity.since_input.is_some_and(|since| since < INPUT_ACTIVE);
                let _ = updates.send(Update::Reading(Source::Input, if active { Reading::Active("in use".into()) } else { Reading::Idle })).await;
                if let Some(since) = activity.since_input {
                    // Whole seconds of the event's wall time identify it across polls.
                    let stamp = (now - since).round() as i64;
                    if last_input != Some(stamp) {
                        last_input = Some(stamp);
                        let at = Instant::now().checked_sub(Duration::from_secs_f64(since)).unwrap_or_else(Instant::now);
                        let _ = updates.send(Update::Activity(Source::Input, at)).await;
                    }
                }
            }
        }
    }
}

/// Jellyfin playback (`jellyfin.rs`), in its own task: a hung connection (each poll is capped
/// at a few seconds anyway) must never delay the wake detection and inhibitor reads below.
async fn follow_jellyfin(updates: mpsc::Sender<Update>) {
    let mut tick = interval(Duration::from_secs(10));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut running = None::<bool>;
    loop {
        tick.tick().await;
        let reading = match jellyfin::poll().await {
            Ok(jellyfin::Playback::NotRunning) => {
                if running != Some(false) {
                    let _ = updates.send(Update::Note(format!("jellyfin: nothing listens on {}, so nobody is watching (idle)", jellyfin::ADDRESS))).await;
                }
                running = Some(false);
                Reading::Idle
            }
            Ok(jellyfin::Playback::Playing(sessions)) => {
                if running == Some(false) {
                    let _ = updates.send(Update::Note("jellyfin: answering again".into())).await;
                }
                running = Some(true);
                if sessions.is_empty() { Reading::Idle } else { Reading::Active(sessions.join("; ")) }
            }
            Err(error) => Reading::Unknown(error),
        };
        let _ = updates.send(Update::Reading(Source::Jellyfin, reading)).await;
    }
}

/// Punktfunk streams, in their own task like Jellyfin: a hung status call (capped anyway) must
/// never delay the wake detection and inhibitor reads below.
async fn follow_punktfunk(updates: mpsc::Sender<Update>) {
    let mut tick = interval(Duration::from_secs(10));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut running = None::<bool>;
    loop {
        tick.tick().await;
        let reading = match output_within(PUNKTFUNK_HOST, &["ctl", "status", "--json"], PUNKTFUNK_LIMIT).await {
            Ok(text) => {
                if running == Some(false) {
                    let _ = updates.send(Update::Note("punktfunk: answering again".into())).await;
                }
                running = Some(true);
                punktfunk_reading(&text).unwrap_or_else(Reading::Unknown)
            }
            // Not installed (its system extension is not merged) or its service is stopped:
            // nobody can stream. Running but not answering is unknown, which holds the machine.
            Err(error) => match output_within("systemctl", &["--user", "is-active", PUNKTFUNK_UNIT], PUNKTFUNK_LIMIT).await {
                Ok(state) if state.trim() == "active" => Reading::Unknown(error),
                Err(unit) if unit.contains("no answer") => Reading::Unknown(format!("{error}; {unit}")),
                _ => {
                    if running != Some(false) {
                        let _ = updates.send(Update::Note(format!("punktfunk: {PUNKTFUNK_UNIT} is not running, so nobody is streaming (idle)"))).await;
                    }
                    running = Some(false);
                    Reading::Idle
                }
            },
        };
        let _ = updates.send(Update::Reading(Source::Punktfunk, reading)).await;
    }
}

async fn follow_polled(updates: mpsc::Sender<Update>) {
    let mut tick = interval(Duration::from_secs(10));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_suspended = suspended_so_far();
    let mut job_seen: BTreeMap<String, Instant> = BTreeMap::new();
    let mut last_udp = Vec::new();
    // Logins and agent work from before this process started don't count; they could predate a suspend.
    let mut ssh_after = wall_now().as_micros() as u64;
    let mut last_login: Option<(u64, String)> = None;
    let started = wall_now();
    let mut last_agent: Option<Duration> = None;
    let marker = std::env::var_os("XDG_RUNTIME_DIR").map(|dir| PathBuf::from(dir).join("monolith-events").join(AGENT_MARKER));
    loop {
        tick.tick().await;
        let now = Instant::now();
        let suspended = suspended_so_far();
        if suspended > last_suspended + Duration::from_secs(3) {
            let _ = updates.send(Update::Wake).await;
        }
        last_suspended = suspended;

        let jobs = match controller::call(&json!({ "op": "status" })).await {
            Ok(status) => {
                let ids: Vec<String> = status["jobs"].as_array().into_iter().flatten().filter_map(|job| job["id"].as_str().map(str::to_owned)).collect();
                job_seen.retain(|id, _| ids.contains(id));
                for id in &ids {
                    job_seen.entry(id.clone()).or_insert(now);
                }
                let fresh: Vec<&String> = ids.iter().filter(|id| now.duration_since(job_seen[*id]) < JOB_CAP).collect();
                if fresh.is_empty() { Reading::Idle } else { Reading::Active(fresh.iter().map(|id| id.as_str()).collect::<Vec<_>>().join(", ")) }
            }
            Err(error) => Reading::Unknown(format!("controller: {error}")),
        };
        let _ = updates.send(Update::Reading(Source::Jobs, jobs)).await;

        let audio = match output("pactl", &["--format=json", "list", "sink-inputs"]).await {
            Ok(text) => audio_reading(&text, is_game).unwrap_or_else(Reading::Unknown),
            Err(error) => Reading::Unknown(error),
        };
        let _ = updates.send(Update::Reading(Source::Audio, audio)).await;

        let since = format!("--since=@{}", ssh_after / 1_000_000);
        let ssh = match output("journalctl", &["--no-pager", "--quiet", "--output=json", &since, "SYSLOG_IDENTIFIER=sshd-session", "SYSLOG_IDENTIFIER=sshd"]).await {
            Ok(text) => {
                if let Some(latest) = ssh_logins(&text, ssh_after).pop() {
                    ssh_after = latest.0;
                    let age = wall_now().saturating_sub(Duration::from_micros(latest.0));
                    let _ = updates.send(Update::Activity(Source::Ssh, instant_ago(age))).await;
                    last_login = Some(latest);
                }
                match &last_login {
                    Some((at, from)) => momentary(Some(wall_now().saturating_sub(Duration::from_micros(*at)).as_secs_f64()), &format!("login from {from}")),
                    None => Reading::Idle,
                }
            }
            Err(error) => Reading::Unknown(error),
        };
        let _ = updates.send(Update::Reading(Source::Ssh, ssh)).await;

        let agents = match marker.as_ref().map(|path| std::fs::metadata(path).and_then(|meta| meta.modified())) {
            None => Reading::Unknown("XDG_RUNTIME_DIR is not set".into()),
            Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Reading::Idle,
            Some(Err(error)) => Reading::Unknown(format!("{AGENT_MARKER}: {error}")),
            Some(Ok(modified)) => {
                let touched = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
                if touched > started && last_agent.is_none_or(|last| touched > last) {
                    last_agent = Some(touched);
                    let _ = updates.send(Update::Activity(Source::Agents, instant_ago(wall_now().saturating_sub(touched)))).await;
                }
                momentary(last_agent.map(|last| wall_now().saturating_sub(last).as_secs_f64()), "working")
            }
        };
        let _ = updates.send(Update::Reading(Source::Agents, agents)).await;

        let tcp: Vec<u16> = ["/proc/net/tcp", "/proc/net/tcp6"].iter().flat_map(|path| established_ports(&std::fs::read_to_string(path).unwrap_or_default())).collect();
        let count = |ports: &[u16]| tcp.iter().filter(|port| ports.contains(port)).count();
        let rdp = count(&[RDP_PORT]);
        let _ = updates.send(Update::Reading(Source::RemoteDesktop, if rdp > 0 { Reading::Active(format!("{rdp} connection(s)")) } else { Reading::Idle })).await;
        let sunshine = count(&SUNSHINE_TCP);
        let _ = updates.send(Update::Reading(Source::Streaming, if sunshine > 0 { Reading::Active(format!("{sunshine} Sunshine TCP connection(s)")) } else { Reading::Idle })).await;
        // Raw evidence for choosing the streaming detector after a real Moonlight session.
        let mut udp: Vec<u16> = ["/proc/net/udp", "/proc/net/udp6"].iter().flat_map(|path| bound_udp_ports(&std::fs::read_to_string(path).unwrap_or_default())).filter(|port| SUNSHINE_UDP.contains(port)).collect();
        udp.sort_unstable();
        udp.dedup();
        if udp != last_udp {
            let _ = updates.send(Update::Note(format!("Sunshine UDP ports bound: {udp:?}"))).await;
            last_udp = udp;
        }

        let blocked = match output("busctl", &["--json=short", "call", "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager", "ListInhibitors"]).await {
            Ok(text) => blocks(&text).unwrap_or_else(|error| vec![format!("inhibitors unreadable: {error}")]),
            Err(error) => vec![format!("inhibitors unreadable: {error}")],
        };
        let _ = updates.send(Update::Blocks(blocked)).await;
    }
}

/// Wall-clock seconds for an `Instant`, past or future, given the wall time at `now`.
fn unix_at_wall(instant: Instant, now: Instant, wall: u64) -> u64 {
    if instant >= now { wall + instant.duration_since(now).as_secs() } else { wall.saturating_sub(now.duration_since(instant).as_secs()) }
}

fn unix_at(instant: Instant, now: Instant) -> u64 {
    unix_at_wall(instant, now, SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs()))
}

fn clock(unix: u64) -> String {
    // SAFETY: an all-zero `tm` is a valid value for localtime_r to overwrite.
    let mut time: libc::tm = unsafe { std::mem::zeroed() };
    let seconds = unix as libc::time_t;
    // SAFETY: localtime_r fills `time` from `seconds`.
    unsafe { libc::localtime_r(&seconds, &mut time) };
    format!("{:02}:{:02}", time.tm_hour, time.tm_min)
}

fn describe(verdict: &Verdict, now: Instant) -> String {
    let since = clock(unix_at(verdict.quiet_since, now));
    match &verdict.state {
        State::Busy(busy) => format!("awake: busy with {}", busy.join("; ")),
        State::Blocked(blocks) => format!("quiet since {since} but sleep is blocked by {}", blocks.join("; ")),
        State::Counting(left) => format!("would suspend at {} (quiet since {since}, clock restarted by {})", clock(unix_at(now + *left, now)), verdict.restarted_by),
    }
}

fn status_file() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("monolith-events").join("sleep-policy.json"))
}

fn write_status(policy: &Policy, verdict: &Verdict, quiet: Duration, acting: bool, cue: bool, now: Instant) {
    let Some(path) = status_file() else { return };
    let (state, until) = match &verdict.state {
        State::Busy(reasons) => ("busy", json!(reasons)),
        State::Blocked(reasons) => ("blocked", json!(reasons)),
        State::Counting(left) => ("counting", json!(unix_at(now + *left, now))),
    };
    let sources: serde_json::Map<String, Value> = policy
        .sources
        .iter()
        .map(|(source, tracked)| {
            let reading = match &tracked.reading {
                Reading::Active(detail) => format!("active: {detail}"),
                Reading::Idle => "idle".into(),
                Reading::Unknown(reason) => format!("unknown: {reason}"),
            };
            (source.name().to_owned(), json!({ "reading": reading, "counts": source.counts(), "last_active_unix": tracked.last_active.map(|at| unix_at(at, now)) }))
        })
        .collect();
    let body = json!({
        "mode": if acting { "suspend" } else { "observe" },
        "pre_sleep_cue": cue,
        "quiet_minutes": quiet.as_secs() / 60,
        "state": state,
        "detail": until,
        "summary": describe(verdict, now),
        "quiet_since_unix": unix_at(verdict.quiet_since, now),
        "restarted_by": verdict.restarted_by,
        "sources": sources,
        "updated_unix": unix_at(now, now),
    });
    let temporary = path.with_extension("json.tmp");
    if std::fs::write(&temporary, body.to_string()).is_ok() {
        let _ = std::fs::rename(&temporary, &path);
    }
}

/// `monolithd sleep-policy`: observe and report when White Monolith would suspend.
pub async fn run(arguments: Vec<String>) -> Result<(), String> {
    if !arguments.is_empty() {
        return Err("usage: monolithd sleep-policy".to_owned());
    }
    let mut config = load_config()?;
    eprintln!("monolithd sleep-policy: {}; quiet period {} min, cue {} min; {}", if config.suspend { "SUSPENDS" } else { "observe only" }, config.quiet_minutes, config.cue_minutes, paths::describe());
    let (sender, mut updates) = mpsc::channel(256);
    tokio::spawn(follow_input(sender.clone()));
    tokio::spawn(follow_jellyfin(sender.clone()));
    tokio::spawn(follow_punktfunk(sender.clone()));
    tokio::spawn(follow_steam_refusals(sender.clone()));
    tokio::spawn(follow_polled(sender));
    // A request left by an earlier run must not keep the job block down.
    clear_sleep_request();
    let mut policy = Policy::new(Instant::now());
    let mut evaluate = interval(Duration::from_secs(5));
    evaluate.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut reload = interval(Duration::from_secs(60));
    reload.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let (mut last_line, mut last_summary) = (String::new(), Instant::now());
    let mut actor = Actor::default();
    loop {
        tokio::select! {
            Some(update) = updates.recv() => {
                let now = Instant::now();
                match update {
                    Update::Reading(source, reading) => {
                        if let Some(line) = policy.set(source, reading, now) {
                            eprintln!("monolithd sleep-policy: {line}");
                        }
                    }
                    Update::Activity(source, at) => policy.activity(source, at),
                    Update::Blocks(blocks) => {
                        let line = if blocks.is_empty() { "none (if the quiet period has already run out, the pre-sleep cue shows first)".to_owned() } else { blocks.join("; ") };
                        if policy.set_blocks(blocks, now) {
                            eprintln!("monolithd sleep-policy: sleep blockers: {line}");
                        }
                    }
                    Update::Wake => {
                        eprintln!("monolithd sleep-policy: woke from sleep; the quiet clock restarts");
                        policy.wake(now);
                        // The watchdog's resume clears the controller's cue.
                        actor = Actor::default();
                        let _ = controller::call(&json!({ "op": "fault.clear", "id": SUSPEND_WARNING })).await;
                        clear_sleep_request();
                    }
                    Update::Note(note) => eprintln!("monolithd sleep-policy: {note}"),
                    Update::SteamRefused(at) => {
                        let refused = at / 1_000_000;
                        let age = wall_now().as_secs().saturating_sub(refused);
                        let verdict = if age > REFUSAL_MAX_AGE {
                            Err(format!("it was {age} s ago, too old to act on"))
                        } else {
                            let idle = steam_power_logs().map(|logs| idle_timer_sleep(&logs, refused));
                            let blocks = list_inhibitors().await.and_then(|text| sleep_blocks(&text));
                            sleep_wins(config.suspend, idle, blocks)
                        };
                        let outcome = match verdict {
                            Err(why) => Err(format!("not overriding: {why}")),
                            Ok(()) => {
                                let reason = format!("Steam's Sleep at {} was refused by the job block", clock(refused));
                                suspend_over_job_block("sleep-policy", "for Steam's Sleep", &reason).await.map_err(|error| format!("could not suspend: {error}"))
                            }
                        };
                        match outcome {
                            Ok(()) => actor.hold_until = Some(Instant::now() + AFTER_SUSPEND),
                            Err(why) => eprintln!(
                                "monolithd sleep-policy: logind refused Steam's suspend at {}; {why}. Steam's picture stays black until a resume (server-config runbooks/steam-suspend.md)",
                                clock(refused)
                            ),
                        }
                    }
                }
            }
            _ = reload.tick() => match load_config() {
                Ok(fresh) => {
                    if fresh.quiet_minutes != config.quiet_minutes {
                        eprintln!("monolithd sleep-policy: quiet period now {} min", fresh.quiet_minutes);
                    }
                    if fresh.suspend != config.suspend {
                        eprintln!("monolithd sleep-policy: {}", if fresh.suspend { "now SUSPENDS at the end of the quiet period" } else { "now observes only" });
                    }
                    config = fresh;
                }
                Err(error) => eprintln!("monolithd sleep-policy: keeping the previous settings: {error}"),
            },
            _ = evaluate.tick() => {
                let now = Instant::now();
                let quiet = Duration::from_secs(config.quiet_minutes * 60);
                policy.grace = Duration::from_secs(config.cue_minutes * 60);
                let verdict = policy.verdict(now, quiet);
                let line = describe(&verdict, now);
                // Log when the meaning changes, not every time the countdown ticks.
                let key = match &verdict.state { State::Counting(_) => format!("counting since {:?}", verdict.quiet_since), _ => line.clone() };
                if key != last_line || now.duration_since(last_summary) >= SUMMARY_EVERY {
                    eprintln!("monolithd sleep-policy: {line}");
                    last_line = key;
                    last_summary = now;
                }
                match actor.plan(&verdict.state, config.suspend, Duration::from_secs(config.cue_minutes * 60), now) {
                    Step::Wait => {}
                    Step::Cue(seconds) => {
                        let reason = format!("suspending at {}", clock(unix_at(now + Duration::from_secs(seconds.saturating_sub(120)), now)));
                        match controller::call(&json!({ "op": "presleep.set", "reason": reason, "seconds": seconds.min(3600) })).await {
                            Ok(reply) if reply["ok"] == true => {
                                if actor.cue_sent.is_none() {
                                    eprintln!("monolithd sleep-policy: showing the pre-sleep cue ({reason})");
                                }
                                actor.cue_sent = Some(now);
                            }
                            Ok(reply) => eprintln!("monolithd sleep-policy: the controller refused the pre-sleep cue: {}", reply["error"]),
                            Err(error) => eprintln!("monolithd sleep-policy: pre-sleep cue: {error}"),
                        }
                    }
                    Step::ClearCue => {
                        if controller::call(&json!({ "op": "presleep.clear" })).await.is_ok() {
                            eprintln!("monolithd sleep-policy: pre-sleep cue withdrawn ({line})");
                            actor.cue_sent = None;
                        }
                    }
                    Step::Suspend => {
                        // Last look at the inhibitors: they are otherwise polled every 10 s.
                        let fresh = match output("busctl", &["--json=short", "call", "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager", "ListInhibitors"]).await {
                            Ok(text) => blocks(&text).unwrap_or_else(|error| vec![format!("inhibitors unreadable: {error}")]),
                            Err(error) => vec![format!("inhibitors unreadable: {error}")],
                        };
                        if !fresh.is_empty() {
                            eprintln!("monolithd sleep-policy: not suspending: {}", fresh.join("; "));
                            policy.set_blocks(fresh, now);
                        } else {
                            eprintln!("monolithd sleep-policy: SUSPENDING (quiet since {}, clock restarted by {})", clock(unix_at(verdict.quiet_since, now)), verdict.restarted_by);
                            match output("systemctl", &["suspend"]).await {
                                Ok(_) => actor.hold_until = Some(now + AFTER_SUSPEND),
                                Err(error) => {
                                    eprintln!("monolithd sleep-policy: suspend failed, retrying in {} min: {error}", RETRY_FAILED_SUSPEND.as_secs() / 60);
                                    actor.hold_until = Some(now + RETRY_FAILED_SUSPEND);
                                    let _ = controller::call(&json!({ "op": "fault.raise", "id": SUSPEND_WARNING, "severity": "warning", "reason": format!("automatic suspend failed: {error}") })).await;
                                }
                            }
                        }
                    }
                }
                write_status(&policy, &verdict, quiet, config.suspend, actor.cue_sent.is_some(), now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);
    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn the_actor_cues_then_suspends_and_backs_off() {
        let now = Instant::now();
        let cue = Duration::from_secs(300);
        let mut actor = Actor::default();
        let counting = |secs| State::Counting(Duration::from_secs(secs));
        assert_eq!(actor.plan(&counting(0), false, cue, now), Step::Wait, "observe only never acts");
        assert_eq!(actor.plan(&counting(600), true, cue, now), Step::Wait, "not yet in the cue window");
        assert_eq!(actor.plan(&counting(299), true, cue, now), Step::Cue(419), "the cue outlives the countdown by two minutes");
        actor.cue_sent = Some(now);
        assert_eq!(actor.plan(&counting(290), true, cue, now + Duration::from_secs(9)), Step::Wait, "renewed only every minute");
        assert_eq!(actor.plan(&counting(239), true, cue, now + CUE_RENEW), Step::Cue(359));
        assert_eq!(actor.plan(&State::Busy(vec!["input".into()]), true, cue, now), Step::ClearCue, "activity withdraws it");
        assert_eq!(actor.plan(&counting(900), true, cue, now), Step::ClearCue, "so does the clock jumping back out of the window");
        assert_eq!(actor.plan(&State::Blocked(vec!["manual".into()]), true, cue, now), Step::ClearCue, "and a block");
        assert_eq!(actor.plan(&counting(0), true, cue, now), Step::Suspend);
        actor.hold_until = Some(now + RETRY_FAILED_SUSPEND);
        assert_eq!(actor.plan(&counting(0), true, cue, now + Duration::from_secs(60)), Step::Wait, "no retry loop");
        assert_eq!(actor.plan(&counting(0), true, cue, now + RETRY_FAILED_SUSPEND), Step::Suspend);
        assert_eq!(actor.plan(&counting(0), false, cue, now + RETRY_FAILED_SUSPEND), Step::ClearCue, "switching off withdraws a shown cue");
    }

    #[test]
    fn the_shipped_config_is_valid_and_the_switch_parses() {
        // The switch itself is the owner's (on since the 2026-09-26 cutover); only validity
        // is asserted here.
        let config = load_config().unwrap();
        assert!(config.cue_minutes < config.quiet_minutes);
        assert!(toml::from_str::<SleepConfig>("version = 1\nquiet_minutes = 120\ncue_minutes = 5\nsuspend = true\n").unwrap().suspend);
        assert!(toml::from_str::<SleepConfig>("version = 1\nquiet_minutes = 120\ncue_minutes = 5\nsuspnd = true\n").is_err(), "a typo is rejected");
    }

    /// This machine's local "YYYY-MM-DD HH:MM:SS" for a Unix time, as Steam writes it.
    fn local_stamp(unix: u64) -> String {
        // SAFETY: an all-zero `tm` is a valid value for localtime_r to overwrite.
        let mut time: libc::tm = unsafe { std::mem::zeroed() };
        let seconds = unix as libc::time_t;
        // SAFETY: localtime_r fills `time` from `seconds`.
        unsafe { libc::localtime_r(&seconds, &mut time) };
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", time.tm_year + 1900, time.tm_mon + 1, time.tm_mday, time.tm_hour, time.tm_min, time.tm_sec)
    }

    #[test]
    fn reads_logind_refusing_steams_suspend_from_the_journal() {
        // The line of 2026-12-07 15:39:44, trimmed to the fields that matter.
        let refused = r#"{"__REALTIME_TIMESTAMP":"1796675984123456","SYSLOG_IDENTIFIER":"steam","MESSAGE":"Error org.freedesktop.login1.BlockedByInhibitorLock: Operation denied due to active block inhibitor"}"#;
        assert_eq!(steam_refusal(refused), Some(1796675984123456));
        assert_eq!(steam_refusal(&refused.replace(r#""steam""#, r#""logger""#)), None, "only Steam's own line counts");
        assert_eq!(steam_refusal(&refused.replace("BlockedByInhibitorLock", "AccessDenied")), None);
        assert_eq!(steam_refusal("not json"), None);
    }

    #[test]
    fn finds_the_sleeps_steams_idle_timer_started() {
        // Steam's power log of 2026-12-07 (idle sleeps at 10:05:02 and 13:59:30; the menu's
        // Sleep at 15:39 and the 15:50 suspend left no Sleep line).
        let log = "\
[2026-12-07 10:05:02] Switching to power state: [ k_ESystemPowerState_Sleep ] reason: 'ComputeNextPowerState: active: 3600 < 3600 (k_EACState_Connected)'
[2026-12-07 10:05:03] Switching to power state: [ k_ESystemPowerState_Normal ] reason: 'ComputeNextPowerState: active: 0 < 3600'
[2026-12-07 13:59:30] Switching to power state: [ k_ESystemPowerState_Sleep ] reason: 'ComputeNextPowerState: active: 3600 < 3600 (k_EACState_Connected)'
[2026-12-07 15:39:41] CGamescopeController: YldSetBlurParams: mode:0 radius:0 duration:0
[2026-12-07 15:50:41] Suspend notification: entering
[2026-12-07 15:51:22] Switching to power state: [ k_ESystemPowerState_Normal ] reason: 'SystemResumingFromSuspend_t: resumed from sleep'
";
        assert_eq!(steam_idle_sleeps(log), vec!["2026-12-07 10:05:02", "2026-12-07 13:59:30"]);
    }

    #[test]
    fn steams_local_time_converts_back_to_unix() {
        for unix in [1796675984, 1796656000, 1800000000] {
            assert_eq!(local_unix(&local_stamp(unix)), Some(unix));
        }
        assert_eq!(local_unix("2026-12-07T15:39:44"), None);
        assert_eq!(local_unix("2026-12-07 15:39"), None);
        assert_eq!(local_unix("yesterday at 3"), None);
    }

    #[test]
    fn tells_steams_idle_timer_from_a_menu_sleep() {
        // The idle line comes 2 to 3 s before the refusal (02:25:43 → 02:25:45, 10:05:02 → 10:05:05).
        let line_at = 1796656000;
        let log = format!("[{}] Switching to power state: [ k_ESystemPowerState_Sleep ] reason: 'ComputeNextPowerState: active: 3600 < 3600 (k_EACState_Connected)'\n", local_stamp(line_at));
        let logs = vec![String::new(), log];
        assert!(idle_timer_sleep(&logs, line_at + 3), "the 10:05 refusal: the timer's");
        assert!(!idle_timer_sleep(&logs, line_at + IDLE_SLEEP_WINDOW + 1), "a refusal long after an old idle line is a menu Sleep");
        assert!(!idle_timer_sleep(&logs, line_at - 60), "an idle line after the refusal says nothing about it");
        assert!(!idle_timer_sleep(&[String::new()], line_at), "no idle line at all: the menu's Sleep (15:39)");
    }

    #[test]
    fn steams_sleep_wins_only_over_the_job_block_alone() {
        let job = (WATCHDOG_WHO.to_owned(), "a job is actively running".to_owned());
        let manual = ("Monolith-Manual-Suspend-Block".to_owned(), "manual".to_owned());
        assert_eq!(sleep_wins(true, Ok(false), Ok(vec![job.clone()])), Ok(()), "a menu Sleep refused by the job block alone");
        assert!(sleep_wins(false, Ok(false), Ok(vec![job.clone()])).unwrap_err().contains("only observes"));
        assert!(sleep_wins(true, Ok(true), Ok(vec![job.clone()])).unwrap_err().contains("idle timer"), "the idle timer never wins");
        assert!(sleep_wins(true, Err("gone".into()), Ok(vec![job.clone()])).unwrap_err().contains("cannot tell"), "unknown is not a menu Sleep");
        assert!(sleep_wins(true, Ok(false), Ok(vec![job.clone(), manual.clone()])).unwrap_err().contains("Monolith-Manual-Suspend-Block"), "another block holds");
        assert!(sleep_wins(true, Ok(false), Ok(vec![manual])).is_err());
        assert!(sleep_wins(true, Ok(false), Ok(vec![])).unwrap_err().contains("no sleep block"), "nothing to yield: a stray line suspends nothing");
        assert!(sleep_wins(true, Ok(false), Err("busctl failed".into())).unwrap_err().contains("unreadable"));
    }

    #[test]
    fn lists_every_sleep_block_and_leaves_the_job_block_out_of_the_others() {
        let list = format!(
            r#"{{"type":"a(ssssuu)","data":[[["sleep","{WATCHDOG_WHO}","a job is actively running","block",1000,10],["sleep","Monolith-Event-Watchdog-x","x","delay",1000,11],["shutdown:sleep","jellyfin-daily-tasks","Jellyfin daily tasks","block",1000,12],["idle","someone","y","block",1000,13]]]}}"#
        );
        assert_eq!(sleep_blocks(&list).unwrap().iter().map(|(who, _)| who.as_str()).collect::<Vec<_>>(), vec![WATCHDOG_WHO, "jellyfin-daily-tasks"]);
        assert_eq!(blocks(&list).unwrap(), vec!["jellyfin-daily-tasks: Jellyfin daily tasks".to_owned()]);
    }

    fn quiet_policy(start: Instant) -> Policy {
        let mut policy = Policy::new(start);
        for source in Source::ALL {
            policy.set(source, Reading::Idle, start);
        }
        policy
    }

    #[test]
    fn a_block_lifting_late_leaves_time_for_the_cue() {
        let start = Instant::now();
        let mut policy = quiet_policy(start);
        policy.grace = Duration::from_secs(300);
        policy.set_blocks(vec!["manual".into()], start);
        assert!(matches!(policy.verdict(start + 3 * HOUR, 2 * HOUR).state, State::Blocked(_)));
        let lifted = start + 3 * HOUR;
        assert!(policy.set_blocks(Vec::new(), lifted));
        assert_eq!(policy.verdict(lifted, 2 * HOUR).state, State::Counting(Duration::from_secs(300)), "a full cue, not an instant suspend");
        assert_eq!(policy.verdict(lifted + Duration::from_secs(120), 2 * HOUR).state, State::Counting(Duration::from_secs(180)));
        assert_eq!(policy.verdict(lifted + Duration::from_secs(300), 2 * HOUR).state, State::Counting(Duration::ZERO), "then it suspends");
        assert!(!policy.set_blocks(Vec::new(), lifted), "no change, no new grace");

        // A block lifting early changes nothing: the ordinary countdown is longer anyway.
        let mut early = quiet_policy(start);
        early.grace = Duration::from_secs(300);
        early.set_blocks(vec!["manual".into()], start);
        early.set_blocks(Vec::new(), start + 10 * 60 * S);
        assert_eq!(early.verdict(start + 10 * 60 * S, 2 * HOUR).state, State::Counting(2 * HOUR - 10 * 60 * S));
    }

    #[test]
    fn unknown_sources_hold_the_machine_awake() {
        let start = Instant::now();
        let policy = Policy::new(start);
        assert!(matches!(policy.verdict(start + 3 * HOUR, 2 * HOUR).state, State::Busy(reasons) if reasons.len() == 7), "jobs, input, music, jellyfin, punktfunk, ssh and agents; remote sessions never hold it");
    }

    #[test]
    fn a_connected_but_untouched_remote_session_does_not_keep_it_awake() {
        let start = Instant::now();
        let mut policy = quiet_policy(start);
        policy.set(Source::RemoteDesktop, Reading::Active("1 connection(s)".into()), start + 10 * S);
        policy.set(Source::Streaming, Reading::Unknown("no data".into()), start + 10 * S);
        let verdict = policy.verdict(start + HOUR, 2 * HOUR);
        assert_eq!(verdict.state, State::Counting(HOUR));
        assert_eq!(verdict.restarted_by, "service start");
    }

    #[test]
    fn the_clock_restarts_when_the_last_activity_ends() {
        let start = Instant::now();
        let mut policy = quiet_policy(start);
        assert_eq!(policy.verdict(start, 2 * HOUR).state, State::Counting(2 * HOUR));
        policy.set(Source::Jobs, Reading::Active("steam:292030".into()), start + 10 * S);
        assert!(matches!(policy.verdict(start + 20 * S, 2 * HOUR).state, State::Busy(_)));
        policy.set(Source::Jobs, Reading::Idle, start + 30 * S);
        policy.set(Source::Audio, Reading::Active("Firefox".into()), start + 40 * S);
        policy.set(Source::Audio, Reading::Idle, start + 100 * S);
        let verdict = policy.verdict(start + 100 * S, 2 * HOUR);
        assert_eq!(verdict.state, State::Counting(2 * HOUR));
        assert_eq!((verdict.quiet_since, verdict.restarted_by.as_str()), (start + 100 * S, "music"));
        assert_eq!(policy.verdict(start + HOUR, 2 * HOUR).state, State::Counting(HOUR + 100 * S));
    }

    #[test]
    fn jellyfin_playback_holds_the_clock_and_a_pause_restarts_it() {
        let start = Instant::now();
        let mut policy = quiet_policy(start);
        policy.set(Source::Jellyfin, Reading::Active("Sintel on TV (viewer)".into()), start + 10 * S);
        assert!(matches!(policy.verdict(start + 3 * HOUR, 2 * HOUR).state, State::Busy(_)), "a film longer than the quiet period is not cut");
        let paused = start + 3 * HOUR;
        policy.set(Source::Jellyfin, Reading::Idle, paused);
        let verdict = policy.verdict(paused + HOUR, 2 * HOUR);
        assert_eq!((verdict.state, verdict.restarted_by.as_str()), (State::Counting(HOUR), "jellyfin"), "a pause gets one full quiet period");
    }

    #[test]
    fn a_punktfunk_stream_holds_the_clock_and_its_end_restarts_it() {
        let start = Instant::now();
        let mut policy = quiet_policy(start);
        policy.set(Source::Punktfunk, Reading::Active("1 client(s) streaming".into()), start + 10 * S);
        assert!(matches!(policy.verdict(start + 3 * HOUR, 2 * HOUR).state, State::Busy(_)), "a stream with no input the machine can see is not cut");
        let ended = start + 3 * HOUR;
        policy.set(Source::Punktfunk, Reading::Idle, ended);
        let verdict = policy.verdict(ended + HOUR, 2 * HOUR);
        assert_eq!((verdict.state, verdict.restarted_by.as_str()), (State::Counting(HOUR), "punktfunk"), "the end of a stream gets one full quiet period");
    }

    #[test]
    fn reads_punktfunk_streams_from_its_status() {
        let idle = r#"{"data":{"active_sessions":0,"audio_streaming":false,"games":[],"native_paired_clients":2,"paired_clients":0,"pin_pending":false,"session":null,"sessions":[],"stream":null,"video_streaming":false},"v":1}"#;
        assert_eq!(punktfunk_reading(idle), Ok(Reading::Idle));
        let streaming = r#"{"data":{"active_sessions":1,"video_streaming":true},"v":1}"#;
        assert_eq!(punktfunk_reading(streaming), Ok(Reading::Active("1 client(s) streaming".into())));
        assert_eq!(punktfunk_reading(r#"{"data":{"active_sessions":0,"video_streaming":true},"v":1}"#), Ok(Reading::Active("streaming".into())));
        assert!(punktfunk_reading(r#"{"data":{},"v":1}"#).is_err(), "a status without the field is unknown, not idle");
        assert!(punktfunk_reading("not json").is_err());
    }

    #[test]
    fn momentary_activity_restarts_the_clock_without_holding_it() {
        let start = Instant::now();
        let mut policy = quiet_policy(start);
        policy.activity(Source::Input, start + HOUR);
        let verdict = policy.verdict(start + HOUR + 10 * S, 2 * HOUR);
        assert_eq!(verdict.state, State::Counting(2 * HOUR - 10 * S));
        assert_eq!(verdict.restarted_by, "input");
        policy.activity(Source::Input, start + 10 * S);
        assert_eq!(policy.verdict(start + HOUR + 10 * S, 2 * HOUR).restarted_by, "input", "an older event never moves the clock back");
    }

    #[test]
    fn an_ssh_login_or_agent_work_restarts_the_clock_and_reads_active_briefly() {
        let start = Instant::now();
        let mut policy = quiet_policy(start);
        policy.activity(Source::Ssh, start + HOUR);
        let verdict = policy.verdict(start + HOUR + 10 * S, 2 * HOUR);
        assert_eq!((verdict.state, verdict.restarted_by.as_str()), (State::Counting(2 * HOUR - 10 * S), "ssh"));
        policy.activity(Source::Agents, start + 2 * HOUR);
        assert_eq!(policy.verdict(start + 2 * HOUR, 2 * HOUR).restarted_by, "agents");
        assert_eq!(momentary(Some(10.0), "working"), Reading::Active("working".into()));
        assert_eq!(momentary(Some(MOMENTARY_ACTIVE + 1.0), "working"), Reading::Idle);
        assert_eq!(momentary(None, "working"), Reading::Idle, "no agent has worked since the policy started");
    }

    #[test]
    fn reads_accepted_ssh_logins_from_the_journal() {
        let journal = concat!(
            r#"{"__REALTIME_TIMESTAMP":"1795491690000000","MESSAGE":"Accepted publickey for chronic_frolic from 100.80.163.0 port 52976 ssh2: ED25519 SHA256:x"}"#, "\n",
            r#"{"__REALTIME_TIMESTAMP":"1795491691000000","MESSAGE":"Received disconnect from 100.80.163.0 port 52976:11: disconnected by user"}"#, "\n",
            r#"{"__REALTIME_TIMESTAMP":"1795492176000000","MESSAGE":"Accepted publickey for chronic_frolic from 100.80.163.7 port 60052 ssh2"}"#, "\n",
            r#"{"__REALTIME_TIMESTAMP":"1795492177000000","MESSAGE":[65,99]}"#, "\n",
            "not json\n",
        );
        assert_eq!(ssh_logins(journal, 0), vec![(1795491690000000, "100.80.163.0".to_owned()), (1795492176000000, "100.80.163.7".to_owned())]);
        assert_eq!(ssh_logins(journal, 1795491690000000), vec![(1795492176000000, "100.80.163.7".to_owned())], "a login already counted is not counted again");
        assert!(ssh_logins("", 0).is_empty());
    }

    #[test]
    fn a_wake_restarts_the_clock() {
        let start = Instant::now();
        let mut policy = quiet_policy(start);
        policy.wake(start + 5 * HOUR);
        let verdict = policy.verdict(start + 5 * HOUR, 2 * HOUR);
        assert_eq!((verdict.state, verdict.restarted_by.as_str()), (State::Counting(2 * HOUR), "wake"));
    }

    #[test]
    fn blocks_hold_sleep_but_not_the_clock() {
        let start = Instant::now();
        let mut policy = quiet_policy(start);
        policy.blocks = vec!["Monolith-Event-Controller: Manual remote suspend block".into()];
        assert!(matches!(policy.verdict(start + 3 * HOUR, 2 * HOUR).state, State::Blocked(_)));
        policy.blocks.clear();
        assert_eq!(policy.verdict(start + 3 * HOUR, 2 * HOUR).state, State::Counting(Duration::ZERO));
    }

    #[test]
    fn music_counts_but_a_game_on_its_menu_does_not() {
        let pactl = r#"[
          {"index":3669,"corked":false,"mute":false,"properties":{"application.name":"TrackmaniaUplay","application.process.id":"2809718"}},
          {"index":3674,"corked":true,"mute":false,"properties":{"application.name":"TrackmaniaUplay","application.process.id":"2809718"}},
          {"index":3689,"corked":false,"mute":false,"properties":{"application.name":"Firefox","application.process.id":"2"}},
          {"index":3700,"corked":false,"mute":true,"properties":{"application.name":"Muted","application.process.id":"77"}}
        ]"#;
        let game = |pid: u32| pid == 2809718;
        assert_eq!(audio_reading(pactl, game).unwrap(), Reading::Active("Firefox".into()));
        let only_game = r#"[{"corked":false,"mute":false,"properties":{"application.name":"TrackmaniaUplay","application.process.id":"2809718"}}]"#;
        assert_eq!(audio_reading(only_game, game).unwrap(), Reading::Idle, "an idle game's menu music is not music");
        assert_eq!(audio_reading("[]", game).unwrap(), Reading::Idle);
        assert!(audio_reading("not json", game).is_err());
    }

    #[test]
    fn recognises_the_steam_launcher_by_its_nul_separated_arguments() {
        let launcher = b"/var/home/u/.local/share/Steam/ubuntu12_32/reaper\0SteamLaunch\0AppId=2225070\0--\0/path/to/proton\0";
        assert!(is_steam_launch(launcher));
        assert!(!is_steam_launch(b"/usr/bin/firefox\0--new-window\0"));
        assert!(!is_steam_launch(b"grep\0SteamLaunch AppId=\0"), "one argument containing the words is not the launcher");
    }

    #[test]
    fn wall_times_work_both_ways() {
        let now = Instant::now();
        assert_eq!(unix_at_wall(now + 2 * HOUR, now, 1_000_000), 1_007_200, "a future suspend time");
        assert_eq!(unix_at_wall(now - 60 * S, now, 1_000_000), 999_940, "a past quiet-since");
    }

    #[test]
    fn reads_established_tcp_and_bound_udp_ports() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 00000000:0D3D 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 1 1\n   1: 0A00000F:0D3D 0A000021:C350 01 00000000:00000000 00:00000000 00000000  1000 0 2 1\n   2: 00000000:BB80 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 3 1\n";
        assert_eq!(established_ports(tcp), vec![3389], "only the established 3389 connection, not the listeners");
        let udp = "  sl  local_address rem_address   st\n  10: 00000000:BB7E 00000000:0000 07 00000000:00000000\n";
        assert_eq!(bound_udp_ports(udp), vec![47998]);
    }

    #[test]
    fn only_other_programs_sleep_blocks_count() {
        let json = r#"{"type":"a(ssssuu)","data":[[["sleep","Monolith-Event-Watchdog","RGB suspend handoff","delay",1000,1],["sleep","Monolith-Event-Watchdog","jobs are running","block",1000,1],["handle-power-key:handle-suspend-key","PowerDevil","KDE handles power events","block",1000,2],["sleep","Monolith-Event-Controller","Manual remote suspend block","block",1000,3],["shutdown:sleep","Some App","Burning a disc","block",1000,4]]]}"#;
        assert_eq!(blocks(json).unwrap(), vec!["Monolith-Event-Controller: Manual remote suspend block".to_owned(), "Some App: Burning a disc".to_owned()]);
    }

    #[test]
    fn the_shipped_sleep_config_is_valid() {
        // The period and cue are the owner's to re-author (one hour since 2026-11-29); only
        // validity is asserted.
        let config = load_config().unwrap();
        assert_eq!(config.version, 1);
        assert!(0 < config.cue_minutes && config.cue_minutes < config.quiet_minutes);
    }
}
