// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Location for apps: the question while it is off, and the sign in the menu bar while GPS is on.
//!
//! The switch, the state and who uses the location come from the crate bunt-location. While location is off the system
//! service keeps the app waiting, and its state is "asking": then the question comes up here. Without the service or
//! without a GPS there is no switch, no question and no sign.
//!
//! GeoClue gives no position without an agent in the session, so the shell is that too ([`Agent`]).

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use bunt_i18n::Translations;
pub use bunt_location::{Location, State};
use bunt_location::{Use, permissions};
use gtk4::{self as gtk, gio, glib, prelude::*};
use gtk4_layer_shell::KeyboardMode;

use crate::{
    extras::{self, Menu},
    menubar,
    service_dialog::Frame,
    shell_settings,
};

/// Only a person answers this window: it is in the lists of comp/src/agent.rs and agent/src/atspi.rs
pub(crate) const NAMESPACE: &str = "bunt-location";
pub const ICON: &str = "location-services-active-symbolic";
pub const OFF_ICON: &str = "location-services-disabled-symbolic";
/// The apps that got the location, with the time: {name of the desktop file: Unix time}. System Settings shows them
const HISTORY: &str = "location-apps";

/// The answers to the question, with their names on D-Bus and their messages
const ANSWERS: [(&str, &str); 3] = [
    ("once", "location-once"),
    ("on", "location-turn-on"),
    (LATER, "location-later"),
];
const LATER: &str = "later";

/// Follows the services of the location, and is the agent of GeoClue
pub fn start() -> Location {
    let location = Location::default();
    let this = location.clone();
    glib::spawn_future_local(async move {
        match gio::bus_get_future(gio::BusType::System).await {
            Ok(bus) => {
                Agent::start(&bus);
                this.follow(&bus);
            }
            Err(err) => eprintln!("bunt-shell: no system bus, location is off: {err}"),
        }
    });
    if let Some(settings) = shell_settings().filter(has_history) {
        let on_state = settings.clone();
        location.subscribe(move |location| remember(location, &on_state));
        location.subscribe_uses(move |location| remember(location, &settings));
    }
    location
}

/// A schema of an older version has no such key
fn has_history(settings: &gio::Settings) -> bool {
    settings
        .settings_schema()
        .is_some_and(|schema| schema.has_key(HISTORY))
}

/// Notes the apps that get the location now. An app that only waits for an answer did not get it
fn remember(location: &Location, settings: &gio::Settings) {
    if location.state() != State::Active {
        return;
    }
    let old: HashMap<String, i64> = settings.value(HISTORY).get().unwrap_or_default();
    let new = with_uses(old.clone(), &location.uses());
    if new != old
        && let Err(err) = settings.set_value(HISTORY, &new.to_variant())
    {
        eprintln!("bunt-shell: {HISTORY}: {err}");
    }
}

fn with_uses(mut history: HashMap<String, i64>, uses: &[Use]) -> HashMap<String, i64> {
    for (id, since) in uses.iter().filter_map(|u| Some((u.who.id()?, u.since))) {
        let time = history.entry(id).or_default();
        *time = since.max(*time);
    }
    history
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
    // The rows follow a new app or a new title while the menu is open
    let refresh = menu.refresher();
    location.subscribe_uses(move |_| refresh());
    let (tr, location) = (tr.clone(), location.clone());
    menu.on_show(move |menu| fill(menu, &tr, &location));
    button
}

/// The menu of the sign: the switch, a row for each app or tab, and the way to System Settings
fn fill(menu: &Menu, tr: &Translations, location: &Location) {
    let active = location.state() == State::Active;
    let setter = location.clone();
    menu.title_switch(
        &tr.get("location-title"),
        location.current() == Some(true),
        move |on| setter.set(on),
    );
    let uses = location.uses();
    if uses.is_empty() {
        menu.text(&tr.get(if active {
            "location-active"
        } else {
            "location-refused"
        }));
    } else {
        menu.section(&tr.get(if active {
            "location-used-by"
        } else {
            "location-asked-by"
        }));
        for used in &uses {
            let (title, subtitle) = row_text(tr, used);
            menu.append(
                &menu.app_row(&used.who.icon(), &title, subtitle.as_deref(), || {
                    menubar::open_settings(Some("location"))
                }),
            );
        }
    }
    menu.separator();
    // "Only This Time": the switch is off already, so it cannot turn GPS off
    if active && location.current() == Some(false) {
        let stop = location.clone();
        menu.action(&tr.get("location-stop"), move || stop.set(false));
    }
    menu.action(&tr.get("location-settings"), || {
        menubar::open_settings(Some("location"))
    });
}

/// The tab with its browser and website below, or the app alone
fn row_text(tr: &Translations, used: &Use) -> (String, Option<String>) {
    let app = used.who.name().unwrap_or_else(|| tr.get("location-portal"));
    used.text(&app, &tr.get("location-private-tab"))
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
                    let allowed = permissions::level(&app).await.min(wanted);
                    invocation.return_value(Some(&(allowed > 0, allowed).to_variant()));
                });
            })
            .property(|_, _, _, _, _| permissions::EXACT.to_variant())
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

#[cfg(test)]
mod tests {
    use bunt_location::Who;

    use super::*;

    #[test]
    fn the_history_keeps_the_last_use_of_installed_apps() {
        let used = |who| Use {
            who,
            tab: None,
            since: 50,
        };
        let old = HashMap::from([("org.example.Maps".to_owned(), 40)]);
        // A program without a desktop file and the portal have no name to keep
        let uses = [used(Who::Program("gps-tool".into())), used(Who::Portal)];
        assert_eq!(with_uses(old.clone(), &uses), old);
    }
}
