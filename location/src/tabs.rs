// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The tabs that use the location. A browser that can name them writes $XDG_RUNTIME_DIR/buntos-location/<process>.json,
//! and removes it after the last one: {"tabs": [{"title": "…", "host": "…", "private": false}]}. The titles of private
//! windows are not in it. The folder is gone after the user logs out.

use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf};

use gio::{glib, prelude::*};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tab {
    pub title: String,
    pub host: String,
    pub private: bool,
}

fn folder() -> PathBuf {
    glib::user_runtime_dir().join("buntos-location")
}

pub(crate) fn read(pid: u32) -> Vec<Tab> {
    fs::read(folder().join(format!("{pid}.json")))
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// A line of its own for each tab, without line breaks from the title
fn parse(text: &[u8]) -> Vec<Tab> {
    let value: serde_json::Value = serde_json::from_slice(text).unwrap_or_default();
    let Some(tabs) = value["tabs"].as_array() else {
        return Vec::new();
    };
    let text = |tab: &serde_json::Value, key: &str| {
        let text = tab[key].as_str().unwrap_or_default();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    tabs.iter()
        .map(|tab| Tab {
            title: text(tab, "title"),
            host: text(tab, "host"),
            private: tab["private"].as_bool().unwrap_or(false),
        })
        .collect()
}

/// Calls `changed` after a browser wrote its file. It makes the folder: GLib looks for a missing one every few seconds
pub(crate) fn watch(changed: impl Fn() + 'static) -> Option<gio::FileMonitor> {
    let folder = folder();
    let made = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder);
    if let Err(err) = made {
        eprintln!("{}: {err}", folder.display());
        return None;
    }
    let monitor = gio::File::for_path(&folder)
        .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        .map_err(|err| eprintln!("{}: {err}", folder.display()))
        .ok()?;
    monitor.connect_changed(move |_, file, other, _| {
        // Browsers write to another name first
        let json = |file: &gio::File| {
            file.basename()
                .is_some_and(|name| name.extension().is_some_and(|end| end == "json"))
        };
        if json(file) || other.is_some_and(json) {
            changed();
        }
    });
    Some(monitor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tab_of_the_file_is_read() {
        let text = r#"{"tabs": [
            {"title": "Berlin -\n Maps ", "host": "maps.example.org", "private": false, "since": 5},
            {"title": "", "host": "", "private": true},
            {"title": 7}
        ]}"#;
        let tab = |title: &str, host: &str, private| Tab {
            title: title.into(),
            host: host.into(),
            private,
        };
        assert_eq!(
            parse(text.as_bytes()),
            [
                tab("Berlin - Maps", "maps.example.org", false),
                tab("", "", true),
                tab("", "", false)
            ]
        );
    }

    #[test]
    fn a_broken_file_gives_no_tabs() {
        for text in ["", "{", "[]", r#"{"tabs": 3}"#] {
            assert!(parse(text.as_bytes()).is_empty(), "{text}");
        }
    }
}
