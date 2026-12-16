//! `GET /monitor` for Monolith Remote: everything Pharos's Server tab shows, in one reply
//! (owner 2026-12-16: "all of it"; storage as tiers plus one line of drives, owner's pick "1").
//!
//! Read without root and without waking a disk:
//! - jobs, failed jobs and the lights' faults from the controller's own status;
//! - temperatures, memory, load and uptime from hwmon and `/proc`;
//! - each storage tier's use from statvfs (the bulk pool through mergerfs), and btrfs health
//!   (missing devices, error counters, scrubs) from the same files the storage observer reads;
//! - each drive's SMART verdict and temperature from Scrutiny's cache, which reads the disks on
//!   its own schedule;
//! - Uptime Kuma's monitors from its status page `monolith`, on loopback.
//!
//! The Kindle waits on this call, so every source has its own short timeout and is reported as
//! unreachable on its own, never failing the reply; storage, drives and Kuma are cached for a
//! minute. `/status` is left as it was: the wake check polls it and must stay fast.

use crate::storage;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const SCRUTINY: &str = "127.0.0.1:18453";
const KUMA: &str = "127.0.0.1:3001";
/// The Kuma status page that lists every monitor (made 2026-12-16 for this endpoint;
/// `server-config/kuma/kuma-status-page.sh` keeps it complete, `kuma-check.py` reports gaps).
pub const KUMA_PAGE: &str = "monolith";
const SOURCE_TIMEOUT: Duration = Duration::from_secs(2);
const CACHE_FOR: Duration = Duration::from_secs(60);
const MAX_REPLY: usize = 4 << 20;
/// Scrutiny's collector runs once a day; readings older than this are shown as stale, not OK.
const DRIVES_STALE_AFTER: i64 = 36 * 3600;

/// White Monolith's storage tiers (vault "White Monolith Server Stack", storage design
/// 2026-09-27): where each tier's use is read, and the filesystems that make it up.
struct Tier {
    name: &'static str,
    layout: &'static str,
    usage: &'static str,
    filesystems: &'static [&'static str],
}

const TIERS: [Tier; 4] = [
    Tier { name: "protected", layout: "mirror", usage: "/var/storage/protected", filesystems: &["/var/storage/protected"] },
    Tier { name: "bulk", layout: "pool", usage: "/var/storage/bulk", filesystems: &["/var/storage/bulk-a", "/var/storage/bulk-b"] },
    Tier { name: "work", layout: "single", usage: "/var/storage/work", filesystems: &["/var/storage/work"] },
    Tier { name: "system", layout: "single", usage: "/var/home", filesystems: &["/var/home"] },
];

fn unreachable(error: impl Into<String>) -> Value {
    json!({ "reachable": false, "error": error.into() })
}

// ---------------------------------------------------------------- the controller (jobs, faults)

/// Jobs with their progress, failed jobs with why, and the lights' active faults.
pub fn controller(status: Result<Value, String>) -> Value {
    let status = match status {
        Ok(status) if status["ok"] == Value::Bool(true) => status,
        Ok(status) => return unreachable(status["error"].as_str().unwrap_or("status failed")),
        Err(error) => return unreachable(error),
    };
    let list = |key: &str, fields: &[&str]| -> Vec<Value> {
        status[key].as_array().into_iter().flatten().map(|item| Value::Object(fields.iter().map(|field| ((*field).to_owned(), item[*field].clone())).collect::<Map<_, _>>())).collect()
    };
    json!({
        "reachable": true,
        "jobs": list("jobs", &["id", "label", "state", "completed", "total"]),
        "failures": list("failures", &["id", "label", "reason"]),
        "faults": list("active_faults", &["id", "severity", "reason"]),
    })
}

// ---------------------------------------------------------------- the machine

pub fn machine() -> Value {
    machine_from(Path::new("/sys/class/hwmon"), Path::new("/proc"))
}

fn machine_from(hwmon: &Path, proc: &Path) -> Value {
    let read = |path: PathBuf| std::fs::read_to_string(path).ok();
    json!({
        "reachable": true,
        // k10temp's temp1 is Tctl; amdgpu's temp1 is the edge sensor.
        "cpu_c": hwmon_temp(hwmon, "k10temp"),
        "gpu_c": hwmon_temp(hwmon, "amdgpu"),
        "memory_percent": read(proc.join("meminfo")).and_then(|text| memory_percent(&text)),
        "load": read(proc.join("loadavg")).and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok()),
        "uptime_seconds": read(proc.join("uptime")).and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok()).map(|seconds| seconds as u64),
    })
}

/// temp1 of the hwmon device with this name, in whole degrees.
fn hwmon_temp(hwmon: &Path, name: &str) -> Option<i64> {
    std::fs::read_dir(hwmon).ok()?.flatten().map(|entry| entry.path()).find(|dir| std::fs::read_to_string(dir.join("name")).map(|text| text.trim() == name).unwrap_or(false)).and_then(|dir| {
        let milli: i64 = std::fs::read_to_string(dir.join("temp1_input")).ok()?.trim().parse().ok()?;
        Some((milli as f64 / 1000.0).round() as i64)
    })
}

/// Memory in use (total minus available), in whole percent.
fn memory_percent(meminfo: &str) -> Option<u64> {
    let field = |name: &str| meminfo.lines().find_map(|line| line.strip_prefix(name)?.trim().split_whitespace().next()?.parse::<f64>().ok());
    let (total, available) = (field("MemTotal:")?, field("MemAvailable:")?);
    (total > 0.0).then(|| ((total - available) * 100.0 / total).round() as u64)
}

// ---------------------------------------------------------------- storage tiers

/// Use as `df` shows it: used / (used + available to users), rounded up.
fn used_percent(path: &str) -> Option<u64> {
    let path = std::ffi::CString::new(path).ok()?;
    // SAFETY: statvfs only writes into the struct we pass, and the path is a valid C string.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let used = (stat.f_blocks - stat.f_bfree) as f64 * stat.f_frsize as f64;
    let available = stat.f_bavail as f64 * stat.f_frsize as f64;
    (used + available > 0.0).then(|| (used * 100.0 / (used + available)).ceil() as u64)
}

/// The date a scrub status text says the last scrub started, as YYYY-MM-DD
/// ("Scrub started:    Tue Dec  1 04:55:39 2026").
fn scrub_started(text: &str) -> Option<String> {
    let line = text.lines().find_map(|line| line.trim().strip_prefix("Scrub started:"))?;
    let words: Vec<&str> = line.split_whitespace().collect();
    let [_, month, day, _, year] = words.as_slice() else { return None };
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|name| name == month)? + 1;
    Some(format!("{year}-{month:02}-{:02}", day.parse::<u32>().ok()?))
}

/// One btrfs filesystem as the tier summary needs it.
async fn filesystem(mount: &str) -> Value {
    let observed = storage::observe(mount).await;
    if !observed.mounted_btrfs {
        return json!({ "mount": mount, "filesystem": observed.fstype, "mounted": observed.fstype.is_some() });
    }
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let started = storage::mount_source(&mountinfo, mount)
        .and_then(|(source, _)| storage::filesystem_dir(&source))
        .and_then(|dir| dir.file_name().map(|fsid| Path::new(storage::MIRROR_DIR).join(format!("{}.status", fsid.to_string_lossy()))))
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| scrub_started(&text));
    json!({
        "mount": mount,
        "filesystem": "btrfs",
        "mounted": true,
        "devices": observed.devices.len(),
        "missing": observed.devices.iter().filter(|device| device.missing).count(),
        "errors": observed.devices.iter().flat_map(|device| device.errors.values()).sum::<u64>(),
        "scrub": {
            "status": observed.scrub.status,
            "percent": observed.scrub.percent,
            "started": started,
            "corrected": observed.scrub.corrected,
            "uncorrectable": observed.scrub.uncorrectable,
            "unreadable": observed.scrub.unreadable,
        },
    })
}

async fn tiers() -> Value {
    let mut out = Vec::new();
    for tier in &TIERS {
        let mut filesystems = Vec::new();
        for mount in tier.filesystems {
            filesystems.push(filesystem(mount).await);
        }
        out.push(json!({ "name": tier.name, "layout": tier.layout, "used_percent": used_percent(tier.usage), "filesystems": filesystems }));
    }
    json!({ "reachable": true, "tiers": out })
}

// ---------------------------------------------------------------- drives (Scrutiny)

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Unix seconds of an RFC 3339 UTC time such as Scrutiny's "2026-12-16T13:01:21Z".
fn unix_of(text: &str) -> Option<i64> {
    let (date, time) = text.trim_end_matches('Z').split_once('T')?;
    let mut date = date.split('-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let mut time = time.split(':').map(|part| part.split('.').next().and_then(|whole| whole.parse::<i64>().ok()));
    let (hour, minute, second) = (time.next()??, time.next()??, time.next().flatten().unwrap_or(0));
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// The LVM volume group a disk belongs to, from the device-mapper names of its holders
/// ("nas--a-prot" is volume group "nas-a"; a hyphen inside a name is doubled).
fn volume_group(block: &Path, device: &str) -> Option<String> {
    let base = block.join(device);
    let mut holders: Vec<PathBuf> = std::fs::read_dir(base.join("holders")).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
    for partition in std::fs::read_dir(&base).into_iter().flatten().flatten() {
        holders.extend(std::fs::read_dir(partition.path().join("holders")).into_iter().flatten().flatten().map(|entry| entry.path()));
    }
    holders.sort();
    holders.iter().find_map(|holder| std::fs::read_to_string(holder.join("dm/name")).ok()).map(|name| vg_of(name.trim()))
}

fn vg_of(dm_name: &str) -> String {
    let mut out = String::new();
    let mut chars = dm_name.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '-' {
            if chars.peek() == Some(&'-') {
                chars.next();
                out.push('-');
                continue;
            }
            break;
        }
        out.push(c);
    }
    out
}

/// One entry per drive: a short name, temperature and a verdict. The name is the label set in
/// Scrutiny if any, else the drive's LVM volume group, else "NVMe" or the device name. Serial
/// numbers and WWNs stay out of the reply.
fn drives_from(summary: &Value, now_unix: i64, group_of: &dyn Fn(&str) -> Option<String>) -> Vec<Value> {
    let mut drives: Vec<Value> = summary["data"]["summary"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(_, entry)| {
            let device = &entry["device"];
            let smart = &entry["smart"];
            let device_name = device["device_name"].as_str().unwrap_or("?");
            let label = device["label"].as_str().map(str::trim).filter(|label| !label.is_empty()).map(str::to_owned);
            let nvme = device["device_protocol"].as_str().is_some_and(|protocol| protocol.eq_ignore_ascii_case("nvme")) || device_name.starts_with("nvme");
            let name = label.or_else(|| group_of(device_name)).unwrap_or_else(|| if nvme { "NVMe".to_owned() } else { device_name.to_owned() });
            let status = device["device_status"].as_u64().unwrap_or(0);
            let age = smart["collector_date"].as_str().and_then(unix_of).map(|at| now_unix - at);
            let health = if status & 1 != 0 {
                "failed"
            } else if status & 2 != 0 {
                "warning"
            } else if age.is_none_or(|age| age > DRIVES_STALE_AFTER) {
                "stale"
            } else {
                "ok"
            };
            json!({ "name": name, "device": device_name, "model": device["model_name"], "temp_c": smart["temp"], "power_on_hours": smart["power_on_hours"], "health": health, "reading_age_seconds": age })
        })
        .collect();
    // NVMe first, then by name, so the line reads the same every time.
    drives.sort_by_key(|drive| (drive["name"] != "NVMe", drive["name"].as_str().unwrap_or("").to_owned()));
    drives
}

async fn drives() -> Value {
    match get(SCRUTINY, "/api/summary").await.and_then(|body| serde_json::from_str::<Value>(&body).map_err(|error| format!("Scrutiny: invalid JSON: {error}"))) {
        Ok(summary) => {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|duration| duration.as_secs() as i64).unwrap_or(0);
            json!({ "reachable": true, "drives": drives_from(&summary, now, &|device| volume_group(Path::new("/sys/block"), device)) })
        }
        Err(error) => unreachable(error),
    }
}

// ---------------------------------------------------------------- Uptime Kuma

/// Every monitor on the status page with its latest beat: Kuma's 0 down, 1 up, 2 pending,
/// 3 maintenance. A monitor with no beat yet counts as pending.
fn kuma_from(page: &Value, heartbeats: &Value) -> Value {
    let mut up = 0;
    let (mut down, mut pending, mut maintenance) = (Vec::new(), Vec::new(), Vec::new());
    for group in page["publicGroupList"].as_array().into_iter().flatten() {
        for monitor in group["monitorList"].as_array().into_iter().flatten() {
            let name = monitor["name"].as_str().unwrap_or("?").to_owned();
            let id = monitor["id"].to_string();
            let latest = heartbeats["heartbeatList"][&id].as_array().into_iter().flatten().max_by(|a, b| a["time"].as_str().unwrap_or("").cmp(b["time"].as_str().unwrap_or("")));
            match latest.and_then(|beat| beat["status"].as_u64()) {
                Some(1) => up += 1,
                Some(0) => down.push(name),
                Some(3) => maintenance.push(name),
                _ => pending.push(name),
            }
        }
    }
    json!({ "reachable": true, "up": up, "down": down, "pending": pending, "maintenance": maintenance })
}

async fn kuma() -> Value {
    let (page_path, beats_path) = (format!("/api/status-page/{KUMA_PAGE}"), format!("/api/status-page/heartbeat/{KUMA_PAGE}"));
    let (page, beats) = tokio::join!(get(KUMA, &page_path), get(KUMA, &beats_path));
    let parse = |result: Result<String, String>| result.and_then(|body| serde_json::from_str::<Value>(&body).map_err(|error| format!("Kuma: invalid JSON: {error}")));
    match (parse(page), parse(beats)) {
        (Ok(page), Ok(beats)) if page["publicGroupList"].is_array() => kuma_from(&page, &beats),
        (Ok(_), Ok(_)) => unreachable(format!("Kuma has no status page {KUMA_PAGE:?}")),
        (Err(error), _) | (_, Err(error)) => unreachable(error),
    }
}

// ---------------------------------------------------------------- plain HTTP on loopback

/// GET over HTTP/1.0 (no chunked replies), within SOURCE_TIMEOUT; the body of a 200, else why.
async fn get(address: &str, path: &str) -> Result<String, String> {
    let work = async {
        let mut stream = TcpStream::connect(address).await.map_err(|error| format!("connect {address}: {error}"))?;
        stream.write_all(format!("GET {path} HTTP/1.0\r\nHost: {address}\r\nAccept: application/json\r\n\r\n").as_bytes()).await.map_err(|error| format!("send to {address}: {error}"))?;
        let mut reply = Vec::new();
        (&mut stream).take(MAX_REPLY as u64 + 1).read_to_end(&mut reply).await.map_err(|error| format!("read from {address}: {error}"))?;
        if reply.len() > MAX_REPLY {
            return Err(format!("reply from {address} is over {} MiB", MAX_REPLY >> 20));
        }
        let text = String::from_utf8_lossy(&reply).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").ok_or_else(|| format!("{address}: reply without a header end"))?;
        let status = head.lines().next().unwrap_or_default().to_owned();
        match status.split_whitespace().nth(1) {
            Some("200") => Ok(body.to_owned()),
            _ => Err(format!("{address}{path} answered {status}")),
        }
    };
    timeout(SOURCE_TIMEOUT, work).await.unwrap_or_else(|_| Err(format!("{address}: no answer in time")))
}

// ---------------------------------------------------------------- the slow parts, cached

static CACHE: Mutex<Option<(Instant, Value)>> = Mutex::new(None);

/// Storage tiers, drives and Kuma, read at most once a minute.
pub async fn slow_parts() -> Value {
    if let Some((at, value)) = CACHE.lock().map(|cache| cache.clone()).unwrap_or(None) {
        if at.elapsed() < CACHE_FOR {
            return value;
        }
    }
    let (storage, drives, kuma) = tokio::join!(timeout(SOURCE_TIMEOUT * 2, tiers()), drives(), kuma());
    let storage = storage.unwrap_or_else(|_| unreachable("storage: no answer in time"));
    let value = json!({ "storage": storage, "drives": drives, "kuma": kuma });
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((Instant::now(), value.clone()));
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_keeps_jobs_failures_and_faults() {
        let status = json!({ "ok": true, "jobs": [{ "id": "hydrus-intake:phone-inbox:1", "label": "Hydrus intake: phone inbox", "state": "leased", "completed": 3, "total": 178, "zone": "ram.0" }],
            "failures": [{ "id": "rsync:3386888", "label": "Services to protected", "reason": "the copy's wrapper process is gone" }],
            "active_faults": [{ "id": "storage:/var/storage/bulk-a:mount", "severity": "fault", "zones": ["ram"], "reason": "/var/storage/bulk-a is not mounted" }] });
        let summary = controller(Ok(status));
        assert_eq!(summary["reachable"], true);
        assert_eq!(summary["jobs"], json!([{ "id": "hydrus-intake:phone-inbox:1", "label": "Hydrus intake: phone inbox", "state": "leased", "completed": 3, "total": 178 }]));
        assert_eq!(summary["failures"][0]["reason"], "the copy's wrapper process is gone");
        assert_eq!(summary["faults"], json!([{ "id": "storage:/var/storage/bulk-a:mount", "severity": "fault", "reason": "/var/storage/bulk-a is not mounted" }]));
        assert_eq!(controller(Err("no answer in time".to_owned())), json!({ "reachable": false, "error": "no answer in time" }));
        assert_eq!(controller(Ok(json!({ "ok": false, "error": "busy" })))["reachable"], false);
    }

    #[test]
    fn machine_reads_hwmon_and_proc() {
        let root = std::env::temp_dir().join(format!("monolithd-monitor-machine-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (dir, name, milli) in [("hwmon0", "nvme", "51850"), ("hwmon1", "amdgpu", "40000"), ("hwmon2", "k10temp", "65375")] {
            std::fs::create_dir_all(root.join("hwmon").join(dir)).unwrap();
            std::fs::write(root.join("hwmon").join(dir).join("name"), format!("{name}\n")).unwrap();
            std::fs::write(root.join("hwmon").join(dir).join("temp1_input"), format!("{milli}\n")).unwrap();
        }
        std::fs::create_dir_all(root.join("proc")).unwrap();
        std::fs::write(root.join("proc/meminfo"), "MemTotal:       32754712 kB\nMemFree:  100 kB\nMemAvailable:   18744356 kB\n").unwrap();
        std::fs::write(root.join("proc/loadavg"), "2.76 2.94 3.08 3/3729 1431645\n").unwrap();
        std::fs::write(root.join("proc/uptime"), "285120.52 1000.0\n").unwrap();
        let m = machine_from(&root.join("hwmon"), &root.join("proc"));
        assert_eq!((m["cpu_c"].clone(), m["gpu_c"].clone(), m["memory_percent"].clone()), (json!(65), json!(40), json!(43)));
        assert_eq!((m["load"].clone(), m["uptime_seconds"].clone()), (json!(2.76), json!(285120)));
        let empty = machine_from(&root.join("none"), &root.join("none"));
        assert_eq!((empty["cpu_c"].clone(), empty["memory_percent"].clone()), (Value::Null, Value::Null));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn scrub_dates_and_volume_groups() {
        let text = "UUID:             89a263e0\nScrub started:    Tue Dec  1 04:55:39 2026\nStatus:           finished\n";
        assert_eq!(scrub_started(text), Some("2026-12-01".to_owned()));
        assert_eq!(scrub_started("Scrub started:    Sat Sep 26 08:27:47 2026"), Some("2026-09-26".to_owned()));
        assert_eq!(scrub_started("Status: no stats available"), None);
        assert_eq!(vg_of("nas--a-prot"), "nas-a");
        assert_eq!(vg_of("work-work"), "work");
        assert_eq!(vg_of("plain"), "plain");
        assert_eq!(unix_of("2026-12-16T13:01:21Z"), Some(1_797_426_081));
        assert_eq!(unix_of("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_of("garbage"), None);
    }

    fn scrutiny_fixture() -> Value {
        // The shape of Scrutiny's /api/summary (2026-12-16), serials and WWNs replaced.
        json!({ "success": true, "data": { "summary": {
            "w1": { "device": { "device_name": "nvme0", "device_protocol": "NVMe", "model_name": "CT1000P1SSD8", "device_status": 0, "label": "", "serial_number": "X1", "wwn": "w1" },
                    "smart": { "collector_date": "2026-12-16T13:01:21Z", "temp": 47, "power_on_hours": 12764 } },
            "w2": { "device": { "device_name": "sdb", "device_protocol": "ATA", "model_name": "WDC WD30EFRX-68EUZN0", "device_status": 0, "label": "", "serial_number": "X2", "wwn": "w2" },
                    "smart": { "collector_date": "2026-12-16T13:01:19Z", "temp": 29, "power_on_hours": 745 } },
            "w3": { "device": { "device_name": "sdc", "device_protocol": "ATA", "model_name": "WDC WD30EFRX-68EUZN0", "device_status": 2, "label": "", "serial_number": "X3", "wwn": "w3" },
                    "smart": { "collector_date": "2026-12-16T13:01:20Z", "temp": 30, "power_on_hours": 745 } },
            "w4": { "device": { "device_name": "sda", "device_protocol": "ATA", "model_name": "WDC WD5000LPLX-08ZNTT0", "device_status": 1, "label": "Black", "serial_number": "X4", "wwn": "w4" },
                    "smart": { "collector_date": "2026-12-14T13:01:18Z", "temp": 33, "power_on_hours": 22641 } } } } })
    }

    #[test]
    fn drives_are_named_judged_and_ordered() {
        let groups = |device: &str| match device { "sdb" => Some("nas-a".to_owned()), "sdc" => Some("nas-b".to_owned()), "sda" => Some("work".to_owned()), _ => None };
        let now = unix_of("2026-12-16T14:00:00Z").unwrap();
        let drives = drives_from(&scrutiny_fixture(), now, &groups);
        let line: Vec<(String, String)> = drives.iter().map(|drive| (drive["name"].as_str().unwrap().to_owned(), drive["health"].as_str().unwrap().to_owned())).collect();
        assert_eq!(line, vec![("NVMe".into(), "ok".into()), ("Black".into(), "failed".into()), ("nas-a".into(), "ok".into()), ("nas-b".into(), "warning".into())]);
        assert_eq!(drives[0]["temp_c"], 47);
        assert!(drives.iter().all(|drive| drive.get("serial_number").is_none() && drive.get("wwn").is_none()), "no serials or WWNs");
        // A day and a half later every reading is stale, unless a failure says more.
        let later = drives_from(&scrutiny_fixture(), now + 2 * 86_400, &groups);
        assert_eq!(later.iter().map(|drive| drive["health"].as_str().unwrap()).collect::<Vec<_>>(), vec!["stale", "failed", "stale", "warning"]);
    }

    #[test]
    fn kuma_counts_up_and_names_the_rest() {
        let page = json!({ "publicGroupList": [{ "name": "All", "monitorList": [{ "id": 1, "name": "Jellyfin" }, { "id": 2, "name": "NIC link (I225-V)" }, { "id": 3, "name": "Sonarr" }, { "id": 4, "name": "New one" }, { "id": 5, "name": "Paperless" }] }] });
        let beats = json!({ "heartbeatList": {
            "1": [{ "status": 0, "time": "2026-12-16 12:00:00.000" }, { "status": 1, "time": "2026-12-16 13:00:00.000" }],
            "2": [{ "status": 1, "time": "2026-12-16 12:50:00.000" }, { "status": 0, "time": "2026-12-16 12:56:46.104" }],
            "3": [{ "status": 1, "time": "2026-12-16 12:00:00.000" }],
            "5": [{ "status": 3, "time": "2026-12-16 12:00:00.000" }] } });
        assert_eq!(kuma_from(&page, &beats), json!({ "reachable": true, "up": 2, "down": ["NIC link (I225-V)"], "pending": ["New one"], "maintenance": ["Paperless"] }));
        assert_eq!(kuma_from(&json!({ "publicGroupList": [] }), &json!({}))["up"], 0);
    }
}
