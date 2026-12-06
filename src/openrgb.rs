//! OpenRGB output: the receiver's writer for QLC+ frames, and the header-probe diagnostic.
//!
//! The palette-driven `render-*` commands that used to live here (the pre-QLC direct-SDK
//! renderer) were removed on 2026-09-25: QLC+ is the sole authoring surface, and nothing
//! called them. Recover them from Git history if ever needed.

use crate::config::{self, Calibration, Gain, Layout, Zone};
use crate::e131::QlcFrame;
use crate::openrgb_sdk::{Client, Color, Controller, Written};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::time::{Duration, Instant};

const SDK_ADDRESS: &str = "127.0.0.1:6742";

/// QLC+ sends a frame every 20 ms (its 50 Hz master timer; measured 2026-12-02).
const QLC_FRAME: Duration = Duration::from_millis(20);
/// Added to a bus's measured step time before it is rounded up to whole QLC+ frames, so a step
/// that takes almost exactly a whole number of frames does not flip between two paces.
const PACE_MARGIN: Duration = Duration::from_millis(4);
/// How many recent steps a pace is taken from (their median, so one slow step is ignored).
const PACE_STEPS: usize = 9;
/// A pace is first set once this many steps have been timed. Until then the acknowledgements
/// alone hold the bus back; the first step after a resume takes several times as long as the rest.
const PACE_MIN_STEPS: usize = 5;
/// A slower pace is taken at once; a faster one only after the recent steps have allowed it
/// for this long without a break. The RAM's four sticks take 52 to 62 ms depending on what
/// else the machine is doing, either side of the 56 ms that fits three frames, and without
/// this the bus went back and forth between 60 and 80 ms steps (2026-12-05).
const RECOVER_AFTER: Duration = Duration::from_secs(30);
/// A step may start this much before it is due: frames arrive with a little jitter.
const FRAME_SLACK: Duration = Duration::from_millis(8);
/// How long a bus waits for its acknowledgements before it steps again regardless. No sound
/// step takes this long (the four RAM sticks together take about 51 ms). A late acknowledgement
/// is logged, not treated as a failed write: OpenRGB is still taking requests.
const ACK_PATIENCE: Duration = Duration::from_millis(250);
/// A device whose colours have not changed is still rewritten this often, in case it lost them
/// without OpenRGB knowing.
const REFRESH: Duration = Duration::from_secs(1);
/// The least time between two log lines of one kind from one bus.
const LOG_SPACING: Duration = Duration::from_secs(60);
/// The LEDs QLC+ drives in the ROG eye: the first 15 slots of the board universe.
const EYE_LEDS: usize = 5;

fn median(costs: &VecDeque<Duration>) -> Option<Duration> {
    let mut sorted: Vec<Duration> = costs.iter().copied().collect();
    sorted.sort();
    sorted.get(sorted.len() / 2).copied()
}

/// Whole QLC+ frames from a step to the next, when the recent steps like it took `costs`.
fn pace_frames(costs: &VecDeque<Duration>) -> u32 {
    median(costs).map_or(1, |median| ((median + PACE_MARGIN).as_micros().div_ceil(QLC_FRAME.as_micros()) as u32).max(1))
}

/// What a bus has learned about one set of its devices written in one step.
struct Pace {
    /// How long the recent steps took, newest last.
    costs: VecDeque<Duration>,
    /// Whole QLC+ frames from such a step to the next.
    frames: u32,
    /// Since when the recent steps have allowed a faster pace.
    faster_since: Option<Instant>,
}

impl Pace {
    fn new() -> Self {
        Self { costs: VecDeque::new(), frames: 1, faster_since: None }
    }

    /// Take in how long a step took. Returns the pace when it was just set or changed.
    fn record(&mut self, cost: Duration, now: Instant) -> Option<u32> {
        self.costs.push_back(cost);
        if self.costs.len() > PACE_STEPS {
            self.costs.pop_front();
        }
        if self.costs.len() < PACE_MIN_STEPS {
            return None;
        }
        let first = self.costs.len() == PACE_MIN_STEPS;
        let needed = pace_frames(&self.costs);
        if needed >= self.frames {
            self.faster_since = None;
            if needed == self.frames {
                return first.then_some(needed);
            }
        } else if now.saturating_duration_since(*self.faster_since.get_or_insert(now)) < RECOVER_AFTER {
            return None;
        }
        self.faster_since = None;
        self.frames = needed;
        Some(needed)
    }
}

/// The writes of one step, until OpenRGB has acknowledged them all.
struct Flight {
    started: Instant,
    writes: Vec<Written>,
    /// When the latest acknowledgement so far arrived.
    acknowledged: Instant,
    /// The devices written, as bits by their place in `QlcOutput::devices`.
    set: u32,
}

enum Landed {
    Writing,
    /// Every write is acknowledged; the step took this long.
    Done(Duration),
    Unanswered,
}

impl Flight {
    fn landed(&mut self, now: Instant, patience: Duration) -> Result<Landed, String> {
        let mut failure = None;
        let acknowledged = &mut self.acknowledged;
        self.writes.retain_mut(|write| match write.poll() {
            None => true,
            Some(Ok(at)) => {
                *acknowledged = (*acknowledged).max(at);
                false
            }
            Some(Err(error)) => {
                failure = Some(error);
                false
            }
        });
        if let Some(error) = failure {
            return Err(error);
        }
        if self.writes.is_empty() {
            return Ok(Landed::Done(self.acknowledged.saturating_duration_since(self.started)));
        }
        Ok(if now.saturating_duration_since(self.started) >= patience { Landed::Unanswered } else { Landed::Writing })
    }
}

/// Devices that share one path to the hardware and so take turns on it: the four RAM sticks
/// on their SMBus adapter, the eye and the strip on the board's USB controller.
///
/// A bus takes one step at a time. A step writes every device on the bus whose colours
/// changed, and the next step waits until OpenRGB has acknowledged all of them: it
/// acknowledges a zone write once the hardware has it (see `openrgb_sdk`). So the bus is
/// never sent more than it can show, and how long a step took is measured, not assumed
/// (2026-12-01: the four sticks together take about 51 ms, 16 SMBus transfers of 0.8 ms
/// each; sent 30 frames a second, OpenRGB showed whichever was newest when the bus came
/// free, in uneven steps).
///
/// Steps start as QLC+ frames arrive, a whole number of frames apart: the median of the
/// recent step times plus a margin, rounded up. A slow fade then advances by the same amount
/// on every step. How long a step takes depends on which devices it writes, so a pace is
/// learned for each set of devices written together: one stick of four steps faster than all
/// four, without either pace disturbing the other. A pace slows down at once and speeds up
/// only after `RECOVER_AFTER` (see `Pace`).
struct Bus {
    name: String,
    /// What has been learned about each set of devices written together, by the set's bits.
    paces: HashMap<u32, Pace>,
    /// When the last step started, and which devices it wrote.
    stepped: Option<(Instant, u32)>,
    in_flight: Option<Flight>,
    /// Steps given up on without all their acknowledgements, and when that was last logged.
    unanswered: u32,
    unanswered_logged: Option<Instant>,
}

impl Bus {
    fn new(name: String) -> Self {
        Self { name, paces: HashMap::new(), stepped: None, in_flight: None, unanswered: 0, unanswered_logged: None }
    }

    /// Whether the next step is due: the last one's pace has passed.
    fn may_step(&self, now: Instant) -> bool {
        self.stepped.is_none_or(|(at, set)| {
            let frames = self.paces.get(&set).map_or(1, |pace| pace.frames);
            now.saturating_duration_since(at) + FRAME_SLACK >= QLC_FRAME * frames
        })
    }

    /// Take in how long a step that wrote `set` took. A pace is logged when it is set or
    /// changes, which `RECOVER_AFTER` keeps rare.
    fn record(&mut self, set: u32, cost: Duration, now: Instant) {
        let pace = self.paces.entry(set).or_insert_with(Pace::new);
        if let Some(frames) = pace.record(cost, now) {
            eprintln!(
                "monolithd output: {}: after a step writing {} device(s) the next starts {frames} QLC+ frame(s) later, {} ms; such a step takes {:.1} ms",
                self.name,
                set.count_ones(),
                (QLC_FRAME * frames).as_millis(),
                median(&pace.costs).unwrap_or(cost).as_secs_f64() * 1000.0
            );
        }
    }

    fn note_unanswered(&mut self, now: Instant, patience: Duration) {
        self.unanswered += 1;
        if self.unanswered_logged.is_none_or(|at| now.saturating_duration_since(at) >= LOG_SPACING) {
            eprintln!(
                "monolithd output: {}: OpenRGB did not acknowledge a step within {} ms ({} since this connection began); carrying on",
                self.name,
                patience.as_millis(),
                self.unanswered
            );
            self.unanswered_logged = Some(now);
        }
    }
}

/// One zone of one controller, and where its colours come from in a QLC+ frame.
struct Device {
    /// The controller's SDK ID.
    controller: usize,
    zone: usize,
    /// Its bus's place in `QlcOutput::buses`.
    bus: usize,
    universe: u16,
    slots: Range<usize>,
    /// The calibration zone whose gain applies.
    gain: &'static str,
    /// The colours last sent, and when.
    sent: Option<(Vec<Color>, Instant)>,
}

impl Device {
    /// Whether the device needs `colors` written: they differ from what it was sent, or it is
    /// time to refresh it.
    fn owes(&self, colors: &[Color], now: Instant) -> bool {
        self.sent.as_ref().is_none_or(|(sent, at)| sent != colors || now.saturating_duration_since(*at) >= REFRESH)
    }
}

/// The part of a controller's location that names its bus: an SMBus device's location ends
/// in its own address, which the four RAM sticks do not share.
fn bus_name(location: &str) -> &str {
    location.split(", address").next().unwrap_or(location)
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
    controllers: Vec<Controller>,
    /// The RAM sticks in universe order, then the eye, then the strip. Nothing is recorded as
    /// sent on a new connection, so a reconnect writes everything.
    devices: Vec<Device>,
    buses: Vec<Bus>,
    ack_patience: Duration,
    board_universe: u16,
    ram_universes: u16,
}

impl QlcOutput {
    pub async fn connect() -> Result<Self, String> {
        Self::connect_to(SDK_ADDRESS).await
    }

    async fn connect_to(address: &str) -> Result<Self, String> {
        let layout = config::load_layout(&crate::paths::config_dir().join("scene-layout.toml"))?;
        let client = Client::connect(address).await?;
        let controllers = client.controllers().await?;
        eprintln!("monolithd output: OpenRGB SDK protocol {}, {} controllers", client.protocol(), controllers.len());
        if client.protocol() < 6 {
            return Err("OpenRGB must speak SDK protocol 6 (OpenRGB 1.0): the output paces itself by its write acknowledgements".to_owned());
        }
        let resolved = resolve(&layout, &controllers)?;
        if layout.qlc_e131.ram_controller_ids.len() != 4 { return Err("qlc_e131.ram_controller_ids must list four SDK IDs".to_owned()); }
        if layout.qlc_e131.board_universe != 5 { return Err("qlc_e131.board_universe must be 5".to_owned()); }
        direct_mode(&resolved).await?;

        let board_universe = layout.qlc_e131.board_universe;
        let mut buses: Vec<Bus> = Vec::new();
        let mut devices = Vec::new();
        let mut add = |controller: &Controller, zone: usize, universe: u16, slots: Range<usize>, gain: &'static str| {
            let name = bus_name(controller.location());
            let bus = buses.iter().position(|bus| bus.name == name).unwrap_or_else(|| {
                buses.push(Bus::new(name.to_owned()));
                buses.len() - 1
            });
            devices.push(Device { controller: controller.id(), zone, bus, universe, slots, gain, sent: None });
        };
        for (offset, controller_id) in layout.qlc_e131.ram_controller_ids.iter().copied().enumerate() {
            let controller = resolved.ram.iter().copied().find(|controller| controller.id() == controller_id)
                .ok_or_else(|| format!("QLC E1.31 maps missing or non-RAM SDK controller {controller_id}"))?;
            if controller.get_zone(0)?.num_leds() != controller.num_leds() {
                return Err(format!("RAM SDK ID {controller_id}: its first zone must hold all {} of its LEDs", controller.num_leds()));
            }
            add(controller, 0, (offset + 1) as u16, 0..3 * controller.num_leds(), "ram");
        }
        let (board, eye_zone, eye_led_count) = resolved.rog_eye;
        if eye_led_count != EYE_LEDS {
            return Err(format!("ROG eye has {eye_led_count} logical LEDs; QLC drives {EYE_LEDS}"));
        }
        add(board, eye_zone, board_universe, 0..3 * EYE_LEDS, "rog_eye");
        let (strip_board, strip_zone, strip_led_count) = resolved.strip;
        add(strip_board, strip_zone, board_universe, 3 * EYE_LEDS..3 * (EYE_LEDS + strip_led_count), "strip");
        let described: Vec<String> = buses.iter().enumerate().map(|(index, bus)| format!("{} ({} device(s))", bus.name, devices.iter().filter(|device| device.bus == index).count())).collect();
        eprintln!("monolithd output: buses: {}", described.join("; "));

        let ram_universes = layout.qlc_e131.ram_controller_ids.len() as u16;
        Ok(Self { controllers, devices, buses, ack_patience: ACK_PATIENCE, board_universe, ram_universes })
    }

    /// Work towards showing `frame`: collect acknowledgements and start every step that is
    /// owed and due. True once every bus shows the frame.
    pub async fn apply(&mut self, frame: &QlcFrame, calibration: &Calibration) -> Result<bool, String> {
        let now = Instant::now();
        let mut wanted = Vec::with_capacity(self.devices.len());
        for device in &self.devices {
            let universe = frame.universe(device.universe)?;
            let slots = universe.get(device.slots.clone())
                .ok_or_else(|| format!("QLC universe {} has {} slots; SDK controller {} zone {} reads {:?}", device.universe, universe.len(), device.controller, device.zone, device.slots))?;
            wanted.push(dmx_colors(slots, calibration.gain(device.gain))?);
        }
        let mut shown = true;
        for bus in 0..self.buses.len() {
            shown &= self.step(bus, &wanted, now).await?;
        }
        Ok(shown)
    }

    /// Move one bus along. True when it shows the colours wanted of it.
    async fn step(&mut self, bus_index: usize, wanted: &[Vec<Color>], now: Instant) -> Result<bool, String> {
        let bus = &mut self.buses[bus_index];
        if let Some(flight) = &mut bus.in_flight {
            let set = flight.set;
            match flight.landed(now, self.ack_patience)? {
                Landed::Writing => return Ok(false),
                Landed::Done(cost) => bus.record(set, cost, now),
                Landed::Unanswered => bus.note_unanswered(now, self.ack_patience),
            }
            bus.in_flight = None;
        }
        let owed: Vec<usize> = (0..self.devices.len()).filter(|&index| self.devices[index].bus == bus_index && self.devices[index].owes(&wanted[index], now)).collect();
        if owed.is_empty() {
            return Ok(true);
        }
        if !bus.may_step(now) {
            return Ok(false);
        }
        let mut writes = Vec::with_capacity(owed.len());
        let set = owed.iter().fold(0, |set, index| set | 1u32 << index);
        for index in owed {
            let device = &mut self.devices[index];
            let controller = self.controllers.iter().find(|controller| controller.id() == device.controller)
                .ok_or_else(|| format!("SDK controller {} is missing", device.controller))?;
            writes.push(controller.write_zone(device.zone, &wanted[index]).await?);
            device.sent = Some((wanted[index].clone(), now));
        }
        bus.stepped = Some((now, set));
        bus.in_flight = Some(Flight { started: now, writes, acknowledged: now, set });
        Ok(false)
    }
}

impl crate::supervisor::Output for QlcOutput {
    type Frame = QlcFrame;
    type Context = Calibration;

    fn apply(&mut self, frame: &QlcFrame, calibration: &Calibration) -> impl std::future::Future<Output = Result<bool, String>> {
        QlcOutput::apply(self, frame, calibration)
    }

    /// Every slot `apply` reads is zero: the RAM universes and the board universe.
    fn is_dark(&self, frame: &QlcFrame) -> bool {
        (1..=self.ram_universes).chain([self.board_universe]).all(|universe| frame.universe(universe).is_ok_and(|slots| slots.iter().all(|slot| *slot == 0)))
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

    fn costs(milliseconds: &[f64]) -> VecDeque<Duration> {
        milliseconds.iter().map(|cost| Duration::from_secs_f64(cost / 1000.0)).collect()
    }

    #[test]
    fn a_bus_paces_itself_in_whole_qlc_frames_from_its_recent_step_times() {
        assert_eq!(pace_frames(&costs(&[])), 1, "nothing measured yet");
        assert_eq!(pace_frames(&costs(&[51.3; 9])), 3, "the four RAM sticks");
        assert_eq!(pace_frames(&costs(&[13.9; 9])), 1, "one stick");
        assert_eq!(pace_frames(&costs(&[25.6; 9])), 2, "two sticks");
        assert_eq!(pace_frames(&costs(&[38.4; 9])), 3, "three sticks: 40 ms would leave no margin");
        assert_eq!(pace_frames(&costs(&[17.1; 9])), 2, "the strip alone: 20 ms would leave no margin");
        assert_eq!(pace_frames(&costs(&[29.9; 9])), 2, "the eye and the strip");
        assert_eq!(pace_frames(&costs(&[51.0, 52.0, 180.0, 51.5, 50.9, 121.0, 51.2, 51.1, 51.4])), 3, "slow steps now and then do not slow the bus down");
    }

    #[test]
    fn a_step_is_due_a_whole_number_of_frames_after_the_last() {
        let start = Instant::now();
        let at = |milliseconds: u64| start + Duration::from_millis(milliseconds);
        let mut bus = Bus::new("test".to_owned());
        assert!(bus.may_step(at(0)), "a new bus steps at once");
        let (four_sticks, one_stick) = (0b1111, 0b0100);
        for _ in 0..PACE_MIN_STEPS {
            bus.record(four_sticks, Duration::from_micros(51_300), at(0));
            bus.record(one_stick, Duration::from_micros(13_900), at(0));
        }
        bus.stepped = Some((at(0), four_sticks));
        assert!(!bus.may_step(at(20)));
        assert!(!bus.may_step(at(41)), "the second frame, arriving late");
        assert!(bus.may_step(at(56)), "the third frame, arriving early");
        assert!(bus.may_step(at(60)));
        bus.stepped = Some((at(0), one_stick));
        assert!(bus.may_step(at(20)), "after one stick: the next frame, whatever four sticks take");
        bus.stepped = Some((at(0), 0b0011));
        assert!(bus.may_step(at(20)), "a set not timed yet is held back by its acknowledgements alone");
    }

    #[test]
    fn a_pace_slows_at_once_and_speeds_up_only_after_a_steady_half_minute() {
        let start = Instant::now();
        let at = |milliseconds: u64| start + Duration::from_millis(milliseconds);
        let (fast, slow) = (Duration::from_millis(52), Duration::from_millis(62));
        let mut pace = Pace::new();
        for step in 0..4 {
            assert_eq!(pace.record(Duration::from_millis(250), at(step * 60)), None, "too few steps timed");
        }
        assert_eq!(pace.frames, 1, "slow first steps after a resume set no pace");
        let mut pace = Pace::new();
        for step in 0..4 {
            assert_eq!(pace.record(fast, at(step * 60)), None);
        }
        assert_eq!(pace.record(fast, at(240)), Some(3), "set: 52 ms fits three frames");

        for step in 0..4 {
            assert_eq!(pace.record(slow, at(1_000 + step * 60)), None, "a few slow steps change nothing");
        }
        assert_eq!(pace.record(slow, at(1_240)), Some(4), "most of the recent steps are slow: slower at once");

        for step in 0..9 {
            assert_eq!(pace.record(fast, at(2_000 + step * 60)), None, "fast again, but not for long enough");
        }
        assert_eq!(pace.record(fast, at(20_000)), None);
        for step in 0..5 {
            assert_eq!(pace.record(slow, at(21_000 + step * 60)), None, "a slow stretch at the slower pace changes nothing");
        }
        for step in 0..5 {
            assert_eq!(pace.record(fast, at(22_000 + step * 60)), None);
        }
        assert_eq!(pace.record(fast, at(51_000)), None, "the slow stretch restarted the wait");
        assert_eq!(pace.record(fast, at(52_300)), Some(3), "half a minute of steps that fit: faster again");
    }

    #[test]
    fn a_device_is_owed_a_write_on_change_and_a_refresh_every_second() {
        let start = Instant::now();
        let at = |milliseconds: u64| start + Duration::from_millis(milliseconds);
        let (violet, dark) = (vec![Color::new(50, 0, 255); 8], vec![Color::new(0, 0, 0); 8]);
        let mut device = Device { controller: 0, zone: 0, bus: 0, universe: 1, slots: 0..24, gain: "ram", sent: None };
        assert!(device.owes(&violet, at(0)), "nothing sent on this connection yet");
        device.sent = Some((violet.clone(), at(0)));
        assert!(device.owes(&dark, at(1)), "a change");
        assert!(!device.owes(&violet, at(999)));
        assert!(device.owes(&violet, at(1000)), "the refresh");
    }

    #[test]
    fn ram_sticks_share_a_bus_and_the_board_has_its_own() {
        assert_eq!(bus_name("I2C: SMBus PIIX4 adapter port 0 at 0b00, address 0x70"), bus_name("I2C: SMBus PIIX4 adapter port 0 at 0b00, address 0x73"));
        assert_eq!(bus_name("HID: /dev/hidraw6"), "HID: /dev/hidraw6");
    }

    /// Against a fake OpenRGB: what is written, and when a frame counts as shown.
    #[tokio::test]
    async fn a_bus_writes_only_changed_devices_and_waits_for_their_acknowledgements() {
        let fake = crate::openrgb_sdk::fake::serve().await;
        let mut output = QlcOutput::connect_to(&fake.address).await.unwrap();
        output.ack_patience = Duration::from_millis(80);
        let calibration = Calibration::default();
        let frame = QlcFrame::filled;
        let pause = || tokio::time::sleep(Duration::from_millis(30));

        assert!(!output.apply(&frame([10; 5]), &calibration).await.unwrap(), "written, not yet acknowledged");
        pause().await;
        assert_eq!(fake.zone_writes(), vec![(0, 0), (1, 0), (2, 0), (3, 0), (4, 0), (4, 1)], "a new connection writes every device");
        assert!(output.apply(&frame([10; 5]), &calibration).await.unwrap(), "acknowledged: the frame is shown");

        assert!(!output.apply(&frame([10, 10, 77, 10, 10]), &calibration).await.unwrap());
        pause().await;
        assert_eq!(fake.zone_writes()[6..], [(2, 0)], "one stick changed: one write");
        assert!(output.apply(&frame([10, 10, 77, 10, 10]), &calibration).await.unwrap());

        // OpenRGB falls silent. The RAM's step stays unacknowledged, so its bus holds the next
        // change back, while the board's bus still takes its own.
        fake.mute.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!output.apply(&frame([20, 10, 77, 10, 10]), &calibration).await.unwrap());
        pause().await;
        assert!(!output.apply(&frame([30, 10, 77, 10, 99]), &calibration).await.unwrap());
        pause().await;
        assert_eq!(fake.zone_writes()[7..], [(0, 0), (4, 0), (4, 1)], "the RAM waits for its acknowledgement; the board does not wait for the RAM");

        // Patience runs out: the RAM steps again without the acknowledgement.
        tokio::time::sleep(Duration::from_millis(80)).await;
        fake.mute.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!output.apply(&frame([30, 10, 77, 10, 99]), &calibration).await.unwrap());
        pause().await;
        assert_eq!(fake.zone_writes()[10..], [(0, 0)], "the change held back is written");
        assert!(output.apply(&frame([30, 10, 77, 10, 99]), &calibration).await.unwrap(), "the late acknowledgements were matched to their own writes");
        assert_eq!(output.buses.iter().map(|bus| bus.unanswered).collect::<Vec<_>>(), vec![1, 1]);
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
