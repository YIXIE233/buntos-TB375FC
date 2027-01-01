// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Gestures of several fingers, on the trackpad and on the touch screen.
//!
//! - Pinch and hold on the trackpad go to the app under the pointer (the protocol pointer-gestures), as scrolling does.
//!   On the touch screen the app gets the fingers themselves (touch.rs) and finds the pinch on its own.
//! - A swipe with three fingers is for the system. libinput reports it on the trackpad, touch.rs finds it on the screen.
//!   Both end in [`Tracker`] and `swipe_moved`, so they do the same. No app gets the swipe.
//! - System Settings > Trackpad picks what each direction does ([`GesturePrefs`]).
//!
//! The login screen has no gestures: it has one window and no account whose settings count.

use smithay::{
    backend::input::{
        GestureBeginEvent, GestureEndEvent, GesturePinchUpdateEvent, GestureSwipeUpdateEvent,
        InputBackend,
    },
    input::pointer,
    utils::{Logical, Point, SERIAL_COUNTER},
};

use crate::{
    prefs::{GesturePrefs, SidewaysAction, VerticalAction},
    shortcuts::{Builtin, SwitcherKey},
    state::BuntState,
    windows::Side,
};

/// Fingers of a swipe that is for the system
const FINGERS: u32 = 3;

/// How far the fingers move until the swipe counts, and from one app to the next
#[derive(Clone, Copy, Debug)]
pub struct Distances {
    pub first: f64,
    pub step: f64,
}

/// In the units of libinput (a mouse of 1000 dpi, slowed down as a trackpad): about 2.5 mm and 7 mm of a trackpad that
/// tells its size. The one of the TB375FC (105 × 63 mm) does not, so libinput takes it for one of 69 × 50 mm and the
/// fingers move 1.5 (sideways) and 1.3 times as far. libinput needs the first 2 mm and up to 110 ms to call it a swipe, so
/// little is left of a quick one: measured on 2026-12-27, 55 to 250 units
pub const TRACKPAD: Distances = Distances {
    first: 30.0,
    step: 80.0,
};

/// The way on the trackpad that moves the workspaces by one screen, in the same units: about 5 cm
const TRACKPAD_WIDTH: f64 = 600.0;

/// The way on the trackpad that opens the overview, in the same units: about 2 cm on the TB375FC
pub const TRACKPAD_LIFT: f64 = 200.0;
/// The same on the touch screen, as a part of its height: about 5 cm
pub const TOUCH_LIFT: f64 = 0.3;

/// In logical pixels of the screen: about 1 cm and 1.7 cm on the TB375FC
pub const TOUCH_SCREEN: Distances = Distances {
    first: 50.0,
    step: 80.0,
};

/// The next thing that a swipe does
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moved {
    /// Steps to the right, negative to the left. `first` is the moment at which the swipe becomes one
    Sideways {
        steps: i32,
        first: bool,
    },
    Up,
    Down,
}

/// Follows the middle of the fingers. The first direction that is far enough holds until the fingers lift
#[derive(Clone, Copy, Debug)]
pub struct Tracker {
    distances: Distances,
    total: Point<f64, Logical>,
    course: Option<Course>,
    /// Where the fingers were when the swipe began to count, in its direction
    from: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Course {
    /// The step that the fingers are at: 0 is where they started
    Sideways(i32),
    Vertical,
}

impl Tracker {
    pub fn new(distances: Distances) -> Self {
        Self {
            distances,
            total: Point::default(),
            course: None,
            from: 0.0,
        }
    }

    /// The fingers moved by `delta` since the last time
    pub fn moved_by(&mut self, delta: Point<f64, Logical>) -> Option<Moved> {
        self.moved_to(self.total + delta)
    }

    /// The fingers are at `total` now, measured from where they started
    pub fn moved_to(&mut self, total: Point<f64, Logical>) -> Option<Moved> {
        self.total = total;
        match self.course {
            None => {
                if total.x.abs().max(total.y.abs()) < self.distances.first {
                    return None;
                }
                if total.x.abs() > total.y.abs() {
                    let steps = self.step_at(total.x);
                    self.course = Some(Course::Sideways(steps));
                    self.from = self.distances.first.copysign(total.x);
                    Some(Moved::Sideways { steps, first: true })
                } else {
                    self.course = Some(Course::Vertical);
                    self.from = self.distances.first.copysign(total.y);
                    Some(if total.y < 0.0 {
                        Moved::Up
                    } else {
                        Moved::Down
                    })
                }
            }
            Some(Course::Sideways(at)) => {
                let now = self.step_at(total.x);
                self.course = Some(Course::Sideways(now));
                (now != at).then_some(Moved::Sideways {
                    steps: now - at,
                    first: false,
                })
            }
            // Up and down do one thing for each swipe
            Some(Course::Vertical) => None,
        }
    }

    /// How far a swipe to the left or right came since it counts, to the right. So the picture starts to move from its place
    pub fn sideways(&self) -> Option<f64> {
        let Some(Course::Sideways(_)) = self.course else {
            return None;
        };
        // From the side on which it started: back over the start, it goes on to the other side
        Some(self.total.x - self.from)
    }

    /// The same for a swipe up or down, to the bottom
    pub fn vertical(&self) -> Option<f64> {
        (self.course == Some(Course::Vertical)).then_some(self.total.y - self.from)
    }

    fn step_at(&self, x: f64) -> i32 {
        let beyond = x.abs() - self.distances.first;
        if beyond < 0.0 {
            return 0;
        }
        let steps = 1 + (beyond / self.distances.step) as i32;
        if x < 0.0 { -steps } else { steps }
    }
}

/// State of the gestures (BuntState::gestures)
#[derive(Debug, Default)]
pub struct Gestures {
    /// Three fingers swipe on the trackpad
    swipe: Option<Tracker>,
    /// The app under the pointer got the begin of a pinch or a hold, so it gets the end too
    pinching: bool,
    holding: bool,
    /// This swipe opened the app switcher. It closes when the fingers lift
    switching: bool,
    /// This swipe moves the workspaces. They go to their place when the fingers lift
    sliding: bool,
    /// This swipe opens or closes the overview. It goes on when the fingers lift
    lifting: bool,
}

impl GesturePrefs {
    /// Whether a swipe in this direction does something
    pub fn uses(&self, moved: Moved) -> bool {
        match moved {
            Moved::Sideways { .. } => self.sideways != SidewaysAction::Off,
            Moved::Up => self.up != VerticalAction::Off,
            Moved::Down => self.down != VerticalAction::Off,
        }
    }
}

impl BuntState {
    pub fn gesture_prefs(&self) -> GesturePrefs {
        self.prefs.gestures.unwrap_or_default()
    }

    /// The settings as they count now: with one workspace a swipe that switches them is off, and an app gets the fingers
    pub(crate) fn swipe_prefs(&self) -> GesturePrefs {
        let mut prefs = self.gesture_prefs();
        if prefs.sideways == SidewaysAction::Workspaces && self.workspaces.count == 1 {
            prefs.sideways = SidewaysAction::Off;
        }
        // Up and down both close the open overview. The windows do not get the other swipes
        if self.overview_takes_input() {
            if prefs.sideways != SidewaysAction::Workspaces {
                prefs.sideways = SidewaysAction::Off;
            }
            (prefs.up, prefs.down) = (VerticalAction::Overview, VerticalAction::Overview);
        }
        prefs
    }

    pub fn set_gesture_prefs(&mut self, prefs: GesturePrefs) {
        self.prefs.gestures = Some(prefs);
        self.prefs.save();
        self.dbus.update(|snapshot| snapshot.gestures = prefs);
        tracing::info!("gestures: {prefs:?}");
    }

    /// Whether swipes are for the system now: not on the login screen, not while the screen is locked or a person picks
    /// the area of a screenshot
    pub(crate) fn swipes_work(&self) -> bool {
        !self.config.session.exit_with_shell
            && !self.session_lock.is_locked()
            && self.screenshot_area.is_none()
    }

    /// The swipe came this far
    pub(crate) fn swipe_moved(&mut self, moved: Moved) {
        let prefs = self.swipe_prefs();
        match (moved, prefs.sideways) {
            // The mark in the switcher follows the fingers
            (Moved::Sideways { steps, .. }, SidewaysAction::SwitchApps) => {
                let open = self.switching_apps();
                let step = if steps < 0 {
                    Builtin::PreviousApp
                } else {
                    Builtin::NextApp
                };
                for _ in 0..steps.unsigned_abs() {
                    self.run(step);
                }
                // A switcher that ⌘⇥ opened stays until ⌘ is up
                self.gestures.switching |= !open && self.switching_apps();
            }
            (Moved::Sideways { steps, first: true }, SidewaysAction::Halves) => {
                self.run(Builtin::Snap(if steps < 0 {
                    Side::Left
                } else {
                    Side::Right
                }));
            }
            (Moved::Sideways { .. }, _) => {}
            (Moved::Up, _) => self.run_vertical(prefs.up, false),
            (Moved::Down, _) => self.run_vertical(prefs.down, true),
        }
    }

    fn run_vertical(&mut self, action: VerticalAction, down: bool) {
        match action {
            VerticalAction::AllApps => self.run(Builtin::ShowLauncher),
            VerticalAction::Maximize => self.run(Builtin::ToggleMaximized),
            VerticalAction::Minimize => self.run(Builtin::Minimize),
            VerticalAction::AgentTerminal => self.toggle_agent_terminal(),
            // The agent terminal is over the windows, so it goes first. The next swipe opens the overview
            VerticalAction::Overview if self.agent_terminal_shown() => self.hide_agent_terminal(),
            VerticalAction::Overview => self.gestures.lifting = self.lift_overview(down),
            VerticalAction::Off => {}
        }
    }

    /// The swipe moves the workspaces by `moved`, a part of the width of the screen
    pub(crate) fn swipe_slides(&mut self, moved: f64) {
        if self.swipe_prefs().sideways == SidewaysAction::Workspaces && self.swipes_work() {
            self.gestures.sliding = true;
            self.drag_workspaces(moved);
        }
    }

    /// The swipe moves the overview by `moved`, a part of its way, to the bottom
    pub(crate) fn swipe_lifts(&mut self, moved: f64) {
        if self.gestures.lifting {
            self.drag_overview(moved);
        }
    }

    /// The fingers are up: the marked app comes to the front
    pub(crate) fn swipe_ended(&mut self) {
        if std::mem::take(&mut self.gestures.sliding) {
            self.release_workspaces(!self.swipes_work());
        }
        if std::mem::take(&mut self.gestures.lifting) {
            self.release_overview(!self.swipes_work());
        }
        if !std::mem::take(&mut self.gestures.switching) {
            return;
        }
        if self.session_lock.is_locked() {
            self.switcher_key_pressed(SwitcherKey::Cancel);
        } else {
            self.finish_switching();
        }
    }

    /// The swipe ends without a choice: the screen locks, or the touch screen is gone
    pub(crate) fn swipe_abandoned(&mut self) {
        if std::mem::take(&mut self.gestures.sliding) {
            self.release_workspaces(true);
        }
        if std::mem::take(&mut self.gestures.lifting) {
            self.release_overview(true);
        }
        if std::mem::take(&mut self.gestures.switching) {
            self.switcher_key_pressed(SwitcherKey::Cancel);
        }
    }

    pub(crate) fn on_swipe_begin<I: InputBackend>(&mut self, event: impl GestureBeginEvent<I>) {
        self.gestures.swipe =
            (event.fingers() == FINGERS && self.swipes_work()).then(|| Tracker::new(TRACKPAD));
    }

    pub(crate) fn on_swipe_update<I: InputBackend>(
        &mut self,
        event: impl GestureSwipeUpdateEvent<I>,
    ) {
        if !self.swipes_work() {
            self.gestures.swipe = None;
        }
        let moved = self
            .gestures
            .swipe
            .as_mut()
            .and_then(|swipe| swipe.moved_by(event.delta()));
        if let Some(moved) = moved {
            self.swipe_moved(moved);
        }
        if let Some(x) = self.gestures.swipe.as_ref().and_then(Tracker::sideways) {
            self.swipe_slides(x / TRACKPAD_WIDTH);
        }
        if let Some(y) = self.gestures.swipe.as_ref().and_then(Tracker::vertical) {
            self.swipe_lifts(y / TRACKPAD_LIFT);
        }
    }

    /// libinput also calls a swipe cancelled when the fingers do not lift at the same time. The app that is marked then
    /// is still the one that the person saw last
    pub(crate) fn on_swipe_end(&mut self) {
        self.gestures.swipe = None;
        self.swipe_ended();
    }

    pub(crate) fn on_pinch_begin<I: InputBackend>(&mut self, event: impl GestureBeginEvent<I>) {
        if !self.gesture_prefs().pinch {
            return;
        }
        self.pointer_reenters(event.time_msec());
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        self.gestures.pinching = true;
        pointer.gesture_pinch_begin(
            self,
            &pointer::GesturePinchBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: event.time_msec(),
                fingers: event.fingers(),
            },
        );
    }

    pub(crate) fn on_pinch_update<I: InputBackend>(
        &mut self,
        event: impl GesturePinchUpdateEvent<I>,
    ) {
        if !self.gestures.pinching {
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_pinch_update(
                self,
                &pointer::GesturePinchUpdateEvent {
                    time: event.time_msec(),
                    delta: event.delta(),
                    scale: event.scale(),
                    rotation: event.rotation(),
                },
            );
        }
    }

    pub(crate) fn on_pinch_end<I: InputBackend>(&mut self, event: impl GestureEndEvent<I>) {
        if !std::mem::take(&mut self.gestures.pinching) {
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_pinch_end(
                self,
                &pointer::GesturePinchEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                    cancelled: event.cancelled(),
                },
            );
        }
    }

    /// Fingers that rest on the trackpad stop a page that still scrolls by itself. Three fingers are the start of a swipe
    pub(crate) fn on_hold_begin<I: InputBackend>(&mut self, event: impl GestureBeginEvent<I>) {
        if event.fingers() >= FINGERS {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        self.gestures.holding = true;
        pointer.gesture_hold_begin(
            self,
            &pointer::GestureHoldBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: event.time_msec(),
                fingers: event.fingers(),
            },
        );
    }

    pub(crate) fn on_hold_end<I: InputBackend>(&mut self, event: impl GestureEndEvent<I>) {
        if !std::mem::take(&mut self.gestures.holding) {
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_hold_end(
                self,
                &pointer::GestureHoldEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                    cancelled: event.cancelled(),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HERE: Distances = Distances {
        first: 50.0,
        step: 80.0,
    };

    fn swipe(path: &[(f64, f64)]) -> Vec<Moved> {
        let mut tracker = Tracker::new(HERE);
        path.iter()
            .filter_map(|at| tracker.moved_to((*at).into()))
            .collect()
    }

    #[test]
    fn up_and_down_count_once() {
        assert_eq!(swipe(&[(0.0, -49.0)]), []);
        assert_eq!(
            swipe(&[(5.0, -50.0), (5.0, -300.0), (0.0, 0.0), (0.0, 200.0)]),
            [Moved::Up]
        );
        assert_eq!(swipe(&[(0.0, 60.0), (300.0, 60.0)]), [Moved::Down]);
    }

    #[test]
    fn sideways_steps_follow_the_fingers_there_and_back() {
        let side = |steps, first| Moved::Sideways { steps, first };
        assert_eq!(
            swipe(&[
                (49.0, 0.0),
                (50.0, 0.0),
                (129.0, 0.0),
                (130.0, 200.0),
                (60.0, 0.0),
                (10.0, 0.0),
                (-50.0, 0.0),
            ]),
            [
                side(1, true),
                side(1, false),
                side(-1, false),
                side(-1, false),
                side(-1, false),
            ]
        );
        // A quick swipe jumps over several steps at once
        assert_eq!(swipe(&[(-210.0, 0.0)]), [side(-3, true)]);
    }

    #[test]
    fn the_workspaces_start_at_their_place() {
        let mut tracker = Tracker::new(HERE);
        tracker.moved_to((-40.0, 0.0).into());
        assert_eq!(tracker.sideways(), None);
        tracker.moved_to((-55.0, 5.0).into());
        assert_eq!(tracker.sideways(), Some(-5.0));
        tracker.moved_to((-350.0, 90.0).into());
        assert_eq!(tracker.sideways(), Some(-300.0));
        tracker.moved_to((20.0, 0.0).into());
        assert_eq!(tracker.sideways(), Some(70.0));
        let mut up = Tracker::new(HERE);
        up.moved_to((0.0, -80.0).into());
        assert_eq!(up.sideways(), None);
    }

    #[test]
    fn small_movements_add_up() {
        let mut tracker = Tracker::new(HERE);
        let moved: Vec<Moved> = (0..10)
            .filter_map(|_| tracker.moved_by((0.0, -9.0).into()))
            .collect();
        assert_eq!(moved, [Moved::Up]);
    }

    #[test]
    fn a_direction_that_is_off_is_not_used() {
        let prefs = GesturePrefs {
            sideways: SidewaysAction::Off,
            down: VerticalAction::Off,
            ..GesturePrefs::default()
        };
        assert!(prefs.uses(Moved::Up));
        assert!(!prefs.uses(Moved::Down));
        assert!(!prefs.uses(Moved::Sideways {
            steps: 1,
            first: true
        }));
    }

    #[test]
    fn a_swipe_up_or_down_moves_the_overview_from_where_it_counts() {
        let mut tracker = Tracker::new(HERE);
        assert_eq!(tracker.moved_to((5.0, -40.0).into()), None);
        assert_eq!(tracker.vertical(), None);
        assert_eq!(tracker.moved_to((5.0, -60.0).into()), Some(Moved::Up));
        assert_eq!(tracker.vertical(), Some(-10.0));
        assert_eq!(tracker.sideways(), None);
        // Back over the start, it goes on
        assert_eq!(tracker.moved_to((5.0, 20.0).into()), None);
        assert_eq!(tracker.vertical(), Some(70.0));
        let mut tracker = Tracker::new(HERE);
        assert_eq!(tracker.moved_to((0.0, 80.0).into()), Some(Moved::Down));
        assert_eq!(tracker.vertical(), Some(30.0));
    }
}
