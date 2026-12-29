// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Location for apps, for the menu bar and System Settings: the switch, and who uses the location now.
//!
//! - org.buntos.Location1 (system bus) holds the switch and gives GeoClue its positions. It starts when an app asks for
//!   one, and ends a minute after the last. While location is off it keeps the app waiting, and its state is "asking".
//!   Without the service or without a GPS there is no switch.
//! - org.buntos.LocationApps1 (system bus) says which processes use GeoClue. It is there only while GeoClue runs.
//!   Without it everything else works, and nobody has a name.
//! - A browser is one process with many tabs. It writes the tabs that use the location to a file ([`tabs`]).
//! - The desktop portal keeps the answers for Flatpak apps ([`permissions`]).

mod apps;
pub mod permissions;
mod tabs;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gio::{glib, prelude::*};

pub use apps::{Who, desktop};
pub use tabs::Tab;

const NAME: &str = "org.buntos.Location1";
const PATH: &str = "/org/buntos/Location1";
const APPS_NAME: &str = "org.buntos.LocationApps1";
const APPS_PATH: &str = "/org/buntos/LocationApps1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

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

/// One row on the screen: an app, or a tab of a browser
#[derive(Clone, Debug)]
pub struct Use {
    pub who: Who,
    /// None for an app without tabs, and for a browser that does not name them
    pub tab: Option<Tab>,
    /// When the app started to use the location (Unix time in seconds)
    pub since: i64,
}

impl Use {
    /// Title and subtitle of its row. `app` is the name of the app, `private` the text for a tab of a private window
    pub fn text(&self, app: &str, private: &str) -> (String, Option<String>) {
        let Some(tab) = &self.tab else {
            return (app.to_owned(), None);
        };
        let title = match (tab.private, tab.title.as_str(), tab.host.as_str()) {
            (true, _, _) => private,
            (_, "", "") => return (app.to_owned(), None),
            (_, "", host) => host,
            (_, title, _) => title,
        };
        let below = if tab.private || tab.host.is_empty() || tab.host == title {
            app.to_owned()
        } else {
            format!("{app} – {}", tab.host)
        };
        (title.to_owned(), Some(below))
    }
}

/// A process that uses the location: process, the name that it gave to GeoClue, start
type Process = (u32, String, i64);
type Listeners = RefCell<Vec<Rc<dyn Fn(&Location)>>>;

/// The switch, the state and the users of the location. A clone shows the same one
#[derive(Clone, Default)]
pub struct Location(Rc<Inner>);

#[derive(Default)]
struct Inner {
    /// None without the service or without a GPS
    enabled: Cell<Option<bool>>,
    /// The service answered, or there is none
    known: Cell<bool>,
    state: Cell<State>,
    processes: RefCell<Vec<Process>>,
    bus: RefCell<Option<gio::DBusConnection>>,
    subscriptions: RefCell<Vec<gio::SignalSubscription>>,
    tabs: RefCell<Option<gio::FileMonitor>>,
    listeners: Listeners,
    use_listeners: Listeners,
}

impl Location {
    /// Follows both services on this connection to the system bus, until the program ends
    pub fn follow(&self, bus: &gio::DBusConnection) {
        self.0.bus.replace(Some(bus.clone()));
        let on_properties = self.listen(bus, NAME, PATH, PROPERTIES, "PropertiesChanged", {
            |this, parameters| this.update(&parameters.child_value(1))
        });
        let on_apps = self.listen(bus, APPS_NAME, APPS_PATH, APPS_NAME, "Changed", {
            |this, _| this.read_processes()
        });
        // Both services end when nobody asks for a position
        let on_owner = {
            let weak = Rc::downgrade(&self.0);
            bus.subscribe_to_signal(
                Some("org.freedesktop.DBus"),
                Some("org.freedesktop.DBus"),
                Some("NameOwnerChanged"),
                Some("/org/freedesktop/DBus"),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    let (Some(inner), Some((name, _, new))) = (
                        weak.upgrade(),
                        signal.parameters.get::<(String, String, String)>(),
                    ) else {
                        return;
                    };
                    Location(inner).owner_changed(&name, !new.is_empty());
                },
            )
        };
        self.0
            .subscriptions
            .replace(vec![on_properties, on_apps, on_owner]);
        let weak = Rc::downgrade(&self.0);
        self.0.tabs.replace(tabs::watch(move || {
            if let Some(inner) = weak.upgrade() {
                Location(inner).notify_uses();
            }
        }));
        // The first question starts the service, and tells if there is one
        self.read();
        self.read_processes();
    }

    fn listen(
        &self,
        bus: &gio::DBusConnection,
        name: &str,
        path: &str,
        interface: &str,
        member: &str,
        run: impl Fn(&Location, &glib::Variant) + 'static,
    ) -> gio::SignalSubscription {
        let weak = Rc::downgrade(&self.0);
        bus.subscribe_to_signal(
            Some(name),
            Some(interface),
            Some(member),
            Some(path),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(inner) = weak.upgrade() {
                    run(&Location(inner), signal.parameters);
                }
            },
        )
    }

    fn owner_changed(&self, name: &str, there: bool) {
        match (name, there) {
            (NAME, true) => self.read(),
            // The switch stays as it was
            (NAME, false) => {
                if self.0.state.replace(State::Idle) != State::Idle {
                    self.notify();
                }
            }
            (APPS_NAME, true) => self.read_processes(),
            (APPS_NAME, false) => self.set_processes(Vec::new()),
            _ => {}
        }
    }

    /// If the switch is on. None if there is nothing to switch
    pub fn current(&self) -> Option<bool> {
        self.0.enabled.get()
    }

    /// If it is known whether there is something to switch
    pub fn known(&self) -> bool {
        self.0.known.get()
    }

    pub fn state(&self) -> State {
        self.0.state.get()
    }

    /// Who uses the location, or waits for it: each app, or each tab of a browser
    pub fn uses(&self) -> Vec<Use> {
        let mut uses = Vec::new();
        for (pid, name, since) in self.0.processes.borrow().iter() {
            let who = Who::find(*pid, name);
            let mut tabs: Vec<Option<Tab>> = tabs::read(*pid).into_iter().map(Some).collect();
            if tabs.is_empty() {
                tabs.push(None);
            }
            uses.extend(tabs.into_iter().map(|tab| Use {
                who: who.clone(),
                tab,
                since: *since,
            }));
        }
        uses
    }

    pub fn set(&self, on: bool) {
        self.call("SetEnabled", (on,).to_variant());
    }

    /// The answer to the question: "once", "on" or "later"
    pub fn answer(&self, answer: &str) {
        self.call("Answer", (answer,).to_variant());
    }

    /// Calls it now, and when the switch or the state changes
    pub fn subscribe(&self, listener: impl Fn(&Location) + 'static) {
        listener(self);
        self.0.listeners.borrow_mut().push(Rc::new(listener));
    }

    /// Calls it now, and when [`Location::uses`] may give something else
    pub fn subscribe_uses(&self, listener: impl Fn(&Location) + 'static) {
        listener(self);
        self.0.use_listeners.borrow_mut().push(Rc::new(listener));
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
                Err(err) => {
                    if !err.matches(gio::DBusError::ServiceUnknown) {
                        eprintln!("{NAME}: {err}");
                    }
                    if !this.0.known.replace(true) {
                        this.notify();
                    }
                }
            }
        });
    }

    fn read_processes(&self) {
        let Some(bus) = self.0.bus.borrow().clone() else {
            return;
        };
        let this = self.clone();
        glib::spawn_future_local(async move {
            let reply = bus
                .call_future(
                    Some(APPS_NAME),
                    APPS_PATH,
                    APPS_NAME,
                    "List",
                    None,
                    glib::VariantTy::new("(a(usx))").ok(),
                    // It runs only together with GeoClue
                    gio::DBusCallFlags::NO_AUTO_START,
                    -1,
                )
                .await;
            // No service: GeoClue does not run, so nobody uses the location
            let list = reply
                .ok()
                .and_then(|reply| reply.child_value(0).get::<Vec<Process>>());
            this.set_processes(list.unwrap_or_default());
        });
    }

    fn set_processes(&self, processes: Vec<Process>) {
        let processes = one_for_each_process(processes);
        if self.0.processes.replace(processes.clone()) != processes {
            self.notify_uses();
        }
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
        let now = (available.then_some(enabled), State::parse(&state), true);
        let before = (
            self.0.enabled.replace(now.0),
            self.0.state.replace(now.1),
            self.0.known.replace(now.2),
        );
        if before != now {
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
                eprintln!("{NAME}.{method}: {err}");
                // Buttons and the question go back to the real state
                this.notify();
            }
        });
    }

    fn notify(&self) {
        self.tell(&self.0.listeners);
    }

    fn notify_uses(&self) {
        self.tell(&self.0.use_listeners);
    }

    fn tell(&self, listeners: &Listeners) {
        // A listener may add another one
        let listeners = listeners.borrow().clone();
        for listener in listeners {
            listener(self);
        }
    }
}

/// An app can have several clients at GeoClue. The first one counts
fn one_for_each_process(mut processes: Vec<Process>) -> Vec<Process> {
    processes.sort_by_key(|(pid, _, since)| (*since, *pid));
    let mut seen = Vec::new();
    processes.retain(|(pid, _, _)| {
        let new = !seen.contains(pid);
        seen.push(*pid);
        new
    });
    processes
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
        let location = Location::default();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        location.subscribe(move |location| {
            log.borrow_mut()
                .push((location.current(), location.state()));
        });
        assert!(!location.known());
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
        assert!(location.known());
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
        let location = Location::default();
        let dict = glib::VariantDict::new(None);
        dict.insert("State", "asking");
        location.update(&dict.end());
        assert_eq!((location.current(), location.state()), (None, State::Idle));
        assert!(!location.known());
    }

    #[test]
    fn a_tab_has_its_title_and_below_it_the_browser() {
        let text = |tab: Option<(&str, &str, bool)>| {
            let used = Use {
                who: Who::Portal,
                tab: tab.map(|(title, host, private)| Tab {
                    title: title.into(),
                    host: host.into(),
                    private,
                }),
                since: 0,
            };
            let (title, below) = used.text("Firefox", "Private tab");
            format!("{title}|{}", below.unwrap_or_default())
        };
        assert_eq!(text(None), "Firefox|");
        assert_eq!(
            text(Some(("Berlin", "maps.example", false))),
            "Berlin|Firefox – maps.example"
        );
        assert_eq!(
            text(Some(("", "maps.example", false))),
            "maps.example|Firefox"
        );
        assert_eq!(text(Some(("a.html", "", false))), "a.html|Firefox");
        assert_eq!(text(Some(("x", "y", true))), "Private tab|Firefox");
        assert_eq!(text(Some(("", "", false))), "Firefox|");
    }

    #[test]
    fn a_process_with_two_clients_is_one_app() {
        let process = |pid, since| (pid, "app".to_owned(), since);
        assert_eq!(
            one_for_each_process(vec![process(7, 30), process(5, 20), process(7, 10)]),
            [process(7, 10), process(5, 20)]
        );
    }

    #[test]
    fn the_users_are_told_only_when_they_change() {
        let location = Location::default();
        let count = Rc::new(Cell::new(0));
        let counter = count.clone();
        location.subscribe_uses(move |_| counter.set(counter.get() + 1));
        assert_eq!(count.get(), 1);
        location.set_processes(Vec::new());
        assert_eq!(count.get(), 1);
        location.set_processes(vec![(u32::MAX, "maps".into(), 1)]);
        location.set_processes(vec![(u32::MAX, "maps".into(), 1)]);
        assert_eq!(count.get(), 2);
        // The process has gone: the name that it gave is left
        let uses = location.uses();
        assert_eq!(uses.len(), 1);
        assert!(uses[0].tab.is_none());
        location.owner_changed(APPS_NAME, false);
        assert_eq!((count.get(), location.uses().len()), (3, 0));
    }
}
