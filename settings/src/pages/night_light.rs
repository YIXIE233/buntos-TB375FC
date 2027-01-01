// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Night Light on the Display page: the switch, the schedule, its two times and the colour. It is for all screens, so
//! it stands apart from the settings of the chosen one. The compositor holds all of it (GetNightLightSettings in
//! comp/src/night_light.rs); the control center has the same switch. An older compositor has no Night Light: the group
//! stays hidden.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use bunt_i18n::FluentArgs;
use gtk4::{self as gtk, gio, glib, prelude::*};

use super::{Context, datetime::time_spin, interface_settings};
use crate::{
    dbus::{self, Debounce, Remote},
    widgets,
};

const COMPOSITOR: &str = "org.buntos.Compositor";
const COMPOSITOR_PATH: &str = "/org/buntos/Compositor";
const COMPOSITOR_INTERFACE: &str = "org.buntos.Compositor1";
/// The names of the schedules, in the order of the menu
const SCHEDULES: [&str; 3] = ["off", "custom", "sunset"];
/// The colours of the slider in kelvin. TEMPERATURES in comp/src/night_light.rs
const WARMEST: u32 = 2700;
const COLDEST: u32 = 6000;
/// A slider and the arrows of a time send many values
const SEND_DELAY: Duration = Duration::from_millis(60);
const TIME_DELAY: Duration = Duration::from_millis(600);
/// Longer than both
const HOLD: Duration = Duration::from_secs(1);
/// A tap on the slider shows the colour for this long
const SHORTEST_PREVIEW: Duration = Duration::from_secs(1);
/// After the last value, so that the value cannot start the preview again
const PREVIEW_END: Duration = Duration::from_millis(120);

/// GetNightLightSettings
#[derive(Clone, Debug, PartialEq)]
struct Settings {
    on: bool,
    schedule: String,
    from: u32,
    to: u32,
    temperature: u32,
    /// Seconds since 1970, 0: it does not change by itself
    next: i64,
}

impl Settings {
    fn parse(reply: &glib::Variant) -> Option<Self> {
        let (on, schedule, from, to, temperature, next) =
            reply.get::<(bool, String, u32, u32, u32, i64)>()?;
        Some(Self {
            on,
            schedule,
            from,
            to,
            temperature,
            next,
        })
    }

    /// The message for the line under the switch. The times are only for a schedule
    fn status(&self) -> &'static str {
        match (self.on, self.next) {
            (true, 0) if self.schedule == "off" => "night-light-on-stays",
            (true, 0) => "night-light-on",
            (false, 0) => "night-light-description",
            (true, _) => "night-light-on-until",
            (false, _) => "night-light-off-until",
        }
    }
}

/// The hour and the minute of a time
struct TimeField {
    hour: gtk::SpinButton,
    minute: gtk::SpinButton,
}

impl TimeField {
    fn new(hour: &str, minute: &str) -> Self {
        Self {
            hour: time_spin(23, 0, hour),
            minute: time_spin(59, 0, minute),
        }
    }

    fn widget(&self) -> gtk::Box {
        let time = gtk::Box::builder()
            .spacing(8)
            .valign(gtk::Align::Center)
            .build();
        time.append(&self.hour);
        time.append(&gtk::Label::new(Some(":")));
        time.append(&self.minute);
        time
    }

    fn minutes(&self) -> u32 {
        (self.hour.value_as_int() * 60 + self.minute.value_as_int()) as u32
    }

    fn set(&self, minutes: u32) {
        if self.minutes() != minutes {
            self.hour.set_value(f64::from(minutes / 60));
            self.minute.set_value(f64::from(minutes % 60));
        }
    }
}

struct NightLight {
    context: Rc<Context>,
    list: gtk::ListBox,
    switch: gtk::Switch,
    status: gtk::Label,
    schedule: gtk::DropDown,
    times: [gtk::ListBoxRow; 2],
    from: TimeField,
    to: TimeField,
    temperature: gtk::Scale,
    /// Shows while Night Light is off: the slider then changes the screens for a moment only
    preview_note: gtk::Label,
    /// Since when a finger or a button is on the slider
    held: Cell<Option<Instant>>,
    compositor: RefCell<Option<Remote>>,
    subscription: RefCell<Option<gio::SignalSubscription>>,
    /// The code sets the controls to what the compositor has: that is no wish of the person
    updating: Cell<bool>,
    /// When the person moved the slider or a time. An older value from the compositor must not move it back
    touched: Cell<Option<Instant>>,
    temperature_delay: Debounce,
    times_delay: Debounce,
}

/// Adds the group to the page `column`. `scroller` is the page
pub fn add(context: &Rc<Context>, column: &gtk::Box, scroller: &gtk::ScrolledWindow) {
    let tr = &context.tr;
    let list = widgets::group(column, Some(&tr.get("night-light-title")), None);
    widgets::set_group_visible(&list, false);

    let status = widgets::subtitle_label("");
    let switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
    let (row, accessories) = widgets::row_parts(
        None,
        &tr.get("night-light-switch"),
        Some(status.upcast_ref()),
    );
    switch.update_property(&[gtk::accessible::Property::Label(
        &tr.get("night-light-switch"),
    )]);
    accessories.append(&switch);
    list.append(&row);

    let labels = SCHEDULES.map(|name| tr.get(&format!("night-light-schedule-{name}")));
    let schedule = gtk::DropDown::from_strings(&labels.each_ref().map(String::as_str));
    list.append(&widgets::row(&tr.get("night-light-schedule"), &schedule));

    let (hour, minute) = (tr.get("datetime-set-hour"), tr.get("datetime-set-minute"));
    let (from, to) = (
        TimeField::new(&hour, &minute),
        TimeField::new(&hour, &minute),
    );
    let times = [
        widgets::row(&tr.get("night-light-from"), &from.widget()),
        widgets::row(&tr.get("night-light-to"), &to.widget()),
    ];
    for row in &times {
        list.append(row);
    }

    // To the right is warmer, so the scale counts down from the coldest colour
    let temperature = gtk::Scale::with_range(
        gtk::Orientation::Horizontal,
        0.0,
        f64::from(COLDEST - WARMEST),
        100.0,
    );
    temperature.set_draw_value(false);
    let preview_note = widgets::subtitle_label(&tr.get("night-light-preview"));
    list.append(&widgets::slider_row_with(
        &tr.get("night-light-temperature"),
        Some(preview_note.upcast_ref()),
        &temperature,
        &tr.get("night-light-less-warm"),
        &tr.get("night-light-more-warm"),
    ));

    let group = Rc::new(NightLight {
        context: context.clone(),
        list,
        switch,
        status,
        schedule,
        times,
        from,
        to,
        temperature,
        preview_note,
        held: Cell::new(None),
        compositor: RefCell::default(),
        subscription: RefCell::default(),
        updating: Cell::new(false),
        touched: Cell::new(None),
        temperature_delay: Debounce::default(),
        times_delay: Debounce::default(),
    });
    group.connect();
    // The compositor can start later, and the clock can have gone on
    let weak = Rc::downgrade(&group);
    widgets::while_mapped(
        scroller,
        move || {
            if let Some(group) = weak.upgrade() {
                group.refresh();
            }
        },
        || {},
    );
    glib::spawn_future_local(group.clone().start());
    widgets::keep_alive(scroller, group);
}

impl NightLight {
    async fn start(self: Rc<Self>) {
        let Ok(bus) = dbus::session().await else {
            return;
        };
        let weak = Rc::downgrade(&self);
        let subscription = dbus::subscribe(
            &bus,
            Some(COMPOSITOR),
            Some(COMPOSITOR_INTERFACE),
            Some("NightLightChanged"),
            None,
            move |_| {
                if let Some(group) = weak.upgrade() {
                    group.refresh();
                }
            },
        );
        self.subscription.replace(Some(subscription));
        self.compositor
            .replace(Some(Remote::new(&bus, COMPOSITOR, COMPOSITOR_PATH)));
        self.refresh();
    }

    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.switch.connect_active_notify(move |switch| {
            if let Some(group) = weak.upgrade().filter(|group| !group.updating.get()) {
                group.send("SetNightLight", (switch.is_active(),).to_variant());
            }
        });
        let weak = Rc::downgrade(self);
        self.schedule.connect_selected_notify(move |_| {
            if let Some(group) = weak.upgrade().filter(|group| !group.updating.get()) {
                group.send_schedule();
            }
        });
        for spin in [
            &self.from.hour,
            &self.from.minute,
            &self.to.hour,
            &self.to.minute,
        ] {
            let weak = Rc::downgrade(self);
            spin.connect_value_changed(move |_| {
                if let Some(group) = weak.upgrade().filter(|group| !group.updating.get()) {
                    group.later(&group.times_delay, TIME_DELAY, Self::send_schedule);
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.temperature.connect_value_changed(move |_| {
            if let Some(group) = weak.upgrade().filter(|group| !group.updating.get()) {
                group.later(&group.temperature_delay, SEND_DELAY, |group| {
                    let kelvin = COLDEST - group.temperature.value().round() as u32;
                    group.send("SetNightLightTemperature", (kelvin,).to_variant());
                });
            }
        });
        // The gestures of the scale take the press for themselves, so this reads the events
        let events = gtk::EventControllerLegacy::new();
        events.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        events.connect_event(move |_, event| {
            use gtk::gdk::EventType;
            if let Some(group) = weak.upgrade() {
                match event.event_type() {
                    EventType::ButtonPress | EventType::TouchBegin => group.hold(),
                    EventType::ButtonRelease | EventType::TouchEnd | EventType::TouchCancel => {
                        group.let_go();
                    }
                    _ => {}
                }
            }
            glib::Propagation::Proceed
        });
        self.temperature.add_controller(events);
    }

    fn hold(&self) {
        self.held.set(Some(Instant::now()));
        self.preview(true);
    }

    fn let_go(self: &Rc<Self>) {
        let Some(since) = self.held.take() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let wait = SHORTEST_PREVIEW
            .saturating_sub(since.elapsed())
            .max(PREVIEW_END);
        glib::timeout_add_local_once(wait, move || {
            // The slider can be held again
            if let Some(group) = weak.upgrade().filter(|group| group.held.get().is_none()) {
                group.preview(false);
            }
        });
    }

    /// An older compositor does not know this and ends the preview after 3 seconds, so an error is no news
    fn preview(&self, on: bool) {
        let Some(compositor) = self.compositor.borrow().clone() else {
            return;
        };
        glib::spawn_future_local(async move {
            let _ = compositor
                .call(
                    COMPOSITOR_INTERFACE,
                    "SetNightLightPreview",
                    Some((on,).to_variant()),
                )
                .await;
        });
    }

    fn later(self: &Rc<Self>, debounce: &Debounce, delay: Duration, send: fn(&Rc<Self>)) {
        self.touched.set(Some(Instant::now()));
        let weak = Rc::downgrade(self);
        debounce.run(delay, move || {
            if let Some(group) = weak.upgrade() {
                send(&group);
            }
        });
    }

    fn send_schedule(self: &Rc<Self>) {
        let name = SCHEDULES[(self.schedule.selected() as usize).min(SCHEDULES.len() - 1)];
        let args = (name, self.from.minutes(), self.to.minutes()).to_variant();
        self.send("SetNightLightSchedule", args);
    }

    /// The compositor answers with NightLightChanged. After an error the controls go back to what it has
    fn send(self: &Rc<Self>, method: &'static str, args: glib::Variant) {
        let Some(compositor) = self.compositor.borrow().clone() else {
            return;
        };
        let group = self.clone();
        glib::spawn_future_local(async move {
            if let Err(err) = compositor
                .call(COMPOSITOR_INTERFACE, method, Some(args))
                .await
            {
                group
                    .context
                    .notify_error("display-error", dbus::message(&err));
                group.touched.set(None);
                group.refresh();
            }
        });
    }

    fn refresh(self: &Rc<Self>) {
        let Some(compositor) = self.compositor.borrow().clone() else {
            return;
        };
        let group = self.clone();
        glib::spawn_future_local(async move {
            let settings = compositor
                .call(COMPOSITOR_INTERFACE, "GetNightLightSettings", None)
                .await
                .ok()
                .and_then(|reply| Settings::parse(&reply));
            widgets::set_group_visible(&group.list, settings.is_some());
            if let Some(settings) = settings {
                group.show(&settings);
            }
        });
    }

    fn show(&self, settings: &Settings) {
        self.updating.set(true);
        self.switch.set_active(settings.on);
        if self.touched.get().is_none_or(|at| at.elapsed() > HOLD) {
            let schedule = SCHEDULES
                .iter()
                .position(|name| *name == settings.schedule)
                .unwrap_or(0);
            self.schedule.set_selected(schedule as u32);
            self.from.set(settings.from);
            self.to.set(settings.to);
            self.temperature
                .set_value(f64::from(COLDEST.saturating_sub(settings.temperature)));
        }
        for row in &self.times {
            row.set_visible(settings.schedule == "custom");
        }
        self.preview_note.set_visible(!settings.on);
        self.status.set_label(&self.status_text(settings));
        self.updating.set(false);
    }

    fn status_text(&self, settings: &Settings) -> String {
        let tr = &self.context.tr;
        let time = glib::DateTime::from_unix_local(settings.next)
            .ok()
            .and_then(|time| {
                let use_24h = interface_settings()
                    .is_some_and(|settings| settings.string("clock-format") == "24h");
                time.format(&tr.get(if use_24h {
                    "update-time-format-24h"
                } else {
                    "update-time-format-12h"
                }))
                .ok()
            })
            .unwrap_or_default();
        let mut args = FluentArgs::new();
        args.set("time", time.to_string());
        tr.get_with(settings.status(), &args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_says_when_it_changes() {
        let status = |on, schedule: &str, next| {
            Settings::parse(&(on, schedule, 0u32, 0u32, 4000u32, next).to_variant())
                .expect("the answer of the compositor")
                .status()
        };
        assert_eq!(status(true, "off", 0i64), "night-light-on-stays");
        assert_eq!(status(false, "off", 0), "night-light-description");
        assert_eq!(status(true, "sunset", 9), "night-light-on-until");
        assert_eq!(status(false, "custom", 9), "night-light-off-until");
        assert_eq!(status(true, "custom", 0), "night-light-on");
        assert!(Settings::parse(&(true,).to_variant()).is_none());
    }
}
