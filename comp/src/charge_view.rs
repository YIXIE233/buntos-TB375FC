// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The battery level on the built-in screen for a moment, when a charger is plugged in during a sleep.
//!
//! The suspend job of the device (bsp/lenovo-tb375fc, charge-sleep) decides when, and for how long. It writes [`FILE`]
//! while the system is up between two sleeps. The compositor then turns the built-in screen on, and the lock screen
//! draws the level (greeter/src/lock/charge.rs). The device still sleeps for logind, so all input goes on being dropped
//! (udev.rs, idle_event): a touch or a key ends the job, and that wakes the screens as always.
//!
//! - The light comes a moment after the screen, and goes a moment before it. So the lock screen has drawn the level
//!   before anybody sees it, and has drawn itself again before the next wake-up shows it
//! - The job sleeps only when the screen is off. On the TB375FC a sleep with the screen on can reset the tablet
//! - Not with a closed lid, not on a screen that is not locked, and not where no job writes the file

use std::time::{Duration, Instant};

pub const FILE: &str = "/run/buntos/charge-view";
/// How often to look for the file. Only from the start of a sleep to its end, and the programs of the session do not run
/// while the system sleeps
pub const LOOK: Duration = Duration::from_millis(100);
/// From the screen to its light
const LIGHT_AFTER: Duration = Duration::from_millis(400);
/// From the end of the light to the end of the screen
const OFF_AFTER: Duration = Duration::from_millis(200);

/// What the file says
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    /// Show the level
    Show,
    /// A person ended the sleep. A screen that is on stays on until the end of the sleep gives it to the lock screen
    Stay,
    Nothing,
}

pub fn asked(file: Option<&str>) -> Asked {
    match file.map(|text| text.split_whitespace().next()) {
        Some(Some("show")) => Asked::Show,
        Some(Some("end")) => Asked::Stay,
        _ => Asked::Nothing,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    Off,
    /// The screen is on without its light, since then
    Dark(Instant),
    Lit,
    /// The light is off again, since then
    Ending(Instant),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    ScreenOn,
    LightOn,
    LightOff,
    ScreenOff,
}

impl View {
    /// The next state, and what to do for it
    pub fn step(self, asked: Asked, now: Instant) -> (Self, Option<Act>) {
        let passed = |since: Instant, time| now.saturating_duration_since(since) >= time;
        match self {
            Self::Off if asked == Asked::Show => (Self::Dark(now), Some(Act::ScreenOn)),
            Self::Dark(_) if asked == Asked::Nothing => (Self::Off, Some(Act::ScreenOff)),
            Self::Dark(since) if passed(since, LIGHT_AFTER) => (Self::Lit, Some(Act::LightOn)),
            Self::Lit if asked == Asked::Nothing => (Self::Ending(now), Some(Act::LightOff)),
            Self::Ending(since) if passed(since, OFF_AFTER) => (Self::Off, Some(Act::ScreenOff)),
            same => (same, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_read() {
        assert_eq!(asked(Some("show 63 charging\n")), Asked::Show);
        assert_eq!(asked(Some("end\n")), Asked::Stay);
        assert_eq!(asked(Some("")), Asked::Nothing);
        assert_eq!(asked(None), Asked::Nothing);
    }

    #[test]
    fn the_light_is_on_only_inside_the_time_of_the_screen() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let (view, act) = View::Off.step(Asked::Show, at(0));
        assert_eq!(act, Some(Act::ScreenOn));
        assert_eq!(view.step(Asked::Show, at(300)), (view, None));
        let (view, act) = view.step(Asked::Show, at(400));
        assert_eq!((view, act), (View::Lit, Some(Act::LightOn)));
        assert_eq!(view.step(Asked::Show, at(5000)), (view, None));
        let (view, act) = view.step(Asked::Nothing, at(5400));
        assert_eq!(act, Some(Act::LightOff));
        assert_eq!(view.step(Asked::Nothing, at(5500)), (view, None));
        // Also if the level is asked for again meanwhile
        assert_eq!(
            view.step(Asked::Show, at(5600)),
            (View::Off, Some(Act::ScreenOff))
        );
    }

    #[test]
    fn a_person_keeps_a_screen_that_is_on_but_turns_none_on() {
        let now = Instant::now();
        assert_eq!(View::Off.step(Asked::Stay, now), (View::Off, None));
        assert_eq!(View::Lit.step(Asked::Stay, now), (View::Lit, None));
    }

    #[test]
    fn a_charger_that_goes_at_once_shows_nothing() {
        let now = Instant::now();
        assert_eq!(
            View::Dark(now).step(Asked::Nothing, now),
            (View::Off, Some(Act::ScreenOff))
        );
    }
}
