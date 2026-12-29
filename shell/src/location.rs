// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Location for apps: the switch, the question while it is off, and the sign in the menu bar while GPS is on.
//!
//! A system service (org.buntos.Location1) holds the switch and gives GeoClue its positions. It starts when an app asks
//! for one, and ends a minute after the last. While location is off it keeps the app waiting, and its state is "asking":
//! then the question comes up here. It never says which app asks, because GeoClue does not know it for normal apps.
//! Without the service or without a GPS there is no switch, no question and no sign.
//!
//! GeoClue gives no position without an agent in the session, so the shell is that too ([`Agent`]).

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use bunt_i18n::Translations;
use gtk4::{self as gtk, gio, glib, prelude::*};
use gtk4_layer_shell::KeyboardMode;

use crate::{
    extras::{self, Listeners, Menu},
    service_dialog::Frame,
};

const NAME: &str = "org.buntos.Location1";
const PATH: &str = "/org/buntos/Location1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// Only a person answers this window: it is in the lists of comp/src/agent.rs and agent/src/atspi.rs
pub(crate) const NAMESPACE: &str = "bunt-location";
pub const ICON: &str = "location-services-active-symbolic";
pub const OFF_ICON: &str = "location-services-disabled-symbolic";

/// What the service does now
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// GPS is off, and nobody waits
    #[default]
    Idle,
    /// Location is off and an app waits: the question
    Asking,
    /// An app waits, and the answer was "Not Now"
    Refused,
    /// GPS is on
    Active,
}

impl State {
    fn parse(state: &str) -> Self {
        match state {
            "asking" => Self::Asking,
            "refused" => Self::Refused,
            "searching" | "fix" => Self::Active,
            // off, idle, unavailable
            _ => Self::Idle,
        }
    }
}

/// The answers to the question, with their names on D-Bus and their messages
const ANSWERS: [(&str, &str); 3] = [
    ("once", "location-once"),
    ("on", "location-turn-on"),
    (LATER, "location-later"),
];
const LATER: &str = "later";

/// The switch and the state. A clone shows the same one
#[derive(Clone)]
pub struct Location(Rc<Inner>);

#[derive(Default)]
struct Inner {
    /// None without the service or without a GPS
    enabled: Cell<Option<bool>>,
    state: Cell<State>,
    bus: RefCell<Option<gio::DBusConnection>>,
    subscription: RefCell<Option<gio::SignalSubscription>>,
    listeners: Listeners<Location>,
}

impl Location {
    pub fn start() -> Self {
        let location = Self(Rc::default());
        let this = location.clone();
        glib::spawn_future_local(async move {
            match gio::bus_get_future(gio::BusType::System).await {
                Ok(bus) => {
                    Agent::start(&bus);
                    this.follow(bus);
                }
                Err(err) => eprintln!("bunt-shell: no system bus, location is off: {err}"),
            }
        });
        location
    }

    /// If the switch is on. None if there is nothing to switch
    pub fn current(&self) -> Option<bool> {
        self.0.enabled.get()
    }

    pub fn state(&self) -> State {
        self.0.state.get()
    }

    pub fn set(&self, on: bool) {
        self.call("SetEnabled", (on,).to_variant());
    }

    fn answer(&self, answer: &str) {
        self.call("Answer", (answer,).to_variant());
    }

    pub fn subscribe(&self, listener: impl Fn(&Location) + 'static) {
        listener(self);
        self.0.listeners.borrow_mut().push(Box::new(listener));
    }

    fn follow(&self, bus: gio::DBusConnection) {
        let weak = Rc::downgrade(&self.0);
        let subscription = bus.subscribe_to_signal(
            Some(NAME),
            Some(PROPERTIES),
            Some("PropertiesChanged"),
            Some(PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(inner) = weak.upgrade() {
                    Location(inner).update(&signal.parameters.child_value(1));
                }
            },
        );
        self.0.subscription.replace(Some(subscription));
        self.0.bus.replace(Some(bus.clone()));
        let (appeared, vanished) = (self.clone(), self.clone());
        crate::dbus::watch_name_owner(
            &bus,
            NAME,
            gio::BusNameWatcherFlags::NONE,
            move |_, _| appeared.read(),
            // It ends by itself when nobody asks. The switch stays as it was
            move || {
                if vanished.0.state.replace(State::Idle) != State::Idle {
                    vanished.notify();
                }
            },
        );
        // The first question starts the service, and tells if there is one
        self.read();
    }

    fn read(&self) {
        let Some(bus) = self.0.bus.borrow().clone() else {
            return;
        };
        let this = self.clone();
        glib::spawn_future_local(async move {
            let reply = bus
                .call_future(
                    Some(NAME),
                    PATH,
                    PROPERTIES,
                    "GetAll",
                    Some(&(NAME,).to_variant()),
                    glib::VariantTy::new("(a{sv})").ok(),
                    gio::DBusCallFlags::NONE,
                    -1,
                )
                .await;
            match reply {
                Ok(reply) => this.update(&reply.child_value(0)),
                Err(err) if err.matches(gio::DBusError::ServiceUnknown) => {}
                Err(err) => eprintln!("bunt-shell: {NAME}: {err}"),
            }
        });
    }

    /// Takes the values of a{sv}
    fn update(&self, properties: &glib::Variant) {
        let properties = glib::VariantDict::new(Some(properties));
        let (Ok(Some(available)), Ok(Some(enabled)), Ok(Some(state))) = (
            properties.lookup::<bool>("Available"),
            properties.lookup::<bool>("Enabled"),
            properties.lookup::<String>("State"),
        ) else {
            return;
        };
        let enabled = available.then_some(enabled);
        let state = State::parse(&state);
        let before = (self.0.enabled.replace(enabled), self.0.state.replace(state));
        if before != (enabled, state) {
            self.notify();
        }
    }

    fn call(&self, method: &'static str, args: glib::Variant) {
        let Some(bus) = self.0.bus.borrow().clone() else {
            return;
        };
        let this = self.clone();
        glib::spawn_future_local(async move {
            let flags = gio::DBusCallFlags::NONE;
            let reply = bus
                .call_future(Some(NAME), PATH, NAME, method, Some(&args), None, flags, -1)
                .await;
            if let Err(err) = reply {
                eprintln!("bunt-shell: {NAME}.{method}: {err}");
                // Buttons and the question go back to the real state
                this.notify();
            }
        });
    }

    fn notify(&self) {
        for listener in self.0.listeners.borrow().iter() {
            listener(self);
        }
    }
}

/// Shows the question for as long as an app waits for the answer
pub fn follow_questions(app: &gtk::Application, tr: &Rc<Translations>, location: &Location) {
    let open: Rc<RefCell<Option<Rc<Frame>>>> = Rc::default();
    let (app, tr) = (app.clone(), tr.clone());
    location.subscribe(move |location| {
        let asking = location.state() == State::Asking;
        let shown = open.borrow().is_some();
        if asking && !shown {
            let frame = question(&app, &tr, location, &open);
            open.replace(Some(frame.clone()));
            frame.present(None);
        } else if !asking && shown {
            // The app has gone, or another shell gave the answer
            close(&open);
        }
    });
}

fn close(open: &RefCell<Option<Rc<Frame>>>) {
    let frame = open.take();
    if let Some(frame) = frame {
        frame.close();
    }
}

/// The question. It comes by itself, so it takes the keyboard only after a click, and no answer is the default:
/// what somebody types into another app must not turn location on
fn question(
    app: &gtk::Application,
    tr: &Translations,
    location: &Location,
    open: &Rc<RefCell<Option<Rc<Frame>>>>,
) -> Rc<Frame> {
    let frame = Rc::new(Frame::new(app, NAMESPACE, KeyboardMode::OnDemand));
    frame.tile(ICON, "service-tile");
    frame.title(&tr.get("location-request"));
    frame.message(&tr.get("location-request-hint"));
    let answer = {
        let (location, open) = (location.clone(), Rc::downgrade(open));
        Rc::new(move |answer: &str| {
            if let Some(open) = open.upgrade() {
                close(&open);
            }
            location.answer(answer);
        })
    };
    let labels = ANSWERS.map(|(_, message)| tr.get(message));
    for (button, (id, _)) in frame.choices(&labels).iter().zip(ANSWERS) {
        let answer = answer.clone();
        button.connect_clicked(move |_| answer(id));
    }
    let escape = answer.clone();
    frame.on_escape(move || escape(LATER));
    // The compositor closed it, for example with the screen it was on
    frame.on_dismiss(move || answer(LATER));
    frame
}

/// The sign in the menu bar: GPS is on, or an app waits and the answer was "Not Now". It cannot be hidden in System
/// Settings, as the sign of the camera
pub fn extra(tr: &Rc<Translations>, location: &Location) -> gtk::MenuButton {
    let image = gtk::Image::new();
    let menu = Menu::new();
    let button = extras::button(&image, &menu, &tr.get("location-title"));
    let weak = button.downgrade();
    location.subscribe(move |location| {
        let Some(button) = weak.upgrade() else {
            return;
        };
        let icon = match location.state() {
            State::Active => Some(ICON),
            State::Refused => Some(OFF_ICON),
            State::Idle | State::Asking => None,
        };
        if icon.is_some() {
            image.set_icon_name(icon);
        }
        button.set_visible(icon.is_some());
    });
    let (tr, location) = (tr.clone(), location.clone());
    menu.on_show(move |menu| {
        let setter = location.clone();
        menu.title_switch(
            &tr.get("location-title"),
            location.current() == Some(true),
            move |on| setter.set(on),
        );
        menu.text(&tr.get(if location.state() == State::Active {
            "location-active"
        } else {
            "location-refused"
        }));
        // "Only This Time": the switch is off already, so it cannot turn GPS off
        if location.state() == State::Active && location.current() == Some(false) {
            let stop = location.clone();
            menu.action(&tr.get("location-stop"), move || stop.set(false));
        }
    });
    button
}

const GEOCLUE: &str = "org.freedesktop.GeoClue2";
const AGENT_PATH: &str = "/org/freedesktop/GeoClue2/Agent";
const AGENT_XML: &str = r#"
<node>
  <interface name="org.freedesktop.GeoClue2.Agent">
    <method name="AuthorizeApp">
      <arg name="desktop_id" type="s" direction="in"/>
      <arg name="req_accuracy_level" type="u" direction="in"/>
      <arg name="authorized" type="b" direction="out"/>
      <arg name="allowed_accuracy_level" type="u" direction="out"/>
    </method>
    <property name="MaxAccuracyLevel" type="u" access="read"/>
  </interface>
</node>
"#;
/// GCLUE_ACCURACY_LEVEL_EXACT
const EXACT: u32 = 8;

/// The GeoClue agent of the session (its name must be in the whitelist of geoclue.conf). It never refuses all at once:
/// with a lower MaxAccuracyLevel GeoClue would turn apps away without a word, and the question could not come.
/// GeoClue asks it only about Flatpak apps that do not use the portal
struct Agent;

impl Agent {
    fn start(bus: &gio::DBusConnection) {
        let info = gio::DBusNodeInfo::for_xml(AGENT_XML)
            .ok()
            .and_then(|node| node.lookup_interface("org.freedesktop.GeoClue2.Agent"));
        let Some(info) = info else {
            return;
        };
        let registered = bus
            .register_object(AGENT_PATH, &info)
            .method_call(|_, _, _, _, _, params, invocation| {
                let (app, wanted) = params.get::<(String, u32)>().unwrap_or_default();
                glib::spawn_future_local(async move {
                    let allowed = stored_permission(&app).await.min(wanted);
                    invocation.return_value(Some(&(allowed > 0, allowed).to_variant()));
                });
            })
            .property(|_, _, _, _, _| EXACT.to_variant())
            .build();
        if let Err(err) = registered {
            eprintln!("bunt-shell: GeoClue agent: {err}");
            return;
        }
        // GeoClue ends when nobody uses it. Each time it starts, it waits for its agent
        crate::dbus::watch_name_owner(
            bus,
            GEOCLUE,
            gio::BusNameWatcherFlags::NONE,
            |bus, _| {
                glib::spawn_future_local(async move {
                    let reply = bus
                        .call_future(
                            Some(GEOCLUE),
                            "/org/freedesktop/GeoClue2/Manager",
                            "org.freedesktop.GeoClue2.Manager",
                            "AddAgent",
                            Some(&("bunt-shell",).to_variant()),
                            None,
                            gio::DBusCallFlags::NO_AUTO_START,
                            -1,
                        )
                        .await;
                    if let Err(err) = reply {
                        eprintln!("bunt-shell: could not become the GeoClue agent: {err}");
                    }
                });
            },
            || {},
        );
    }
}

/// What the user allowed this Flatpak app in the question of the desktop portal. 0 without an answer
async fn stored_permission(app: &str) -> u32 {
    let Ok(bus) = gio::bus_get_future(gio::BusType::Session).await else {
        return 0;
    };
    let reply = bus
        .call_future(
            Some("org.freedesktop.impl.portal.PermissionStore"),
            "/org/freedesktop/impl/portal/PermissionStore",
            "org.freedesktop.impl.portal.PermissionStore",
            "Lookup",
            Some(&("location", "location").to_variant()),
            glib::VariantTy::new("(a{sas}v)").ok(),
            gio::DBusCallFlags::NONE,
            -1,
        )
        .await;
    reply.map_or(0, |reply| permission(&reply.child_value(0), app))
}

/// The accuracy level of `app` in the permissions of the portal: {app: [level, time of the last use]}
fn permission(apps: &glib::Variant, app: &str) -> u32 {
    let apps: HashMap<String, Vec<String>> = apps.get().unwrap_or_default();
    match apps
        .get(app)
        .and_then(|values| values.first())
        .map(String::as_str)
    {
        Some("EXACT") => EXACT,
        Some("STREET") => 6,
        Some("NEIGHBORHOOD") => 5,
        Some("CITY") => 4,
        Some("COUNTRY") => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn properties(available: bool, enabled: bool, state: &str) -> glib::Variant {
        let dict = glib::VariantDict::new(None);
        dict.insert("Available", available);
        dict.insert("Enabled", enabled);
        dict.insert("State", state);
        dict.end()
    }

    #[test]
    fn the_switch_and_the_state_follow_the_service() {
        let location = Location(Rc::default());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        location.subscribe(move |location| {
            log.borrow_mut()
                .push((location.current(), location.state()));
        });
        for (enabled, state) in [
            (false, "off"),
            (false, "asking"),
            (false, "searching"),
            (false, "fix"),
            (false, "refused"),
            (true, "idle"),
        ] {
            location.update(&properties(true, enabled, state));
        }
        location.update(&properties(false, true, "unavailable"));
        assert_eq!(
            *seen.borrow(),
            [
                (None, State::Idle),
                (Some(false), State::Idle),
                (Some(false), State::Asking),
                // From the search to a position nothing changes on the screen
                (Some(false), State::Active),
                (Some(false), State::Refused),
                (Some(true), State::Idle),
                (None, State::Idle),
            ]
        );
    }

    #[test]
    fn half_an_answer_changes_nothing() {
        let location = Location(Rc::default());
        let dict = glib::VariantDict::new(None);
        dict.insert("State", "asking");
        location.update(&dict.end());
        assert_eq!((location.current(), location.state()), (None, State::Idle));
    }

    #[test]
    fn flatpak_apps_need_a_stored_answer() {
        let apps = HashMap::from([
            ("org.example.Maps", vec!["EXACT", "123"]),
            ("org.example.Weather", vec!["CITY", "0"]),
            ("org.example.No", vec!["NONE", "0"]),
            ("org.example.Empty", vec![]),
        ])
        .to_variant();
        let level = |app| permission(&apps, app);
        assert_eq!(level("org.example.Maps"), EXACT);
        assert_eq!(level("org.example.Weather"), 4);
        assert_eq!(level("org.example.No"), 0);
        assert_eq!(level("org.example.Empty"), 0);
        assert_eq!(level("org.example.Unknown"), 0);
    }
}
