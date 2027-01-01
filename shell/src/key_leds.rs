// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The lights on the mute keys: lit while the output or the microphone is muted, no matter who muted it.
//!
//! The kernel names such a light `<device>::mute` or `<device>::micmute`, for laptops, USB keyboards and tablet covers alike.
//! So nothing here knows a keyboard. logind writes the light for the session, as for the brightness of the screen.
//! Some laptops let the kernel drive the light (a trigger). Those stay with the kernel.

use std::{
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use gtk4::{gio, glib, prelude::*};

use crate::sound::Sound;

const LEDS: &str = "/sys/class/leds";
/// A new keyboard gets its files here. The kernel tells nobody about new files in /sys
const INPUT_DEVICES: &str = "/dev/input";
/// The lights of a new keyboard come a moment after its first file
const SETTLE: Duration = Duration::from_millis(700);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Mute,
    MicMute,
}

/// The key that a light with this name is on
fn key_of(name: &str) -> Option<Key> {
    // The function is the last part: "input12::mute", "platform::micmute", "pogo-keyboard:white:mute"
    match name.rsplit_once(':')?.1 {
        "mute" => Some(Key::Mute),
        "micmute" => Some(Key::MicMute),
        _ => None,
    }
}

/// Whether the kernel drives the light: the trigger in brackets is another one than "none"
fn has_trigger(text: &str) -> bool {
    text.split_whitespace()
        .find_map(|trigger| trigger.strip_prefix('[')?.strip_suffix(']'))
        .is_some_and(|trigger| trigger != "none")
}

/// The lights that do not show the state yet: (name, the level to write)
fn wrong(dir: &Path, output_muted: bool, microphone_muted: bool) -> Vec<(String, u32)> {
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    let number = |path| read(path).trim().parse::<u32>().ok();
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let on = match key_of(&name)? {
                Key::Mute => output_muted,
                Key::MicMute => microphone_muted,
            };
            let light = entry.path();
            if has_trigger(&read(light.join("trigger"))) {
                return None;
            }
            let level = if on {
                number(light.join("max_brightness"))?
            } else {
                0
            };
            (number(light.join("brightness"))? != level).then_some((name, level))
        })
        .collect()
}

fn write(name: &str, level: u32) {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) else {
        return;
    };
    bus.call(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1/session/auto",
        "org.freedesktop.login1.Session",
        "SetBrightness",
        Some(&("leds", name, level).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        -1,
        gio::Cancellable::NONE,
        |result| {
            if let Err(err) = result {
                eprintln!("bunt-shell: key light: {err}");
            }
        },
    );
}

fn show(sound: &Sound) {
    // Without a device nothing is muted
    let output_muted = sound.volume().is_some_and(|(_, muted)| muted);
    let microphone_muted = sound.microphone_muted().unwrap_or(false);
    for (name, level) in wrong(Path::new(LEDS), output_muted, microphone_muted) {
        write(&name, level);
    }
}

pub fn start(sound: &Sound) {
    sound.subscribe(show);
    // A keyboard that is attached later starts with its lights off
    let monitor = gio::File::for_path(INPUT_DEVICES)
        .monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE);
    let monitor = match monitor {
        Ok(monitor) => monitor,
        Err(err) => {
            eprintln!("bunt-shell: {INPUT_DEVICES}: {err}");
            return;
        }
    };
    let sound = sound.clone();
    let waiting = Rc::new(std::cell::Cell::new(false));
    monitor.connect_changed(move |_, _, _, event| {
        if event != gio::FileMonitorEvent::Created || waiting.replace(true) {
            return;
        }
        let (sound, waiting) = (sound.clone(), waiting.clone());
        glib::timeout_add_local_once(SETTLE, move || {
            waiting.set(false);
            show(&sound);
        });
    });
    // As long as the shell runs
    std::mem::forget(monitor);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_tells_the_key() {
        for (name, key) in [
            ("input12::mute", Some(Key::Mute)),
            ("platform::micmute", Some(Key::MicMute)),
            ("pogo-keyboard::micmute", Some(Key::MicMute)),
            ("hda:white:mute", Some(Key::Mute)),
            ("input12::capslock", None),
            ("pogo-keyboard::kbd_backlight", None),
            ("mute", None),
        ] {
            assert_eq!(key_of(name), key, "{name}");
        }
    }

    #[test]
    fn a_light_with_a_trigger_belongs_to_the_kernel() {
        assert!(!has_trigger("[none] timer audio-mute\n"));
        assert!(has_trigger("none timer [audio-mute]\n"));
        assert!(!has_trigger(""));
    }

    #[test]
    fn only_wrong_lights_are_written() {
        let dir = std::env::temp_dir().join(format!("bunt-shell-leds-{}", std::process::id()));
        for (name, level, max, trigger) in [
            ("a::mute", 0, 1, "[none]"),
            ("a::micmute", 1, 1, "[none]"),
            ("b::mute", 0, 255, "[none]"),
            ("c::mute", 0, 1, "none [audio-mute]"),
            ("a::capslock", 0, 1, "[none]"),
        ] {
            let light = dir.join(name);
            std::fs::create_dir_all(&light).unwrap();
            std::fs::write(light.join("brightness"), format!("{level}\n")).unwrap();
            std::fs::write(light.join("max_brightness"), format!("{max}\n")).unwrap();
            std::fs::write(light.join("trigger"), trigger).unwrap();
        }
        let sorted = |output, microphone| {
            let mut list = wrong(&dir, output, microphone);
            list.sort();
            list
        };
        let owned = |list: &[(&str, u32)]| -> Vec<(String, u32)> {
            list.iter()
                .map(|(name, level)| ((*name).to_owned(), *level))
                .collect()
        };
        assert_eq!(
            sorted(true, true),
            owned(&[("a::mute", 1), ("b::mute", 255)])
        );
        assert_eq!(sorted(false, false), owned(&[("a::micmute", 0)]));
        assert_eq!(sorted(false, true), []);
        let _ = std::fs::remove_dir_all(dir);
    }
}
