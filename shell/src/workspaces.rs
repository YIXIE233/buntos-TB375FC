// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The workspaces in the menu bar: one dot or one number for each, and the one that is shown is brighter. A click goes
//! there. System Settings > Desktop & Dock picks dots or numbers, or automatic (the default): dots, but only when more than
//! the first workspace is in use, so a person who never leaves it is not asked to understand them. The Window menu of the
//! app in front (appmenu.rs) moves a window to a workspace too. With one workspace there is nothing of this.
//!
//! The compositor has the workspaces (comp/src/workspaces.rs): GetWorkspaces, SwitchWorkspace, MoveWindowToWorkspace and
//! the signal WorkspacesChanged. They count from 1. GetWorkspacesInUse and WorkspacesInUseChanged are for the automatic look.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use bunt_i18n::{FluentArgs, Translations};
use gtk4::{self as gtk, gio, glib, prelude::*};

use crate::extras::Listeners;

const NAME: &str = "org.buntos.Compositor";
const PATH: &str = "/org/buntos/Compositor";
const INTERFACE: &str = "org.buntos.Compositor1";
const KEY: &str = "menu-bar-workspaces";
/// The most that the compositor offers (MOST in comp/src/workspaces.rs)
pub const MOST: u32 = 3;

/// The automatic dots stay this long after the person is back on the first workspace. They see the bright dot move there
const COOLDOWN: Duration = Duration::from_secs(3);

/// How the menu bar shows them
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Look {
    /// Dots while more than the first workspace is in use
    #[default]
    Automatic,
    Dots,
    Numbers,
}

impl Look {
    /// The look with this name in the settings. A name of a later version is automatic
    fn named(name: &str) -> Self {
        match name {
            "dots" => Self::Dots,
            "numbers" => Self::Numbers,
            _ => Self::Automatic,
        }
    }

    /// Whether the menu bar shows `count` workspaces
    fn shows(self, count: u32, in_use: bool) -> bool {
        count > 1 && (self != Self::Automatic || in_use)
    }
}

/// The state of the workspaces. A clone is the same state
#[derive(Clone)]
pub struct Workspaces(Rc<Inner>);

struct Inner {
    /// How many there are, and the one that is shown. None while the compositor does not answer
    state: Cell<Option<(u32, u32)>>,
    /// More than the first one is in use. Also true with a compositor that does not know
    in_use: Cell<bool>,
    /// The dots go away when it ends
    cooldown: RefCell<Option<glib::SourceId>>,
    look: Cell<Look>,
    proxy: RefCell<Option<gio::DBusProxy>>,
    subscriptions: RefCell<Vec<gio::SignalSubscription>>,
    listeners: Listeners<Workspaces>,
}

impl Workspaces {
    pub fn start(settings: Option<gio::Settings>) -> Self {
        let this = Self(Rc::new(Inner {
            state: Cell::new(None),
            in_use: Cell::new(true),
            cooldown: RefCell::default(),
            look: Cell::default(),
            proxy: RefCell::default(),
            subscriptions: RefCell::default(),
            listeners: Listeners::default(),
        }));
        // The program may be newer than the installed schema
        if let Some(settings) = settings.filter(|settings| {
            settings
                .settings_schema()
                .is_some_and(|schema| schema.has_key(KEY))
        }) {
            this.0.look.set(Look::named(&settings.string(KEY)));
            // The handler keeps the settings until the shell ends
            let (keep_alive, state) = (settings.clone(), this.clone());
            settings.connect_changed(Some(KEY), move |settings, _| {
                let _ = &keep_alive;
                state.0.look.set(Look::named(&settings.string(KEY)));
                state.notify();
            });
        }
        let state = this.clone();
        gio::DBusProxy::for_bus(
            gio::BusType::Session,
            gio::DBusProxyFlags::DO_NOT_LOAD_PROPERTIES
                | gio::DBusProxyFlags::DO_NOT_CONNECT_SIGNALS,
            None,
            NAME,
            PATH,
            INTERFACE,
            gio::Cancellable::NONE,
            move |result| match result {
                Ok(proxy) => state.follow(proxy),
                Err(err) => eprintln!("bunt-shell: {NAME}: {err}"),
            },
        );
        this
    }

    /// How many there are, and the one that is shown. None if there is only one
    pub fn visible(&self) -> Option<(u32, u32)> {
        self.0.state.get().filter(|(count, _)| *count > 1)
    }

    /// The same for the menu bar. None also while the automatic look has nothing to say
    fn in_menu_bar(&self) -> Option<(u32, u32)> {
        let (look, in_use) = (self.0.look.get(), self.0.in_use.get());
        self.visible()
            .filter(|(count, _)| look.shows(*count, in_use))
    }

    pub fn show(&self, number: u32) {
        self.call("SwitchWorkspace", number);
    }

    /// Moves the window in front there. The person goes with it
    pub fn move_window(&self, number: u32) {
        self.call("MoveWindowToWorkspace", number);
    }

    pub fn subscribe(&self, listener: impl Fn(&Workspaces) + 'static) {
        listener(self);
        self.0.listeners.borrow_mut().push(Box::new(listener));
    }

    fn call(&self, method: &'static str, number: u32) {
        let Some(proxy) = self.0.proxy.borrow().clone() else {
            return;
        };
        glib::spawn_future_local(async move {
            let reply = proxy
                .call_future(
                    method,
                    Some(&(number,).to_variant()),
                    gio::DBusCallFlags::NO_AUTO_START,
                    2000,
                )
                .await;
            if let Err(err) = reply {
                eprintln!("bunt-shell: {method}: {err}");
            }
        });
    }

    fn follow(&self, proxy: gio::DBusProxy) {
        let weak = Rc::downgrade(&self.0);
        let subscription = proxy.connection().subscribe_to_signal(
            Some(NAME),
            Some(INTERFACE),
            Some("WorkspacesChanged"),
            Some(PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(inner) = weak.upgrade() {
                    Workspaces(inner).update(signal.parameters.get());
                }
            },
        );
        let weak = Rc::downgrade(&self.0);
        let in_use = proxy.connection().subscribe_to_signal(
            Some(NAME),
            Some(INTERFACE),
            Some("WorkspacesInUseChanged"),
            Some(PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let (Some(inner), Some((in_use,))) = (weak.upgrade(), signal.parameters.get()) {
                    Workspaces(inner).in_use_changed(in_use);
                }
            },
        );
        self.0.subscriptions.replace(vec![subscription, in_use]);
        let weak = Rc::downgrade(&self.0);
        proxy.connect_notify_local(Some("g-name-owner"), move |_, _| {
            if let Some(inner) = weak.upgrade() {
                Workspaces(inner).read();
            }
        });
        self.0.proxy.replace(Some(proxy));
        self.read();
    }

    fn read(&self) {
        let Some(proxy) = self.0.proxy.borrow().clone() else {
            return;
        };
        let this = self.clone();
        glib::spawn_future_local(async move {
            // First, so that the dots do not show for a moment
            let in_use = proxy
                .call_future(
                    "GetWorkspacesInUse",
                    None,
                    gio::DBusCallFlags::NO_AUTO_START,
                    2000,
                )
                .await;
            let in_use = in_use.ok().and_then(|reply| reply.get());
            this.set_in_use(in_use.is_none_or(|(in_use,)| in_use));
            let reply = proxy
                .call_future(
                    "GetWorkspaces",
                    None,
                    gio::DBusCallFlags::NO_AUTO_START,
                    2000,
                )
                .await;
            this.update(reply.ok().and_then(|reply| reply.get()));
        });
    }

    fn update(&self, state: Option<(u32, u32)>) {
        if self.0.state.replace(state) != state {
            self.notify();
        }
    }

    /// The signal of the compositor. Dots come at once and go after the cooldown. A visit to another workspace ends it
    fn in_use_changed(&self, in_use: bool) {
        if in_use {
            return self.set_in_use(true);
        }
        if !self.0.in_use.get() || self.0.cooldown.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(&self.0);
        let cooldown = glib::timeout_add_local_once(COOLDOWN, move || {
            if let Some(inner) = weak.upgrade() {
                // It has ended by itself: nothing to remove
                inner.cooldown.take();
                Workspaces(inner).set_in_use(false);
            }
        });
        self.0.cooldown.replace(Some(cooldown));
    }

    fn set_in_use(&self, in_use: bool) {
        if let Some(cooldown) = self.0.cooldown.take() {
            cooldown.remove();
        }
        if self.0.in_use.replace(in_use) != in_use {
            self.notify();
        }
    }

    fn notify(&self) {
        for listener in self.0.listeners.borrow().iter() {
            listener(self);
        }
    }
}

/// The dots or the numbers for one menu bar
pub fn indicator(tr: &Rc<Translations>, workspaces: &Workspaces) -> gtk::Box {
    let row = gtk::Box::builder()
        .css_classes(["workspaces"])
        .visible(false)
        .build();
    row.update_property(&[gtk::accessible::Property::Label(&tr.get("workspaces"))]);
    let (weak, tr) = (row.downgrade(), tr.clone());
    // The buttons are made again only for another number or look: a new one would lose the finger that is on it
    let made: Cell<(u32, Look)> = Cell::default();
    workspaces.subscribe(move |workspaces| {
        let Some(row) = weak.upgrade() else {
            return;
        };
        let Some((count, current)) = workspaces.in_menu_bar() else {
            return row.set_visible(false);
        };
        let look = workspaces.0.look.get();
        if made.replace((count, look)) != (count, look) {
            while let Some(button) = row.first_child() {
                row.remove(&button);
            }
            for number in 1..=count {
                row.append(&button(look, number, workspaces));
            }
        }
        mark(&tr, &row, current);
        row.set_visible(true);
    });
    row
}

fn button(look: Look, number: u32, workspaces: &Workspaces) -> gtk::Button {
    let mark: gtk::Widget = if look == Look::Numbers {
        gtk::Label::builder()
            .label(number.to_string())
            .css_classes(["workspace-number"])
            .build()
            .upcast()
    } else {
        gtk::Box::builder()
            .css_classes(["workspace-dot"])
            .build()
            .upcast()
    };
    mark.set_halign(gtk::Align::Center);
    mark.set_valign(gtk::Align::Center);
    let button = gtk::Button::builder()
        .child(&mark)
        .css_classes(["workspace"])
        .build();
    let workspaces = workspaces.clone();
    button.connect_clicked(move |_| workspaces.show(number));
    button
}

/// Makes the one that is shown brighter, and says so to a screen reader
fn mark(tr: &Translations, row: &gtk::Box, current: u32) {
    let mut next = row.first_child();
    let mut number = 0;
    while let Some(button) = next {
        number += 1;
        let message = if number == current {
            button.add_css_class("current");
            "workspace-current"
        } else {
            button.remove_css_class("current");
            "workspace"
        };
        let mut args = FluentArgs::new();
        args.set("number", number.to_string());
        let label = tr.get_with(message, &args);
        button.set_tooltip_text(Some(&label));
        button.update_property(&[gtk::accessible::Property::Label(&label)]);
        next = button.next_sibling();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_is_not_known_is_automatic() {
        assert_eq!(Look::named("dots"), Look::Dots);
        assert_eq!(Look::named("numbers"), Look::Numbers);
        assert_eq!(Look::named("names"), Look::Automatic);
    }

    #[test]
    fn the_automatic_look_waits_until_workspaces_are_in_use() {
        assert!(!Look::Automatic.shows(2, false));
        assert!(Look::Automatic.shows(2, true));
        assert!(Look::Dots.shows(2, false));
        assert!(Look::Numbers.shows(3, false));
        assert!(!Look::Dots.shows(1, true));
    }

    #[test]
    fn the_schema_offers_the_looks() {
        let schema = include_str!("../data/org.buntos.shell.gschema.xml");
        let key = schema
            .split_once(&format!("<key name=\"{KEY}\""))
            .and_then(|(_, rest)| rest.split_once("</key>"))
            .map(|(key, _)| key)
            .expect("the key is in the schema");
        for name in ["automatic", "dots", "numbers"] {
            assert!(
                key.contains(&format!("<choice value=\"{name}\"/>")),
                "{name}"
            );
        }
        assert!(key.contains("<default>'automatic'</default>"));
    }

    #[test]
    fn the_compositor_offers_no_more_than_the_menu_knows() {
        let source = include_str!("../../comp/src/workspaces.rs");
        assert!(source.contains(&format!("pub const MOST: u32 = {MOST};")));
    }
}
