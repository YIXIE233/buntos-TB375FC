// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The battery level over the whole lock screen, for some seconds after a charger was plugged in during a sleep: a ring
//! on black, as on a phone. The suspend job (bsp/lenovo-tb375fc, charge-sleep) writes the level into [`FILE`], and the
//! compositor turns the screen on for it (comp/src/charge_view.rs). Without the file nothing changes here.

use std::{cell::Cell, time::Duration};

use bunt_i18n::Translations;
use gtk4::{self as gtk, gio, glib, prelude::*, subclass::prelude::*};

pub const FILE: &str = "/run/buntos/charge-view";
/// At this level and below the ring is red, as the first warning of the shell (shell/src/power.rs)
const LOW: u32 = 20;
/// The ring fills up in this time. It waits for the light of the screen (LIGHT_AFTER in the compositor)
const FILL: Duration = Duration::from_millis(900);
const FILL_AFTER: Duration = Duration::from_millis(350);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Charging,
    Slow,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Charge {
    pub level: u32,
    pub kind: Kind,
}

impl Charge {
    /// "show <percent> <charging, slow or full>". Anything else shows nothing
    fn parse(text: &str) -> Option<Self> {
        let mut words = text.split_whitespace();
        if words.next() != Some("show") {
            return None;
        }
        let level = words.next()?.parse::<u32>().ok()?.min(100);
        let kind = match words.next()? {
            "slow" => Kind::Slow,
            "full" => Kind::Full,
            _ => Kind::Charging,
        };
        Some(Self { level, kind })
    }

    fn message(self) -> &'static str {
        match self.kind {
            Kind::Charging => "lock-charge-charging",
            Kind::Slow => "lock-charge-slow",
            Kind::Full => "lock-charge-full",
        }
    }

    /// --green, --orange and --red of the dark tokens (theme/tokens.css)
    fn color(self) -> (f64, f64, f64) {
        let (r, g, b) = match self.kind {
            Kind::Slow => (255, 146, 48),
            Kind::Charging if self.level <= LOW => (255, 66, 69),
            _ => (48, 209, 88),
        };
        (
            f64::from(r) / 255.0,
            f64::from(g) / 255.0,
            f64::from(b) / 255.0,
        )
    }
}

/// What the lock screen shows
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Show {
    Level(Charge),
    /// The level goes: black at once, and the lock screen only after [`DARK`]. The compositor sees the end up to 0.1 s
    /// later and then turns the light off, so the lock screen was seen for a moment
    Dark,
    /// A person ended the sleep
    Lock,
}

/// Longer than the compositor needs for the light, and shorter than the time until the system sleeps again: the next
/// wake-up must find the lock screen
pub const DARK: Duration = Duration::from_millis(350);

fn show(file: Option<&str>) -> Show {
    match file {
        None => Show::Dark,
        Some(text) => Charge::parse(text).map_or(Show::Lock, Show::Level),
    }
}

/// How much of its way the ring has gone after this time: fast first, then slower
fn filled(passed: Duration) -> f64 {
    let part = passed.saturating_sub(FILL_AFTER).as_secs_f64() / FILL.as_secs_f64();
    1.0 - (1.0 - part.min(1.0)).powi(3)
}

mod imp {
    use super::*;
    use gtk::{gdk, graphene, pango};
    use std::cell::RefCell;

    pub struct Ring {
        pub charge: Cell<Charge>,
        pub text: RefCell<String>,
        pub filled: Cell<f64>,
        /// Only black
        pub dark: Cell<bool>,
    }

    impl Default for Ring {
        fn default() -> Self {
            Self {
                charge: Cell::new(Charge {
                    level: 0,
                    kind: Kind::Charging,
                }),
                text: RefCell::default(),
                filled: Cell::new(1.0),
                dark: Cell::new(false),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Ring {
        const NAME: &'static str = "BuntChargeRing";
        type Type = super::Ring;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Ring {}

    impl Ring {
        /// One line with its middle at (x, y). `size` is the size of the letters in pixels
        fn line(
            &self,
            snapshot: &gtk::Snapshot,
            markup: &str,
            size: f64,
            alpha: f32,
            (x, y): (f64, f64),
        ) {
            let layout = self.obj().create_pango_layout(None);
            let mut font = layout.context().font_description().unwrap_or_default();
            font.set_absolute_size(size * f64::from(pango::SCALE));
            layout.set_font_description(Some(&font));
            layout.set_markup(markup);
            let (width, height) = layout.pixel_size();
            snapshot.save();
            snapshot.translate(&graphene::Point::new(
                (x - f64::from(width) / 2.0) as f32,
                (y - f64::from(height) / 2.0) as f32,
            ));
            snapshot.append_layout(&layout, &gdk::RGBA::new(1.0, 1.0, 1.0, alpha));
            snapshot.restore();
        }
    }

    impl WidgetImpl for Ring {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let widget = self.obj();
            let (width, height) = (f64::from(widget.width()), f64::from(widget.height()));
            let all = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
            snapshot.append_color(&gdk::RGBA::BLACK, &all);
            if self.dark.get() {
                return;
            }
            let charge = self.charge.get();
            // The sizes of the drawing that the user chose: a ring as wide as 57 % of the short side
            let ring = width.min(height) * 0.57;
            let line = ring * 0.05;
            let (x, y) = (width / 2.0, height / 2.0 - ring * 0.08);
            {
                let cr = snapshot.append_cairo(&all);
                let radius = (ring - line) / 2.0;
                cr.set_line_width(line);
                cr.set_line_cap(gtk::cairo::LineCap::Round);
                cr.set_source_rgb(0.165, 0.169, 0.18);
                cr.arc(x, y, radius, 0.0, std::f64::consts::TAU);
                let _ = cr.stroke();
                let (r, g, b) = charge.color();
                cr.set_source_rgb(r, g, b);
                let part = f64::from(charge.level) / 100.0 * self.filled.get();
                if part > 0.0 {
                    let top = -std::f64::consts::FRAC_PI_2;
                    cr.arc(x, y, radius, top, top + std::f64::consts::TAU * part);
                    let _ = cr.stroke();
                }
                // The bolt, on a field of 11 × 14
                let unit = ring * 0.155 / 14.0;
                cr.translate(x - 5.5 * unit, y - ring * 0.25);
                cr.scale(unit, unit);
                for (x, y) in [
                    (7.0, 0.0),
                    (0.0, 8.0),
                    (4.4, 8.0),
                    (3.6, 14.0),
                    (11.0, 5.6),
                    (6.2, 5.6),
                ] {
                    cr.line_to(x, y);
                }
                cr.close_path();
                let _ = cr.fill();
            }
            self.line(
                snapshot,
                &format!(
                    "<span weight=\"600\" font_features=\"tnum\">{}<span size=\"50%\" weight=\"500\">%</span></span>",
                    charge.level
                ),
                ring * 0.29,
                1.0,
                (x, y + ring * 0.09),
            );
            self.line(
                snapshot,
                &glib::markup_escape_text(&self.text.borrow()),
                ring * 0.105,
                0.72,
                (x, y + ring * 0.62),
            );
        }
    }
}

glib::wrapper! {
    pub struct Ring(ObjectSubclass<imp::Ring>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Ring {
    pub fn new() -> Self {
        glib::Object::builder()
            .property("hexpand", true)
            .property("vexpand", true)
            .build()
    }

    pub fn set(&self, tr: &Translations, charge: Charge) {
        let text = tr.get(charge.message());
        self.update_property(&[gtk::accessible::Property::Label(&format!(
            "{}%, {text}",
            charge.level
        ))]);
        self.imp().dark.set(false);
        self.imp().charge.set(charge);
        self.imp().text.replace(text);
        self.queue_draw();
    }

    pub fn darken(&self) {
        self.imp().dark.set(true);
        self.queue_draw();
    }

    pub fn is_dark(&self) -> bool {
        self.imp().dark.get()
    }

    /// Fills the ring from empty. The clock begins with the first frame, so with the screen
    pub fn fill(&self) {
        if !self.settings().is_gtk_enable_animations() {
            return;
        }
        self.imp().filled.set(0.0);
        let start = Cell::new(None);
        self.add_tick_callback(move |ring, clock| {
            let now = clock.frame_time();
            let start = start.get().unwrap_or_else(|| {
                start.set(Some(now));
                now
            });
            let passed = Duration::from_micros(u64::try_from(now - start).unwrap_or(0));
            ring.imp().filled.set(filled(passed));
            ring.queue_draw();
            if passed >= FILL_AFTER + FILL {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }
}

/// Calls `changed` with what to show, now if there is something, and at each change. Watches as long as the value lives
pub fn watch(path: &str, changed: impl Fn(Show) + 'static) -> Option<gio::FileMonitor> {
    let file = gio::File::for_path(path);
    let path = std::path::PathBuf::from(path);
    let read = move || show(std::fs::read_to_string(&path).ok().as_deref());
    let monitor = file
        .monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
        .inspect_err(|err| eprintln!("bunt-lock: cannot wait for the charger: {err}"))
        .ok()?;
    if let level @ Show::Level(_) = read() {
        changed(level);
    }
    monitor.connect_changed(move |_, _, _, _| changed(read()));
    Some(monitor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_level_is_shown() {
        let charge = |level, kind| Some(Charge { level, kind });
        assert_eq!(
            Charge::parse("show 63 charging\n"),
            charge(63, Kind::Charging)
        );
        assert_eq!(Charge::parse("show 8 slow"), charge(8, Kind::Slow));
        assert_eq!(Charge::parse("show 250 full"), charge(100, Kind::Full));
        for text in ["", "end\n", "show", "show x charging", "show 5"] {
            assert_eq!(Charge::parse(text), None, "{text}");
        }
    }

    #[test]
    fn the_end_is_dark_but_a_person_gets_the_lock_screen() {
        assert_eq!(show(None), Show::Dark);
        assert_eq!(show(Some("end\n")), Show::Lock);
        assert!(matches!(show(Some("show 63 slow\n")), Show::Level(_)));
    }

    #[test]
    fn the_ring_waits_for_the_light_and_fills_once() {
        assert_eq!(filled(Duration::ZERO), 0.0);
        assert_eq!(filled(FILL_AFTER), 0.0);
        assert!(filled(FILL_AFTER + FILL / 2) > 0.5);
        assert_eq!(filled(FILL_AFTER + FILL), 1.0);
        assert_eq!(filled(Duration::from_secs(9)), 1.0);
    }

    #[test]
    fn a_low_battery_is_red_and_a_slow_charger_orange() {
        let color = |level, kind| Charge { level, kind }.color();
        assert_eq!(color(21, Kind::Charging), color(100, Kind::Full));
        assert_ne!(color(20, Kind::Charging), color(21, Kind::Charging));
        assert_eq!(color(5, Kind::Slow), color(90, Kind::Slow));
    }
}
