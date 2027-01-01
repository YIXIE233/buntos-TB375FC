// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The keys that open an app: APP 1 and APP 2 of a keyboard cover, or any key that the person gave the shortcuts
//! "launcher.app-1" and "launcher.app-2". System Settings › Keyboard writes the choice. The key brings the app to the front if
//! it runs, as its icon in the Dock.

use gtk4::{gio, prelude::*};

use crate::{dock, toplevels::Toplevels, volume_hud::VolumeHud};

/// The settings keys, for the first and the second key
const SETTINGS: [&str; 2] = ["app-key-1", "app-key-2"];
/// The choices that are not one app: what the person uses now as browser and terminal
const BROWSER: &str = "browser";
const TERMINAL: &str = "terminal";
/// The terminal of buntOS
const FOOT: &str = "foot.desktop";

/// `index` is 0 or 1
pub fn open(
    index: usize,
    settings: Option<&gio::Settings>,
    toplevels: Option<&Toplevels>,
    hud: &VolumeHud,
) {
    let Some(settings) = settings else {
        return;
    };
    // GLib ends the program for a key that the installed schema does not have
    let known = settings
        .settings_schema()
        .is_some_and(|schema| schema.has_key(SETTINGS[index]));
    if !known {
        return;
    }
    let choice = settings.string(SETTINGS[index]);
    if choice.is_empty() {
        return;
    }
    match app(&choice) {
        Some(info) => dock::activate_or_launch(&info, toplevels, hud.window()),
        None => eprintln!("bunt-shell: {}: no app for {choice:?}", SETTINGS[index]),
    }
}

fn app(choice: &str) -> Option<gio::AppInfo> {
    match choice {
        BROWSER => gio::AppInfo::default_for_uri_scheme("https"),
        TERMINAL => desktop_app(FOOT).or_else(|| {
            gio::AppInfo::all().into_iter().find(|info| {
                info.should_show()
                    && info
                        .downcast_ref::<gio_unix::DesktopAppInfo>()
                        .and_then(|info| info.categories())
                        .is_some_and(|list| list.split(';').any(|one| one == "TerminalEmulator"))
            })
        }),
        id => desktop_app(id),
    }
}

fn desktop_app(id: &str) -> Option<gio::AppInfo> {
    gio_unix::DesktopAppInfo::new(id).map(|info| info.upcast())
}
