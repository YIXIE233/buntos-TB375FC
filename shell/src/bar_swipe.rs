// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A swipe down from the menu bar with one finger opens a panel: the agent terminal from the middle third
//! (comp/src/agent_terminal.rs), Control Center from the right third, as on an iPad. System Settings > Menu Bar picks the
//! panel of each part. The left third has the menus of the app and no swipe.
//!
//! The finger starts on the menu bar and may leave it: the compositor sends the whole movement to the surface where it
//! started. The panel opens while the finger is still down. GTK ignores the lift of that finger (`check_autohide` in
//! gdksurface.c), so the panel stays. A tap still opens the item under the finger, and the mouse does not swipe.
//!
//! The menus of the app may reach into the middle. GTK opens them at the press, before a swipe can be known. So a finger
//! on such a menu belongs to the swipe at first, and the menu opens when the finger lifts at the same place.

use std::{cell::RefCell, rc::Rc};

use gtk4::{self as gtk, gio, prelude::*};

const MIDDLE_KEY: &str = "menu-bar-swipe-middle";
const RIGHT_KEY: &str = "menu-bar-swipe-right";
/// How far down the finger goes until the panel opens: about 1 cm on the TB375FC
const DISTANCE: f64 = 44.0;
/// A finger that moved less than this in each direction did not swipe: it is a tap
const TAP: f64 = 16.0;

const COMPOSITOR: &str = "org.buntos.Compositor";
const COMPOSITOR_PATH: &str = "/org/buntos/Compositor";
const COMPOSITOR_INTERFACE: &str = "org.buntos.Compositor1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Panel {
    NotificationCenter,
    ControlCenter,
    AgentTerminal,
}

impl Panel {
    /// The panel with this name in the settings. "off" and names of a later version open nothing
    fn named(name: &str) -> Option<Self> {
        match name {
            "notification-center" => Some(Self::NotificationCenter),
            "control-center" => Some(Self::ControlCenter),
            "agent-terminal" => Some(Self::AgentTerminal),
            _ => None,
        }
    }
}

/// Whether the finger went down far enough, and more down than sideways
fn pulled(dx: f64, dy: f64) -> bool {
    dy >= DISTANCE && dy > dx.abs()
}

/// The setting of the third in which the finger started
fn key(x: f64, width: f64) -> Option<&'static str> {
    if x < width / 3.0 {
        None
    } else if x < width * 2.0 / 3.0 {
        Some(MIDDLE_KEY)
    } else {
        Some(RIGHT_KEY)
    }
}

fn tapped(dx: f64, dy: f64) -> bool {
    dx.abs() < TAP && dy.abs() < TAP
}

/// The item of a GtkPopoverMenuBar at this place
fn menu_at(bar: &gtk::Widget, x: f64, y: f64) -> Option<gtk::Widget> {
    let mut widget = bar.pick(x, y, gtk::PickFlags::DEFAULT)?;
    loop {
        let parent = widget.parent()?;
        if parent.is::<gtk::PopoverMenuBar>() {
            return Some(widget);
        }
        widget = parent;
    }
}

fn show_agent_terminal() {
    gio::bus_get(gio::BusType::Session, gio::Cancellable::NONE, |bus| {
        let bus = match bus {
            Ok(bus) => bus,
            Err(err) => return eprintln!("bunt-shell: ShowAgentTerminal: {err}"),
        };
        bus.call(
            Some(COMPOSITOR),
            COMPOSITOR_PATH,
            COMPOSITOR_INTERFACE,
            "ShowAgentTerminal",
            None,
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
            |result| {
                if let Err(err) = result {
                    eprintln!("bunt-shell: ShowAgentTerminal: {err}");
                }
            },
        );
    });
}

/// Lets a swipe down from `bar` open the panels of these two buttons
pub fn attach(
    bar: &gtk::Box,
    settings: &gio::Settings,
    notifications: &gtk::MenuButton,
    controls: &gtk::MenuButton,
) {
    let known = settings
        .settings_schema()
        .is_some_and(|schema| schema.has_key(MIDDLE_KEY) && schema.has_key(RIGHT_KEY));
    if !known {
        // The program is newer than the installed schema
        return;
    }
    // Before the buttons (Capture), so that the item under the finger does not open too
    let drag = gtk::GestureDrag::builder()
        .touch_only(true)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let settings = settings.clone();
    let panel_at = move |bar: &gtk::Widget, x: f64| {
        let key = key(x, f64::from(bar.width()))?;
        Panel::named(&settings.string(key))
    };
    // The panel of this swipe, until it opens, and the menu under the finger
    let panel: Rc<RefCell<Option<Panel>>> = Rc::default();
    let menu: Rc<RefCell<Option<gtk::Widget>>> = Rc::default();

    let (pending, held) = (panel.clone(), menu.clone());
    drag.connect_drag_begin(move |drag, x, y| {
        let bar = drag.widget();
        let panel = bar.as_ref().and_then(|bar| panel_at(bar, x));
        let item = bar
            .filter(|_| panel.is_some())
            .and_then(|bar| menu_at(&bar, x, y));
        if item.is_some() {
            drag.set_state(gtk::EventSequenceState::Claimed);
        }
        pending.replace(panel);
        held.replace(item);
    });

    let (pending, held) = (panel.clone(), menu.clone());
    let (notifications, controls) = (notifications.clone(), controls.clone());
    drag.connect_drag_update(move |drag, dx, dy| {
        if !pulled(dx, dy) {
            return;
        }
        let Some(panel) = pending.take() else {
            return;
        };
        held.take();
        drag.set_state(gtk::EventSequenceState::Claimed);
        let button = match panel {
            Panel::NotificationCenter => &notifications,
            Panel::ControlCenter => &controls,
            Panel::AgentTerminal => return show_agent_terminal(),
        };
        if !button.is_active() {
            button.popup();
        }
    });

    drag.connect_drag_end(move |_, dx, dy| {
        panel.take();
        if let Some(item) = menu.take()
            && tapped(dx, dy)
        {
            item.activate();
        }
    });
    bar.add_controller(drag);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_swipe_goes_down_and_far_enough() {
        assert!(pulled(0.0, 44.0));
        assert!(pulled(-40.0, 60.0));
        assert!(!pulled(0.0, 43.0));
        assert!(!pulled(80.0, 60.0));
        assert!(!pulled(0.0, -60.0));
    }

    #[test]
    fn the_middle_and_the_right_have_a_setting() {
        assert_eq!(key(0.0, 1309.0), None);
        assert_eq!(key(436.0, 1309.0), None);
        assert_eq!(key(437.0, 1309.0), Some(MIDDLE_KEY));
        assert_eq!(key(872.0, 1309.0), Some(MIDDLE_KEY));
        assert_eq!(key(873.0, 1309.0), Some(RIGHT_KEY));
    }

    #[test]
    fn a_finger_that_shakes_still_taps() {
        assert!(tapped(0.0, 0.0));
        assert!(tapped(-15.0, 15.0));
        assert!(!tapped(0.0, 16.0));
        assert!(!tapped(-16.0, 0.0));
    }

    /// The names here, the choices in the schema and the list in System Settings (settings/src/pages/menu_bar.rs) are
    /// the same
    #[test]
    fn the_schema_offers_the_panels() {
        let schema = include_str!("../data/org.buntos.shell.gschema.xml");
        for (key, default) in [
            (MIDDLE_KEY, "agent-terminal"),
            (RIGHT_KEY, "control-center"),
        ] {
            let (_, entry) = schema.split_once(&format!("name=\"{key}\"")).unwrap();
            let (entry, _) = entry.split_once("</key>").unwrap();
            assert!(entry.contains(&format!("<default>'{default}'</default>")));
            let choices: Vec<Option<Panel>> = entry
                .split("<choice value=\"")
                .skip(1)
                .map(|choice| Panel::named(choice.split('"').next().unwrap()))
                .collect();
            assert_eq!(
                choices,
                [
                    Some(Panel::NotificationCenter),
                    Some(Panel::ControlCenter),
                    Some(Panel::AgentTerminal),
                    None
                ]
            );
        }
    }
}
