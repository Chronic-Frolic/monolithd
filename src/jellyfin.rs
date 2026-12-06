//! Jellyfin playback, for the sleep policy (owner decision 2026-09-25: remote playback counts
//! as activity, like music). Someone watching from a TV or phone produces no input here, so
//! without this source the quiet clock would run out mid-film.
//!
//! The source asks Jellyfin's own API, `GET /Sessions`, on loopback, and counts a session
//! whose `NowPlayingItem` is set and not paused. A paused session counts as idle: like a
//! connected but untouched remote desktop (owner decision 2026-09-25), it must not keep the
//! machine awake, and the quiet clock restarts at the pause, so a pause gets one full quiet
//! period before the suspend. A client that vanishes mid-film (TV switched off) stops
//! reporting progress, and Jellyfin ends that playback by itself (`docs/runbook.md`).
//!
//! Readings: nothing listening on the port means Jellyfin is not running, so nobody can be
//! watching: idle. Any other failure (no key file, HTTP 401, a timeout, unexpected JSON) is
//! unknown, which the sleep policy counts as busy. Error texts never contain the key.
//!
//! The request is HTTP/1.0 so the reply comes without chunked encoding (Kestrel answers an
//! HTTP/1.0 request with `Connection: close` and a plain body); no HTTP crate is needed.
//! `ws::http_get` doesn't fit: it needs `Content-Length` (Chromium's DevTools never closes),
//! which Jellyfin's chunked HTTP/1.1 replies lack, and it sends no `Authorization`.

use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Jellyfin's loopback port on White Monolith (`server-config` `quadlets/jellyfin.container`).
pub const ADDRESS: &str = "127.0.0.1:18451";
/// An API key Jellyfin issued for monolithd ("monolithd" under Dashboard → API Keys), as
/// `JELLYFIN_API_KEY=…` in this file under `$HOME`, mode 0600, outside Git.
const KEY_FILE: &str = ".config/monolith/jellyfin.env";
const KEY_NAME: &str = "JELLYFIN_API_KEY";
/// The whole exchange, connect to last byte. A container restart can leave a connection
/// hanging; the poll must never stall on it.
const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_REPLY: usize = 8 << 20;

/// What one poll found.
#[derive(Debug, Clone, PartialEq)]
pub enum Playback {
    /// Nothing listens on the port: Jellyfin is not running.
    NotRunning,
    /// One line per session playing right now (paused sessions are left out).
    Playing(Vec<String>),
}

/// Poll Jellyfin once. `Err` is unknown, with a reason fit for the log.
pub async fn poll() -> Result<Playback, String> {
    poll_at(ADDRESS, key_file()).await
}

fn key_file() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(KEY_FILE))
}

async fn poll_at(address: &str, key_file: Option<PathBuf>) -> Result<Playback, String> {
    match timeout(TIMEOUT, exchange(address, key_file)).await {
        Err(_) => Err(format!("no reply from {address} within {} s", TIMEOUT.as_secs())),
        Ok(Err(error)) => Err(error),
        Ok(Ok(None)) => Ok(Playback::NotRunning),
        Ok(Ok(Some(body))) => now_playing(&body).map(Playback::Playing),
    }
}

/// `Ok(None)`: connection refused. `Ok(Some(body))`: HTTP 200.
async fn exchange(address: &str, key_file: Option<PathBuf>) -> Result<Option<String>, String> {
    let mut stream = match TcpStream::connect(address).await {
        Ok(stream) => stream,
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => return Ok(None),
        Err(error) => return Err(format!("connect {address}: {error}")),
    };
    let path = key_file.ok_or("HOME is not set")?;
    let text = std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let key = key_from_env(&text).ok_or_else(|| format!("{}: no {KEY_NAME}", path.display()))?;
    let request = format!("GET /Sessions HTTP/1.0\r\nHost: {address}\r\nAccept: application/json\r\nAuthorization: MediaBrowser Client=\"monolithd\", Token=\"{key}\"\r\n\r\n");
    stream.write_all(request.as_bytes()).await.map_err(|error| format!("send to {address}: {error}"))?;
    let mut reply = Vec::new();
    (&mut stream).take(MAX_REPLY as u64 + 1).read_to_end(&mut reply).await.map_err(|error| format!("read from {address}: {error}"))?;
    if reply.len() > MAX_REPLY {
        return Err(format!("reply from {address} is over {} MiB", MAX_REPLY >> 20));
    }
    body_of(&reply).map(Some)
}

fn key_from_env(text: &str) -> Option<&str> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix(KEY_NAME)?.strip_prefix('='))
        .map(|value| value.trim().trim_matches(|c| c == '"' || c == '\''))
        .find(|value| !value.is_empty())
}

/// The body of an HTTP 200 reply; any other status is an error (status line only).
fn body_of(reply: &[u8]) -> Result<String, String> {
    let text = String::from_utf8_lossy(reply);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("reply without a header end")?;
    let status = head.lines().next().unwrap_or_default();
    match status.split_whitespace().nth(1) {
        Some("200") => Ok(body.to_owned()),
        Some(_) => Err(format!("Jellyfin answered {status}")),
        None => Err(format!("not an HTTP reply: {:?}", status.chars().take(60).collect::<String>())),
    }
}

/// Sessions playing right now, from a `/Sessions` body: "Title on Device (user)".
fn now_playing(body: &str) -> Result<Vec<String>, String> {
    let sessions: Value = serde_json::from_str(body).map_err(|error| format!("/Sessions is not JSON: {error}"))?;
    let sessions = sessions.as_array().ok_or("/Sessions is not a list")?;
    Ok(sessions
        .iter()
        .filter(|session| session["NowPlayingItem"].is_object() && session["PlayState"]["IsPaused"] != true)
        .map(|session| {
            let item = &session["NowPlayingItem"];
            let name = item["Name"].as_str().unwrap_or("something");
            let title = match item["SeriesName"].as_str() {
                Some(series) => format!("{series}: {name}"),
                None => name.to_owned(),
            };
            let device = session["DeviceName"].as_str().or(session["Client"].as_str()).unwrap_or("a client");
            match session["UserName"].as_str() {
                Some(user) => format!("{title} on {device} ({user})"),
                None => format!("{title} on {device}"),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    // Hand-written in the shape of Jellyfin 12.2's /Sessions (only the fields read here).
    const SESSIONS: &str = r#"[
        {"Client": "Jellyfin Android TV", "DeviceName": "Living room TV", "UserName": "viewer",
         "NowPlayingItem": {"Name": "Sintel", "Type": "Movie"}, "PlayState": {"IsPaused": false}},
        {"Client": "Jellyfin Web", "DeviceName": "Firefox", "UserName": "viewer",
         "NowPlayingItem": {"Name": "Pilot", "SeriesName": "Some Show", "Type": "Episode"}, "PlayState": {"IsPaused": true}},
        {"Client": "Jellyfin Mobile", "DeviceName": "Phone", "UserName": "viewer", "PlayState": {}},
        {"Client": "media-e2e", "DeviceName": "media-e2e", "NowPlayingItem": {"Name": "Pilot", "SeriesName": "Some Show"}, "PlayState": {"IsPaused": false}}
    ]"#;

    #[test]
    fn only_unpaused_sessions_with_an_item_count() {
        assert_eq!(now_playing(SESSIONS).unwrap(), vec!["Sintel on Living room TV (viewer)", "Some Show: Pilot on media-e2e"]);
        assert_eq!(now_playing("[]").unwrap(), Vec::<String>::new());
        assert!(now_playing("{}").is_err(), "not a list");
        assert!(now_playing("<html>").is_err());
    }

    #[test]
    fn the_key_is_read_from_the_env_file() {
        assert_eq!(key_from_env("# comment\nOTHER=1\nJELLYFIN_API_KEY=abc123\n"), Some("abc123"));
        assert_eq!(key_from_env("JELLYFIN_API_KEY=\"abc123\"\n"), Some("abc123"));
        assert_eq!(key_from_env("JELLYFIN_API_KEY=\nJELLYFIN_API_KEY_OLD=x\n"), None);
    }

    #[test]
    fn only_http_200_has_a_body() {
        assert_eq!(body_of(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n[]").unwrap(), "[]");
        assert_eq!(body_of(b"HTTP/1.1 401 Unauthorized\r\n\r\n").unwrap_err(), "Jellyfin answered HTTP/1.1 401 Unauthorized");
        assert!(body_of(b"garbage").is_err());
    }

    async fn serve_once(reply: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = socket.read(&mut request).await.unwrap();
            socket.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request[..n]).into_owned()
        });
        (address, server)
    }

    fn key_file_with(text: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("monolithd-jellyfin-test-{}-{}", std::process::id(), text.len()));
        std::fs::write(&path, text).unwrap();
        path
    }

    #[tokio::test]
    async fn a_poll_sends_the_key_and_reads_the_sessions() {
        let (address, server) = serve_once("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n[{\"DeviceName\": \"TV\", \"NowPlayingItem\": {\"Name\": \"Sintel\"}, \"PlayState\": {\"IsPaused\": false}}]").await;
        let key = key_file_with("JELLYFIN_API_KEY=secret-key\n");
        assert_eq!(poll_at(&address, Some(key.clone())).await, Ok(Playback::Playing(vec!["Sintel on TV".into()])));
        let request = server.await.unwrap();
        assert!(request.starts_with("GET /Sessions HTTP/1.0\r\n"), "{request}");
        assert!(request.contains("Token=\"secret-key\""));
        let _ = std::fs::remove_file(key);
    }

    #[tokio::test]
    async fn errors_never_contain_the_key() {
        let (address, _server) = serve_once("HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n").await;
        let key = key_file_with("JELLYFIN_API_KEY=secret-key-401\n");
        let error = poll_at(&address, Some(key.clone())).await.unwrap_err();
        assert!(error.contains("401") && !error.contains("secret"), "{error}");
        let _ = std::fs::remove_file(key);
    }

    #[tokio::test]
    async fn nothing_listening_is_not_running() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        drop(listener);
        assert_eq!(poll_at(&address, None).await, Ok(Playback::NotRunning), "no key needed to know nobody is watching");
    }

    #[tokio::test]
    async fn a_hung_server_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let key = key_file_with("JELLYFIN_API_KEY=k-hung\n");
        let _hold = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let started = std::time::Instant::now();
        let error = poll_at(&address, Some(key.clone())).await.unwrap_err();
        assert!(error.contains("within 3 s") && started.elapsed() < Duration::from_secs(5), "{error}");
        let _ = std::fs::remove_file(key);
    }
}
