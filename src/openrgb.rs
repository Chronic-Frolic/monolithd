//! OpenRGB output: the receiver's writer for QLC+ frames, and the header-probe diagnostic.
//!
//! The palette-driven `render-*` commands that used to live here (the pre-QLC direct-SDK
//! renderer) were removed on 2026-09-25: QLC+ is the sole authoring surface, and nothing
//! called them. Recover them from Git history if ever needed.

use crate::config::{self, Calibration, Gain, Layout, Zone};
use crate::e131::QlcFrame;
use crate::openrgb_sdk::{Client, Color, Controller};
use std::time::{Duration, Instant};

const SDK_ADDRESS: &str = "127.0.0.1:6742";

/// A device (a RAM stick, the eye, the strip) is written when its colours change. Until
/// 2026-12-02 every frame rewrote every device, 30 times a second, which kept the RAM's SMBus
/// about 92 % busy under a look that never moved. OpenRGB writes on its own threads and
/// reports nothing back, so a write that arrived while a device thread was busy cannot be
/// told from one that was shown: unchanged colours are sent again `CONFIRMS` times,
/// `CONFIRM_AFTER` apart, and after that once every `REFRESH`.
/// `CONFIRM_AFTER` is longer than a RAM step (see `e131`), so no confirmation lands between
/// two steps of a running fade.
pub(crate) const CONFIRM_AFTER: Duration = Duration::from_millis(100);
const CONFIRMS: u8 = 2;
const REFRESH: Duration = Duration::from_secs(1);

/// What a device was last sent.
#[derive(Debug, Clone)]
struct Sent {
    colors: Vec<Color>,
    at: Instant,
    confirms_left: u8,
}

/// Whether a device needs `colors` written now.
fn due(sent: Option<&Sent>, colors: &[Color], now: Instant) -> bool {
    let Some(sent) = sent else { return true };
    if sent.colors != colors {
        return true;
    }
    let age = now.saturating_duration_since(sent.at);
    age >= REFRESH || (sent.confirms_left > 0 && age >= CONFIRM_AFTER)
}

/// The record of a device after `colors` were written to it at `now`.
fn written(sent: Option<Sent>, colors: Vec<Color>, now: Instant) -> Sent {
    let confirms_left = match &sent {
        Some(sent) if sent.colors == colors => sent.confirms_left.saturating_sub(1),
        _ => CONFIRMS,
    };
    Sent { colors, at: now, confirms_left }
}

struct Resolved<'a> {
    ram: Vec<&'a Controller>,
    rog_eye: (&'a Controller, usize, usize),
    strip: (&'a Controller, usize, usize),
}

fn configured_zone<'a>(layout: &'a Layout, name: &str) -> Result<&'a Zone, String> {
    let zone = layout.zones.get(name).ok_or_else(|| format!("missing zone {name}"))?;
    if !zone.available { return Err(format!("zone {name} is unavailable")); }
    Ok(zone)
}

fn matches_ram(controller: &Controller, zone: &Zone) -> bool {
    zone.vendor.as_deref().is_none_or(|vendor| controller.vendor() == vendor)
        && zone.location_prefix.as_deref().is_none_or(|prefix| controller.location().starts_with(prefix))
}

fn resolve<'a>(layout: &Layout, controllers: &'a [Controller]) -> Result<Resolved<'a>, String> {
    let ram_zone = configured_zone(layout, "ram")?;
    if ram_zone.kind != "controllers" { return Err("ram must be a controllers zone".to_owned()); }
    let mut ram: Vec<&Controller> = controllers.iter().filter(|controller| matches_ram(controller, ram_zone)).collect();
    if ram.len() != 4 { return Err(format!("expected four RAM controllers, found {}", ram.len())); }
    if let Some(order) = &ram_zone.controller_ids {
        if order.len() != 4 { return Err("ram.controller_ids must list four SDK IDs".to_owned()); }
        let mut ordered = Vec::with_capacity(4);
        for id in order {
            ordered.push(ram.iter().copied().find(|controller| controller.id() == *id).ok_or_else(|| format!("configured RAM SDK ID {id} is missing"))?);
        }
        ram = ordered;
    } else {
        ram.sort_by_key(|controller| controller.id());
    }
    if ram.iter().any(|controller| controller.num_leds() != 8) { return Err("every RAM controller must expose eight LEDs".to_owned()); }

    let eye_zone = configured_zone(layout, "rog_eye")?;
    if eye_zone.kind != "zone" { return Err("rog_eye must be a zone".to_owned()); }
    let board = controllers.iter().find(|controller| {
        eye_zone.controller_vendor.as_deref().is_none_or(|vendor| controller.vendor() == vendor)
            && eye_zone.controller_serial.as_deref().is_none_or(|serial| controller.serial() == serial)
    }).ok_or_else(|| "configured ASUS ROG-eye controller is missing".to_owned())?;
    let index = eye_zone.zone_index.ok_or_else(|| "rog_eye.zone_index is required".to_owned())?;
    let led_count = board.get_zone(index)?.num_leds();
    if led_count < 3 { return Err(format!("ROG eye zone has {led_count} LEDs; expected at least 3")); }

    let strip_zone = configured_zone(layout, "strip")?;
    if strip_zone.kind != "zone" { return Err("strip must be a zone".to_owned()); }
    let strip_index = strip_zone.zone_index.ok_or_else(|| "strip.zone_index is required".to_owned())?;
    let strip_led_count = board.get_zone(strip_index)?.num_leds();
    let configured_strip_led_count = strip_zone.led_count.ok_or_else(|| "strip.led_count is required".to_owned())?;
    if strip_led_count != configured_strip_led_count {
        return Err(format!("strip has {strip_led_count} LEDs; expected {configured_strip_led_count}"));
    }
    Ok(Resolved { ram, rog_eye: (board, index, led_count), strip: (board, strip_index, strip_led_count) })
}

fn dmx_colors(slots: &[u8], gain: Gain) -> Result<Vec<Color>, String> {
    if slots.len() % 3 != 0 { return Err(format!("DMX RGB payload has {} slots, not a multiple of three", slots.len())); }
    Ok(slots
        .chunks_exact(3)
        .map(|rgb| {
            let [red, green, blue] = gain.apply([rgb[0], rgb[1], rgb[2]]);
            Color::new(red, green, blue)
        })
        .collect())
}

pub struct QlcOutput {
    layout: Layout,
    controllers: Vec<Controller>,
    /// What each device was last sent: the RAM sticks in universe order, then the eye, then
    /// the strip. Empty on a new connection, so a reconnect writes everything.
    sent: Vec<Option<Sent>>,
}

impl QlcOutput {
    pub async fn connect() -> Result<Self, String> {
        let layout = config::load_layout(&crate::paths::config_dir().join("scene-layout.toml"))?;
        let client = Client::connect(SDK_ADDRESS).await?;
        let controllers = client.controllers().await?;
        eprintln!("monolithd output: OpenRGB SDK protocol {}, {} controllers", client.protocol(), controllers.len());
        let resolved = resolve(&layout, &controllers)?;
        if layout.qlc_e131.ram_controller_ids.len() != 4 { return Err("qlc_e131.ram_controller_ids must list four SDK IDs".to_owned()); }
        if layout.qlc_e131.board_universe != 5 { return Err("qlc_e131.board_universe must be 5".to_owned()); }
        for controller_id in &layout.qlc_e131.ram_controller_ids {
            if !resolved.ram.iter().any(|controller| controller.id() == *controller_id) {
                return Err(format!("QLC E1.31 maps missing or non-RAM SDK controller {controller_id}"));
            }
        }
        direct_mode(&resolved).await?;
        let sent = vec![None; layout.qlc_e131.ram_controller_ids.len() + 2];
        Ok(Self { layout, controllers, sent })
    }

    pub async fn apply(&mut self, frame: &QlcFrame, calibration: &Calibration) -> Result<(), String> {
        let now = Instant::now();
        let (eye_slot, strip_slot) = (self.sent.len() - 2, self.sent.len() - 1);
        let resolved = resolve(&self.layout, &self.controllers)?;
        for (offset, controller_id) in self.layout.qlc_e131.ram_controller_ids.iter().copied().enumerate() {
            let controller = resolved.ram.iter().copied().find(|controller| controller.id() == controller_id)
                .ok_or_else(|| format!("configured QLC RAM SDK ID {controller_id} is missing"))?;
            let colors = dmx_colors(frame.universe((offset + 1) as u16)?, calibration.gain("ram"))?;
            if colors.len() != controller.num_leds() {
                return Err(format!("QLC universe {} has {} RGB pixels; RAM SDK ID {controller_id} has {} LEDs", offset + 1, colors.len(), controller.num_leds()));
            }
            if due(self.sent[offset].as_ref(), &colors, now) {
                controller.set_leds(&colors).await?;
                self.sent[offset] = Some(written(self.sent[offset].take(), colors, now));
            }
        }

        let board_slots = frame.universe(self.layout.qlc_e131.board_universe)?;
        let eye_colors = dmx_colors(&board_slots[..15], calibration.gain("rog_eye"))?;
        let (board, eye_zone, eye_led_count) = resolved.rog_eye;
        if eye_led_count != eye_colors.len() {
            return Err(format!("ROG eye has {eye_led_count} logical LEDs; QLC board prefix has {}", eye_colors.len()));
        }
        if due(self.sent[eye_slot].as_ref(), &eye_colors, now) {
            board.set_zone_leds(eye_zone, &eye_colors).await?;
            self.sent[eye_slot] = Some(written(self.sent[eye_slot].take(), eye_colors, now));
        }

        let strip_colors = dmx_colors(&board_slots[15..], calibration.gain("strip"))?;
        let (strip_board, strip_zone, strip_led_count) = resolved.strip;
        if strip_colors.len() != strip_led_count {
            return Err(format!("strip has {strip_led_count} LEDs; QLC board payload has {}", strip_colors.len()));
        }
        if due(self.sent[strip_slot].as_ref(), &strip_colors, now) {
            strip_board.set_zone_leds(strip_zone, &strip_colors).await?;
            self.sent[strip_slot] = Some(written(self.sent[strip_slot].take(), strip_colors, now));
        }
        Ok(())
    }
}

impl crate::supervisor::Output for QlcOutput {
    type Frame = QlcFrame;
    type Context = Calibration;

    fn apply(&mut self, frame: &QlcFrame, calibration: &Calibration) -> impl std::future::Future<Output = Result<(), String>> {
        QlcOutput::apply(self, frame, calibration)
    }

    /// Every slot `apply` reads is zero: the RAM universes and the board universe.
    fn is_dark(&self, frame: &QlcFrame) -> bool {
        let ram = (1..=self.layout.qlc_e131.ram_controller_ids.len()).map(|universe| universe as u16);
        ram.chain([self.layout.qlc_e131.board_universe]).all(|universe| frame.universe(universe).is_ok_and(|slots| slots.iter().all(|slot| *slot == 0)))
    }
}

async fn direct_mode(resolved: &Resolved<'_>) -> Result<(), String> {
    for controller in &resolved.ram { controller.set_controllable_mode().await?; }
    resolved.rog_eye.0.set_controllable_mode().await?;
    Ok(())
}

/// How many LEDs of each RAM stick light to display the number `n`, left to right.
fn stick_levels(n: usize) -> [usize; 4] {
    std::array::from_fn(|position| n.saturating_sub(position * 8).min(8))
}

/// How many of the eye's three visible LEDs light to display `n`: one per full 32.
fn eye_blocks(n: usize) -> usize {
    (n / 32).min(3)
}

/// A header with exactly one LED lit; `number` is 1-based.
fn single_led(count: usize, number: usize, lit: Color, dark: Color) -> Vec<Color> {
    (0..count).map(|index| if index + 1 == number { lit } else { dark }).collect()
}

/// Diagnostic for finding where one device on the ARGB header ends and the next begins.
///
/// Lights LED `number` of the header (raw white, no calibration) for `dwell`, for each
/// number in turn, while RAM and the eye display that number so a person can read it:
/// RAM fills 8 LEDs per stick left to right (green), and each full 32 lights one of the
/// eye's LEDs (blue). Needs OpenRGB reachable from the host, so the lighting stack must
/// be stopped and the standalone SDK server running (see probe-header.sh).
pub async fn probe_header(numbers: std::ops::RangeInclusive<usize>, dwell: std::time::Duration) -> Result<(), String> {
    let (layout, controllers) = loop_until_discovered().await?;
    let resolved = resolve(&layout, &controllers)?;
    direct_mode(&resolved).await?;
    let (board, header_zone, count) = resolved.strip;
    let (_, eye_zone, eye_count) = resolved.rog_eye;
    if *numbers.start() == 0 || *numbers.end() > count {
        return Err(format!("numbers must be 1 through {count} (the header is configured for {count} LEDs)"));
    }
    let (off, white, green, blue) = (Color::new(0, 0, 0), Color::new(255, 255, 255), Color::new(0, 255, 0), Color::new(0, 0, 255));
    for number in numbers {
        board.set_zone_leds(header_zone, &single_led(count, number, white, off)).await?;
        for (controller, level) in resolved.ram.iter().zip(stick_levels(number)) {
            let colors = (0..controller.num_leds()).map(|index| if index + level >= controller.num_leds() { green } else { off }).collect::<Vec<_>>();
            controller.set_leds(&colors).await?;
        }
        let blocks = eye_blocks(number);
        let eye = (0..eye_count).map(|index| if index < 3 && index < blocks { blue } else { off }).collect::<Vec<_>>();
        board.set_zone_leds(eye_zone, &eye).await?;
        println!("LED {number}");
        tokio::time::sleep(dwell).await;
    }
    board.set_zone_leds(header_zone, &vec![off; count]).await?;
    board.set_zone_leds(eye_zone, &vec![off; eye_count]).await?;
    for controller in &resolved.ram {
        controller.set_all_leds(off).await?;
    }
    Ok(())
}

/// A freshly started OpenRGB takes several seconds to detect its devices; wait for the
/// Monolith controllers to appear (up to 40 s).
async fn loop_until_discovered() -> Result<(Layout, Vec<Controller>), String> {
    let mut last = String::from("no attempt made");
    for _ in 0..80 {
        let attempt = async {
            let layout = config::load_layout(&crate::paths::config_dir().join("scene-layout.toml"))?;
            let controllers = Client::connect(SDK_ADDRESS).await?.controllers().await?;
            resolve(&layout, &controllers)?;
            Ok::<_, String>((layout, controllers))
        };
        match attempt.await {
            Ok(found) => return Ok(found),
            Err(error) => last = error,
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    Err(format!("OpenRGB did not expose the Monolith controllers: {last}"))
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn a_device_is_written_on_change_then_confirmed_twice_then_refreshed() {
        let start = Instant::now();
        let at = |milliseconds: u64| start + Duration::from_millis(milliseconds);
        let (violet, dark) = (vec![Color::new(50, 0, 255); 8], vec![Color::new(0, 0, 0); 8]);
        assert!(due(None, &violet, at(0)), "nothing sent on this connection yet");
        let sent = written(None, violet.clone(), at(0));
        assert!(due(Some(&sent), &dark, at(1)), "a change is written at once");
        assert!(!due(Some(&sent), &violet, at(99)));
        assert!(due(Some(&sent), &violet, at(100)), "first confirmation");
        let sent = written(Some(sent), violet.clone(), at(100));
        assert!(!due(Some(&sent), &violet, at(199)));
        assert!(due(Some(&sent), &violet, at(200)), "second confirmation");
        let sent = written(Some(sent), violet.clone(), at(200));
        assert!(!due(Some(&sent), &violet, at(1199)), "confirmed: quiet until the refresh");
        assert!(due(Some(&sent), &violet, at(1200)), "refresh");
        let sent = written(Some(sent), violet.clone(), at(1200));
        assert!(!due(Some(&sent), &violet, at(1400)), "a refresh is not confirmed again");
        let sent = written(Some(sent), dark.clone(), at(1500));
        assert!(due(Some(&sent), &dark, at(1600)), "new colours are confirmed afresh");
    }

    #[test]
    fn ram_sticks_display_a_number_eight_leds_at_a_time() {
        assert_eq!(stick_levels(1), [1, 0, 0, 0]);
        assert_eq!(stick_levels(8), [8, 0, 0, 0]);
        assert_eq!(stick_levels(13), [8, 5, 0, 0]);
        assert_eq!(stick_levels(32), [8, 8, 8, 8]);
        assert_eq!(stick_levels(40), [8, 8, 8, 8], "RAM saturates at 32; the eye takes over");
    }

    #[test]
    fn the_eye_counts_full_blocks_of_thirty_two() {
        assert_eq!([31, 32, 63, 64, 70, 96, 200].map(eye_blocks), [0, 1, 1, 2, 2, 3, 3]);
    }

    #[test]
    fn exactly_one_header_led_is_lit_and_numbers_are_one_based() {
        let (lit, dark) = (Color::new(255, 255, 255), Color::new(0, 0, 0));
        let leds = single_led(5, 3, lit, dark);
        assert_eq!(leds.iter().map(|c| c.r).collect::<Vec<_>>(), vec![0, 0, 255, 0, 0]);
        assert_eq!(single_led(5, 1, lit, dark)[0].r, 255);
        assert!(single_led(5, 6, lit, dark).iter().all(|c| c.r == 0));
    }
}

#[cfg(test)]
mod calibration_reach_tests {
    use super::*;

    #[test]
    fn gain_is_applied_to_every_decoded_pixel() {
        let colors = dmx_colors(&[255, 255, 255, 10, 200, 30], Gain([1.0, 0.5, 1.0])).unwrap();
        assert_eq!(colors.len(), 2);
        let expected = [Color::new(255, 128, 255), Color::new(10, 100, 30)];
        for (got, want) in colors.iter().zip(expected) {
            assert_eq!((got.r, got.g, got.b), (want.r, want.g, want.b));
        }
        assert!(dmx_colors(&[1, 2], Gain::UNITY).is_err());
    }

}
