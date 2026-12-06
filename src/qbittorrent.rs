//! qBittorrent downloads as controller jobs (reporter roadmap row "Acquisition | qBittorrent |
//! Job"; owner go 2026-12-06). Like every job, a download holds the watchdog's sleep block, so
//! the sleep policy's quiet period cannot cut it.
//!
//! The source is qBittorrent's own WebAPI on loopback (`/api/v2/torrents/info`), logged in with
//! the WebUI account in `~/.config/monolith/qbittorrent.env` (`QBT_USER`, `QBT_PASS`, mode 0600,
//! outside Git; never logged). The rules:
//!
//! - A torrent is receiving while qBittorrent says data is arriving (`downloading`, `forcedDL`,
//!   or fetching metadata at a download rate above zero). Disk work on a download (`moving` out
//!   of the temp folder, `checkingDL`, `allocating`, `checkingResumeData` while unfinished) keeps
//!   a running job alive but never starts one.
//! - Stalled and queued downloads never hold the machine (owner decision 2026-12-06, "Never
//!   while stalled"). When nothing in a job has received data for `QUIET` (60 s, which rides
//!   out the short gaps a swarm has between pieces), the job fails with "no data arriving",
//!   which releases its zone at once; the next data starts a new job.
//! - Seeding is neither job nor activity.
//! - Bars follow `config/reporters.toml` (`[bars] default`, or a `qbittorrent` override):
//!   `per_service` is one job `qbittorrent:downloads` over every unfinished download, in MiB,
//!   that keeps the ones that finish while it runs, so the bar never moves backwards;
//!   `per_item` is one job `qbittorrent:<hash>` per receiving torrent.
//! - A job completes when every torrent in it has finished. A torrent stopped by hand, in
//!   error, missing its files or removed leaves its job; a job left empty fails with that reason.
//! - qBittorrent not running (connection refused): jobs fail "qBittorrent is not running", with
//!   no warning, because stopping the container is deliberate. Any other failure for
//!   `BLIND_AFTER` (login refused, an HTTP error, unexpected JSON, a timeout): warning
//!   `qbittorrent:blind` and the jobs fail; cleared at the next good read.
//!
//! HTTP (probed 2026-12-06 against qBittorrent 5.2.4): replies are keep-alive with
//! `Content-Length` and the server never closes, so a reply is read to its length. The WebUI's
//! host-header check and its session cookie (`QBT_SID_8446`) follow the public port, so every
//! request says `Host: localhost:8446` with a matching `Referer`; with `Host: 127.0.0.1:18446`
//! the session is refused (401). Login answers 204 with the cookie, a wrong password 401.

use crate::reporter::{BarMode, Ending, Executor};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{interval, timeout, MissedTickBehavior};

pub const JOB_PREFIX: &str = "qbittorrent:";
const AGGREGATE: &str = "downloads";
const AGGREGATE_LABEL: &str = "qBittorrent downloads";
/// qBittorrent's loopback port on White Monolith (`server-config` `quadlets/qbittorrent.container`).
const ADDRESS: &str = "127.0.0.1:18446";
/// The WebUI's public address (Tailscale Serve `:8446`), which its host-header check expects.
const HOST: &str = "localhost:8446";
const CREDENTIALS: &str = ".config/monolith/qbittorrent.env";
const POLL: Duration = Duration::from_secs(5);
const REASSERT: Duration = Duration::from_secs(30);
const QUIET: Duration = Duration::from_secs(60);
const BLIND_AFTER: Duration = Duration::from_secs(60);
const BLIND_ID: &str = "qbittorrent:blind";
/// One whole poll: login when needed and up to two lists.
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_HEAD: usize = 64 << 10;
const MAX_REPLY: usize = 32 << 20;
const MIB: u64 = 1 << 20;

/// One torrent as `/api/v2/torrents/info` lists it (only the fields read here).
#[derive(Debug, Clone, PartialEq)]
pub struct Torrent {
    pub hash: String,
    pub name: String,
    pub state: String,
    /// Bytes selected for download (`size`).
    pub size: u64,
    /// Bytes still to download (`amount_left`).
    pub left: u64,
    /// Download rate in bytes per second (`dlspeed`).
    pub dlspeed: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Look {
    /// Data is arriving: starts a job and holds it.
    Receiving,
    /// Disk work on a download: holds a running job, never starts one.
    Busy,
    /// Stalled or queued: part of the bar, holds nothing.
    Waiting,
    Finished,
    /// Leaves its job, with the reason.
    Left(String),
}

pub fn look(torrent: &Torrent) -> Look {
    let unfinished = torrent.left > 0 || torrent.size == 0;
    match torrent.state.as_str() {
        "moving" => Look::Busy,
        "checkingDL" | "allocating" | "checkingResumeData" if unfinished => Look::Busy,
        _ if !unfinished => Look::Finished,
        "downloading" | "forcedDL" => Look::Receiving,
        "metaDL" | "forcedMetaDL" if torrent.dlspeed > 0 => Look::Receiving,
        "metaDL" | "forcedMetaDL" | "stalledDL" | "queuedDL" => Look::Waiting,
        "stoppedDL" | "pausedDL" => Look::Left("stopped by hand".to_owned()),
        "error" => Look::Left("qBittorrent reports an error".to_owned()),
        "missingFiles" => Look::Left("its files are missing".to_owned()),
        // Seeding states with bytes still unselected count as finished downloads.
        "uploading" | "stalledUP" | "queuedUP" | "forcedUP" | "stoppedUP" | "pausedUP" | "checkingUP" => Look::Finished,
        other => Look::Left(format!("unknown state {other:?}")),
    }
}

fn short(name: &str) -> String {
    if name.chars().count() <= 60 {
        name.to_owned()
    } else {
        format!("{}…", name.chars().take(59).collect::<String>())
    }
}

/// What one poll found.
#[derive(Debug, Clone, PartialEq)]
pub enum Reading {
    /// Nothing listens on the port.
    NotRunning,
    /// Every downloading torrent, plus the job members asked for by hash.
    Torrents(Vec<Torrent>),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Start { key: String, label: String, completed: u32, total: u32 },
    Progress { key: String, completed: u32, total: u32 },
    End { key: String, ending: Ending },
    Warn { reason: String },
    /// The same warning again, without a log line (the controller forgets faults on restart).
    Raise { reason: String },
    Clear,
    Note(String),
}

pub fn controller_id(key: &str) -> String {
    format!("{JOB_PREFIX}{key}")
}

#[derive(Debug, Clone, PartialEq)]
struct Member {
    size: u64,
    done: u64,
    finished: bool,
}

impl Member {
    fn of(torrent: &Torrent) -> Self {
        let mut member = Member { size: 0, done: 0, finished: false };
        member.update(torrent, &look(torrent));
        member
    }

    fn update(&mut self, torrent: &Torrent, look: &Look) {
        self.size = torrent.size;
        self.finished = *look == Look::Finished;
        self.done = if self.finished { torrent.size } else { torrent.size.saturating_sub(torrent.left) };
    }
}

#[derive(Debug)]
struct Group {
    label: String,
    members: BTreeMap<String, Member>,
    /// Why the last member to leave left.
    gone: Option<String>,
    last_receiving: Instant,
    /// The controller knows the job.
    announced: bool,
    sent: Option<(u32, u32)>,
}

impl Group {
    fn new(label: String, now: Instant) -> Self {
        Group { label, members: BTreeMap::new(), gone: None, last_receiving: now, announced: false, sent: None }
    }

    /// `(completed, total)` in MiB; a total of at least 1, so a torrent still fetching its
    /// metadata (size 0) is an empty bar.
    fn bar(&self) -> (u32, u32) {
        let size: u64 = self.members.values().map(|member| member.size).sum();
        let done: u64 = self.members.values().map(|member| member.done).sum();
        let total = size.div_ceil(MIB).clamp(1, u32::MAX as u64) as u32;
        ((done / MIB).min(total as u64) as u32, total)
    }
}

#[derive(Debug)]
pub struct Core {
    mode: BarMode,
    groups: BTreeMap<String, Group>,
    /// Controller jobs left from before this process started, adopted or ended at the first read.
    leftovers: BTreeSet<String>,
    failing_since: Option<Instant>,
    /// The warning raised, with its reason.
    blind: Option<String>,
    resend_warning: bool,
    not_running: bool,
}

impl Core {
    pub fn new(mode: BarMode) -> Self {
        Core { mode, groups: BTreeMap::new(), leftovers: BTreeSet::new(), failing_since: None, blind: None, resend_warning: false, not_running: false }
    }

    /// Take over `qbittorrent:` jobs (and the blind warning) left by an earlier run.
    pub fn recover(&mut self, status: &Value) {
        for id in status["jobs"].as_array().into_iter().flatten().filter_map(|job| job["id"].as_str()) {
            if let Some(key) = id.strip_prefix(JOB_PREFIX) {
                self.leftovers.insert(key.to_owned());
            }
        }
        if status["active_faults"].as_array().into_iter().flatten().any(|fault| fault["id"] == BLIND_ID) {
            self.blind = Some(String::new());
        }
    }

    /// Resend every job's progress and the warning on the next read.
    pub fn reassert(&mut self) {
        for group in self.groups.values_mut() {
            group.sent = None;
        }
        self.resend_warning = self.blind.is_some();
    }

    /// The torrents in jobs, which the next read must include even once they stop downloading.
    pub fn members(&self) -> Vec<String> {
        self.groups.values().flat_map(|group| group.members.keys().cloned()).collect()
    }

    pub fn started(&mut self, key: &str, sent: (u32, u32)) {
        if let Some(group) = self.groups.get_mut(key) {
            group.announced = true;
            group.sent = Some(sent);
        }
    }

    pub fn progressed(&mut self, key: &str, sent: (u32, u32)) {
        if let Some(group) = self.groups.get_mut(key) {
            group.sent = Some(sent);
        }
    }

    /// The controller no longer knows the job (it restarted): announce it again.
    pub fn forget(&mut self, key: &str) {
        if let Some(group) = self.groups.get_mut(key) {
            group.announced = false;
            group.sent = None;
        }
    }

    pub fn tick(&mut self, now: Instant, reading: Reading) -> Vec<Action> {
        let mut actions = Vec::new();
        match reading {
            Reading::NotRunning => {
                self.failing_since = None;
                self.clear_blind(&mut actions);
                if !self.not_running {
                    actions.push(Action::Note(format!("nothing listens on {ADDRESS}: qBittorrent is not running")));
                    self.not_running = true;
                }
                self.end_all("qBittorrent is not running", &mut actions);
            }
            Reading::Failed(reason) => {
                if self.failing_since.is_none() {
                    actions.push(Action::Note(format!("cannot read qBittorrent: {reason}")));
                }
                let since = *self.failing_since.get_or_insert(now);
                if now.duration_since(since) >= BLIND_AFTER {
                    let reason = format!("qBittorrent's downloads cannot be read: {reason}");
                    if self.blind.as_deref() != Some(reason.as_str()) {
                        actions.push(Action::Warn { reason: reason.clone() });
                        self.blind = Some(reason);
                    } else if self.resend_warning {
                        actions.push(Action::Raise { reason });
                    }
                    self.resend_warning = false;
                    self.end_all("the reporter cannot read qBittorrent's downloads", &mut actions);
                }
            }
            Reading::Torrents(torrents) => {
                if self.not_running {
                    actions.push(Action::Note("qBittorrent is answering again".to_owned()));
                    self.not_running = false;
                }
                self.failing_since = None;
                self.clear_blind(&mut actions);
                self.observe(now, &torrents, &mut actions);
            }
        }
        actions
    }

    fn clear_blind(&mut self, actions: &mut Vec<Action>) {
        if self.blind.take().is_some() {
            actions.push(Action::Clear);
        }
        self.resend_warning = false;
    }

    fn end_all(&mut self, reason: &str, actions: &mut Vec<Action>) {
        for (key, group) in std::mem::take(&mut self.groups) {
            if group.announced {
                actions.push(Action::End { key, ending: Ending::Fail(reason.to_owned()) });
            }
        }
        for key in std::mem::take(&mut self.leftovers) {
            actions.push(Action::End { key, ending: Ending::Fail(reason.to_owned()) });
        }
    }

    fn observe(&mut self, now: Instant, torrents: &[Torrent], actions: &mut Vec<Action>) {
        let by_hash: BTreeMap<&str, &Torrent> = torrents.iter().map(|torrent| (torrent.hash.as_str(), torrent)).collect();
        for group in self.groups.values_mut() {
            let (mut receiving, mut gone) = (false, None);
            group.members.retain(|hash, member| {
                let Some(torrent) = by_hash.get(hash.as_str()) else {
                    gone = Some("a download was removed from qBittorrent".to_owned());
                    return false;
                };
                match look(torrent) {
                    Look::Left(reason) => {
                        gone = Some(format!("{}: {reason}", short(&torrent.name)));
                        false
                    }
                    look => {
                        member.update(torrent, &look);
                        receiving |= matches!(look, Look::Receiving | Look::Busy);
                        true
                    }
                }
            });
            if receiving {
                group.last_receiving = now;
            }
            if gone.is_some() {
                group.gone = gone;
            }
        }

        let grouped: BTreeSet<&String> = self.groups.values().flat_map(|group| group.members.keys()).collect();
        let fresh: Vec<(&Torrent, Look)> = torrents
            .iter()
            .filter(|torrent| !grouped.contains(&torrent.hash))
            .map(|torrent| (torrent, look(torrent)))
            .filter(|(_, look)| matches!(look, Look::Receiving | Look::Busy | Look::Waiting))
            .collect();
        match self.mode {
            BarMode::PerService => {
                let receiving = fresh.iter().any(|(_, look)| *look == Look::Receiving);
                if receiving || self.groups.contains_key(AGGREGATE) {
                    let group = self.groups.entry(AGGREGATE.to_owned()).or_insert_with(|| Group::new(AGGREGATE_LABEL.to_owned(), now));
                    for (torrent, _) in &fresh {
                        group.members.insert(torrent.hash.clone(), Member::of(torrent));
                    }
                    if receiving {
                        group.last_receiving = now;
                    }
                }
            }
            BarMode::PerItem => {
                for (torrent, _) in fresh.iter().filter(|(_, look)| *look == Look::Receiving) {
                    let mut group = Group::new(format!("qBittorrent: {}", short(&torrent.name)), now);
                    group.members.insert(torrent.hash.clone(), Member::of(torrent));
                    self.groups.insert(torrent.hash.clone(), group);
                }
            }
        }

        for key in std::mem::take(&mut self.leftovers) {
            match self.groups.get_mut(&key) {
                Some(group) => {
                    group.announced = true;
                    group.sent = None;
                }
                None => actions.push(Action::End { key, ending: Ending::Fail("nothing was downloading when the reporter restarted".to_owned()) }),
            }
        }

        let mut ended = Vec::new();
        for (key, group) in &self.groups {
            let unfinished = group.members.values().filter(|member| !member.finished).count();
            let ending = if group.members.is_empty() {
                Some(Ending::Fail(group.gone.clone().unwrap_or_else(|| "nothing left to download".to_owned())))
            } else if unfinished == 0 {
                Some(Ending::Complete)
            } else if now.duration_since(group.last_receiving) >= QUIET {
                Some(Ending::Fail(format!("no data arriving: {unfinished} download{} stalled or queued", if unfinished == 1 { "" } else { "s" })))
            } else {
                None
            };
            match ending {
                Some(ending) => {
                    if group.announced {
                        actions.push(Action::End { key: key.clone(), ending });
                    }
                    ended.push(key.clone());
                }
                None => {
                    let (completed, total) = group.bar();
                    if !group.announced {
                        actions.push(Action::Start { key: key.clone(), label: group.label.clone(), completed, total });
                    } else if group.sent != Some((completed, total)) {
                        actions.push(Action::Progress { key: key.clone(), completed, total });
                    }
                }
            }
        }
        for key in ended {
            self.groups.remove(&key);
        }
    }
}

// ---------------------------------------------------------------- WebAPI client

/// `user=…&pass=…` from the credentials file.
fn credentials(text: &str) -> Option<(String, String)> {
    let value = |name: &str| {
        text.lines()
            .filter_map(|line| line.trim().strip_prefix(name)?.strip_prefix('='))
            .map(|value| value.trim().trim_matches(|c| c == '"' || c == '\'').to_owned())
            .find(|value| !value.is_empty())
    };
    Some((value("QBT_USER")?, value("QBT_PASS")?))
}

fn form_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (byte as char).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[derive(Debug)]
struct Reply {
    status: u16,
    status_line: String,
    /// `name=value` of the first `Set-Cookie`.
    cookie: Option<String>,
    body: Vec<u8>,
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// Read one HTTP reply: to `Content-Length` when given (the server keeps the connection open),
/// otherwise to the end of the stream.
async fn read_reply<R: AsyncRead + Unpin>(stream: &mut R) -> Result<Reply, String> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 16 << 10];
    let head_end = loop {
        if let Some(at) = find(&data, b"\r\n\r\n") {
            break at;
        }
        if data.len() > MAX_HEAD {
            return Err(format!("reply header over {} KiB", MAX_HEAD >> 10));
        }
        let read = stream.read(&mut buffer).await.map_err(|error| format!("read from {ADDRESS}: {error}"))?;
        if read == 0 {
            return Err("the connection closed before the reply header ended".to_owned());
        }
        data.extend_from_slice(&buffer[..read]);
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default().to_owned();
    let status = status_line.split_whitespace().nth(1).and_then(|code| code.parse().ok()).ok_or_else(|| format!("not an HTTP reply: {:?}", status_line.chars().take(60).collect::<String>()))?;
    let (mut length, mut cookie) = (None, None);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let (name, value) = (name.trim().to_ascii_lowercase(), value.trim());
        match name.as_str() {
            "content-length" => length = Some(value.parse::<usize>().map_err(|_| format!("bad Content-Length {value:?}"))?),
            "transfer-encoding" if value.eq_ignore_ascii_case("chunked") => return Err("chunked replies are not supported".to_owned()),
            "set-cookie" if cookie.is_none() => cookie = value.split(';').next().map(|pair| pair.trim().to_owned()).filter(|pair| pair.contains('=')),
            _ => {}
        }
    }
    let mut body = data[head_end + 4..].to_vec();
    let limit = length.unwrap_or(MAX_REPLY);
    if limit > MAX_REPLY {
        return Err(format!("reply over {} MiB", MAX_REPLY >> 20));
    }
    while body.len() < limit {
        let read = stream.read(&mut buffer).await.map_err(|error| format!("read from {ADDRESS}: {error}"))?;
        if read == 0 {
            if length.is_some() {
                return Err("the connection closed mid-reply".to_owned());
            }
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    if length.is_none() && body.len() >= MAX_REPLY {
        return Err(format!("reply over {} MiB", MAX_REPLY >> 20));
    }
    body.truncate(limit);
    Ok(Reply { status, status_line, cookie, body })
}

pub fn parse_torrents(body: &[u8]) -> Result<Vec<Torrent>, String> {
    let list: Value = serde_json::from_slice(body).map_err(|error| format!("the torrent list is not JSON: {error}"))?;
    let list = list.as_array().ok_or("the torrent list is not a list")?;
    list.iter()
        .map(|torrent| {
            let text = |key: &str| torrent[key].as_str().map(str::to_owned).ok_or_else(|| format!("a torrent has no {key}"));
            let number = |key: &str| torrent[key].as_u64().or_else(|| torrent[key].as_i64().map(|value| value.max(0) as u64)).ok_or_else(|| format!("a torrent has no {key}"));
            Ok(Torrent { hash: text("hash")?, name: text("name")?, state: text("state")?, size: number("size")?, left: number("amount_left")?, dlspeed: number("dlspeed")? })
        })
        .collect()
}

pub struct Client {
    address: String,
    credentials: Option<PathBuf>,
    cookie: Option<String>,
}

impl Client {
    pub fn new() -> Self {
        let credentials = std::env::var_os("HOME").filter(|home| !home.is_empty()).map(|home| PathBuf::from(home).join(CREDENTIALS));
        Client { address: ADDRESS.to_owned(), credentials, cookie: None }
    }

    /// One read: every downloading torrent, plus `members` that left that list (finished,
    /// stopped or removed), so a job can tell which.
    pub async fn fetch(&mut self, members: &[String]) -> Reading {
        match timeout(FETCH_TIMEOUT, self.fetch_lists(members)).await {
            Err(_) => Reading::Failed(format!("no reply from {} within {} s", self.address, FETCH_TIMEOUT.as_secs())),
            Ok(Err(error)) => Reading::Failed(error),
            Ok(Ok(None)) => Reading::NotRunning,
            Ok(Ok(Some(torrents))) => Reading::Torrents(torrents),
        }
    }

    async fn fetch_lists(&mut self, members: &[String]) -> Result<Option<Vec<Torrent>>, String> {
        let Some(mut torrents) = self.list("/api/v2/torrents/info?filter=downloading").await? else { return Ok(None) };
        let missing: Vec<&str> = members.iter().map(String::as_str).filter(|hash| !torrents.iter().any(|torrent| torrent.hash == *hash)).collect();
        if !missing.is_empty() {
            let Some(more) = self.list(&format!("/api/v2/torrents/info?hashes={}", missing.join("%7C"))).await? else { return Ok(None) };
            torrents.extend(more);
        }
        Ok(Some(torrents))
    }

    /// GET a torrent list with the session cookie, logging in first, or again once on 403.
    async fn list(&mut self, path: &str) -> Result<Option<Vec<Torrent>>, String> {
        for attempt in 0..2 {
            let cookie = match self.cookie.clone() {
                Some(cookie) => cookie,
                None => match self.login().await? {
                    Some(cookie) => {
                        self.cookie = Some(cookie.clone());
                        cookie
                    }
                    None => return Ok(None),
                },
            };
            let request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}\r\nReferer: http://{HOST}\r\nCookie: {cookie}\r\nAccept: application/json\r\n\r\n");
            let Some(reply) = self.exchange(&request).await? else { return Ok(None) };
            match reply.status {
                200 => return parse_torrents(&reply.body).map(Some),
                403 if attempt == 0 => self.cookie = None,
                _ => return Err(format!("{}: qBittorrent answered {}", path.split('?').next().unwrap_or(path), reply.status_line)),
            }
        }
        Err("qBittorrent refused a fresh session".to_owned())
    }

    /// The session cookie, or `None` when nothing listens. Error texts never carry the password.
    async fn login(&mut self) -> Result<Option<String>, String> {
        let path = self.credentials.clone().ok_or("HOME is not set")?;
        let text = std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        let (user, password) = credentials(&text).ok_or_else(|| format!("{}: no QBT_USER and QBT_PASS", path.display()))?;
        let form = format!("username={}&password={}", form_encode(&user), form_encode(&password));
        let request = format!(
            "POST /api/v2/auth/login HTTP/1.1\r\nHost: {HOST}\r\nReferer: http://{HOST}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{form}",
            form.len()
        );
        let Some(reply) = self.exchange(&request).await? else { return Ok(None) };
        match (reply.status, reply.cookie) {
            (200 | 204, Some(cookie)) => Ok(Some(cookie)),
            (200 | 204, None) => Err("login answered without a session cookie".to_owned()),
            (401, _) => Err(format!("login refused: check QBT_USER and QBT_PASS in {}", path.display())),
            (403, _) => Err("login refused: qBittorrent banned this address after failed logins".to_owned()),
            (_, _) => Err(format!("login: qBittorrent answered {}", reply.status_line)),
        }
    }

    /// `Ok(None)`: connection refused (qBittorrent is not running).
    async fn exchange(&self, request: &str) -> Result<Option<Reply>, String> {
        let mut stream = match TcpStream::connect(&self.address).await {
            Ok(stream) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => return Ok(None),
            Err(error) => return Err(format!("connect {}: {error}", self.address)),
        };
        stream.write_all(request.as_bytes()).await.map_err(|error| format!("send to {}: {error}", self.address))?;
        read_reply(&mut stream).await.map(Some)
    }
}

async fn apply(executor: &mut Executor, core: &mut Core, action: Action) {
    match action {
        Action::Start { key, label, completed, total } => {
            let id = controller_id(&key);
            if executor.start(&id, &label, total).await {
                if completed > 0 && !executor.progress(&id, completed, total).await {
                    core.forget(&key);
                    return;
                }
                core.started(&key, (completed, total));
            }
        }
        Action::Progress { key, completed, total } => {
            if executor.progress(&controller_id(&key), completed, total).await {
                core.progressed(&key, (completed, total));
            } else {
                core.forget(&key);
            }
        }
        Action::End { key, ending } => executor.end(controller_id(&key), ending).await,
        Action::Warn { reason } => executor.warn(BLIND_ID, &reason).await,
        Action::Raise { reason } => executor.raise(BLIND_ID, &reason).await,
        Action::Clear => executor.clear(BLIND_ID).await,
        Action::Note(message) => executor.log(message),
    }
}

pub async fn follow(mode: BarMode, dry_run: bool) -> Result<(), String> {
    let mut executor = Executor::new("qbittorrent-reporter", dry_run);
    let mut core = Core::new(mode);
    if let Some(status) = executor.status().await {
        core.recover(&status);
    }
    executor.log(format!("following qBittorrent on {ADDRESS}, bars {mode:?}; stalled or queued downloads hold nothing after {} s", QUIET.as_secs()));
    let mut client = Client::new();
    let mut tick = interval(POLL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut reassert = interval(REASSERT);
    reassert.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = reassert.tick() => core.reassert(),
        }
        executor.retry().await;
        let reading = client.fetch(&core.members()).await;
        for action in core.tick(Instant::now(), reading) {
            apply(&mut executor, &mut core, action).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    const S: Duration = Duration::from_secs(1);
    const M: u64 = MIB;

    fn torrent(hash: &str, state: &str, size: u64, left: u64, dlspeed: u64) -> Torrent {
        Torrent { hash: hash.into(), name: format!("Torrent {hash}"), state: state.into(), size, left, dlspeed }
    }

    fn read(torrents: Vec<Torrent>) -> Reading {
        Reading::Torrents(torrents)
    }

    fn started(core: &mut Core, actions: &[Action]) {
        for action in actions {
            if let Action::Start { key, completed, total, .. } = action {
                core.started(key, (*completed, *total));
            }
            if let Action::Progress { key, completed, total } = action {
                core.progressed(key, (*completed, *total));
            }
        }
    }

    #[test]
    fn states_are_read_as_receiving_busy_waiting_finished_or_leaving() {
        assert_eq!(look(&torrent("a", "downloading", 10, 5, 1)), Look::Receiving);
        assert_eq!(look(&torrent("a", "forcedDL", 10, 5, 0)), Look::Receiving);
        assert_eq!(look(&torrent("a", "metaDL", 0, 0, 0)), Look::Waiting, "a magnet with no peers holds nothing");
        assert_eq!(look(&torrent("a", "metaDL", 0, 0, 900)), Look::Receiving);
        assert_eq!(look(&torrent("a", "stalledDL", 10, 5, 0)), Look::Waiting);
        assert_eq!(look(&torrent("a", "queuedDL", 10, 10, 0)), Look::Waiting);
        assert_eq!(look(&torrent("a", "checkingResumeData", 10, 5, 0)), Look::Busy);
        assert_eq!(look(&torrent("a", "checkingResumeData", 10, 0, 0)), Look::Finished, "seeding torrents checked at startup are not downloads");
        assert_eq!(look(&torrent("a", "moving", 10, 0, 0)), Look::Busy, "a finished download moving out of the temp folder");
        assert_eq!(look(&torrent("a", "stalledUP", 10, 0, 0)), Look::Finished);
        assert_eq!(look(&torrent("a", "stoppedDL", 10, 5, 0)), Look::Left("stopped by hand".into()));
        assert_eq!(look(&torrent("a", "missingFiles", 10, 5, 0)), Look::Left("its files are missing".into()));
        assert!(matches!(look(&torrent("a", "brandNew", 10, 5, 0)), Look::Left(_)));
    }

    #[test]
    fn stalled_and_queued_downloads_alone_never_start_a_job() {
        let mut core = Core::new(BarMode::PerService);
        let start = Instant::now();
        let waiting = vec![torrent("a", "stalledDL", 10 * M, 5 * M, 0), torrent("b", "queuedDL", M, M, 0), torrent("c", "metaDL", 0, 0, 0), torrent("d", "checkingDL", M, M, 0)];
        for second in [0, 60, 3600] {
            assert!(core.tick(start + S * second, read(waiting.clone())).is_empty());
        }
    }

    #[test]
    fn one_bar_covers_every_unfinished_download_and_never_moves_back() {
        let mut core = Core::new(BarMode::PerService);
        let start = Instant::now();
        let actions = core.tick(start, read(vec![torrent("a", "downloading", 100 * M, 50 * M, M), torrent("b", "stalledDL", 100 * M, 100 * M, 0)]));
        assert_eq!(actions, vec![Action::Start { key: "downloads".into(), label: AGGREGATE_LABEL.into(), completed: 50, total: 200 }]);
        started(&mut core, &actions);
        assert_eq!(core.members(), vec!["a".to_owned(), "b".to_owned()]);
        // a finished and left the downloading list; the reader adds it back by hash, seeding
        let actions = core.tick(start + S * 5, read(vec![torrent("b", "downloading", 100 * M, 60 * M, M), torrent("a", "uploading", 100 * M, 0, 0)]));
        assert_eq!(actions, vec![Action::Progress { key: "downloads".into(), completed: 140, total: 200 }]);
        started(&mut core, &actions);
        let actions = core.tick(start + S * 10, read(vec![torrent("c", "queuedDL", 50 * M, 50 * M, 0), torrent("b", "downloading", 100 * M, 60 * M, M), torrent("a", "stalledUP", 100 * M, 0, 0)]));
        assert_eq!(actions, vec![Action::Progress { key: "downloads".into(), completed: 140, total: 250 }], "a download added while the job runs joins its bar");
        started(&mut core, &actions);
        let actions = core.tick(start + S * 15, read(vec![torrent("a", "stalledUP", 100 * M, 0, 0), torrent("b", "moving", 100 * M, 0, 0), torrent("c", "uploading", 50 * M, 0, 0)]));
        assert_eq!(actions, vec![Action::Progress { key: "downloads".into(), completed: 250, total: 250 }], "a download still moving out of the temp folder keeps the job");
        started(&mut core, &actions);
        let actions = core.tick(start + S * 20, read(vec![torrent("a", "stalledUP", 100 * M, 0, 0), torrent("b", "uploading", 100 * M, 0, 0), torrent("c", "uploading", 50 * M, 0, 0)]));
        assert_eq!(actions, vec![Action::End { key: "downloads".into(), ending: Ending::Complete }]);
        assert!(core.members().is_empty());
        assert!(core.tick(start + S * 25, read(vec![torrent("a", "stalledUP", 100 * M, 0, 0)])).is_empty(), "seeding is no job");
    }

    #[test]
    fn a_job_with_no_data_arriving_for_a_minute_fails_and_new_data_starts_another() {
        let mut core = Core::new(BarMode::PerService);
        let start = Instant::now();
        let actions = core.tick(start, read(vec![torrent("a", "downloading", 10 * M, 5 * M, M)]));
        started(&mut core, &actions);
        let stalled = vec![torrent("a", "stalledDL", 10 * M, 5 * M, 0)];
        assert!(core.tick(start + S * 59, read(stalled.clone())).is_empty(), "a short gap between pieces keeps the job");
        assert_eq!(core.tick(start + S * 60, read(stalled.clone())), vec![Action::End { key: "downloads".into(), ending: Ending::Fail("no data arriving: 1 download stalled or queued".into()) }]);
        assert!(core.tick(start + S * 120, read(stalled)).is_empty(), "the stalled download holds nothing afterwards");
        let actions = core.tick(start + S * 130, read(vec![torrent("a", "downloading", 10 * M, 4 * M, M)]));
        assert_eq!(actions, vec![Action::Start { key: "downloads".into(), label: AGGREGATE_LABEL.into(), completed: 6, total: 10 }]);
    }

    #[test]
    fn per_item_bars_follow_each_receiving_torrent() {
        let mut core = Core::new(BarMode::PerItem);
        let start = Instant::now();
        let actions = core.tick(start, read(vec![torrent("a", "downloading", 10 * M, 5 * M, M), torrent("b", "stalledDL", 10 * M, 10 * M, 0), torrent("c", "forcedDL", 4 * M, 4 * M, M)]));
        assert_eq!(
            actions,
            vec![
                Action::Start { key: "a".into(), label: "qBittorrent: Torrent a".into(), completed: 5, total: 10 },
                Action::Start { key: "c".into(), label: "qBittorrent: Torrent c".into(), completed: 0, total: 4 },
            ]
        );
        started(&mut core, &actions);
        let actions = core.tick(start + S * 5, read(vec![torrent("a", "uploading", 10 * M, 0, 0), torrent("b", "stalledDL", 10 * M, 10 * M, 0), torrent("c", "stoppedDL", 4 * M, 3 * M, 0)]));
        assert_eq!(
            actions,
            vec![
                Action::End { key: "a".into(), ending: Ending::Complete },
                Action::End { key: "c".into(), ending: Ending::Fail("Torrent c: stopped by hand".into()) },
            ]
        );
    }

    #[test]
    fn a_removed_download_leaves_its_job_and_an_empty_job_fails() {
        let mut core = Core::new(BarMode::PerService);
        let start = Instant::now();
        let actions = core.tick(start, read(vec![torrent("a", "downloading", 10 * M, 5 * M, M), torrent("b", "downloading", 10 * M, 5 * M, M)]));
        started(&mut core, &actions);
        let actions = core.tick(start + S * 5, read(vec![torrent("b", "downloading", 10 * M, 4 * M, M)]));
        assert_eq!(actions, vec![Action::Progress { key: "downloads".into(), completed: 6, total: 10 }]);
        started(&mut core, &actions);
        assert_eq!(core.tick(start + S * 10, read(vec![])), vec![Action::End { key: "downloads".into(), ending: Ending::Fail("a download was removed from qBittorrent".into()) }]);
    }

    #[test]
    fn a_job_never_announced_is_never_ended() {
        let mut core = Core::new(BarMode::PerService);
        let start = Instant::now();
        assert_eq!(core.tick(start, read(vec![torrent("a", "downloading", 10 * M, 5 * M, M)])).len(), 1);
        // the announcement was refused (say the completion hold), and the download then stalled
        assert_eq!(core.tick(start + S * 5, read(vec![torrent("a", "stalledDL", 10 * M, 5 * M, 0)])).len(), 1, "the start is retried");
        assert!(core.tick(start + S * 65, read(vec![torrent("a", "stalledDL", 10 * M, 5 * M, 0)])).is_empty());
    }

    #[test]
    fn qbittorrent_stopping_ends_jobs_without_a_warning() {
        let mut core = Core::new(BarMode::PerService);
        let start = Instant::now();
        let actions = core.tick(start, read(vec![torrent("a", "downloading", 10 * M, 5 * M, M)]));
        started(&mut core, &actions);
        let actions = core.tick(start + S * 5, Reading::NotRunning);
        assert_eq!(actions.len(), 2);
        assert!(matches!(&actions[0], Action::Note(_)));
        assert_eq!(actions[1], Action::End { key: "downloads".into(), ending: Ending::Fail("qBittorrent is not running".into()) });
        assert!(core.tick(start + S * 10, Reading::NotRunning).is_empty(), "noted once");
        assert!(matches!(core.tick(start + S * 15, read(vec![])).as_slice(), [Action::Note(note)] if note.contains("again")));
    }

    #[test]
    fn a_blind_reporter_warns_after_a_minute_ends_its_jobs_and_clears_at_the_next_read() {
        let mut core = Core::new(BarMode::PerService);
        let start = Instant::now();
        let actions = core.tick(start, read(vec![torrent("a", "downloading", 10 * M, 5 * M, M)]));
        started(&mut core, &actions);
        let failed = || Reading::Failed("login refused".into());
        assert!(matches!(core.tick(start + S * 5, failed()).as_slice(), [Action::Note(_)]));
        assert!(core.tick(start + S * 64, failed()).is_empty());
        let actions = core.tick(start + S * 65, failed());
        assert_eq!(
            actions,
            vec![
                Action::Warn { reason: "qBittorrent's downloads cannot be read: login refused".into() },
                Action::End { key: "downloads".into(), ending: Ending::Fail("the reporter cannot read qBittorrent's downloads".into()) },
            ]
        );
        assert!(core.tick(start + S * 70, failed()).is_empty(), "warned once");
        core.reassert();
        assert_eq!(core.tick(start + S * 75, failed()), vec![Action::Raise { reason: "qBittorrent's downloads cannot be read: login refused".into() }]);
        assert_eq!(core.tick(start + S * 80, read(vec![])), vec![Action::Clear]);
    }

    #[test]
    fn a_reassert_resends_progress() {
        let mut core = Core::new(BarMode::PerService);
        let start = Instant::now();
        let downloading = vec![torrent("a", "downloading", 10 * M, 5 * M, M)];
        let actions = core.tick(start, read(downloading.clone()));
        started(&mut core, &actions);
        assert!(core.tick(start + S * 5, read(downloading.clone())).is_empty());
        core.reassert();
        assert_eq!(core.tick(start + S * 10, read(downloading)), vec![Action::Progress { key: "downloads".into(), completed: 5, total: 10 }]);
        core.forget("downloads");
        assert!(matches!(core.tick(start + S * 15, read(vec![torrent("a", "downloading", 10 * M, 5 * M, M)])).as_slice(), [Action::Start { .. }]), "a job the controller forgot is announced again");
    }

    #[test]
    fn jobs_left_by_an_earlier_run_are_adopted_or_ended() {
        let status = serde_json::json!({ "jobs": [{ "id": "qbittorrent:downloads" }, { "id": "qbittorrent:old" }, { "id": "steam:7" }], "active_faults": [{ "id": "qbittorrent:blind" }] });
        let mut core = Core::new(BarMode::PerService);
        core.recover(&status);
        let actions = core.tick(Instant::now(), read(vec![torrent("a", "downloading", 10 * M, 5 * M, M)]));
        assert_eq!(
            actions,
            vec![
                Action::Clear,
                Action::End { key: "old".into(), ending: Ending::Fail("nothing was downloading when the reporter restarted".into()) },
                Action::Progress { key: "downloads".into(), completed: 5, total: 10 },
            ],
            "the live job gets its progress, not a second announcement; other services' jobs are left alone"
        );
        let mut idle = Core::new(BarMode::PerService);
        idle.recover(&status);
        assert_eq!(idle.tick(Instant::now(), Reading::NotRunning).len(), 4, "note, clear and both leftovers ended");
    }

    #[test]
    fn bars_are_whole_mib_with_a_total_of_at_least_one() {
        let mut group = Group::new("x".into(), Instant::now());
        assert_eq!(group.bar(), (0, 1));
        group.members.insert("a".into(), Member { size: 0, done: 0, finished: false });
        assert_eq!(group.bar(), (0, 1), "a magnet still fetching metadata is an empty bar");
        group.members.insert("b".into(), Member { size: 3 * M + 1, done: 2 * M + 5, finished: false });
        assert_eq!(group.bar(), (2, 4));
    }

    #[test]
    fn the_credentials_file_and_form_encoding() {
        assert_eq!(credentials("# qBittorrent WebUI\nQBT_USER=admin\nQBT_PASS='p@ss w&rd'\n"), Some(("admin".into(), "p@ss w&rd".into())));
        assert_eq!(credentials("QBT_USER=admin\n"), None);
        assert_eq!(credentials("QBT_USERNAME=x\nQBT_PASS=y\n"), None, "names match exactly");
        assert_eq!(form_encode("p@ss w&rd=1~"), "p%40ss%20w%26rd%3D1~");
    }

    #[test]
    fn the_torrent_list_parses_and_a_wrong_shape_is_an_error() {
        // In the shape of qBittorrent 5.2.4's /api/v2/torrents/info (a subset of the fields).
        let body = br#"[{"hash":"aa","name":"Made in Abyss S02","state":"downloading","size":52344000000,"amount_left":28519000000,"dlspeed":52187000,"progress":0.455,"category":"tv"},
                        {"hash":"bb","name":"magnet","state":"metaDL","size":-1,"amount_left":0,"dlspeed":0}]"#;
        let torrents = parse_torrents(body).unwrap();
        assert_eq!(torrents[0], Torrent { hash: "aa".into(), name: "Made in Abyss S02".into(), state: "downloading".into(), size: 52344000000, left: 28519000000, dlspeed: 52187000 });
        assert_eq!((torrents[1].size, look(&torrents[1])), (0, Look::Waiting));
        assert!(parse_torrents(b"{}").is_err());
        assert!(parse_torrents(br#"[{"hash":"aa"}]"#).is_err());
        assert!(parse_torrents(b"Forbidden").is_err());
    }

    /// A WebAPI stand-in that, like qBittorrent, keeps every connection open after replying.
    async fn fake_qbittorrent(first_list_forbidden: bool) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let server = tokio::spawn(async move {
            let mut open = Vec::new();
            let mut lists = 0;
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0u8; 8192];
                let read = stream.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                seen.lock().unwrap().push(request.clone());
                let reply = if request.starts_with("POST /api/v2/auth/login") {
                    if request.ends_with("password=right") {
                        "HTTP/1.1 204 OK\r\nconnection: keep-alive\r\ncontent-length: 0\r\nset-cookie: QBT_SID_8446=abc123; HttpOnly; path=/; SameSite=Strict\r\n\r\n".to_owned()
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nconnection: keep-alive\r\ncontent-length: 12\r\n\r\nUnauthorized".to_owned()
                    }
                } else if !request.contains("Cookie: QBT_SID_8446=abc123") || (first_list_forbidden && lists == 0) {
                    lists += 1;
                    "HTTP/1.1 403 Forbidden\r\nconnection: keep-alive\r\ncontent-length: 9\r\n\r\nForbidden".to_owned()
                } else {
                    lists += 1;
                    let body = if request.contains("hashes=") { r#"[{"hash":"gone","name":"x","state":"stalledUP","size":5,"amount_left":0,"dlspeed":0}]"# } else { r#"[{"hash":"aa","name":"x","state":"downloading","size":10,"amount_left":5,"dlspeed":1}]"# };
                    format!("HTTP/1.1 200 OK\r\nconnection: keep-alive\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len())
                };
                stream.write_all(reply.as_bytes()).await.unwrap();
                open.push(stream);
            }
        });
        (address, requests, server)
    }

    fn client_for(address: &str, password: &str, tag: &str) -> (Client, PathBuf) {
        let file = std::env::temp_dir().join(format!("monolithd-qbt-test-{}-{tag}.env", std::process::id()));
        std::fs::write(&file, format!("QBT_USER=admin\nQBT_PASS={password}\n")).unwrap();
        (Client { address: address.to_owned(), credentials: Some(file.clone()), cookie: None }, file)
    }

    #[tokio::test]
    async fn logs_in_reads_kept_alive_replies_and_asks_for_job_members_by_hash() {
        let (address, requests, server) = fake_qbittorrent(true).await;
        let (mut client, file) = client_for(&address, "right", "members");
        let reading = client.fetch(&["aa".to_owned(), "gone".to_owned()]).await;
        server.abort();
        std::fs::remove_file(file).unwrap();
        let Reading::Torrents(torrents) = reading else { panic!("{reading:?}") };
        assert_eq!(torrents.iter().map(|torrent| torrent.hash.as_str()).collect::<Vec<_>>(), vec!["aa", "gone"]);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.iter().filter(|request| request.starts_with("POST /api/v2/auth/login")).count(), 2, "a 403 means a fresh login: {requests:?}");
        assert!(requests.iter().all(|request| request.contains("Host: localhost:8446\r\n") && request.contains("Referer: http://localhost:8446\r\n")));
        assert!(requests.iter().any(|request| request.starts_with("GET /api/v2/torrents/info?filter=downloading ")));
        assert!(requests.iter().any(|request| request.starts_with("GET /api/v2/torrents/info?hashes=gone ")), "only members missing from the list: {requests:?}");
    }

    #[tokio::test]
    async fn a_refused_login_is_an_error_without_the_password_and_a_closed_port_is_not_running() {
        let (address, _, server) = fake_qbittorrent(false).await;
        let (mut client, file) = client_for(&address, "wrong-secret", "refused");
        let reading = client.fetch(&[]).await;
        server.abort();
        std::fs::remove_file(file).unwrap();
        let Reading::Failed(error) = reading else { panic!("{reading:?}") };
        assert!(error.contains("login refused") && !error.contains("wrong-secret"), "{error}");
        let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().to_string();
        let (mut closed, file) = client_for(&port, "right", "closed");
        assert_eq!(closed.fetch(&[]).await, Reading::NotRunning);
        std::fs::remove_file(file).unwrap();
    }
}
