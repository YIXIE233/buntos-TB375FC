// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the user allowed Flatpak apps, in the permission store of the desktop portal: table "location", entry
//! "location", for each app its accuracy and the time of its last use. Other apps are never asked.

use std::collections::HashMap;

use gio::{glib, prelude::*};

const NAME: &str = "org.freedesktop.impl.portal.PermissionStore";
const PATH: &str = "/org/freedesktop/impl/portal/PermissionStore";
const ENTRY: &str = "location";
/// GCLUE_ACCURACY_LEVEL_EXACT
pub const EXACT: u32 = 8;

/// The answer for one app
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permission {
    /// The accuracy level of GeoClue. 0 is no
    pub level: u32,
    /// Unix time in seconds, 0 for never
    pub last_use: i64,
}

/// The answers of all apps that ever asked
pub async fn all() -> HashMap<String, Permission> {
    let Ok(bus) = gio::bus_get_future(gio::BusType::Session).await else {
        return HashMap::new();
    };
    let reply = call(&bus, "Lookup", &(ENTRY, ENTRY).to_variant(), "(a{sas}v)").await;
    // Without an answer in the store it gives an error
    reply.map_or_else(|_| HashMap::new(), |reply| parse(&reply.child_value(0)))
}

/// The accuracy level that the user allowed this app. 0 without an answer
pub async fn level(app: &str) -> u32 {
    all().await.get(app).map_or(0, |answer| answer.level)
}

/// Changes the answer of an app that has one. It counts from the next request of the app
pub async fn set(app: &str, allow: bool) -> Result<(), glib::Error> {
    let bus = gio::bus_get_future(gio::BusType::Session).await?;
    let last_use = all().await.get(app).map_or(0, |answer| answer.last_use);
    let values = vec![
        if allow { "EXACT" } else { "NONE" }.to_owned(),
        last_use.to_string(),
    ];
    let args = (ENTRY, false, ENTRY, app, values).to_variant();
    call(&bus, "SetPermission", &args, "()").await.map(|_| ())
}

/// Calls `changed` when an answer changes. It stops when the returned value is dropped
pub fn watch(bus: &gio::DBusConnection, changed: impl Fn() + 'static) -> gio::SignalSubscription {
    bus.subscribe_to_signal(
        Some(NAME),
        Some(NAME),
        Some("Changed"),
        Some(PATH),
        Some(ENTRY),
        gio::DBusSignalFlags::NONE,
        move |_| changed(),
    )
}

async fn call(
    bus: &gio::DBusConnection,
    method: &str,
    args: &glib::Variant,
    reply: &str,
) -> Result<glib::Variant, glib::Error> {
    bus.call_future(
        Some(NAME),
        PATH,
        NAME,
        method,
        Some(args),
        glib::VariantTy::new(reply).ok(),
        gio::DBusCallFlags::NONE,
        -1,
    )
    .await
}

/// {app: [accuracy, time of the last use]}
fn parse(apps: &glib::Variant) -> HashMap<String, Permission> {
    let apps: HashMap<String, Vec<String>> = apps.get().unwrap_or_default();
    apps.into_iter()
        .map(|(app, values)| {
            let level = match values.first().map(String::as_str) {
                Some("EXACT") => EXACT,
                Some("STREET") => 6,
                Some("NEIGHBORHOOD") => 5,
                Some("CITY") => 4,
                Some("COUNTRY") => 1,
                _ => 0,
            };
            let last_use = values.get(1).and_then(|time| time.parse().ok());
            let last_use = last_use.unwrap_or(0);
            (app, Permission { level, last_use })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatpak_apps_need_a_stored_answer() {
        let apps = parse(
            &HashMap::from([
                ("org.example.Maps", vec!["EXACT", "123"]),
                ("org.example.Weather", vec!["CITY", "0"]),
                ("org.example.No", vec!["NONE", "0"]),
                ("org.example.Empty", vec![]),
            ])
            .to_variant(),
        );
        let get = |app: &str| apps.get(app).map(|answer| (answer.level, answer.last_use));
        assert_eq!(get("org.example.Maps"), Some((EXACT, 123)));
        assert_eq!(get("org.example.Weather"), Some((4, 0)));
        assert_eq!(get("org.example.No"), Some((0, 0)));
        assert_eq!(get("org.example.Empty"), Some((0, 0)));
        assert_eq!(get("org.example.Unknown"), None);
    }
}
