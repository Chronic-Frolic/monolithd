//! Virtual keyboard and pointer for Monolith Remote: the media pad on the e-ink appliance
//! (vault note "Kindle Paperwhite 4 (10th gen)", owner's go 2026-12-13).
//!
//! The same rule as the actions: a fixed allow-list. Only the keys in `KEYS` can be pressed,
//! pointer moves and wheel steps are clamped, and the only clicks are left and right. Nothing
//! else can be typed. The device is created through the kernel's uinput with plain ioctls (no
//! extra crate); the user service may open `/dev/uinput` because the owner's account is in the
//! `input` group. It is created on the first request and kept open; a failed write drops it,
//! so the next request creates it again.

use serde_json::Value;
use std::fs::File;
use std::sync::Mutex;

/// Key names a client may press, with their Linux key codes (`input-event-codes.h`).
/// `back` is Escape, which Steam Big Picture and most media apps treat as back.
pub const KEYS: [(&str, u16); 13] = [
    ("up", 103),
    ("down", 108),
    ("left", 105),
    ("right", 106),
    ("enter", 28),
    ("back", 1),
    ("home", 172),
    ("volumeup", 115),
    ("volumedown", 114),
    ("mute", 113),
    ("playpause", 164),
    ("next", 163),
    ("previous", 165),
];
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
/// Largest pointer move per request, in pixels per axis; clients send small batches.
pub const MAX_MOVE: i32 = 400;
/// Largest wheel step per request.
pub const MAX_WHEEL: i32 = 10;

pub fn key_code(name: &str) -> Option<u16> {
    KEYS.iter().find(|(known, _)| *known == name).map(|(_, code)| *code)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Press and release a key or button.
    Tap(u16),
    Move { dx: i32, dy: i32 },
    Wheel(i32),
}

/// Where events go: the uinput device in production, a recorder in tests.
pub trait Sink: Send + Sync {
    fn send(&self, events: &[Event]) -> Result<(), String>;
}

fn integer(body: &Value, name: &str, limit: i32) -> Result<i32, String> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(0),
        Some(value) => {
            let number = value.as_f64().ok_or_else(|| format!("{name} must be a number"))?;
            Ok((number.round().clamp(f64::from(-limit), f64::from(limit))) as i32)
        }
    }
}

/// Turn a `/pointer` body, `{"dx": .., "dy": .., "wheel": .., "click": "left"|"right"}`, every
/// field optional, into events: move first, then wheel, then the click.
pub fn pointer_events(body: &Value) -> Result<Vec<Event>, String> {
    let Value::Object(fields) = body else { return Err("body must be a JSON object".to_owned()) };
    if let Some(unknown) = fields.keys().find(|key| !matches!(key.as_str(), "dx" | "dy" | "wheel" | "click")) {
        return Err(format!("unknown field {unknown:?}"));
    }
    let (dx, dy, wheel) = (integer(body, "dx", MAX_MOVE)?, integer(body, "dy", MAX_MOVE)?, integer(body, "wheel", MAX_WHEEL)?);
    let click = match body.get("click") {
        None | Some(Value::Null) => None,
        Some(Value::String(button)) if button == "left" => Some(BTN_LEFT),
        Some(Value::String(button)) if button == "right" => Some(BTN_RIGHT),
        Some(_) => return Err("click must be \"left\" or \"right\"".to_owned()),
    };
    let mut events = Vec::new();
    if dx != 0 || dy != 0 {
        events.push(Event::Move { dx, dy });
    }
    if wheel != 0 {
        events.push(Event::Wheel(wheel));
    }
    if let Some(button) = click {
        events.push(Event::Tap(button));
    }
    Ok(events)
}

// ---------------------------------------------------------------- uinput

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_WHEEL: u16 = 8;
const UI_SET_EVBIT: u64 = 0x4004_5564;
const UI_SET_KEYBIT: u64 = 0x4004_5565;
const UI_SET_RELBIT: u64 = 0x4004_5566;
const UI_DEV_CREATE: u64 = 0x5501;
const BUS_VIRTUAL: u16 = 0x06;
const DEVICE_NAME: &str = "Monolith Remote pad";

/// `struct input_event` on 64-bit Linux: a zero time (the kernel stamps it), type, code, value.
fn event_bytes(kind: u16, code: u16, value: i32) -> [u8; 24] {
    let mut bytes = [0u8; 24];
    bytes[16..18].copy_from_slice(&kind.to_ne_bytes());
    bytes[18..20].copy_from_slice(&code.to_ne_bytes());
    bytes[20..24].copy_from_slice(&value.to_ne_bytes());
    bytes
}

/// The raw writes for a batch of events, each followed by a sync report.
pub fn encode(events: &[Event]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut push = |kind, code, value| out.extend_from_slice(&event_bytes(kind, code, value));
    for event in events {
        match *event {
            Event::Tap(code) => {
                push(EV_KEY, code, 1);
                push(EV_SYN, 0, 0);
                push(EV_KEY, code, 0);
                push(EV_SYN, 0, 0);
            }
            Event::Move { dx, dy } => {
                if dx != 0 {
                    push(EV_REL, REL_X, dx);
                }
                if dy != 0 {
                    push(EV_REL, REL_Y, dy);
                }
                push(EV_SYN, 0, 0);
            }
            Event::Wheel(steps) => {
                push(EV_REL, REL_WHEEL, steps);
                push(EV_SYN, 0, 0);
            }
        }
    }
    out
}

pub struct Uinput {
    device: Mutex<Option<File>>,
}

impl Uinput {
    pub fn new() -> Self {
        Self { device: Mutex::new(None) }
    }

    fn create() -> Result<File, String> {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")
            .map_err(|error| format!("open /dev/uinput: {error}"))?;
        let fd = file.as_raw_fd();
        let set = |request: u64, value: u16| -> Result<(), String> {
            // SAFETY: plain integer ioctls on a descriptor we own.
            if unsafe { libc::ioctl(fd, request as _, libc::c_int::from(value)) } < 0 {
                return Err(format!("uinput ioctl {request:#x} {value}: {}", std::io::Error::last_os_error()));
            }
            Ok(())
        };
        for kind in [EV_SYN, EV_KEY, EV_REL] {
            set(UI_SET_EVBIT, kind)?;
        }
        for code in KEYS.iter().map(|(_, code)| *code).chain([BTN_LEFT, BTN_RIGHT]) {
            set(UI_SET_KEYBIT, code)?;
        }
        for code in [REL_X, REL_Y, REL_WHEEL] {
            set(UI_SET_RELBIT, code)?;
        }
        // struct uinput_user_dev: name[80], input_id (4 × u16), ff_effects_max, 4 × 64 axis values.
        let mut setup = vec![0u8; 80 + 8 + 4 + 4 * 64 * 4];
        setup[..DEVICE_NAME.len()].copy_from_slice(DEVICE_NAME.as_bytes());
        for (index, value) in [BUS_VIRTUAL, 0x1209, 0x6d72, 1].iter().enumerate() {
            setup[80 + index * 2..82 + index * 2].copy_from_slice(&value.to_ne_bytes());
        }
        file.write_all(&setup).map_err(|error| format!("uinput setup: {error}"))?;
        // SAFETY: as above.
        if unsafe { libc::ioctl(fd, UI_DEV_CREATE as _) } < 0 {
            return Err(format!("uinput create: {}", std::io::Error::last_os_error()));
        }
        eprintln!("Monolith Remote: created the virtual input device {DEVICE_NAME:?}");
        // Give the compositor a moment to pick the new device up, or the first event is lost.
        std::thread::sleep(std::time::Duration::from_millis(300));
        Ok(file)
    }
}

impl Default for Uinput {
    fn default() -> Self {
        Self::new()
    }
}

impl Sink for Uinput {
    fn send(&self, events: &[Event]) -> Result<(), String> {
        use std::io::Write;
        let mut device = self.device.lock().map_err(|_| "input device lock poisoned".to_owned())?;
        if device.is_none() {
            *device = Some(Self::create()?);
        }
        let result = device.as_mut().expect("just created").write_all(&encode(events));
        result.map_err(|error| {
            *device = None;
            format!("uinput write: {error}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_key_allow_list_is_fixed() {
        let names: Vec<&str> = KEYS.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["up", "down", "left", "right", "enter", "back", "home", "volumeup", "volumedown", "mute", "playpause", "next", "previous"]);
        assert_eq!(key_code("up"), Some(103));
        assert_eq!(key_code("sysrq"), None);
        assert_eq!(key_code("UP"), None, "names are exact");
    }

    #[test]
    fn pointer_bodies_are_clamped_and_checked() {
        assert_eq!(pointer_events(&json!({ "dx": 10000, "dy": -5.4, "wheel": -50, "click": "left" })).unwrap(), vec![Event::Move { dx: 400, dy: -5 }, Event::Wheel(-10), Event::Tap(BTN_LEFT)]);
        assert_eq!(pointer_events(&json!({ "click": "right" })).unwrap(), vec![Event::Tap(BTN_RIGHT)]);
        assert_eq!(pointer_events(&json!({})).unwrap(), vec![]);
        assert!(pointer_events(&json!({ "click": "middle" })).is_err());
        assert!(pointer_events(&json!({ "dx": "far" })).is_err());
        assert!(pointer_events(&json!({ "text": "rm -rf" })).is_err(), "unknown fields are refused");
        assert!(pointer_events(&json!([1, 2])).is_err());
    }

    #[test]
    fn events_encode_as_press_release_and_sync() {
        let bytes = encode(&[Event::Tap(103)]);
        assert_eq!(bytes.len(), 4 * 24);
        let field = |record: usize| {
            let at = record * 24;
            (u16::from_ne_bytes([bytes[at + 16], bytes[at + 17]]), u16::from_ne_bytes([bytes[at + 18], bytes[at + 19]]), i32::from_ne_bytes(bytes[at + 20..at + 24].try_into().unwrap()))
        };
        assert_eq!([field(0), field(1), field(2), field(3)], [(EV_KEY, 103, 1), (EV_SYN, 0, 0), (EV_KEY, 103, 0), (EV_SYN, 0, 0)]);
        assert_eq!(encode(&[Event::Move { dx: 3, dy: 0 }]).len(), 2 * 24, "a zero axis is not written");
    }
}
