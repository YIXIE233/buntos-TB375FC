// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A swipe down from the menu bar with one finger opens a panel, as on an iPad: Notification Center from the left half,
//! Control Center from the right half. System Settings > Menu Bar picks the panel of each half.
//!
//! The finger starts on the menu bar and may leave it: the compositor sends the whole movement to the surface where it
//! started. The panel opens while the finger is still down. GTK ignores the lift of that finger (`check_autohide` in
//! gdksurface.c), so the panel stays. A tap still opens the item under the finger, and the mouse does not swipe.

use gtk4::{self as gtk, gio, prelude::*};

const LEFT_KEY: &str = "menu-bar-swipe-left";
const RIGHT_KEY: &str = "menu-bar-swipe-right";
/// How far down the finger goes until the panel opens: about 1 cm on the TB375FC
const DISTANCE: f64 = 44.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Panel {
    NotificationCenter,
    ControlCenter,
}

impl Panel {
    /// The panel with this name in the settings. "off" and names of a later version open nothing
    fn named(name: &str) -> Option<Self> {
        match name {
            "notification-center" => Some(Self::NotificationCenter),
            "control-center" => Some(Self::ControlCenter),
            _ => None,
        }
    }
}

/// Whether the finger went down far enough, and more down than sideways
fn pulled(dx: f64, dy: f64) -> bool {
    dy >= DISTANCE && dy > dx.abs()
}

/// The setting of the half in which the finger started
fn key(x: f64, width: f64) -> &'static str {
    if x < width / 2.0 { LEFT_KEY } else { RIGHT_KEY }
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
        .is_some_and(|schema| schema.has_key(LEFT_KEY) && schema.has_key(RIGHT_KEY));
    if !known {
        // The program is newer than the installed schema
        return;
    }
    // Before the buttons (Capture), so that the item under the finger does not open too
    let drag = gtk::GestureDrag::builder()
        .touch_only(true)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let (settings, notifications, controls) =
        (settings.clone(), notifications.clone(), controls.clone());
    drag.connect_drag_update(move |drag, dx, dy| {
        if !pulled(dx, dy) {
            return;
        }
        let (Some((x, _)), Some(bar)) = (drag.start_point(), drag.widget()) else {
            return;
        };
        let name = settings.string(key(x, f64::from(bar.width())));
        let Some(panel) = Panel::named(&name) else {
            return;
        };
        let button = match panel {
            Panel::NotificationCenter => &notifications,
            Panel::ControlCenter => &controls,
        };
        drag.set_state(gtk::EventSequenceState::Claimed);
        if !button.is_active() {
            button.popup();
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
    fn each_half_has_its_setting() {
        assert_eq!(key(0.0, 1309.0), LEFT_KEY);
        assert_eq!(key(654.0, 1309.0), LEFT_KEY);
        assert_eq!(key(655.0, 1309.0), RIGHT_KEY);
    }

    /// The names here, the choices in the schema and the list in System Settings (settings/src/pages/menu_bar.rs) are
    /// the same
    #[test]
    fn the_schema_offers_the_panels() {
        let schema = include_str!("../data/org.buntos.shell.gschema.xml");
        for (key, default) in [
            (LEFT_KEY, "notification-center"),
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
                    None
                ]
            );
        }
    }
}
