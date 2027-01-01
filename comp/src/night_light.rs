// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Night Light: warmer colours on all screens in the evening, as Night Shift of macOS and Night light of Windows.
//!
//! - The schedule is off, from sunset to sunrise, or between two times. The sun is calculated for the main city of the
//!   time zone (zone.tab), so this needs no position and no network. A time zone without a place (UTC) gets 18:00 to
//!   6:00.
//! - The switch works at any time. Against the schedule it holds until the next change of the schedule, without a
//!   schedule until somebody presses it again. Both survive a new login.
//! - The sun brings the colour in 30 minutes, a set time in one, the switch in half a second.
//!
//! The display driver of the TB375FC has neither GAMMA_LUT nor CTM, so the GPU does it: the last thing that is drawn on
//! a screen multiplies what is there ([`Tint`]). Screenshots, recordings and the picture for a mirror are taken before
//! it. The pointer is on its own plane over that, so its image is made warmer itself (cursor.rs).
//!
//! The formulas for the sun and the colour come from wlsunset (color_math.rs).

mod color_math;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        gles::{
            GlesError, GlesFrame, GlesPixelProgram, GlesRenderer, Uniform, UniformName,
            UniformType, ffi,
        },
        utils::CommitCounter,
    },
    utils::{Buffer, Physical, Rectangle, Scale, Size, Transform},
};

use crate::state::BuntState;
use color_math::Sun;

/// The warmest and the least warm colour that somebody can pick, in kelvin
pub const TEMPERATURES: (u32, u32) = (2700, 6000);
pub const MINUTES_A_DAY: u32 = 24 * 60;

/// How long the schedule takes to bring or take the colour
const SUN_RAMP: i64 = 30 * 60;
const TIMES_RAMP: i64 = 60;
/// A larger change than this fades. Smaller ones are the steps of the schedule
const JUMP: f64 = 0.05;
const FADE: Duration = Duration::from_millis(500);
/// Every screen must draw the last step of a fade, so the screens go on for a moment
const AFTER_FADE: Duration = Duration::from_millis(100);
/// The colour shows this long while somebody moves its slider, also by day
const PREVIEW: Duration = Duration::from_secs(3);
/// The same while a finger or a button is on the slider. An end, in case the release never comes
const HELD_PREVIEW: Duration = Duration::from_secs(20);
/// The time zone and the clock can change at any time
const PLAN_AGAIN: i64 = 60;

const LOCALTIME: &str = "/etc/localtime";
const ZONEINFO: &str = "/usr/share/zoneinfo";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Schedule {
    /// From sunset to sunrise
    Sunset,
    /// Between two times of the day
    Custom,
    #[default]
    #[serde(other)]
    Off,
}

impl Schedule {
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Sunset => "sunset",
            Self::Custom => "custom",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Off, Self::Sunset, Self::Custom]
            .into_iter()
            .find(|schedule| schedule.name() == name)
    }
}

/// Somebody pressed the switch against the schedule
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manual {
    pub on: bool,
    /// Seconds since 1970. The schedule goes on then. None: until somebody presses the switch again
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NightLightPrefs {
    pub schedule: Schedule,
    /// Minutes after midnight, for [`Schedule::Custom`]
    pub from: u32,
    pub to: u32,
    /// The colour of white, in kelvin
    pub temperature: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual: Option<Manual>,
}

impl Default for NightLightPrefs {
    fn default() -> Self {
        Self {
            schedule: Schedule::Off,
            from: 22 * 60,
            to: 7 * 60,
            temperature: 4000,
            manual: None,
        }
    }
}

/// What System Settings and the control center show (dbus.rs, GetNightLightSettings)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NightLightState {
    pub on: bool,
    pub schedule: Schedule,
    pub from: u32,
    pub to: u32,
    pub temperature: u32,
    /// When `on` changes by itself, in seconds since 1970. 0: never
    pub next: i64,
}

/// The part of the schedule that a moment is in
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Phase {
    night: bool,
    since: i64,
    until: Option<i64>,
}

/// `changes` are the moments when the night begins (true) or ends. `otherwise` is for a time without any
fn phase(now: i64, mut changes: Vec<(i64, bool)>, otherwise: bool) -> Phase {
    changes.sort_unstable();
    let last = changes.iter().rev().find(|(at, _)| *at <= now);
    let next = changes.iter().find(|(at, _)| *at > now);
    let night = match (last, next) {
        (Some((_, night)), _) => *night,
        (None, Some((_, night))) => !night,
        (None, None) => otherwise,
    };
    Phase {
        night,
        since: last.map_or(i64::MIN / 2, |(at, _)| *at),
        // Near the pole a sunset can come after another one
        until: changes
            .iter()
            .find(|(at, kind)| *at > now && *kind != night)
            .map(|(at, _)| *at),
    }
}

fn sun_phase(now: i64, (latitude, longitude): (f64, f64)) -> Phase {
    let today = (now + (longitude * 240.0) as i64).div_euclid(86_400);
    let mut changes = Vec::new();
    for day in today - 1..=today + 2 {
        if let Sun::Times(rise, set) = color_math::sun(day, latitude, longitude) {
            changes.extend([(rise, false), (set, true)]);
        }
    }
    let down = color_math::sun(today, latitude, longitude) == Sun::Down;
    phase(now, changes, down)
}

/// `at(day, minute)` is the moment of that minute, `day` days from today
fn times_phase(now: i64, from: u32, to: u32, at: impl Fn(i32, u32) -> i64) -> Phase {
    if from == to {
        return phase(now, Vec::new(), true);
    }
    let changes = (-1..=2)
        .flat_map(|day| [(at(day, from), true), (at(day, to), false)])
        .collect();
    phase(now, changes, false)
}

/// The moment in the local time zone. mktime also reads /etc/localtime again if it changed
fn local_moment(now: i64, day: i32, minute: u32) -> i64 {
    // SAFETY: all pointers are to local variables, and a zeroed tm is valid
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let now = now as libc::time_t;
        libc::localtime_r(&now, &mut tm);
        tm.tm_mday += day;
        tm.tm_hour = (minute / 60) as i32;
        tm.tm_min = (minute % 60) as i32;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm) as i64
    }
}

/// The name of the time zone, from the link that timedated makes
fn zone_name() -> Option<String> {
    let target = std::fs::read_link(LOCALTIME).ok()?;
    let target = target.to_str()?;
    Some(target.split_once("zoneinfo/")?.1.to_owned())
}

fn zone_place(name: &str) -> Option<(f64, f64)> {
    let read = |file: &str| std::fs::read_to_string(format!("{ZONEINFO}/{file}"));
    let table = read("zone.tab").or_else(|_| read("zone1970.tab")).ok()?;
    find_place(&table, name).or_else(|| {
        // An old name (Australia/Tasmania) is a link to a new one
        let links = read("tzdata.zi").ok()?;
        find_place(&table, link_target(&links, name)?)
    })
}

/// `L <zone> <old name>`
fn link_target<'a>(links: &'a str, name: &str) -> Option<&'a str> {
    links.lines().find_map(|line| {
        let mut words = line.split(' ');
        (words.next() == Some("L"))
            .then(|| (words.next(), words.next()))
            .filter(|(_, old)| *old == Some(name))?
            .0
    })
}

/// The latitude and the longitude in zone.tab: country, place (-4253+14719), zone, comment
fn find_place(table: &str, name: &str) -> Option<(f64, f64)> {
    table
        .lines()
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| {
            let mut columns = line.split('\t').skip(1);
            let place = columns.next()?;
            (columns.next()? == name).then_some(place)
        })
        .and_then(parse_place)
}

/// ±DDMM±DDDMM or ±DDMMSS±DDDMMSS
fn parse_place(text: &str) -> Option<(f64, f64)> {
    let middle = text.rfind(['+', '-']).filter(|at| *at > 0)?;
    let angle = |text: &str, degrees: usize| {
        let (sign, digits) = (text.get(..1)?, text.get(1..)?);
        let part = |from: usize, to: usize| digits.get(from..to)?.parse::<f64>().ok();
        let seconds = part(degrees + 2, degrees + 4).unwrap_or(0.0);
        let value = part(0, degrees)? + part(degrees, degrees + 2)? / 60.0 + seconds / 3600.0;
        Some(if sign == "-" { -value } else { value })
    };
    Some((angle(&text[..middle], 2)?, angle(&text[middle..], 3)?))
}

#[derive(Clone, Copy)]
struct Fade {
    from: f64,
    to: f64,
    since: Instant,
}

pub struct NightLight {
    prefs: NightLightPrefs,
    /// The time zone and its place
    zone: Option<(String, Option<(f64, f64)>)>,
    /// When the schedule was worked out, and where it is. No phase without a schedule
    planned_at: Option<i64>,
    phase: Option<Phase>,
    /// The phase that began then has its full colour (or none) without the slow change: the switch or a new schedule
    /// brought it
    settled: Option<i64>,
    preview_until: Option<Instant>,
    /// Where the colour has to go, and where it is: 0 is none, 1 is all of it
    target: f64,
    /// None before the first look at the clock. That one does not fade
    shown: Option<f64>,
    fade: Option<Fade>,
    faded_at: Option<Instant>,
    /// The factors for red, green and blue
    color: [f32; 3],
    id: Id,
    commit: CommitCounter,
}

impl NightLight {
    pub fn new(mut prefs: NightLightPrefs) -> Self {
        // The file can be edited by hand
        prefs.from %= MINUTES_A_DAY;
        prefs.to %= MINUTES_A_DAY;
        prefs.temperature = prefs.temperature.clamp(TEMPERATURES.0, TEMPERATURES.1);
        Self {
            prefs,
            zone: None,
            planned_at: None,
            phase: None,
            settled: None,
            preview_until: None,
            target: 0.0,
            shown: None,
            fade: None,
            faded_at: None,
            color: [1.0; 3],
            id: Id::new(),
            commit: CommitCounter::default(),
        }
    }

    /// A screen with this colour, for the tests of other files
    #[cfg(test)]
    pub fn with_color(color: [f32; 3]) -> Self {
        Self {
            color,
            ..Self::new(NightLightPrefs::default())
        }
    }

    /// Look at the clock. True if the saved settings changed: the switch gave way to the schedule
    fn plan(&mut self, now: i64, clock: Instant) -> bool {
        let fresh = self.planned_at.is_some_and(|at| {
            (at..at + PLAN_AGAIN).contains(&now)
                && !self
                    .phase
                    .and_then(|phase| phase.until)
                    .is_some_and(|until| until <= now)
        });
        if !fresh {
            self.planned_at = Some(now);
            self.phase = match self.prefs.schedule {
                Schedule::Off => None,
                Schedule::Custom => Some(times_phase(
                    now,
                    self.prefs.from,
                    self.prefs.to,
                    |day, minute| local_moment(now, day, minute),
                )),
                Schedule::Sunset => Some(match self.place() {
                    Some(place) => sun_phase(now, place),
                    None => times_phase(now, 18 * 60, 6 * 60, |day, minute| {
                        local_moment(now, day, minute)
                    }),
                }),
            };
        }
        let mut given_way = false;
        if let Some(Manual {
            on,
            until: Some(until),
        }) = self.prefs.manual
            && until <= now
        {
            self.prefs.manual = None;
            given_way = true;
            // The schedule now wants what the switch already did
            if let Some(phase) = self.phase.filter(|phase| phase.night == on) {
                self.settled = Some(phase.since);
            }
        }
        self.preview_until = self.preview_until.filter(|until| clock < *until);
        self.target = self.wanted(now);
        given_way
    }

    fn place(&mut self) -> Option<(f64, f64)> {
        let name = zone_name()?;
        if self.zone.as_ref().is_none_or(|(known, _)| *known != name) {
            let place = zone_place(&name);
            tracing::info!("night light: time zone {name}, place {place:?}");
            self.zone = Some((name, place));
        }
        self.zone.as_ref().and_then(|(_, place)| *place)
    }

    fn wanted(&self, now: i64) -> f64 {
        if self.preview_until.is_some() {
            return 1.0;
        }
        if let Some(manual) = self.prefs.manual {
            return if manual.on { 1.0 } else { 0.0 };
        }
        let Some(phase) = self.phase else {
            return 0.0;
        };
        let ramp = match self.prefs.schedule {
            Schedule::Sunset => SUN_RAMP,
            _ => TIMES_RAMP,
        };
        let way = if self.settled == Some(phase.since) {
            1.0
        } else {
            ((now - phase.since) as f64 / ramp as f64).clamp(0.0, 1.0)
        };
        if phase.night { way } else { 1.0 - way }
    }

    /// Take the colour a step on. True if the screens must be drawn again
    fn step(&mut self, clock: Instant) -> bool {
        let target = self.target;
        let shown = self.shown.unwrap_or(target);
        let goal = self.fade.map_or(shown, |fade| fade.to);
        if (target - goal).abs() > JUMP {
            self.fade = Some(Fade {
                from: shown,
                to: target,
                since: clock,
            });
        } else if let Some(fade) = &mut self.fade {
            fade.to = target;
        }
        let shown = match self.fade {
            Some(fade) => {
                let way =
                    clock.saturating_duration_since(fade.since).as_secs_f64() / FADE.as_secs_f64();
                if way >= 1.0 {
                    self.fade = None;
                    self.faded_at = Some(clock);
                }
                fade.from + (fade.to - fade.from) * way.min(1.0)
            }
            None => target,
        };
        self.shown = Some(shown);
        let white = color_math::white_point(self.prefs.temperature);
        // Steps of a 255th: a smaller one changes no pixel, and each costs a frame on all screens
        let color =
            white.map(|white| ((1.0 + (white - 1.0) * shown) * 255.0).round() as f32 / 255.0);
        if color == self.color {
            return false;
        }
        self.color = color;
        self.commit.increment();
        true
    }

    /// A fade runs, so the screens go on
    pub fn fades(&self) -> bool {
        self.fade.is_some() || self.faded_at.is_some_and(|at| at.elapsed() < AFTER_FADE)
    }

    /// The factors for red, green and blue. None while the colours are as they are
    pub fn color(&self) -> Option<[f32; 3]> {
        (self.color != [1.0; 3]).then_some(self.color)
    }

    /// Shows the colour for a time, or longer if it already does
    fn preview(&mut self, length: Duration, clock: Instant) {
        self.preview_until = self.preview_until.max(Some(clock + length));
    }

    fn on(&self) -> bool {
        match (self.prefs.manual, self.phase) {
            (Some(manual), _) => manual.on,
            (None, phase) => phase.is_some_and(|phase| phase.night),
        }
    }

    fn switch(&mut self, on: bool) {
        self.prefs.manual = match self.phase {
            Some(phase) if phase.night == on => {
                self.settled = Some(phase.since);
                None
            }
            Some(phase) => Some(Manual {
                on,
                until: phase.until,
            }),
            None => on.then_some(Manual { on, until: None }),
        };
        self.preview_until = None;
    }

    /// A new schedule holds at once, without the slow change
    fn set_schedule(&mut self, schedule: Schedule, from: u32, to: u32, now: i64, clock: Instant) {
        self.prefs.schedule = schedule;
        self.prefs.from = from % MINUTES_A_DAY;
        self.prefs.to = to % MINUTES_A_DAY;
        self.prefs.manual = None;
        self.planned_at = None;
        self.plan(now, clock);
        self.settled = self.phase.map(|phase| phase.since);
        self.target = self.wanted(now);
    }

    fn state(&self) -> NightLightState {
        let next = match (self.prefs.manual, self.phase) {
            (Some(manual), _) => manual.until,
            (None, phase) => phase.and_then(|phase| phase.until),
        };
        NightLightState {
            on: self.on(),
            schedule: self.prefs.schedule,
            from: self.prefs.from,
            to: self.prefs.to,
            temperature: self.prefs.temperature,
            next: next.unwrap_or(0),
        }
    }

    /// The element for a screen of `size` pixels, in the orientation that a person sees. It goes over all others
    /// but the pointer
    pub fn tint(&self, renderer: &mut GlesRenderer, size: Size<i32, Physical>) -> Option<Tint> {
        let color = self.color()?;
        Some(Tint {
            program: program(renderer)?,
            id: self.id.clone(),
            commit: self.commit,
            size,
            color,
        })
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

impl BuntState {
    /// Once a second
    pub fn night_light_tick(&mut self) {
        if self.night_light.plan(now(), Instant::now()) {
            self.save_night_light();
        }
        if self.night_light.step(Instant::now()) || self.night_light.fades() {
            self.queue_redraw_all();
        }
        let state = self.night_light.state();
        if self.dbus.snapshot(|snapshot| snapshot.night_light) != state {
            self.dbus.update(|snapshot| snapshot.night_light = state);
            self.dbus
                .send(crate::dbus::Command::NightLightChanged(state.on));
        }
    }

    /// Before each frame
    pub(crate) fn update_night_light(&mut self) {
        if self.night_light.fade.is_some() {
            self.night_light.step(Instant::now());
        }
    }

    pub fn set_night_light(&mut self, on: bool) {
        self.night_light.plan(now(), Instant::now());
        self.night_light.switch(on);
        tracing::info!("night light: {}", if on { "on" } else { "off" });
        self.save_night_light();
        self.night_light_tick();
    }

    pub fn set_night_light_schedule(&mut self, schedule: Schedule, from: u32, to: u32) {
        self.night_light
            .set_schedule(schedule, from, to, now(), Instant::now());
        tracing::info!("night light: schedule {}, {from} to {to}", schedule.name());
        self.save_night_light();
        self.night_light_tick();
    }

    pub fn set_night_light_temperature(&mut self, kelvin: u32) {
        self.night_light.prefs.temperature = kelvin.clamp(TEMPERATURES.0, TEMPERATURES.1);
        self.night_light.preview(PREVIEW, Instant::now());
        self.save_night_light();
        self.night_light_tick();
    }

    /// The slider is held or let go
    pub fn set_night_light_preview(&mut self, on: bool) {
        if on {
            self.night_light.preview(HELD_PREVIEW, Instant::now());
        } else {
            self.night_light.preview_until = None;
        }
        self.night_light_tick();
    }

    fn save_night_light(&mut self) {
        let prefs = self.night_light.prefs;
        self.prefs.night_light = (prefs != NightLightPrefs::default()).then_some(prefs);
        self.prefs.save();
    }
}

const SHADER: &str = r#"
precision mediump float;
uniform float alpha;
uniform vec3 color;
#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

void main() {
    gl_FragColor = vec4(color, 1.0);
}
"#;

/// The shader in the GL context of the renderer. None if it does not compile
struct Compiled(Option<GlesPixelProgram>);

fn program(renderer: &mut GlesRenderer) -> Option<GlesPixelProgram> {
    if let Some(Compiled(program)) = renderer.egl_context().user_data().get::<Compiled>() {
        return program.clone();
    }
    let program = renderer
        .compile_custom_pixel_shader(SHADER, &[UniformName::new("color", UniformType::_3f)])
        .inspect_err(|err| tracing::warn!("no night light: {err}"))
        .ok();
    renderer
        .egl_context()
        .user_data()
        .insert_if_missing(|| Compiled(program.clone()));
    program
}

/// Multiplies all that is under it with a colour. The damage tracker draws the scene again wherever this is drawn, so
/// no pixel is multiplied twice
#[derive(Debug)]
pub struct Tint {
    program: GlesPixelProgram,
    id: Id,
    commit: CommitCounter,
    size: Size<i32, Physical>,
    color: [f32; 3],
}

impl Element for Tint {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size((f64::from(self.size.w), f64::from(self.size.h)).into())
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        Rectangle::from_size(self.size)
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<GlesRenderer> for Tint {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        // SAFETY: the context of the frame is current. Smithay expects the blending of the last call
        frame.with_context(|gl| unsafe {
            gl.Enable(ffi::BLEND);
            gl.BlendFunc(ffi::DST_COLOR, ffi::ZERO);
        })?;
        let drawn = frame.render_pixel_shader_to(
            &self.program,
            src,
            dst,
            self.size.to_logical(1).to_buffer(1, Transform::Normal),
            Some(damage),
            1.0,
            &[Uniform::new("color", self.color)],
        );
        frame.with_context(|gl| unsafe {
            gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA);
        })?;
        drawn
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use smithay::backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer};

    use super::*;
    use crate::{render::OutputRenderElements, testing};

    const HOUR: i64 = 3600;
    const HOBART: (f64, f64) = (-42.883, 147.317);
    /// 2027-01-01 00:00 in Hobart
    const NEW_YEAR: i64 = 20_819 * 86_400 - 11 * HOUR;

    fn light(schedule: Schedule) -> NightLight {
        let mut light = NightLight::new(NightLightPrefs {
            schedule,
            ..NightLightPrefs::default()
        });
        light.zone = zone_name().map(|name| (name, Some(HOBART)));
        light
    }

    /// Without the clock of the machine: the tests set the phase
    fn at(light: &mut NightLight, now: i64, phase: Phase) {
        light.phase = Some(phase);
        light.planned_at = Some(now);
        light.plan(now, Instant::now());
    }

    #[test]
    fn places_of_time_zones() {
        let table = "# comment\nAU\t-4253+14719\tAustralia/Hobart\tTasmania\nUS\t+404251-0740023\tAmerica/New_York\tEastern\n";
        let (latitude, longitude) = find_place(table, "Australia/Hobart").unwrap();
        assert!((latitude + 42.883).abs() < 0.001 && (longitude - 147.317).abs() < 0.001);
        let (latitude, longitude) = find_place(table, "America/New_York").unwrap();
        assert!((latitude - 40.714).abs() < 0.001 && (longitude + 74.006).abs() < 0.001);
        assert_eq!(find_place(table, "Etc/UTC"), None);
        let links = "# version\nL Australia/Hobart Australia/Tasmania\nL Etc/UTC UTC\n";
        assert_eq!(
            link_target(links, "Australia/Tasmania"),
            Some("Australia/Hobart")
        );
        assert_eq!(link_target(links, "Australia/Hobart"), None);
        for bad in ["", "+", "-4253", "x+y", "-42+147", "é-é"] {
            assert_eq!(parse_place(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_night_is_from_sunset_to_sunrise() {
        let night = |hour: i64| sun_phase(NEW_YEAR + hour * HOUR, HOBART);
        assert!(night(3).night && !night(12).night && night(23).night);
        // At noon the next change is the sunset of the same day, at 23:00 the sunrise of the next
        assert_eq!((night(12).until.unwrap() - NEW_YEAR) / HOUR, 20);
        assert_eq!((night(23).until.unwrap() - NEW_YEAR) / HOUR, 24 + 5);
        assert_eq!(night(23).since, night(12).until.unwrap());
        // Weeks without a sunrise, and without a sunset
        let pole = |latitude| sun_phase(NEW_YEAR, (latitude, 0.0));
        assert!(pole(80.0).night && !pole(-80.0).night);
        assert_eq!(pole(80.0).until, None);
    }

    #[test]
    fn set_times_can_cross_midnight_or_not() {
        let at = |day: i32, minute: u32| i64::from(day) * 86_400 + i64::from(minute) * 60;
        let night =
            |hour: i64, from: u32, to: u32| times_phase(hour * HOUR, from * 60, to * 60, at);
        assert!(night(23, 22, 7).night && night(3, 22, 7).night && !night(7, 22, 7).night);
        assert_eq!(night(23, 22, 7).until, Some(31 * HOUR));
        assert_eq!(night(3, 22, 7).since, -2 * HOUR);
        assert!(night(14, 13, 15).night && !night(15, 13, 15).night);
        // The same time twice is the whole day
        assert!(night(12, 8, 8).night && night(12, 8, 8).until.is_none());
    }

    #[test]
    fn the_sun_brings_the_colour_slowly() {
        let mut light = light(Schedule::Sunset);
        let evening = Phase {
            night: true,
            since: 1000,
            until: Some(50_000),
        };
        at(&mut light, 1000, evening);
        assert_eq!(light.target, 0.0);
        at(&mut light, 1000 + SUN_RAMP / 2, evening);
        assert_eq!(light.target, 0.5);
        at(&mut light, 1000 + SUN_RAMP, evening);
        assert_eq!(light.target, 1.0);
        let morning = Phase {
            night: false,
            since: 50_000,
            until: None,
        };
        at(&mut light, 50_000 + SUN_RAMP / 4, morning);
        assert_eq!(light.target, 0.75);
        // The steps of the schedule do not fade
        light.step(Instant::now());
        at(&mut light, 50_010 + SUN_RAMP / 4, morning);
        light.step(Instant::now());
        assert!(!light.fades());
    }

    #[test]
    fn the_switch_holds_until_the_schedule_changes() {
        let evening = Phase {
            night: true,
            since: 1000,
            until: Some(50_000),
        };
        let morning = Phase {
            night: false,
            since: 50_000,
            until: Some(90_000),
        };
        let mut light = light(Schedule::Sunset);
        at(&mut light, 10_000, evening);
        light.switch(false);
        assert!(!light.on());
        assert_eq!(light.state().next, 50_000);
        at(&mut light, 49_999, evening);
        assert_eq!(light.target, 0.0);
        // At sunrise the schedule wants it off too: no colour comes back to go away slowly
        light.phase = Some(morning);
        light.planned_at = Some(50_000);
        assert!(light.plan(50_000, Instant::now()));
        assert_eq!((light.prefs.manual, light.target), (None, 0.0));
        // On by day, until the sunset, and then it just stays
        light.switch(true);
        assert_eq!(light.state().next, 90_000);
        at(
            &mut light,
            90_000,
            Phase {
                night: true,
                since: 90_000,
                until: None,
            },
        );
        assert_eq!((light.prefs.manual, light.target), (None, 1.0));
        // Off and on again goes back to the schedule, with all of the colour
        light.switch(false);
        light.switch(true);
        assert_eq!(light.prefs.manual, None);
        light.plan(90_001, Instant::now());
        assert_eq!(light.target, 1.0);
    }

    #[test]
    fn without_a_schedule_the_switch_stays() {
        let mut light = light(Schedule::Off);
        let clock = Instant::now();
        light.plan(1000, clock);
        assert!(!light.on());
        light.switch(true);
        light.plan(10_000_000, clock);
        assert_eq!(
            (light.on(), light.target, light.state().next),
            (true, 1.0, 0)
        );
        light.switch(false);
        light.plan(10_000_001, clock);
        assert_eq!(light.prefs, NightLightPrefs::default());
        assert_eq!(light.target, 0.0);
    }

    #[test]
    fn a_new_schedule_holds_at_once() {
        let mut light = light(Schedule::Off);
        let clock = Instant::now();
        // Midnight to midnight is the whole day in each time zone
        light.set_schedule(Schedule::Custom, 0, 0, 1_798_800_000, clock);
        assert!(light.on());
        assert_eq!(light.target, 1.0);
        light.set_schedule(Schedule::Off, 0, 0, 1_798_800_000, clock);
        assert_eq!(light.target, 0.0);
    }

    #[test]
    fn the_switch_fades_and_the_first_look_does_not() {
        let mut light = light(Schedule::Off);
        light.prefs.manual = Some(Manual {
            on: true,
            until: None,
        });
        let start = Instant::now();
        light.plan(0, start);
        assert!(light.step(start));
        assert!(!light.fades());
        let warm = light.color().unwrap();
        light.switch(false);
        light.plan(0, start);
        light.step(start);
        assert!(light.step(start + FADE / 2));
        let half = light.color().unwrap();
        assert!(half[2] > warm[2] && half[2] < 1.0);
        assert!(light.step(start + FADE));
        assert_eq!(light.color(), None);
        // Nothing changes, so nothing is drawn
        assert!(!light.step(start + FADE * 2));
    }

    #[test]
    fn the_slider_shows_the_colour_by_day() {
        let mut light = light(Schedule::Off);
        let clock = Instant::now();
        light.preview(PREVIEW, clock);
        light.plan(0, clock);
        assert_eq!((light.target, light.on()), (1.0, false));
        light.plan(0, clock + PREVIEW);
        assert_eq!(light.target, 0.0);
        // A value from a held slider does not make the preview shorter
        light.preview(HELD_PREVIEW, clock);
        light.preview(PREVIEW, clock);
        light.plan(0, clock + PREVIEW);
        assert_eq!(light.target, 1.0);
        light.plan(0, clock + HELD_PREVIEW);
        assert_eq!(light.target, 0.0);
    }

    /// Each pixel is multiplied one time, also where only a part is drawn again, and all goes back after it
    #[test]
    fn the_tint_multiplies_each_pixel_once() {
        let _gl = testing::gl_lock();
        let Some(mut renderer) = testing::software_renderer() else {
            eprintln!("no software EGL device; skipping");
            return;
        };
        let (width, height) = (64, 64);
        let mut picture = testing::argb(64, 64, [200, 100, 240, 255]);
        let mut buffer = MemoryRenderBuffer::from_slice(
            &picture,
            Fourcc::Argb8888,
            (width, height),
            1,
            Transform::Normal,
            None,
        );
        let mut light = light(Schedule::Off);
        light.color = [1.0, 0.5, 0.25];
        let mut frames =
            testing::Frames::with_buffers(&mut renderer, (width, height).into(), 1.0, 2);
        let mut draw = |buffer: &MemoryRenderBuffer, light: &NightLight| {
            let mut elements = vec![testing::background(&mut renderer, buffer)];
            if let Some(tint) = light.tint(&mut renderer, (width, height).into()) {
                elements.insert(0, OutputRenderElements::Tint(tint));
            }
            frames.render(&mut renderer, &elements)
        };
        let near = |pixels: &[u8], x, y, wanted: [u8; 3]| {
            let pixel = testing::pixel(pixels, 64, x, y);
            for (is, should) in pixel.iter().zip(wanted) {
                assert!(is.abs_diff(should) <= 1, "{pixel:?} instead of {wanted:?}");
            }
        };
        for _ in 0..3 {
            let pixels = draw(&buffer, &light);
            near(&pixels, 5, 5, [200, 50, 60]);
        }
        // The app draws a part of its window again, in each buffer of the screen
        for round in 0..4u8 {
            let value = 100 + round * 20;
            for y in 10..20 {
                for x in 10..20 {
                    let at = (y * 64 + x) * 4;
                    picture[at..at + 4].copy_from_slice(&[value, value, value, 255]);
                }
            }
            buffer
                .render()
                .draw(|memory| {
                    memory.copy_from_slice(&picture);
                    Ok::<_, ()>(vec![Rectangle::new((10, 10).into(), (10, 10).into())])
                })
                .unwrap();
            let pixels = draw(&buffer, &light);
            near(&pixels, 15, 15, [value, value / 2, value / 4]);
            near(&pixels, 5, 5, [200, 50, 60]);
            near(&pixels, 25, 15, [200, 50, 60]);
        }
        // Another colour, and then none
        light.color = [1.0, 1.0, 0.5];
        light.commit.increment();
        let pixels = draw(&buffer, &light);
        near(&pixels, 5, 5, [200, 100, 120]);
        light.color = [1.0; 3];
        let pixels = draw(&buffer, &light);
        near(&pixels, 5, 5, [200, 100, 240]);
    }
}
