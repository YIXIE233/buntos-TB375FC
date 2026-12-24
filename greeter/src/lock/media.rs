// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What plays, on the lock screen: title, artist, and buttons for previous, play or pause, and next. The compositor
//! keeps the device awake while a media player plays (comp/src/media.rs), so the music must stop without the password.
//!
//! The players are programs of the user on the session bus (MPRIS). Their texts are shown as plain text in one line
//! each. Pictures are not loaded: a program could name any file or address. Nothing here waits for a player, and the
//! only calls are the three buttons, so a player can neither stop nor open the lock.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use bunt_i18n::Translations;
use gtk4::{self as gtk, gio, glib, prelude::*};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BUS: &str = "org.freedesktop.DBus";
/// These repeat another player, or a player on a phone (as in comp/src/media.rs)
const RELAYS: &[&str] = &["playerctld", "kdeconnect"];
/// Milliseconds
const ANSWER: i32 = 2000;
/// Longer texts are cut before GTK sees them
const TEXT: usize = 200;

/// The state of a player
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Playing {
    name: String,
    title: String,
    artist: String,
    playing: bool,
    paused: bool,
    next: bool,
    previous: bool,
}

pub struct Media {
    bus: RefCell<Option<gio::DBusConnection>>,
    shown: RefCell<Option<Playing>>,
    /// The screen keyboard needs the room
    covered: Cell<bool>,
    /// A look at the players runs, and something changed since it started
    looking: Cell<bool>,
    look_again: Cell<bool>,
    subscriptions: RefCell<Vec<gio::SignalSubscription>>,
    labels: (String, String),
    card: gtk::Box,
    title: gtk::Label,
    artist: gtk::Label,
    previous: gtk::Button,
    toggle: gtk::Button,
    next: gtk::Button,
}

impl Media {
    pub fn new(tr: &Translations) -> Rc<Self> {
        let label = |class: &str| {
            gtk::Label::builder()
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .single_line_mode(true)
                .max_width_chars(34)
                .css_classes([class])
                .build()
        };
        let button = |icon: &str, text: &str| {
            gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(text)
                // The password field keeps the keyboard
                .focus_on_click(false)
                .can_focus(false)
                .css_classes(["lock-media-button"])
                .build()
        };
        let (title, artist) = (label("lock-media-title"), label("lock-media-artist"));
        let labels = (tr.get("lock-media-play"), tr.get("lock-media-pause"));
        let previous = button(
            "media-skip-backward-symbolic",
            &tr.get("lock-media-previous"),
        );
        let toggle = button("media-playback-pause-symbolic", &labels.1);
        let next = button("media-skip-forward-symbolic", &tr.get("lock-media-next"));
        let buttons = gtk::Box::builder()
            .spacing(24)
            .halign(gtk::Align::Center)
            .build();
        for button in [&previous, &toggle, &next] {
            buttons.append(button);
        }
        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .halign(gtk::Align::Center)
            .visible(false)
            .css_classes(["lock-media"])
            .build();
        card.append(&title);
        card.append(&artist);
        card.append(&buttons);
        let media = Rc::new(Self {
            bus: RefCell::default(),
            shown: RefCell::default(),
            covered: Cell::new(false),
            looking: Cell::new(false),
            look_again: Cell::new(false),
            subscriptions: RefCell::default(),
            labels,
            card,
            title,
            artist,
            previous,
            toggle,
            next,
        });
        for (button, method) in [
            (&media.previous, "Previous"),
            (&media.toggle, "PlayPause"),
            (&media.next, "Next"),
        ] {
            let weak = Rc::downgrade(&media);
            button.connect_clicked(move |_| {
                if let Some(media) = weak.upgrade() {
                    media.call(method);
                }
            });
        }
        media.listen();
        media
    }

    /// The card. It is hidden while there is no player
    pub fn widget(&self) -> &gtk::Box {
        &self.card
    }

    fn listen(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(bus) = gio::bus_get_future(gio::BusType::Session).await else {
                return;
            };
            let Some(media) = weak.upgrade() else {
                return;
            };
            let on_change = |weak: std::rc::Weak<Self>| {
                move |_: gio::DBusSignalRef<'_>| {
                    if let Some(media) = weak.upgrade() {
                        media.look();
                    }
                }
            };
            let names = bus.subscribe_to_signal(
                Some(BUS),
                Some(BUS),
                Some("NameOwnerChanged"),
                Some("/org/freedesktop/DBus"),
                Some(PREFIX.trim_end_matches('.')),
                gio::DBusSignalFlags::MATCH_ARG0_NAMESPACE,
                on_change(weak.clone()),
            );
            let states = bus.subscribe_to_signal(
                None,
                Some(PROPERTIES),
                Some("PropertiesChanged"),
                Some(PATH),
                Some(PLAYER),
                gio::DBusSignalFlags::NONE,
                on_change(weak.clone()),
            );
            media.subscriptions.borrow_mut().extend([names, states]);
            media.bus.replace(Some(bus));
            media.look();
        });
    }

    /// Reads the players again, one time after the last change
    fn look(self: &Rc<Self>) {
        self.look_again.set(true);
        if self.looking.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            loop {
                let Some(media) = weak.upgrade() else {
                    return;
                };
                if !media.look_again.replace(false) {
                    media.looking.set(false);
                    return;
                }
                let bus = media.bus.borrow().clone();
                drop(media);
                let players = match bus {
                    Some(bus) => players(&bus).await,
                    None => Vec::new(),
                };
                if let Some(media) = weak.upgrade() {
                    media.show(players);
                }
            }
        });
    }

    fn show(&self, players: Vec<Playing>) {
        let before = self.shown.borrow().as_ref().map(|shown| shown.name.clone());
        let now = chosen(players, before.as_deref());
        if *self.shown.borrow() == now {
            return;
        }
        if let Some(now) = &now {
            self.title.set_text(&now.title);
            self.artist.set_text(&now.artist);
            self.artist.set_visible(!now.artist.is_empty());
            self.previous.set_sensitive(now.previous);
            self.next.set_sensitive(now.next);
            let (icon, label) = if now.playing {
                ("media-playback-pause-symbolic", &self.labels.1)
            } else {
                ("media-playback-start-symbolic", &self.labels.0)
            };
            self.toggle.set_icon_name(icon);
            self.toggle.set_tooltip_text(Some(label));
        }
        self.shown.replace(now);
        self.update_visible();
    }

    /// The screen keyboard came or went
    pub fn set_covered(&self, covered: bool) {
        self.covered.set(covered);
        self.update_visible();
    }

    fn update_visible(&self) {
        self.card
            .set_visible(self.shown.borrow().is_some() && !self.covered.get());
    }

    fn call(&self, method: &'static str) {
        let name = self.shown.borrow().as_ref().map(|shown| shown.name.clone());
        let (Some(bus), Some(name)) = (self.bus.borrow().clone(), name) else {
            return;
        };
        glib::spawn_future_local(async move {
            let answer = bus.call_future(
                Some(&name),
                PATH,
                PLAYER,
                method,
                None,
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                ANSWER,
            );
            if let Err(err) = answer.await {
                eprintln!("bunt-lock: the media player does not take {method}: {err}");
            }
        });
    }
}

fn is_player(name: &str) -> bool {
    name.strip_prefix(PREFIX).is_some_and(|name| {
        !RELAYS.iter().any(|relay| {
            name.strip_prefix(relay)
                .is_some_and(|end| !end.starts_with(char::is_alphanumeric))
        })
    })
}

/// The player to show: one that plays, else the one that is shown, else one that is paused
fn chosen(players: Vec<Playing>, before: Option<&str>) -> Option<Playing> {
    let active = |player: &&Playing| player.playing || player.paused;
    players
        .iter()
        .find(|player| player.playing)
        .or_else(|| {
            players
                .iter()
                .filter(active)
                .find(|player| before == Some(player.name.as_str()))
        })
        .or_else(|| players.iter().find(active))
        .cloned()
}

async fn players(bus: &gio::DBusConnection) -> Vec<Playing> {
    let names = bus
        .call_future(
            Some(BUS),
            "/org/freedesktop/DBus",
            BUS,
            "ListNames",
            None,
            None,
            gio::DBusCallFlags::NONE,
            ANSWER,
        )
        .await
        .ok()
        .and_then(|reply| reply.child_value(0).get::<Vec<String>>())
        .unwrap_or_default();
    let mut players = Vec::new();
    for name in names.into_iter().filter(|name| is_player(name)) {
        let state = bus
            .call_future(
                Some(&name),
                PATH,
                PROPERTIES,
                "GetAll",
                Some(&(PLAYER,).to_variant()),
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                ANSWER,
            )
            .await;
        if let Ok(state) = state {
            players.push(read(name, &state.child_value(0)));
        }
    }
    players
}

/// The properties (a{sv}) of a player. Each value can have a wrong type
fn read(name: String, properties: &glib::Variant) -> Playing {
    let properties = glib::VariantDict::new(Some(properties));
    let value = |key: &str| properties.lookup_value(key, None);
    let status = value("PlaybackStatus")
        .and_then(|status| status.get::<String>())
        .unwrap_or_default();
    let allowed = |key: &str| value(key).and_then(|value| value.get()).unwrap_or(false);
    let metadata = value("Metadata")
        .filter(|metadata| metadata.is_type(glib::VariantTy::VARDICT))
        .map(|metadata| glib::VariantDict::new(Some(&metadata)));
    let detail = |key: &str| {
        metadata
            .as_ref()
            .and_then(|metadata| metadata.lookup_value(key, None))
    };
    let title = detail("xesam:title").and_then(|title| title.get::<String>());
    let artist = detail("xesam:artist").and_then(|artist| artist.get::<Vec<String>>());
    let title = one_line(&title.unwrap_or_default());
    Playing {
        title: if title.is_empty() {
            program(&name)
        } else {
            title
        },
        artist: one_line(&artist.unwrap_or_default().join(", ")),
        playing: status == "Playing",
        paused: status == "Paused",
        next: allowed("CanGoNext"),
        previous: allowed("CanGoPrevious"),
        name,
    }
}

/// "org.mpris.MediaPlayer2.vlc.instance7" -> "vlc", for a player without a title
fn program(name: &str) -> String {
    let name = name.strip_prefix(PREFIX).unwrap_or(name);
    one_line(name.split('.').next().unwrap_or(name))
}

fn one_line(text: &str) -> String {
    text.chars()
        .take(TEXT)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(name: &str, status: &str) -> Playing {
        Playing {
            name: format!("{PREFIX}{name}"),
            playing: status == "Playing",
            paused: status == "Paused",
            ..Playing::default()
        }
    }

    #[test]
    fn the_player_that_plays_is_shown_and_a_paused_one_stays() {
        let shown = |players: &[Playing], before: Option<&str>| {
            let before = before.map(|name| format!("{PREFIX}{name}"));
            chosen(players.to_vec(), before.as_deref()).map(|player| player.name)
        };
        let (a, b) = (player("a", "Paused"), player("b", "Playing"));
        assert_eq!(shown(&[a.clone(), b.clone()], Some("a")), Some(b.name));
        let b = player("b", "Paused");
        assert_eq!(shown(&[a.clone(), b.clone()], Some("b")), Some(b.name));
        assert_eq!(shown(std::slice::from_ref(&a), Some("b")), Some(a.name));
        assert_eq!(shown(&[player("a", "Stopped")], Some("a")), None);
        assert_eq!(shown(&[], None), None);
    }

    #[test]
    fn relays_are_no_players() {
        assert!(is_player("org.mpris.MediaPlayer2.firefox.instance_1_2"));
        assert!(!is_player("org.mpris.MediaPlayer2.playerctld"));
        assert!(!is_player("org.mpris.MediaPlayer2.kdeconnect.mpris_1"));
        assert!(!is_player("org.example.Player"));
    }

    #[test]
    fn the_state_is_read_and_wrong_types_do_no_harm() {
        let metadata = glib::VariantDict::new(None);
        metadata.insert("xesam:title", "One\nSong");
        metadata.insert("xesam:artist", vec!["A".to_owned(), "B".to_owned()]);
        let properties = glib::VariantDict::new(None);
        properties.insert("PlaybackStatus", "Playing");
        properties.insert_value("Metadata", &metadata.end());
        properties.insert("CanGoNext", true);
        properties.insert("CanGoPrevious", "yes");
        let state = read("org.mpris.MediaPlayer2.x".into(), &properties.end());
        assert_eq!(state.title, "One Song");
        assert_eq!(state.artist, "A, B");
        assert!(state.playing && !state.paused && state.next && !state.previous);

        let properties = glib::VariantDict::new(None);
        properties.insert("PlaybackStatus", 3u32);
        properties.insert("Metadata", "none");
        let state = read(
            "org.mpris.MediaPlayer2.vlc.instance7".into(),
            &properties.end(),
        );
        assert_eq!(state.title, "vlc");
        assert!(!state.playing && !state.paused);
    }

    #[test]
    fn long_texts_are_cut() {
        assert_eq!(one_line(&"x".repeat(5000)).len(), TEXT);
    }
}
