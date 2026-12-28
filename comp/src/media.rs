// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Music goes on with a closed lid (user's decision, 2026-12-24). While a media player plays, the closed lid, the
//! power key and the time without input turn only the screen off. The device sleeps when nothing has played for
//! [`QUIET`], so a pause between two songs does not end the music. A player that was paused before does not count: the
//! device then sleeps at once, as without this rule. "Sleep" in the power menu always sleeps.
//!
//! A media player is a program that says so: it has a name under [`PREFIX`] on the session bus (MPRIS, the interface
//! of the media keys), and its `PlaybackStatus` is `Playing`. Music and video players have it, and browsers have it
//! for a page that plays sound or video. A game, a notification sound or a call has not, so they do not keep the device
//! awake. Whether sound really comes out is not checked.
//!
//! [`RELAYS`] do not count: they repeat the state of another player, or of a player on a phone.
//!
//! On the TB375FC a hardware video decoder that starts while the built-in screen is off can reset the device
//! (docs/tb375fc/video-decode.md 7.4). While it runs, and while there is a program of [`DECODES_LATER`], a screen that
//! would go off only gets dark: the backlight is off, the display hardware runs on ([`Media::needs_display`], `set_dark`
//! in udev.rs). That costs power, so all other players let the screen go off.
//!
//! In a sleep the display must go off, or the memory and VCORE stay on for all of it: 61 mA instead of 12 (TB375FC,
//! 2026-12-28). The programs are frozen then, so a player that is only paused starts no decoder
//! ([`Media::needs_display_asleep`]). A decoder that still runs gets some time to stop before the sleep (idle.rs):
//! Helium lets it go 10 s after a pause.
//!
//! The media keys of a keyboard or a headset go to the player that plays, or to the last one that did, also while the
//! screen is locked or off ([`Media::control`]). The lock screen has buttons for the same (greeter/src/lock/media.rs).
//! So music can be paused without the password, and the device then sleeps.
//!
//! A thread listens on the session bus and keeps one flag, so nothing runs while no player changes its state.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use smithay::input::keyboard::Keysym;
use zbus::{
    MatchRule, Message, blocking, message::Type as MessageType, zvariant::OwnedValue,
    zvariant::Value,
};

/// The bus names of media players start with this
const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BUS: &str = "org.freedesktop.DBus";
const VIDEO_DEVICES: &str = "/sys/class/video4linux";

/// Names after [`PREFIX`] that are no players of this device: playerctld repeats the last player, KDE Connect shows
/// the players of a phone
const RELAYS: &[&str] = &["playerctld", "kdeconnect"];
/// Names after [`PREFIX`] of programs that start the hardware decoder by themselves later, for the next video.
/// Helium calls itself "chromium" here too, and so do Electron apps
const DECODES_LATER: &[&str] = &["firefox", "chromium"];

/// How long nothing must play before the device sleeps
pub const QUIET: Duration = Duration::from_secs(60);
/// A locked screen that was woken during music goes off again after this time without input
pub const PEEK: Duration = Duration::from_secs(15);
/// A player that does not answer within this time does not play
const ANSWER: Duration = Duration::from_secs(2);

/// A key for a media player
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKey {
    PlayPause,
    Pause,
    Stop,
    Next,
    Previous,
}

impl MediaKey {
    pub fn of(key: Keysym) -> Option<Self> {
        match key {
            Keysym::XF86_AudioPlay => Some(Self::PlayPause),
            Keysym::XF86_AudioPause => Some(Self::Pause),
            Keysym::XF86_AudioStop => Some(Self::Stop),
            Keysym::XF86_AudioNext => Some(Self::Next),
            Keysym::XF86_AudioPrev => Some(Self::Previous),
            _ => None,
        }
    }

    /// The method of [`PLAYER`]
    fn method(self) -> &'static str {
        match self {
            Self::PlayPause => "PlayPause",
            Self::Pause => "Pause",
            Self::Stop => "Stop",
            Self::Next => "Next",
            Self::Previous => "Previous",
        }
    }
}

/// Whether this key (evdev code) works on a dark screen during music without turning it on: volume (113 to 115), next
/// (163), play/pause (164), previous (165), stop (166), play (200, 207) and pause (201, 119)
pub fn works_in_the_dark(code: u32) -> bool {
    matches!(code, 113..=115 | 119 | 163..=166 | 200 | 201 | 207)
}

/// What the thread knows
#[derive(Debug, Default)]
struct Known {
    /// A player that counts plays
    playing: AtomicBool,
    /// There is a player for the media keys
    player: AtomicBool,
    /// There is a program of [`DECODES_LATER`], playing or not
    decodes_later: AtomicBool,
}

/// What the thread is told
enum Told {
    /// A player came, went, or changed its state
    Changed,
    Key(MediaKey),
}

/// The media players (BuntState::media)
#[derive(Debug, Default)]
pub struct Media {
    known: Arc<Known>,
    /// None without a thread
    keys: Option<mpsc::Sender<Told>>,
    hold: Hold,
}

impl Media {
    /// Listens on the session bus. Without one (the login screen) nothing plays
    pub fn start() -> Self {
        let (tell, told) = mpsc::channel();
        let media = Self {
            keys: Some(tell.clone()),
            ..Self::default()
        };
        let known = media.known.clone();
        if let Err(err) = thread::Builder::new()
            .name("bunt-comp-media".into())
            .spawn(move || watch(&known, tell, &told))
        {
            tracing::warn!("failed to start the media player thread: {err}");
        }
        media
    }

    /// The device is about to sleep by itself or by the power key: whether a player keeps it awake. Ask again until it
    /// is false
    pub fn keeps_awake(&mut self, now: Instant) -> bool {
        let playing = self.known.playing.load(Ordering::Relaxed);
        let before = self.hold;
        let awake = self.hold.step(playing, now);
        if awake && before == Hold::Idle {
            tracing::info!("media: a player plays, no sleep until it stops");
        } else if !awake && before != Hold::Idle {
            tracing::info!("media: nothing plays any more");
        }
        awake
    }

    /// A player keeps the device awake since the last [`Self::keeps_awake`]
    pub fn holds(&self) -> bool {
        self.hold != Hold::Idle
    }

    /// Whether the built-in screen must only get dark and not go off, because the hardware decoder runs or can start
    pub fn needs_display(&self) -> bool {
        needs_display(
            decoder(Path::new(VIDEO_DEVICES)),
            self.known.decodes_later.load(Ordering::Relaxed),
        )
    }

    /// The same for a sleep. A player that was paused stays paused after the wake-up, but one that plays goes on at
    /// once, maybe before the screen is on
    pub fn needs_display_asleep(&self) -> bool {
        needs_display(
            decoder(Path::new(VIDEO_DEVICES)),
            self.known.decodes_later.load(Ordering::Relaxed)
                && self.known.playing.load(Ordering::Relaxed),
        )
    }

    /// Whether a program has the hardware decoder now, also for a video that was paused a moment ago
    pub fn decoder_runs(&self) -> bool {
        decoder(Path::new(VIDEO_DEVICES)) == Decoder::Running
    }

    /// Whether a media key has a player to go to. Without one it goes to the app as any key
    pub fn has_player(&self) -> bool {
        self.known.player.load(Ordering::Relaxed)
    }

    pub fn control(&self, key: MediaKey) {
        if let Some(keys) = &self.keys {
            // Without a session bus the thread has ended
            let _ = keys.send(Told::Key(key));
        }
    }

    /// The user is back, or the device sleeps: the next question starts from the beginning
    pub fn reset(&mut self) {
        self.hold = Hold::Idle;
    }
}

/// What keeps the device awake
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// Nothing did so far
    #[default]
    Idle,
    /// A player plays
    Playing,
    /// It stopped then
    Quiet(Instant),
}

impl Hold {
    fn step(&mut self, playing: bool, now: Instant) -> bool {
        *self = match *self {
            _ if playing => Self::Playing,
            Self::Playing => Self::Quiet(now),
            Self::Quiet(since) if now.saturating_duration_since(since) >= QUIET => Self::Idle,
            unchanged => unchanged,
        };
        *self != Self::Idle
    }
}

/// The hardware video decoder of the device
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decoder {
    None,
    Stopped,
    Running,
}

/// Looks in `root` ([`VIDEO_DEVICES`]) for the decoder of the TB375FC (patch 0222). Its driver holds the power
/// for as long as a program decodes
fn decoder(root: &Path) -> Decoder {
    let read = |path: &Path| std::fs::read_to_string(path).unwrap_or_default();
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| read(&path.join("name")).trim() == "mt6897-vdec")
        .map_or(Decoder::None, |path| {
            match read(&path.join("device/power/runtime_status")).trim() {
                "suspended" => Decoder::Stopped,
                _ => Decoder::Running,
            }
        })
}

fn needs_display(decoder: Decoder, decodes_later: bool) -> bool {
    match decoder {
        Decoder::None => false,
        Decoder::Stopped => decodes_later,
        Decoder::Running => true,
    }
}

/// Whether the bus name `name` belongs to one of the `programs`: "firefox" and "firefox.instance_1", not "firefoxy"
fn is_one_of(name: &str, programs: &[&str]) -> bool {
    name.strip_prefix(PREFIX).is_some_and(|name| {
        programs.iter().any(|program| {
            name.strip_prefix(program)
                .is_some_and(|end| !end.starts_with(char::is_alphanumeric))
        })
    })
}

/// Whether the program with this bus name is a player: it keeps the device awake, and the media keys can go to it
fn is_player(name: &str) -> bool {
    name.starts_with(PREFIX) && !is_one_of(name, RELAYS)
}

/// The player for the media keys: one that plays, else the one before, else one that is paused
fn chosen(players: &[(String, String)], before: Option<&str>) -> Option<String> {
    let with = |wanted: &str| players.iter().find(|(_, status)| status == wanted);
    with("Playing")
        .or_else(|| {
            players
                .iter()
                .find(|(name, _)| before.is_some_and(|before| before == name))
        })
        .or_else(|| with("Paused"))
        .map(|(name, _)| name.clone())
}

fn watch(known: &Known, tell: mpsc::Sender<Told>, told: &mpsc::Receiver<Told>) {
    let connection = match blocking::connection::Builder::session()
        .and_then(|builder| builder.method_timeout(ANSWER).build())
    {
        Ok(connection) => connection,
        Err(err) => {
            tracing::info!("no session bus; media players do not keep the device awake: {err}");
            return;
        }
    };
    // Listen first, then look: a player that starts in between is not missed
    let rules = [
        // A player appears or goes away
        MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(BUS)
            .and_then(|rule| rule.interface(BUS))
            .and_then(|rule| rule.member("NameOwnerChanged"))
            .and_then(|rule| rule.arg0ns(PREFIX.trim_end_matches('.')))
            .map(|rule| (rule.build(), (|_| true) as fn(&Message) -> bool)),
        MatchRule::builder()
            .msg_type(MessageType::Signal)
            .path(PATH)
            .and_then(|rule| rule.interface(PROPERTIES))
            .and_then(|rule| rule.member("PropertiesChanged"))
            .and_then(|rule| rule.add_arg(PLAYER))
            .map(|rule| (rule.build(), status_changed as fn(&Message) -> bool)),
    ];
    for rule in rules {
        let listening =
            rule.and_then(|(rule, matters)| listen(&connection, rule, matters, tell.clone()));
        if let Err(err) = listening {
            tracing::warn!(
                "cannot listen to media players; they do not keep the device awake: {err}"
            );
            return;
        }
    }
    drop(tell);
    let mut player = None;
    let mut keys = Vec::new();
    loop {
        let players = players(&connection);
        let playing = players.iter().any(|(_, status)| status == "Playing");
        let decodes_later = players
            .iter()
            .any(|(name, _)| is_one_of(name, DECODES_LATER));
        player = chosen(&players, player.as_deref());
        // First this: who sees the player must also see that it decodes
        known.decodes_later.store(decodes_later, Ordering::Relaxed);
        known.playing.store(playing, Ordering::Relaxed);
        known.player.store(player.is_some(), Ordering::Relaxed);
        for key in keys.drain(..) {
            if let Some(player) = &player {
                control(&connection, player, key);
            }
        }
        // Keeps the sender of `Media` alive, so this ends only with the compositor
        let Ok(first) = told.recv() else {
            return;
        };
        for told in std::iter::once(first).chain(told.try_iter()) {
            if let Told::Key(key) = told {
                keys.push(key);
            }
        }
    }
}

fn control(connection: &blocking::Connection, player: &str, key: MediaKey) {
    if let Err(err) = connection.call_method(Some(player), PATH, Some(PLAYER), key.method(), &()) {
        tracing::info!("media: the player does not take {}: {err}", key.method());
    }
}

/// Tells the thread about each signal of `rule` that `matters`
fn listen(
    connection: &blocking::Connection,
    rule: MatchRule<'static>,
    matters: fn(&Message) -> bool,
    tell: mpsc::Sender<Told>,
) -> zbus::Result<()> {
    let messages = blocking::MessageIterator::for_match_rule(rule, connection, None)?;
    thread::Builder::new()
        .name("bunt-comp-media-listen".into())
        .spawn(move || {
            for message in messages.flatten() {
                if matters(&message) && tell.send(Told::Changed).is_err() {
                    return;
                }
            }
        })
        .map_err(|err| zbus::Error::InputOutput(err.into()))?;
    Ok(())
}

/// Whether PropertiesChanged is about the state, not about the title or the volume
fn status_changed(message: &Message) -> bool {
    const STATUS: &str = "PlaybackStatus";
    let body = message.body();
    let Ok((_, changed, invalidated)) =
        body.deserialize::<(&str, HashMap<&str, Value<'_>>, Vec<&str>)>()
    else {
        return false;
    };
    changed.contains_key(STATUS) || invalidated.contains(&STATUS)
}

/// The players and their states
fn players(connection: &blocking::Connection) -> Vec<(String, String)> {
    let names = connection
        .call_method(
            Some(BUS),
            "/org/freedesktop/DBus",
            Some(BUS),
            "ListNames",
            &(),
        )
        .and_then(|reply| reply.body().deserialize::<Vec<String>>());
    let names = match names {
        Ok(names) => names,
        Err(err) => {
            tracing::warn!("cannot look for media players: {err}");
            return Vec::new();
        }
    };
    names
        .into_iter()
        .filter(|name| is_player(name))
        .filter_map(|name| Some((status(connection, &name)?, name)))
        .map(|(status, name)| (name, status))
        .collect()
}

fn status(connection: &blocking::Connection, name: &str) -> Option<String> {
    connection
        .call_method(
            Some(name),
            PATH,
            Some(PROPERTIES),
            "Get",
            &(PLAYER, "PlaybackStatus"),
        )
        .and_then(|reply| reply.body().deserialize::<OwnedValue>())
        .ok()
        .and_then(|value| String::try_from(value).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_player_keeps_the_device_awake_until_it_was_quiet_for_a_minute() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut hold = Hold::default();
        assert!(hold.step(true, at(0)));
        assert!(hold.step(true, at(3000)));
        // A pause between two songs
        assert!(hold.step(false, at(3001)));
        assert!(hold.step(false, at(3060)));
        assert!(hold.step(true, at(3061)));
        // The end
        assert!(hold.step(false, at(4000)));
        assert!(hold.step(false, at(4059)));
        assert!(!hold.step(false, at(4060)));
        assert!(!hold.step(false, at(4061)));
    }

    #[test]
    fn music_that_was_paused_before_does_not_delay_the_sleep() {
        let mut hold = Hold::default();
        assert!(!hold.step(false, Instant::now()));
    }

    #[test]
    fn a_reset_forgets_the_music() {
        let now = Instant::now();
        let mut media = Media::default();
        media.hold.step(true, now);
        assert!(media.holds());
        media.reset();
        assert!(!media.hold.step(false, now));
    }

    #[test]
    fn which_names_are_players() {
        for name in [
            "spotify",
            "vlc",
            "chromium.instance4711",
            "firefox.instance_1_9",
        ] {
            assert!(is_player(&format!("{PREFIX}{name}")), "{name}");
        }
        for name in ["playerctld", "kdeconnect.mpris_1"] {
            assert!(!is_player(&format!("{PREFIX}{name}")), "{name}");
        }
        assert!(!is_player("org.mpris.MediaPlayer2"));
        assert!(!is_player("com.example.Game"));
    }

    #[test]
    fn the_display_runs_on_for_the_decoder() {
        for (name, later) in [
            ("firefox.instance_1_9", true),
            ("firefox", true),
            ("firefoxy", false),
            ("chromium.instance4711", true),
            ("spotify", false),
        ] {
            assert_eq!(
                is_one_of(&format!("{PREFIX}{name}"), DECODES_LATER),
                later,
                "{name}"
            );
        }
        assert!(!needs_display(Decoder::None, true));
        assert!(!needs_display(Decoder::Stopped, false));
        assert!(needs_display(Decoder::Stopped, true));
        assert!(needs_display(Decoder::Running, false));
    }

    #[test]
    fn the_keys_go_to_the_player_that_plays_or_played() {
        let players = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(name, status)| ((*name).into(), (*status).into()))
                .collect()
        };
        let list = players(&[("a", "Paused"), ("b", "Playing"), ("c", "Stopped")]);
        assert_eq!(chosen(&list, None).as_deref(), Some("b"));
        assert_eq!(chosen(&list, Some("a")).as_deref(), Some("b"));
        let list = players(&[("a", "Paused"), ("b", "Paused"), ("c", "Stopped")]);
        assert_eq!(chosen(&list, Some("b")).as_deref(), Some("b"));
        assert_eq!(chosen(&list, Some("gone")).as_deref(), Some("a"));
        let list = players(&[("c", "Stopped")]);
        assert_eq!(chosen(&list, None), None);
        assert_eq!(chosen(&list, Some("c")).as_deref(), Some("c"));
    }

    #[test]
    fn the_power_key_and_letters_turn_the_screen_on() {
        for code in [30, 57, 116, 142, 224, 225] {
            assert!(!works_in_the_dark(code), "{code}");
        }
        for code in [113, 114, 115, 163, 164, 165, 200, 201] {
            assert!(works_in_the_dark(code), "{code}");
        }
    }

    #[test]
    fn the_decoder_is_found_by_its_name() {
        let root = std::env::temp_dir().join(format!("bunt-comp-media-{}", std::process::id()));
        let video = |number: u32, name: &str, status: &str| {
            let power = root.join(format!("video{number}/device/power"));
            std::fs::create_dir_all(&power).unwrap();
            std::fs::write(root.join(format!("video{number}/name")), name).unwrap();
            std::fs::write(power.join("runtime_status"), status).unwrap();
        };
        assert_eq!(decoder(&root), Decoder::None, "no such directory");
        video(0, "mt6897-camsv\n", "active\n");
        assert_eq!(decoder(&root), Decoder::None, "only a camera");
        video(1, "mt6897-vdec\n", "suspended\n");
        assert_eq!(decoder(&root), Decoder::Stopped);
        video(1, "mt6897-vdec\n", "active\n");
        assert_eq!(decoder(&root), Decoder::Running);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A player on a real bus. Runs only in its own bus: `BUNT_TEST_BUS=1 dbus-run-session -- cargo test -p bunt-comp media::`
    #[test]
    fn a_player_on_the_bus() {
        if std::env::var_os("BUNT_TEST_BUS").is_none() {
            return;
        }
        struct Player(Arc<std::sync::Mutex<&'static str>>);
        #[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
        impl Player {
            #[zbus(property)]
            fn playback_status(&self) -> String {
                (*self.0.lock().unwrap()).into()
            }
            fn play_pause(&self) {
                let mut state = self.0.lock().unwrap();
                *state = if *state == "Playing" {
                    "Paused"
                } else {
                    "Playing"
                };
            }
        }
        let media = Media::start();
        let wait = |want: bool| {
            let end = Instant::now() + Duration::from_secs(5);
            while media.known.playing.load(Ordering::Relaxed) != want {
                assert!(Instant::now() < end, "still {}", !want);
                thread::sleep(Duration::from_millis(5));
            }
        };
        let player = |name: &str, status: &'static str| {
            let state = Arc::new(std::sync::Mutex::new(status));
            let connection = blocking::connection::Builder::session()
                .and_then(|builder| builder.serve_at(PATH, Player(state.clone())))
                .and_then(|builder| builder.name(format!("{PREFIX}{name}")))
                .and_then(|builder| builder.build())
                .unwrap();
            (connection, state)
        };
        let set =
            |(connection, state): &(blocking::Connection, Arc<std::sync::Mutex<&'static str>>),
             status: &'static str| {
                *state.lock().unwrap() = status;
                let player = connection
                    .object_server()
                    .interface::<_, Player>(PATH)
                    .unwrap();
                zbus::block_on(
                    player
                        .get()
                        .playback_status_changed(player.signal_emitter()),
                )
                .unwrap();
            };
        thread::sleep(Duration::from_millis(300));
        wait(false);
        let relay = player("playerctld", "Playing");
        let music = player("music", "Paused");
        thread::sleep(Duration::from_millis(300));
        wait(false);
        set(&music, "Playing");
        wait(true);
        set(&music, "Paused");
        wait(false);
        set(&music, "Playing");
        wait(true);
        // A media key
        assert!(media.has_player());
        media.control(MediaKey::PlayPause);
        let end = Instant::now() + Duration::from_secs(5);
        while *music.1.lock().unwrap() != "Paused" {
            assert!(Instant::now() < end, "the key did not come");
            thread::sleep(Duration::from_millis(5));
        }
        set(&music, "Playing");
        wait(true);
        // A player that ends or crashes sends no state
        drop(music);
        wait(false);
        drop(relay);
        // One that plays before its name appears
        let _late = player("late", "Playing");
        wait(true);
    }
}
