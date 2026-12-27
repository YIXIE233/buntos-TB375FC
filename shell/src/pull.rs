// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A panel of the menu bar (Control Center, Notification Center) moves with a finger. It comes down from the menu bar
//! under a finger that pulls (bar_swipe.rs), and a finger that pushes up on the open panel takes it back. When the finger
//! lifts, the panel goes on at the speed of the finger, to its place or back under the menu bar. A finger that lands on
//! it on the way catches it.
//!
//! - Only the finished picture moves: the popover keeps its place and its size, and [`Slot`] draws its child higher up.
//!   The edge of the popover, just under the menu bar, cuts off the rest. GTK draws the widgets again for a new size, and
//!   that takes far too long for each frame (docs/issues/desktop.md, "The app drawer opens slowly").
//! - A finger that moves a slider or scrolls the list keeps doing that: these widgets claim it first.
//! - A tap on the item in the menu bar opens the panel as before, and a tap outside closes it at once.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Rc,
};

use gtk4::{self as gtk, gdk, glib, prelude::*};

/// A finger that moved less than this in each direction did not swipe: it is a tap
pub const TAP: f64 = 16.0;
/// A slow finger takes the panel this far (about 2 cm on the TB375FC), or the panel goes back
const FAR: f64 = 88.0;
/// From this speed on, in px per second, only the direction of the finger counts
const FLICK: f64 = 300.0;
/// The speed is that of the last moments before the finger lifts, in ms
const RECENT: u32 = 80;
/// Room under the panel that still belongs to it, for a finger that pushes it up from below
const REACH: i32 = 72;

/// How strong the spring is, per second. From rest the panel is 95% there after 0.24 s
const STRENGTH: f64 = 20.0;
/// Closer than this the panel is at its place
const REST: f64 = 0.25;
/// With only this much of the panel left on the screen, nothing of it can be seen: the empty edge around the controls
const EDGE: f64 = 8.0;

/// A finger that holds the panel. All places are heights in px, down is positive
struct Finger {
    start: f64,
    /// Where the finger took the panel, and how much of the panel was shown then
    grip: (f64, f64),
    /// Where the panel goes if the finger does not decide
    open: bool,
    /// The last places of the finger and their times in ms
    track: VecDeque<(u32, f64)>,
}

impl Finger {
    fn new(start: f64, grip: (f64, f64), open: bool) -> Self {
        Self {
            start,
            grip,
            open,
            track: VecDeque::new(),
        }
    }

    /// How much of the panel is shown with the finger here
    fn moved(&mut self, y: f64, time: u32) -> f64 {
        self.track.push_back((time, y));
        while self
            .track
            .front()
            .is_some_and(|(then, _)| time.wrapping_sub(*then) > RECENT)
        {
            self.track.pop_front();
        }
        self.grip.1 + y - self.grip.0
    }

    /// The speed in px per second of a finger that lifts at this time. A finger that rested before has none
    fn speed(&self, time: u32) -> f64 {
        let recent = |(then, _): &&(u32, f64)| time.wrapping_sub(*then) <= RECENT;
        let (Some((from, y0)), Some((to, y1))) =
            (self.track.iter().find(recent), self.track.back())
        else {
            return 0.0;
        };
        match to.wrapping_sub(*from) {
            0 => 0.0,
            took => (y1 - y0) * 1000.0 / f64::from(took),
        }
    }

    /// Whether the panel opens when the finger lifts at this speed
    fn opens(&self, speed: f64) -> bool {
        let way = self.track.back().map_or(0.0, |(_, y)| y - self.start);
        if speed.abs() >= FLICK {
            speed > 0.0
        } else if way.abs() >= FAR {
            way > 0.0
        } else {
            self.open
        }
    }
}

/// Takes the panel to its place after the finger lifts. It starts at the speed of the finger and is critically damped: it
/// gets slower all the way and does not swing
#[derive(Clone, Copy)]
struct Spring {
    /// The distance to its place at the start, and how fast that changes in a second
    from: f64,
    speed: f64,
    /// In µs, as the frame clock
    since: i64,
}

impl Spring {
    /// The distance that is left
    fn left(&self, now: i64) -> f64 {
        let t = (now - self.since).max(0) as f64 / 1e6;
        let push = self.speed + STRENGTH * self.from;
        let left = (self.from + push * t) * (-STRENGTH * t).exp();
        // A fast finger with a short way left would take it past its place. It stops there
        if left * self.from <= 0.0 { 0.0 } else { left }
    }
}

/// How much of a panel of this height is shown, and whether the way ends there
fn on_the_way(spring: &Spring, open: bool, height: f64, now: i64) -> (f64, bool) {
    let left = spring.left(now);
    let shown = if open { height + left } else { left };
    let shown = shown.clamp(0.0, height);
    let there = if open { REST } else { EDGE };
    // A finger that lifts on its way out still takes the panel away from its place for a moment
    let arrived = left.abs() < there && spring.left(now + 1000).abs() <= left.abs();
    (shown, arrived)
}

mod slot {
    use std::cell::Cell;

    use gtk4::{self as gtk, glib, graphene, prelude::*, subclass::prelude::*};

    #[derive(Default)]
    pub struct Imp {
        /// How far above its place the child is drawn
        pub up: Cell<f64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Imp {
        const NAME: &'static str = "BuntPullSlot";
        type Type = super::Slot;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Imp {
        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for Imp {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            self.obj()
                .first_child()
                .map_or(gtk::SizeRequestMode::ConstantSize, |child| {
                    child.request_mode()
                })
        }

        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let Some(child) = self.obj().first_child() else {
                return (0, 0, -1, -1);
            };
            if orientation == gtk::Orientation::Horizontal {
                let (min, natural, _, _) = child.measure(orientation, -1);
                return (min, natural, -1, -1);
            }
            let (min, natural, _, _) = child.measure(orientation, for_size);
            // A screen without this room gives less
            (min, natural + super::REACH, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _baseline: i32) {
            if let Some(child) = self.obj().first_child() {
                let (_, natural, _, _) = child.measure(gtk::Orientation::Vertical, width);
                child.allocate(width, natural.min(height), -1, None);
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let slot = self.obj();
            let Some(child) = slot.first_child() else {
                return;
            };
            let up = self.up.get();
            if up > 0.0 {
                // Whole pixels, so that the letters stay sharp and come from the cache
                let scale = slot
                    .native()
                    .and_then(|native| native.surface())
                    .map_or(1.0, |surface| surface.scale());
                let up = (up * scale).round() / scale;
                snapshot.translate(&graphene::Point::new(0.0, -up as f32));
            }
            slot.snapshot_child(&child, snapshot);
        }
    }
}

glib::wrapper! {
    /// Holds the content of the popover and draws it higher up while it moves
    pub struct Slot(ObjectSubclass<slot::Imp>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Slot {
    fn new() -> Self {
        glib::Object::new()
    }

    fn set_up(&self, up: f64) {
        use gtk::subclass::prelude::ObjectSubclassIsExt;
        if self.imp().up.replace(up) != up {
            self.queue_draw();
        }
    }

    fn up(&self) -> f64 {
        use gtk::subclass::prelude::ObjectSubclassIsExt;
        self.imp().up.get()
    }

    /// The room under the child
    fn reach(&self) -> i32 {
        self.first_child()
            .map_or(0, |child| (self.height() - child.height()).max(0))
    }
}

/// The movement of one popover. A copy moves the same popover
#[derive(Clone)]
pub struct Pull(Rc<Inner>);

struct Inner {
    popover: gtk::Popover,
    slot: Slot,
    drag: gtk::GestureDrag,
    finger: RefCell<Option<Finger>>,
    /// The way that is left after a finger, and whether it opens the panel
    spring: Cell<Option<(Spring, bool)>>,
    tick: RefCell<Option<gtk::TickCallbackId>>,
}

impl Pull {
    /// The popover has its content already
    pub fn new(popover: &gtk::Popover) -> Self {
        let slot = Slot::new();
        if let Some(child) = popover.child() {
            popover.set_child(gtk::Widget::NONE);
            child.set_parent(&slot);
        }
        popover.set_child(Some(&slot));
        let drag = gtk::GestureDrag::builder()
            .touch_only(true)
            .propagation_phase(gtk::PropagationPhase::Bubble)
            .build();
        let pull = Self(Rc::new(Inner {
            popover: popover.clone(),
            slot,
            drag,
            finger: RefCell::default(),
            spring: Cell::default(),
            tick: RefCell::default(),
        }));
        pull.follow_the_bar();
        pull.follow_the_panel();
        pull.close_from_below();
        let weak = Rc::downgrade(&pull.0);
        popover.connect_unmap(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.reset();
            }
        });
        pull
    }

    /// The finger of `drag` went down from the menu bar by `dy`: opens the panel of `button`, under the finger
    pub fn begin(&self, button: &gtk::MenuButton, drag: &gtk::GestureDrag, dy: f64) {
        if button.is_active() {
            return;
        }
        // The popover takes the input, so `drag` ends in popup(). Read it first
        let event = drag
            .last_updated_sequence()
            .and_then(|sequence| drag.last_event(Some(&sequence)));
        let Some((_, y)) = event.as_ref().and_then(gdk::Event::position) else {
            return button.popup();
        };
        let time = drag.current_event_time();
        // Nothing of the panel shows before the first place of the finger counts
        self.0.slot.set_up(f64::from(i16::MAX));
        button.popup();
        if !self.0.popover.is_mapped() {
            return self.0.reset();
        }
        // The panel follows the finger. Its own way to appear (popups.rs) would fade it
        self.0.popover.remove_css_class("drop-in");
        let start = y - dy;
        let mut finger = Finger::new(start, (start + TAP, 0.0), false);
        let shown = finger.moved(y, time);
        self.0.finger.replace(Some(finger));
        self.0.show(shown);
    }

    /// The finger that pulls started on the menu bar, and its events still belong to that surface. GTK gives them to the
    /// popover, because the popover has the grab. Gestures ignore events of another surface, so this reads them itself
    fn follow_the_bar(&self) {
        let events = gtk::EventControllerLegacy::new();
        events.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&self.0);
        events.connect_event(move |_, event| {
            let Some(inner) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if event.surface() == inner.popover.surface() || inner.finger.borrow().is_none() {
                return glib::Propagation::Proceed;
            }
            match event.event_type() {
                gdk::EventType::TouchUpdate => {
                    if let Some((_, y)) = event.position() {
                        inner.moved(y, event.time());
                    }
                }
                gdk::EventType::TouchEnd | gdk::EventType::TouchCancel => inner.lift(event.time()),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.0.popover.add_controller(events);
    }

    /// A finger on the panel pushes it up, or catches it on its way
    fn follow_the_panel(&self) {
        let drag = &self.0.drag;
        let weak = Rc::downgrade(&self.0);
        drag.connect_drag_begin(move |drag, _, _| {
            // Capture: the panel is on its way, and the finger does not touch what is under it
            if let Some(inner) = weak.upgrade()
                && drag.propagation_phase() == gtk::PropagationPhase::Capture
            {
                drag.set_state(gtk::EventSequenceState::Claimed);
                inner.catch(0.0, drag.current_event_time());
            }
        });
        let weak = Rc::downgrade(&self.0);
        drag.connect_drag_update(move |drag, dx, dy| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let time = drag.current_event_time();
            if inner.finger.borrow().is_some() {
                inner.moved(dy, time);
            } else if -dy >= TAP && -dy > dx.abs() {
                drag.set_state(gtk::EventSequenceState::Claimed);
                inner.catch(dy, time);
            }
        });
        let weak = Rc::downgrade(&self.0);
        drag.connect_drag_end(move |drag, _, _| {
            if let Some(inner) = weak.upgrade() {
                inner.lift(drag.current_event_time());
            }
        });
        self.0.popover.add_controller(drag.clone());
    }

    /// The room under the panel ([`REACH`]) looks like the outside, so a tap there closes the panel too
    fn close_from_below(&self) {
        let click = gtk::GestureClick::builder().button(0).build();
        let below = {
            let weak = Rc::downgrade(&self.0);
            move |y: f64| weak.upgrade().filter(|inner| y > inner.height())
        };
        let pressed = below.clone();
        click.connect_pressed(move |click, _, _, y| {
            // A finger may still push. The mouse closes at the press, as outside
            let touch = click
                .current_event_device()
                .is_some_and(|device| device.source() == gdk::InputSource::Touchscreen);
            if let Some(inner) = pressed(y).filter(|_| !touch) {
                inner.popover.popdown();
            }
        });
        click.connect_released(move |_, _, _, y| {
            if let Some(inner) = below(y) {
                inner.popover.popdown();
            }
        });
        self.0.popover.add_controller(click);
    }
}

impl Inner {
    /// The height of the panel without the room under it
    fn height(&self) -> f64 {
        let height = match self.popover.height() {
            // It opens in this moment
            0 => self.popover.measure(gtk::Orientation::Vertical, -1).1 - REACH,
            height => height - self.slot.reach(),
        };
        f64::from(height)
    }

    fn show(&self, shown: f64) {
        self.slot.set_up((self.height() - shown).max(0.0));
    }

    /// A finger takes the panel where it is now. `y` counts from the place where the finger landed
    fn catch(&self, y: f64, time: u32) {
        let open = self.spring.get().is_none_or(|(_, open)| open);
        self.stop();
        let shown = (self.height() - self.slot.up()).max(0.0);
        let mut finger = Finger::new(0.0, (y, shown), open);
        finger.moved(y, time);
        self.finger.replace(Some(finger));
    }

    fn moved(&self, y: f64, time: u32) {
        let shown = self
            .finger
            .borrow_mut()
            .as_mut()
            .map(|finger| finger.moved(y, time));
        if let Some(shown) = shown {
            self.show(shown);
        }
    }

    /// The finger is gone: the panel goes on by itself
    fn lift(self: &Rc<Self>, time: u32) {
        let Some(finger) = self.finger.take() else {
            return;
        };
        let speed = finger.speed(time);
        let open = finger.opens(speed);
        let up = self.slot.up().min(self.height());
        let from = if open { -up } else { self.height() - up };
        let spring = Spring {
            from,
            speed,
            since: glib::monotonic_time(),
        };
        self.spring.set(Some((spring, open)));
        let animate = self.popover.settings().is_gtk_enable_animations();
        if !animate || from == 0.0 {
            return self.arrive(open);
        }
        self.drag
            .set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        let tick = self.popover.add_tick_callback(move |_, clock| {
            if let Some(inner) = weak.upgrade() {
                inner.step(clock.frame_time());
            }
            glib::ControlFlow::Continue
        });
        self.tick.replace(Some(tick));
    }

    /// One frame of the way
    fn step(&self, now: i64) {
        let Some((spring, open)) = self.spring.get() else {
            return;
        };
        let (shown, there) = on_the_way(&spring, open, self.height(), now);
        if there {
            return self.arrive(open);
        }
        self.show(shown);
        // Almost there: a tap goes to the control under the finger again
        if open && spring.left(now).abs() < TAP {
            self.drag
                .set_propagation_phase(gtk::PropagationPhase::Bubble);
        }
    }

    fn arrive(&self, open: bool) {
        self.stop();
        if open {
            self.slot.set_up(0.0);
        } else {
            self.popover.popdown();
        }
    }

    fn stop(&self) {
        self.spring.set(None);
        if let Some(tick) = self.tick.take() {
            tick.remove();
        }
        self.drag
            .set_propagation_phase(gtk::PropagationPhase::Bubble);
    }

    /// The popover is gone. The next one starts at its place
    fn reset(&self) {
        self.stop();
        self.finger.take();
        self.slot.set_up(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEIGHT: f64 = 524.0;
    /// 120 Hz, in µs
    const FRAME: i64 = 8333;

    /// A finger that starts at 14 on the menu bar and goes down by `way` in `ms`, with a place each 8 ms
    fn pulls(way: f64, ms: u32) -> (Finger, u32) {
        let mut finger = Finger::new(14.0, (14.0 + TAP, 0.0), false);
        goes(&mut finger, (14.0, 14.0 + way), (1000, 1000 + ms));
        (finger, 1000 + ms)
    }

    fn goes(finger: &mut Finger, (from, to): (f64, f64), (start, end): (u32, u32)) {
        for time in (start..=end).step_by(8) {
            let part = f64::from(time - start) / f64::from(end - start);
            finger.moved(from + (to - from) * part, time);
        }
    }

    fn opens(finger: &Finger, time: u32) -> bool {
        finger.opens(finger.speed(time))
    }

    /// How much is shown in each frame until the panel arrives
    fn frames(from: f64, speed: f64, open: bool) -> Vec<f64> {
        let spring = Spring {
            from,
            speed,
            since: 0,
        };
        let mut way = Vec::new();
        for frame in 0.. {
            let (shown, there) = on_the_way(&spring, open, HEIGHT, frame * FRAME);
            way.push(shown);
            if there {
                break;
            }
            assert!(frame < 90, "{from} at {speed}: still moves");
        }
        way
    }

    #[test]
    fn the_panel_follows_the_finger() {
        let mut finger = Finger::new(14.0, (30.0, 0.0), false);
        assert_eq!(finger.moved(30.0, 1), 0.0);
        assert_eq!(finger.moved(230.0, 2), 200.0);
        assert_eq!(finger.moved(130.0, 3), 100.0);
        // A finger that pushes up takes the open panel where it is
        let mut finger = Finger::new(0.0, (-16.0, HEIGHT), true);
        assert_eq!(finger.moved(-16.0, 1), HEIGHT);
        assert_eq!(finger.moved(-116.0, 2), HEIGHT - 100.0);
    }

    #[test]
    fn a_short_pull_goes_back_and_a_long_or_fast_one_opens() {
        // Slow: 200 px per second
        for (way, open) in [(20.0, false), (80.0, false), (90.0, true), (400.0, true)] {
            let (finger, end) = pulls(way, (way * 5.0) as u32);
            assert_eq!(opens(&finger, end), open, "{way}");
        }
        // A flick of 50 px in 48 ms
        let (finger, end) = pulls(50.0, 48);
        assert!(opens(&finger, end));
        // The same finger rests before it lifts
        assert_eq!(finger.speed(end + 200), 0.0);
        assert!(!opens(&finger, end + 200));
    }

    #[test]
    fn a_push_up_closes_in_the_same_way() {
        for (way, ms, open) in [
            (-80.0, 400, true),
            (-96.0, 480, false),
            (-50.0, 48, false),
            // A finger that goes down on the open panel changes nothing
            (60.0, 48, true),
        ] {
            let mut finger = Finger::new(0.0, (-16.0, HEIGHT), true);
            goes(&mut finger, (0.0, way), (1000, 1000 + ms));
            assert_eq!(opens(&finger, 1000 + ms), open, "{way} in {ms} ms");
        }
    }

    #[test]
    fn the_last_direction_counts_when_the_finger_is_fast() {
        let (mut finger, end) = pulls(400.0, 800);
        goes(&mut finger, (414.0, 314.0), (end + 8, end + 108));
        assert!(!opens(&finger, end + 108));
        // The time of the events starts again at 0 after 49 days
        let mut finger = Finger::new(0.0, (16.0, 0.0), false);
        for step in 0..8_u32 {
            finger.moved(
                f64::from(step) * 8.0,
                (u32::MAX - 20).wrapping_add(step * 8),
            );
        }
        let speed = finger.speed((u32::MAX - 20).wrapping_add(56));
        assert!((speed - 1000.0).abs() < 1.0, "{speed}");
    }

    #[test]
    fn a_caught_panel_goes_on_if_the_finger_only_holds_it() {
        for open in [true, false] {
            let mut finger = Finger::new(0.0, (0.0, 200.0), open);
            assert_eq!(finger.moved(0.0, 1000), 200.0);
            assert_eq!(finger.moved(3.0, 1400), 203.0);
            assert_eq!(opens(&finger, 1500), open);
        }
        let mut finger = Finger::new(0.0, (0.0, 200.0), false);
        goes(&mut finger, (0.0, 100.0), (1000, 1500));
        assert!(opens(&finger, 1500));
    }

    #[test]
    fn it_starts_at_the_speed_of_the_finger_and_never_swings() {
        for (from, speed) in [(-324.0, 900.0), (-500.0, 3000.0), (-60.0, 9000.0)] {
            let way = frames(from, speed, true);
            assert_eq!(way[0], HEIGHT + from);
            let first = (way[1] - way[0]) / (FRAME as f64 / 1e6);
            if speed < 5000.0 {
                assert!((first - speed).abs() < 0.35 * speed + 500.0, "{first}");
            }
            assert!(way.windows(2).all(|two| two[1] >= two[0]));
            assert!(way[way.len() - 1] > HEIGHT - 1.0);
        }
        for (from, speed) in [(400.0, -1200.0), (HEIGHT, 0.0), (64.0, 0.0)] {
            let way = frames(from, speed, false);
            assert!(way.windows(2).all(|two| two[1] <= two[0]));
            assert!(way[way.len() - 1] < EDGE);
            // It leaves quickly: the input is free again after a third of a second
            assert!(way.len() < 40, "{}", way.len());
        }
        // The speed at the very start is exactly that of the finger
        let spring = Spring {
            from: -324.0,
            speed: 900.0,
            since: 0,
        };
        assert!((spring.left(100) + 324.0 - 0.09).abs() < 1e-3);
    }

    #[test]
    fn it_does_not_end_while_it_still_moves_away() {
        // The finger lets go of the open panel while it still pushes a little: the panel turns and comes back
        let way = frames(-0.1, -200.0, true);
        assert!(way.len() > 5);
        assert!(way.iter().any(|shown| *shown < HEIGHT - 2.0));
        assert_eq!(frames(0.0, 0.0, true).len(), 1);
    }
}
