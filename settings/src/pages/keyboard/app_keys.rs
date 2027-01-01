// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The apps that the two app keys of a keyboard open (APP 1 and APP 2 of a tablet cover, the program keys of others).
//! The shell reads the choice at each press (shell/src/app_keys.rs).

use bunt_i18n::Translations;
use gtk4::{self as gtk, gio, prelude::*};

use crate::{
    pages::{has_key, shell_settings},
    widgets,
};

/// The title of each row and its key in the settings of the shell
const KEYS: [(&str, &str); 2] = [
    ("keyboard-app-key-1", "app-key-1"),
    ("keyboard-app-key-2", "app-key-2"),
];

/// The choices: (what the settings hold, the name). The ones that follow other settings come first, then the apps by name.
/// An app that is gone stays in the list under its ID, so that the row shows what the key has
fn choices(
    fixed: [(&str, String); 3],
    mut apps: Vec<(String, String)>,
    current: &str,
) -> Vec<(String, String)> {
    apps.sort_by_key(|(_, name)| name.to_lowercase());
    let mut list: Vec<(String, String)> = fixed
        .into_iter()
        .map(|(id, name)| (id.to_owned(), name))
        .chain(apps)
        .collect();
    if !list.iter().any(|(id, _)| id == current) {
        list.push((current.to_owned(), current.to_owned()));
    }
    list
}

fn apps() -> Vec<(String, String)> {
    gio::AppInfo::all()
        .into_iter()
        .filter(|app| app.should_show())
        .filter_map(|app| Some((app.id()?.to_string(), app.name().to_string())))
        .collect()
}

pub fn add(tr: &Translations, column: &gtk::Box) {
    let Some(settings) = shell_settings() else {
        return;
    };
    if !KEYS.iter().all(|(_, key)| has_key(&settings, key)) {
        return;
    }
    let list = widgets::group(
        column,
        Some(&tr.get("keyboard-app-keys")),
        Some(&tr.get("keyboard-app-keys-description")),
    );
    let apps = apps();
    for (title, key) in KEYS {
        let fixed = [
            ("browser", tr.get("keyboard-app-key-browser")),
            ("terminal", tr.get("keyboard-app-key-terminal")),
            ("", tr.get("keyboard-app-key-nothing")),
        ];
        let current = settings.string(key);
        let choices = choices(fixed, apps.clone(), &current);
        let names: Vec<&str> = choices.iter().map(|(_, name)| name.as_str()).collect();
        let menu = gtk::DropDown::from_strings(&names);
        let selected = choices.iter().position(|(id, _)| *id == current.as_str());
        menu.set_selected(selected.unwrap_or(0) as u32);
        menu.set_valign(gtk::Align::Center);
        let settings = settings.clone();
        menu.connect_selected_notify(move |menu| {
            if let Some((id, _)) = choices.get(menu.selected() as usize)
                && let Err(err) = settings.set_string(key, id)
            {
                eprintln!("bunt-settings: {key}: {err}");
            }
        });
        list.append(&widgets::row(&tr.get(title), &menu));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_come_by_name_after_the_fixed_choices() {
        let pair = |id: &str, name: &str| (id.to_owned(), name.to_owned());
        let list = |current| {
            let fixed = [
                ("browser", "Browser".to_owned()),
                ("terminal", "Terminal".to_owned()),
                ("", "Nothing".to_owned()),
            ];
            let apps = vec![pair("z.desktop", "zebra"), pair("f.desktop", "Files")];
            choices(fixed, apps, current)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };
        let usual = ["browser", "terminal", "", "f.desktop", "z.desktop"];
        assert_eq!(list("f.desktop"), usual);
        assert_eq!(list(""), usual);
        // An app that is not installed any more
        assert_eq!(list("gone.desktop").last().unwrap(), "gone.desktop");
    }
}
