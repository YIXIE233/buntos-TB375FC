// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The names in the overview of all windows: under each window its app, and under each workspace its number.
//!
//! The compositor draws the windows and takes the input (comp/src/overview.rs). It says where the names go with the signal
//! OverviewChanged. The names are in one window for each screen, which lies between the wallpaper and the windows and lets
//! each click through.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::{Rc, Weak},
    time::Duration,
};

use bunt_i18n::{FluentArgs, Translations};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use gtk4_layer_shell::{Edge, Layer, LayerShell};

use crate::layer_window;

const NAME: &str = "org.buntos.Compositor";
const PATH: &str = "/org/buntos/Compositor";
const INTERFACE: &str = "org.buntos.Compositor1";
/// The compositor looks for this name (LABELS_NAMESPACE in comp/src/overview_scene.rs)
const NAMESPACE: &str = "bunt-overview";
/// style.css, .overview-names
const FADE: Duration = Duration::from_millis(200);
const ICON: i32 = 22;
const SPACING: i32 = 7;
/// A wide letter of the font
const LETTER: i32 = 9;
/// The name of a very narrow window gets this much room
const NARROWEST: i32 = 140;
const WORKSPACE_WIDTH: i32 = 180;
/// Between the picture of a workspace and its name
const WORKSPACE_GAP: i32 = 7;

/// (app ID, title, middle, top, width)
type WindowName = (String, String, i32, i32, i32);
/// (name of the screen, windows, workspaces as (middle, lower end), where to say that there is no window or -1)
type Screen = (String, Vec<WindowName>, Vec<(i32, i32)>, i32);

/// The windows with the names. The subscription keeps it until the shell ends
struct Overview {
    app: gtk::Application,
    tr: Rc<Translations>,
    windows: RefCell<HashMap<String, gtk::ApplicationWindow>>,
    hide: RefCell<Option<glib::SourceId>>,
}

pub fn start(app: &gtk::Application, tr: &Rc<Translations>) {
    let overview = Rc::new(Overview {
        app: app.clone(),
        tr: tr.clone(),
        windows: RefCell::default(),
        hide: RefCell::default(),
    });
    gio::bus_get(
        gio::BusType::Session,
        gio::Cancellable::NONE,
        move |result| {
            let connection = match result {
                Ok(connection) => connection,
                Err(err) => return eprintln!("bunt-shell: session bus: {err}"),
            };
            let subscription = connection.subscribe_to_signal(
                Some(NAME),
                Some(INTERFACE),
                Some("OverviewChanged"),
                Some(PATH),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some((screens,)) = signal.parameters.get::<(Vec<Screen>,)>() {
                        overview.update(&screens);
                    }
                },
            );
            // Until the shell ends
            std::mem::forget(subscription);
        },
    );
}

impl Overview {
    fn update(self: &Rc<Self>, screens: &[Screen]) {
        if let Some(hide) = self.hide.take() {
            hide.remove();
        }
        let open: HashSet<&String> = screens.iter().map(|(name, ..)| name).collect();
        for (name, window) in self.windows.borrow().iter() {
            if !open.contains(name)
                && let Some(names) = window.child()
            {
                names.remove_css_class("shown");
            }
        }
        for screen in screens {
            self.show(screen);
        }
        if screens.is_empty() {
            let this = Rc::downgrade(self);
            self.hide
                .replace(Some(glib::timeout_add_local_once(FADE, move || {
                    if let Some(this) = Weak::upgrade(&this) {
                        this.hide.take();
                        for window in this.windows.borrow().values() {
                            window.set_visible(false);
                        }
                    }
                })));
        }
    }

    fn show(&self, (screen, windows, workspaces, empty): &Screen) {
        let Some(monitor) = monitor(screen) else {
            return;
        };
        let window = self
            .windows
            .borrow_mut()
            .entry(screen.clone())
            .or_insert_with(|| names_window(&self.app))
            .clone();
        window.set_monitor(Some(&monitor));
        let names = gtk::Fixed::builder()
            .css_classes(["overview-names"])
            .build();
        let mut apps: HashMap<&str, u32> = HashMap::new();
        for (app_id, ..) in windows {
            *apps.entry(app_id).or_default() += 1;
        }
        let limit = monitor.geometry().width();
        for (app_id, title, middle, top, width) in windows {
            let width = (*width).max(NARROWEST);
            let info = crate::apps::for_window(app_id);
            let app = info.as_ref().map(|info| info.name().to_string());
            let image = match info.as_ref().and_then(|info| info.icon()) {
                Some(icon) => gtk::Image::from_gicon(&icon),
                None => gtk::Image::from_icon_name("application-x-executable"),
            };
            image.set_pixel_size(ICON);
            let label = gtk::Label::builder()
                .label(name_of(
                    app.as_deref(),
                    app_id,
                    title,
                    apps[app_id.as_str()],
                ))
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(letters(width))
                .build();
            let row = gtk::Box::builder()
                .spacing(SPACING)
                .halign(gtk::Align::Center)
                .hexpand(true)
                .build();
            row.append(&image);
            row.append(&label);
            put(&names, &row, *middle, *top, width, limit);
        }
        for (index, (middle, bottom)) in workspaces.iter().enumerate() {
            let mut args = FluentArgs::new();
            args.set("number", (index + 1).to_string());
            let label = gtk::Label::builder()
                .label(self.tr.get_with("workspace", &args))
                .hexpand(true)
                .css_classes(["overview-workspace"])
                .build();
            put(
                &names,
                &label,
                *middle,
                bottom + WORKSPACE_GAP,
                WORKSPACE_WIDTH,
                limit,
            );
        }
        if *empty >= 0 {
            let label = gtk::Label::builder()
                .label(self.tr.get("overview-empty"))
                .hexpand(true)
                .css_classes(["overview-empty"])
                .build();
            put(&names, &label, limit / 2, empty - 12, limit, limit);
        }
        // The names of the last time are at other places. They do not fade out: the windows leave them at once
        let shown = window.is_visible();
        window.set_child(Some(&names));
        if !shown {
            window.set_visible(true);
        }
        // The transition starts only after the first picture without the class
        glib::idle_add_local_once(move || names.add_css_class("shown"));
    }
}

/// A row of `width` around `middle`, moved to the side if it would leave the screen
fn put(
    names: &gtk::Fixed,
    row: &impl IsA<gtk::Widget>,
    middle: i32,
    y: i32,
    width: i32,
    limit: i32,
) {
    let holder = gtk::Box::builder().width_request(width).build();
    holder.append(row);
    names.put(&holder, f64::from(left(middle, width, limit)), f64::from(y));
}

/// How many letters of a name fit next to the icon. A long name does not make the row wider than the window
fn letters(width: i32) -> i32 {
    ((width - ICON - SPACING) / LETTER).max(1)
}

fn left(middle: i32, width: i32, limit: i32) -> i32 {
    (middle - width / 2).clamp(0, (limit - width).max(0))
}

/// The name of the app. With more than one of its windows, or without a name, the title says more
fn name_of(app: Option<&str>, app_id: &str, title: &str, windows: u32) -> String {
    match app {
        Some(app) if windows == 1 || title.trim().is_empty() => app,
        _ if !title.trim().is_empty() => title,
        _ => app_id,
    }
    .to_owned()
}

fn monitor(name: &str) -> Option<gdk::Monitor> {
    gdk::Display::default()?
        .monitors()
        .iter::<gdk::Monitor>()
        .flatten()
        .find(|monitor| {
            monitor
                .connector()
                .is_some_and(|connector| connector == name)
        })
}

fn names_window(app: &gtk::Application) -> gtk::ApplicationWindow {
    let window = layer_window(app, NAMESPACE);
    window.set_layer(Layer::Bottom);
    for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
        window.set_anchor(edge, true);
    }
    // The whole screen, below the bars too: the compositor counts from its corner
    window.set_exclusive_zone(-1);
    window.connect_realize(|window| {
        if let Some(surface) = window.surface() {
            surface.connect_layout(|surface, _, _| {
                surface.set_input_region(Some(&gtk::cairo::Region::create()));
            });
        }
    });
    window
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_of_one_app_show_their_titles() {
        assert_eq!(
            name_of(Some("Files"), "org.gnome.Nautilus", "Home", 1),
            "Files"
        );
        assert_eq!(
            name_of(Some("Files"), "org.gnome.Nautilus", "Home", 2),
            "Home"
        );
        assert_eq!(
            name_of(Some("Files"), "org.gnome.Nautilus", " ", 2),
            "Files"
        );
        assert_eq!(name_of(None, "some.tool", "Tool", 1), "Tool");
        assert_eq!(name_of(None, "some.tool", "", 1), "some.tool");
    }

    #[test]
    fn names_stay_on_the_screen() {
        assert_eq!(left(600, 200, 1309), 500);
        assert_eq!(left(40, 200, 1309), 0);
        assert_eq!(left(1300, 200, 1309), 1109);
        assert_eq!(left(200, 500, 400), 0);
    }

    #[test]
    fn the_compositor_looks_for_this_window() {
        let source = include_str!("../../comp/src/overview_scene.rs");
        assert!(source.contains(&format!("const LABELS_NAMESPACE: &str = \"{NAMESPACE}\";")));
    }
}
