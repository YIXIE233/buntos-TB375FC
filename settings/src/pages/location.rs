// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Location: the switch, the apps and browser tabs that use the location now, and the apps with access.
//!
//! Only Flatpak apps have a permission that can be given and taken back: the desktop portal asks for them and keeps the
//! answer. All other apps can use the location while the switch is on. The shell notes each one that did (GSettings
//! org.buntos.shell location-apps), and the page says so instead of a switch that could not stop them.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use bunt_i18n::{FluentArgs, Translations};
use bunt_location::{
    Location, State, desktop,
    permissions::{self, Permission},
};
use gtk4::{self as gtk, gio, glib, prelude::*};

use super::{Context, has_key, shell_settings};
use crate::{
    dbus,
    widgets::{self, BadgeSize, Tint, badge},
};

const ICON: &str = "location-services-active-symbolic";
const HISTORY: &str = "location-apps";
const APP_ICON_SIZE: i32 = 24;

struct LocationPage {
    context: Rc<Context>,
    location: Location,
    switch: gtk::Switch,
    content: gtk::ScrolledWindow,
    no_gps: gtk::Box,
    now: gtk::ListBox,
    once: gtk::ListBox,
    apps: gtk::ListBox,
    history: Option<gio::Settings>,
    permissions: RefCell<HashMap<String, Permission>>,
    /// Follows the answers of the portal
    watch: RefCell<Option<gio::SignalSubscription>>,
    /// Counts the readings of the permissions, so that an old one stops
    reading: Cell<u64>,
}

pub fn build(context: &Rc<Context>) -> gtk::Widget {
    let tr = &context.tr;
    let (scroller, column) = widgets::page();
    let switch = gtk::Switch::new();
    switch.update_property(&[gtk::accessible::Property::Label(&tr.get("page-location"))]);
    let hero = widgets::group(&column, None, None);
    hero.append(&widgets::hero_row(
        &badge(ICON, Tint::Blue, BadgeSize::Medium),
        &tr.get("page-location"),
        &tr.get("location-description"),
        Some(switch.upcast_ref()),
    ));
    // "Only This Time" in the question of the shell: the switch is off, and GPS is on
    let once = widgets::group(&column, None, None);
    let (once_row, accessories) = widgets::rich_row(None, &tr.get("location-once"), None);
    let stop = gtk::Button::with_label(&tr.get("location-stop"));
    accessories.append(&stop);
    once.append(&once_row);

    let now = widgets::group(&column, Some(&tr.get("location-now")), None);
    let apps = widgets::group(
        &column,
        Some(&tr.get("location-apps")),
        Some(&tr.get("location-apps-description")),
    );
    let no_gps = widgets::placeholder(
        ICON,
        Tint::Gray,
        &tr.get("location-no-gps"),
        &tr.get("location-no-gps-description"),
    );
    let whole = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    whole.append(&scroller);
    whole.append(&no_gps);

    let page = Rc::new(LocationPage {
        context: context.clone(),
        location: Location::default(),
        switch: switch.clone(),
        content: scroller,
        no_gps,
        now,
        once,
        apps,
        history: shell_settings().filter(|settings| has_key(settings, HISTORY)),
        permissions: RefCell::default(),
        watch: RefCell::default(),
        reading: Cell::default(),
    });
    let location = page.location.clone();
    switch.connect_active_notify(move |switch| {
        // Also after the page itself set it
        if location
            .current()
            .is_some_and(|current| current != switch.is_active())
        {
            location.set(switch.is_active());
        }
    });
    let location = page.location.clone();
    stop.connect_clicked(move |_| location.set(false));
    page.follow();
    widgets::keep_alive(&whole, page);
    whole.upcast()
}

impl LocationPage {
    fn follow(self: &Rc<Self>) {
        // The page can go before the bus answers
        let weak = Rc::downgrade(self);
        let on_state = weak.clone();
        self.location.subscribe(move |_| {
            if let Some(page) = on_state.upgrade() {
                page.show_state();
            }
        });
        let on_uses = weak.clone();
        self.location.subscribe_uses(move |_| {
            if let Some(page) = on_uses.upgrade() {
                page.show_users();
                page.show_apps();
            }
        });
        if let Some(history) = &self.history {
            let on_history = weak.clone();
            history.connect_changed(Some(HISTORY), move |_, _| {
                if let Some(page) = on_history.upgrade() {
                    page.show_apps();
                }
            });
        }
        let on_permissions = weak.clone();
        glib::spawn_future_local(async move {
            match dbus::system().await {
                Ok(bus) => {
                    if let Some(page) = weak.upgrade() {
                        page.location.follow(&bus);
                    }
                }
                Err(err) => eprintln!("bunt-settings: no system bus: {err}"),
            }
            let Ok(bus) = dbus::session().await else {
                return;
            };
            if let Some(page) = weak.upgrade() {
                let watch = permissions::watch(&bus, move || {
                    if let Some(page) = on_permissions.upgrade() {
                        page.read_permissions();
                    }
                });
                page.watch.replace(Some(watch));
                page.read_permissions();
            }
        });
    }

    fn read_permissions(self: &Rc<Self>) {
        let reading = self.reading.get() + 1;
        self.reading.set(reading);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let answers = permissions::all().await;
            if let Some(page) = weak.upgrade()
                && page.reading.get() == reading
            {
                page.permissions.replace(answers);
                page.show_apps();
            }
        });
    }

    fn show_state(self: &Rc<Self>) {
        let current = self.location.current();
        self.switch.set_active(current == Some(true));
        self.content
            .set_visible(current.is_some() || !self.location.known());
        self.switch.set_sensitive(current.is_some());
        self.no_gps
            .set_visible(current.is_none() && self.location.known());
        let once = current == Some(false) && self.location.state() == State::Active;
        widgets::set_group_visible(&self.once, once);
        self.show_users();
        self.show_apps();
    }

    fn show_users(&self) {
        let tr = &self.context.tr;
        widgets::clear(&self.now);
        let state = self.location.state();
        let asked = state != State::Active;
        let mut uses = self.location.uses();
        if state == State::Idle {
            // An app that has just started or stopped
            uses.clear();
        }
        for used in &uses {
            let app = used.who.name().unwrap_or_else(|| tr.get("location-portal"));
            let (title, mut below) = used.text(&app, &tr.get("location-private-tab"));
            if asked {
                let text = tr.get("location-asked");
                below = Some(below.map_or(text.clone(), |below| format!("{below} – {text}")));
            }
            let icon = app_icon(&used.who.icon());
            let (row, _) = widgets::rich_row(Some(icon.upcast_ref()), &title, below.as_deref());
            row.set_tooltip_text(Some(&title));
            self.now.append(&row);
        }
        if uses.is_empty() {
            // GPS is on, but the service that knows the apps is not there
            let text = if state == State::Active {
                "location-somebody"
            } else {
                "location-nobody"
            };
            self.now
                .append(&widgets::rich_row(None, &tr.get(text), None).0);
        }
    }

    fn show_apps(self: &Rc<Self>) {
        let tr = &self.context.tr;
        let history: HashMap<String, i64> = self
            .history
            .as_ref()
            .and_then(|settings| settings.value(HISTORY).get())
            .unwrap_or_default();
        let active = self.location.state() == State::Active;
        let now: Vec<String> = self
            .location
            .uses()
            .iter()
            .filter(|_| active)
            .filter_map(|used| used.who.id())
            .collect();
        let mut apps: Vec<_> = access(&history, &self.permissions.borrow())
            .into_iter()
            // An app that was removed has no desktop file
            .filter_map(|app| Some((desktop(&app.id)?, app)))
            .collect();
        apps.sort_by_key(|(info, _)| info.name().to_lowercase());

        widgets::clear(&self.apps);
        if apps.is_empty() {
            self.apps
                .append(&widgets::rich_row(None, &tr.get("location-no-apps"), None).0);
        }
        for (info, app) in apps {
            let mut below = if now.contains(&app.id) {
                tr.get("location-used-now")
            } else {
                last_use(tr, app.last_use)
            };
            if app.allowed.is_none() && is_browser(&info) {
                below = format!("{below} – {}", tr.get("location-asks-each-site"));
            }
            let icon = info
                .icon()
                .unwrap_or_else(|| gio::ThemedIcon::new("application-x-executable").upcast());
            let name = info.name();
            let (row, accessories) =
                widgets::rich_row(Some(app_icon(&icon).upcast_ref()), &name, Some(&below));
            if let Some(allowed) = app.allowed {
                accessories.append(&self.permission_switch(&app.id, &name, allowed));
            }
            self.apps.append(&row);
        }
    }

    fn permission_switch(self: &Rc<Self>, id: &str, name: &str, allowed: bool) -> gtk::Switch {
        let switch = gtk::Switch::builder()
            .active(allowed)
            .valign(gtk::Align::Center)
            .build();
        switch.update_property(&[gtk::accessible::Property::Label(name)]);
        let (weak, id) = (Rc::downgrade(self), id.to_owned());
        switch.connect_active_notify(move |switch| {
            let (weak, id, allow) = (weak.clone(), id.clone(), switch.is_active());
            glib::spawn_future_local(async move {
                let result = permissions::set(&id, allow).await;
                if let Some(page) = weak.upgrade()
                    && let Err(err) = result
                {
                    page.context
                        .notify_error("location-permission-failed", dbus::message(&err));
                    // The switch goes back
                    page.show_apps();
                }
            });
        });
        switch
    }
}

fn app_icon(icon: &gio::Icon) -> gtk::Image {
    gtk::Image::builder()
        .gicon(icon)
        .pixel_size(APP_ICON_SIZE)
        .build()
}

fn is_browser(info: &impl IsA<gio::AppInfo>) -> bool {
    info.as_ref()
        .supported_types()
        .iter()
        .any(|kind| kind == "x-scheme-handler/https")
}

/// An app in the list
#[derive(Debug, PartialEq, Eq)]
struct Access {
    id: String,
    /// The answer for a Flatpak app. None for an app that is never asked
    allowed: Option<bool>,
    last_use: i64,
}

/// Each app once: the ones with an answer at the portal, and the ones that used the location
fn access(
    history: &HashMap<String, i64>,
    permissions: &HashMap<String, Permission>,
) -> Vec<Access> {
    let mut apps: Vec<Access> = permissions
        .iter()
        // The portal keeps answers without an app under an empty name
        .filter(|(id, _)| !id.is_empty())
        .map(|(id, answer)| Access {
            id: id.clone(),
            allowed: Some(answer.level > 0),
            last_use: answer.last_use.max(history.get(id).copied().unwrap_or(0)),
        })
        .collect();
    let others = history
        .iter()
        .filter(|(id, _)| !permissions.contains_key(*id));
    apps.extend(others.map(|(id, last_use)| Access {
        id: id.clone(),
        allowed: None,
        last_use: *last_use,
    }));
    apps
}

fn last_use(tr: &Translations, time: i64) -> String {
    let (Ok(then), Ok(now)) = (
        glib::DateTime::from_unix_local(time),
        glib::DateTime::now_local(),
    ) else {
        return tr.get("location-never-used");
    };
    if time <= 0 {
        return tr.get("location-never-used");
    }
    let day = |date: &glib::DateTime| date.ymd();
    if day(&then) == day(&now) {
        return tr.get("location-used-today");
    }
    if now
        .add_days(-1)
        .is_ok_and(|before| day(&before) == day(&then))
    {
        return tr.get("location-used-yesterday");
    }
    let mut args = FluentArgs::new();
    args.set("date", then.format("%x").unwrap_or_default().to_string());
    tr.get_with("location-used-on", &args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_is_in_the_list_once_and_only_an_asked_app_has_a_switch() {
        let history = HashMap::from([("maps".to_owned(), 90), ("firefox".to_owned(), 70)]);
        let answer = |level, last_use| Permission { level, last_use };
        let permissions = HashMap::from([
            ("maps".to_owned(), answer(8, 20)),
            ("weather".to_owned(), answer(0, 0)),
            (String::new(), answer(8, 5)),
        ]);
        let mut apps = access(&history, &permissions);
        apps.sort_by(|a, b| a.id.cmp(&b.id));
        let app = |id: &str, allowed, last_use| Access {
            id: id.into(),
            allowed,
            last_use,
        };
        assert_eq!(
            apps,
            [
                app("firefox", None, 70),
                app("maps", Some(true), 90),
                app("weather", Some(false), 0),
            ]
        );
    }
}
