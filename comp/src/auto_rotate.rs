// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The picture of the built-in screen turns with the device. iio-sensor-proxy (net.hadess.SensorProxy on the system
//! bus) reads the accelerometer and tells which edge is up.
//!
//! - The picture follows the device while "Rotate Automatically" is on in System Settings and the built-in screen
//!   shows its own picture: not off, not behind a closed lid, and not a mirror of another screen.
//! - With a keyboard cover in use the device stands on it, so the picture goes back to the standard orientation and
//!   stays there. A cover that is folded behind the screen (SW_TABLET_MODE) does not count.
//! - External screens never turn: they do not move with the device.
//! - An automatic turn is not saved. Turning the switch off keeps the orientation of that moment, also for the next
//!   login. A rotation that somebody picks for the built-in screen turns the switch off.
//!
//! The sensor costs power, so this program holds its claim on it only while the picture can turn. Without an
//! accelerometer nothing here has an effect, and the settings do not show the switch.
//!
//! This file has the rules ([`AutoRotate`]) and the bus thread ([`Sensor`]). udev.rs turns the screen. Touch and pen
//! use the rotation of the output, so they need no work here (touch.rs, pen.rs).

use std::{
    collections::HashMap,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use smithay::reexports::calloop::channel::Sender as LoopSender;
use zbus::{
    MatchRule, Message as BusMessage, blocking,
    message::Type as MessageType,
    zvariant::{OwnedValue, Value},
};

const NAME: &str = "net.hadess.SensorProxy";
const PATH: &str = "/net/hadess/SensorProxy";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";

/// A claim returns after the first reading of the sensor. The proxy reads every 0.7 s
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// The wait after a refused claim. It doubles with each refusal, up to the second value
const RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(64));

/// The edge of the device that is up
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Orientation {
    Normal,
    LeftUp,
    BottomUp,
    RightUp,
}

impl Orientation {
    /// AccelerometerOrientation. None for "undefined": the device lies flat, or the sensor has no value yet
    fn parse(name: &str) -> Option<Self> {
        match name {
            "normal" => Some(Self::Normal),
            "left-up" => Some(Self::LeftUp),
            "bottom-up" => Some(Self::BottomUp),
            "right-up" => Some(Self::RightUp),
            _ => None,
        }
    }

    /// How far the device is turned clockwise (udev.rs, ROTATIONS). A quarter turn clockwise puts the left edge up
    fn degrees(self) -> u32 {
        match self {
            Self::Normal => 0,
            Self::LeftUp => 90,
            Self::BottomUp => 180,
            Self::RightUp => 270,
        }
    }
}

/// What the bus thread tells the event loop
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// There is an accelerometer
    Accelerometer(bool),
    Orientation(Orientation),
}

/// The rules, and what they look at (BuntState::auto_rotate)
pub struct AutoRotate {
    sensor: Option<Sensor>,
    accelerometer: bool,
    /// None until the sensor answers after each claim: an old value can be wrong
    orientation: Option<Orientation>,
    /// The last word to the sensor
    wanted: bool,
    /// False on another virtual terminal. The proxy gives the sensor only to the active session
    pub session_active: bool,
    /// Attached keyboards that are a part of the device (lid::INTERNAL_PROPERTY)
    pub keyboards: Vec<String>,
    /// The keyboard cover is folded behind the screen (SW_TABLET_MODE)
    pub tablet_mode: bool,
}

impl Default for AutoRotate {
    fn default() -> Self {
        Self {
            sensor: None,
            accelerometer: false,
            orientation: None,
            wanted: false,
            session_active: true,
            keyboards: Vec::new(),
            tablet_mode: false,
        }
    }
}

impl AutoRotate {
    pub fn start(&mut self, events: LoopSender<Event>) {
        self.sensor = Some(Sensor::start(events, blocking::connection::Builder::system));
    }

    pub fn accelerometer(&self) -> bool {
        self.accelerometer
    }

    pub fn event(&mut self, event: Event) {
        match event {
            Event::Accelerometer(present) => {
                self.accelerometer = present;
                self.orientation = None;
            }
            // A value that was on its way when the picture stopped to follow
            Event::Orientation(_) if !self.wanted => {}
            Event::Orientation(orientation) => self.orientation = Some(orientation),
        }
    }

    /// The rotation that the built-in screen must have, or None to leave it. Also starts and stops the sensor.
    /// `enabled` is the switch, `shown` tells that the built-in screen shows its own picture
    pub fn update(&mut self, enabled: bool, shown: bool) -> Option<u32> {
        let follows = enabled && shown && self.session_active;
        let keyboard = !self.keyboards.is_empty() && !self.tablet_mode;
        let wanted = follows && !keyboard;
        if self.wanted != wanted {
            self.wanted = wanted;
            self.orientation = None;
            if let Some(sensor) = &self.sensor {
                sensor.want(wanted);
            }
        }
        if !follows || !self.accelerometer {
            None
        } else if keyboard {
            Some(Orientation::Normal.degrees())
        } else {
            self.orientation.map(Orientation::degrees)
        }
    }
}

enum Message {
    Want(bool),
    /// The unique bus name of the proxy, or None when it went away. It ends when no sensor is left
    Owner(Option<String>),
    Changed(HashMap<String, OwnedValue>),
}

/// The thread that talks to iio-sensor-proxy
struct Sensor {
    messages: mpsc::Sender<Message>,
}

impl Sensor {
    fn start(
        events: LoopSender<Event>,
        bus: fn() -> zbus::Result<blocking::connection::Builder<'static>>,
    ) -> Self {
        let (messages, receiver) = mpsc::channel();
        let sender = messages.clone();
        if let Err(err) = thread::Builder::new()
            .name("bunt-comp-sensor".into())
            .spawn(move || {
                if let Err(err) = run(bus, &events, sender, receiver) {
                    tracing::warn!("the screen does not follow the accelerometer: {err}");
                }
            })
        {
            tracing::warn!("failed to start the sensor thread: {err}");
        }
        Self { messages }
    }

    fn want(&self, wanted: bool) {
        let _ = self.messages.send(Message::Want(wanted));
    }
}

/// What the thread knows about the proxy
#[derive(Debug, Default)]
struct Link {
    owner: Option<String>,
    accelerometer: bool,
    wanted: bool,
    claimed: bool,
    refused: u32,
    retry_at: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Claim,
    Release,
}

impl Link {
    /// The proxy tells only a client with a claim that an accelerometer appeared. A claim without an accelerometer
    /// costs nothing, so hold one until there is one
    fn next(&self, now: Instant) -> Option<Step> {
        let hold = self.owner.is_some() && (self.wanted || !self.accelerometer);
        match (hold, self.claimed) {
            (true, false) if self.retry_at.is_none_or(|at| now >= at) => Some(Step::Claim),
            (false, true) => Some(Step::Release),
            _ => None,
        }
    }

    fn claimed(&mut self) {
        self.claimed = true;
        self.refused = 0;
        self.retry_at = None;
    }

    fn refused(&mut self, now: Instant) {
        let wait = RETRY.0 * 2u32.saturating_pow(self.refused.min(16));
        self.refused += 1;
        self.retry_at = Some(now + wait.min(RETRY.1));
    }

    fn try_now(&mut self) {
        self.refused = 0;
        self.retry_at = None;
    }

    /// Take the properties over, and tell what is new
    fn changed(&mut self, properties: &HashMap<String, OwnedValue>) -> Vec<Event> {
        let mut events = Vec::new();
        if let Some(Value::Bool(present)) = properties.get("HasAccelerometer").map(|value| &**value)
            && self.accelerometer != *present
        {
            self.accelerometer = *present;
            events.push(Event::Accelerometer(*present));
        }
        if self.claimed
            && self.wanted
            && self.accelerometer
            && let Some(Value::Str(name)) = properties
                .get("AccelerometerOrientation")
                .map(|value| &**value)
            && let Some(orientation) = Orientation::parse(name)
        {
            events.push(Event::Orientation(orientation));
        }
        events
    }
}

fn run(
    bus: fn() -> zbus::Result<blocking::connection::Builder<'static>>,
    events: &LoopSender<Event>,
    sender: mpsc::Sender<Message>,
    messages: mpsc::Receiver<Message>,
) -> zbus::Result<()> {
    let connection = bus()?.method_timeout(CALL_TIMEOUT).build()?;
    // Listen first and ask then, so that nothing falls between
    let owner = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(DBUS)?
        .path(DBUS_PATH)?
        .interface(DBUS)?
        .member("NameOwnerChanged")?
        .arg(0, NAME)?
        .build();
    listen(&connection, owner, sender.clone(), |message| {
        let (_, _, new): (String, String, String) = message.body().deserialize().ok()?;
        Some(Message::Owner((!new.is_empty()).then_some(new)))
    })?;
    let changed = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(NAME)?
        .path(PATH)?
        .interface(PROPERTIES)?
        .member("PropertiesChanged")?
        .build();
    listen(&connection, changed, sender, |message| {
        let (interface, properties, _): (String, HashMap<String, OwnedValue>, Vec<String>) =
            message.body().deserialize().ok()?;
        (interface == NAME).then_some(Message::Changed(properties))
    })?;
    // An error means that nobody has the name
    let owner: Option<String> = connection
        .call_method(Some(DBUS), DBUS_PATH, Some(DBUS), "GetNameOwner", &(NAME,))
        .and_then(|reply| reply.body().deserialize())
        .ok();

    let mut link = Link::default();
    let mut next = Some(Message::Owner(owner));
    loop {
        let mut news = Vec::new();
        match next.take() {
            Some(Message::Want(wanted)) => {
                link.wanted = wanted;
                link.try_now();
            }
            // The signal and the answer above can tell the same
            Some(Message::Owner(owner)) if owner == link.owner => {}
            Some(Message::Owner(owner)) => {
                // The claim ends with the proxy that gave it
                if std::mem::take(&mut link.accelerometer) {
                    news.push(Event::Accelerometer(false));
                }
                link.owner = owner;
                link.claimed = false;
                link.try_now();
                if link.owner.is_some() {
                    news.extend(link.changed(&read(&connection)));
                }
            }
            Some(Message::Changed(properties)) => news.extend(link.changed(&properties)),
            None => {}
        }
        while let Some(step) = link.next(Instant::now()) {
            match step {
                Step::Claim => match call(&connection, "ClaimAccelerometer") {
                    Ok(()) => {
                        link.claimed();
                        news.extend(link.changed(&read(&connection)));
                    }
                    Err(err) => {
                        if link.refused == 0 {
                            tracing::warn!("iio-sensor-proxy refused the accelerometer: {err}");
                        }
                        // After a timeout the proxy can hold the claim all the same
                        let _ = call(&connection, "ReleaseAccelerometer");
                        link.refused(Instant::now());
                    }
                },
                Step::Release => {
                    if let Err(err) = call(&connection, "ReleaseAccelerometer") {
                        tracing::warn!("failed to release the accelerometer: {err}");
                    }
                    link.claimed = false;
                }
            }
        }
        for event in news {
            if events.send(event).is_err() {
                return Ok(());
            }
        }
        next = match link.retry_at {
            Some(at) => match messages.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(message) => Some(message),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            },
            None => match messages.recv() {
                Ok(message) => Some(message),
                Err(_) => return Ok(()),
            },
        };
    }
}

fn call(connection: &blocking::Connection, method: &str) -> zbus::Result<()> {
    connection
        .call_method(Some(NAME), PATH, Some(NAME), method, &())
        .map(|_| ())
}

/// All properties. Empty if the proxy does not answer
fn read(connection: &blocking::Connection) -> HashMap<String, OwnedValue> {
    connection
        .call_method(Some(NAME), PATH, Some(PROPERTIES), "GetAll", &(NAME,))
        .and_then(|reply| reply.body().deserialize())
        .inspect_err(|err| tracing::warn!("failed to read iio-sensor-proxy: {err}"))
        .unwrap_or_default()
}

/// Pass each signal of `rule` on to the thread
fn listen(
    connection: &blocking::Connection,
    rule: MatchRule<'static>,
    sender: mpsc::Sender<Message>,
    message: fn(&BusMessage) -> Option<Message>,
) -> zbus::Result<()> {
    let signals = blocking::MessageIterator::for_match_rule(rule, connection, None)?;
    thread::Builder::new()
        .name("bunt-comp-sensor-signal".into())
        .spawn(move || {
            for signal in signals.flatten() {
                if let Some(message) = message(&signal)
                    && sender.send(message).is_err()
                {
                    return;
                }
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_sensor() -> AutoRotate {
        let mut rotate = AutoRotate::default();
        rotate.event(Event::Accelerometer(true));
        assert_eq!(rotate.update(true, true), None);
        rotate
    }

    #[test]
    fn the_picture_follows_the_edge_that_is_up() {
        let mut rotate = with_sensor();
        for (name, degrees) in [
            ("left-up", 90),
            ("bottom-up", 180),
            ("right-up", 270),
            ("normal", 0),
        ] {
            rotate.event(Event::Orientation(Orientation::parse(name).unwrap()));
            assert_eq!(rotate.update(true, true), Some(degrees), "{name}");
        }
        // Flat on a table: the picture stays
        assert_eq!(Orientation::parse("undefined"), None);
        assert_eq!(rotate.update(true, true), Some(0));
    }

    #[test]
    fn the_switch_and_a_dark_screen_stop_the_sensor() {
        for (enabled, shown, active) in [
            (false, true, true),
            // Off, behind the closed lid with only an external screen, or a mirror
            (true, false, true),
            // Another virtual terminal
            (true, true, false),
        ] {
            let mut rotate = with_sensor();
            rotate.event(Event::Orientation(Orientation::LeftUp));
            assert!(rotate.wanted);
            rotate.session_active = active;
            assert_eq!(rotate.update(enabled, shown), None);
            assert!(!rotate.wanted);
            // A late value changes nothing, and the old one does not come back
            rotate.event(Event::Orientation(Orientation::RightUp));
            rotate.session_active = true;
            assert_eq!(rotate.update(true, true), None);
            assert!(rotate.wanted);
            rotate.event(Event::Orientation(Orientation::BottomUp));
            assert_eq!(rotate.update(true, true), Some(180));
        }
    }

    #[test]
    fn the_keyboard_cover_holds_the_standard_orientation() {
        let mut rotate = with_sensor();
        rotate.event(Event::Orientation(Orientation::LeftUp));
        assert_eq!(rotate.update(true, true), Some(90));
        rotate.keyboards.push("event9".into());
        assert_eq!(rotate.update(true, true), Some(0));
        assert!(!rotate.wanted);
        // With the switch off the picture stays as the person left it
        assert_eq!(rotate.update(false, true), None);
        // Folded behind the screen it is a tablet again
        rotate.tablet_mode = true;
        assert_eq!(rotate.update(true, true), None);
        assert!(rotate.wanted);
        rotate.tablet_mode = false;
        rotate.keyboards.clear();
        rotate.event(Event::Orientation(Orientation::RightUp));
        assert_eq!(rotate.update(true, true), Some(270));
    }

    #[test]
    fn without_an_accelerometer_nothing_turns() {
        let mut rotate = AutoRotate::default();
        rotate.keyboards.push("event9".into());
        assert_eq!(rotate.update(true, true), None);
        let mut rotate = with_sensor();
        rotate.event(Event::Orientation(Orientation::LeftUp));
        rotate.event(Event::Accelerometer(false));
        assert_eq!(rotate.update(true, true), None);
    }

    #[test]
    fn a_claim_is_held_only_while_it_is_useful() {
        let now = Instant::now();
        let mut link = Link::default();
        assert_eq!(link.next(now), None);
        // No accelerometer yet: a claim is the only way to hear about one
        link.owner = Some(":1.7".into());
        assert_eq!(link.next(now), Some(Step::Claim));
        link.claimed();
        assert_eq!(link.next(now), None);
        link.accelerometer = true;
        assert_eq!(link.next(now), Some(Step::Release));
        link.claimed = false;
        assert_eq!(link.next(now), None);
        link.wanted = true;
        assert_eq!(link.next(now), Some(Step::Claim));
        // Refused: wait longer each time, up to the limit
        link.refused(now);
        assert_eq!(link.next(now), None);
        assert_eq!(link.next(now + RETRY.0), Some(Step::Claim));
        for _ in 0..40 {
            link.refused(now);
        }
        assert_eq!(link.retry_at, Some(now + RETRY.1));
        link.try_now();
        assert_eq!(link.next(now), Some(Step::Claim));
    }

    /// The thread with a proxy on a real bus: it claims and releases, follows the signals that the proxy sends only
    /// to it, and comes back when the proxy starts again. dbus-run-session starts the bus and runs this test again in
    /// it, as in dbus.rs
    #[test]
    fn the_thread_follows_a_proxy_on_a_bus() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
        };

        use smithay::reexports::calloop::channel;

        const DBUS_RUN_SESSION: &str = "/usr/bin/dbus-run-session";
        const INSIDE: &str = "BUNT_COMP_TEST_SESSION_BUS";
        const TEST: &str = "auto_rotate::tests::the_thread_follows_a_proxy_on_a_bus";
        const WAIT: Duration = Duration::from_secs(10);

        if std::env::var_os(INSIDE).is_none() {
            if !std::path::Path::new(DBUS_RUN_SESSION).exists() {
                eprintln!("no {DBUS_RUN_SESSION}; skipping");
                return;
            }
            let output = std::process::Command::new(DBUS_RUN_SESSION)
                .arg("--")
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(INSIDE, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        #[derive(Default)]
        struct Shared {
            accelerometer: AtomicBool,
            orientation: Mutex<String>,
            client: Mutex<Option<String>>,
            refuse: AtomicU32,
            claims: AtomicU32,
        }
        struct Proxy(Arc<Shared>);
        #[zbus::interface(name = "net.hadess.SensorProxy")]
        impl Proxy {
            fn claim_accelerometer(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
            ) -> zbus::fdo::Result<()> {
                if self.0.refuse.load(SeqCst) > 0 {
                    self.0.refuse.fetch_sub(1, SeqCst);
                    return Err(zbus::fdo::Error::AccessDenied("Not Authorized".into()));
                }
                self.0.claims.fetch_add(1, SeqCst);
                *self.0.client.lock().unwrap() = Some(header.sender().unwrap().to_string());
                Ok(())
            }
            fn release_accelerometer(&self) {
                *self.0.client.lock().unwrap() = None;
            }
            #[zbus(property)]
            fn has_accelerometer(&self) -> bool {
                self.0.accelerometer.load(SeqCst)
            }
            #[zbus(property)]
            fn accelerometer_orientation(&self) -> String {
                self.0.orientation.lock().unwrap().clone()
            }
        }

        let serve = |shared: &Arc<Shared>| {
            blocking::connection::Builder::session()
                .unwrap()
                .serve_at(PATH, Proxy(shared.clone()))
                .unwrap()
                .name(NAME)
                .unwrap()
                .build()
                .unwrap()
        };
        let signal = |connection: &blocking::Connection, shared: &Shared, name: &str, value| {
            let client = shared.client.lock().unwrap().clone().expect("a claim");
            let properties = HashMap::from([(name, value)]);
            connection
                .emit_signal(
                    Some(client.as_str()),
                    PATH,
                    PROPERTIES,
                    "PropertiesChanged",
                    &(NAME, properties, Vec::<String>::new()),
                )
                .unwrap();
        };
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + WAIT;
            while !done() {
                assert!(Instant::now() < deadline, "{what}");
                thread::sleep(Duration::from_millis(10));
            }
        };

        let (events, receiver) = channel::channel();
        let next = || {
            let deadline = Instant::now() + WAIT;
            loop {
                match receiver.try_recv() {
                    Ok(event) => break event,
                    Err(_) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => panic!("no event: {err}"),
                }
            }
        };
        let sensor = Sensor::start(events, blocking::connection::Builder::session);
        sensor.want(true);

        // The proxy starts with only a light sensor, and the accelerometer comes later
        let shared = Arc::new(Shared::default());
        *shared.orientation.lock().unwrap() = "undefined".into();
        let proxy = serve(&shared);
        until("no claim", &|| shared.client.lock().unwrap().is_some());
        shared.accelerometer.store(true, SeqCst);
        signal(&proxy, &shared, "HasAccelerometer", Value::from(true));
        assert_eq!(next(), Event::Accelerometer(true));
        signal(
            &proxy,
            &shared,
            "AccelerometerOrientation",
            Value::from("left-up"),
        );
        assert_eq!(next(), Event::Orientation(Orientation::LeftUp));

        // Nobody needs it: the claim ends. The next claim reads the orientation of that moment
        sensor.want(false);
        until("still a claim", &|| shared.client.lock().unwrap().is_none());
        *shared.orientation.lock().unwrap() = "right-up".into();
        // logind can be late with the active session: the proxy refuses the first claim
        shared.refuse.store(1, SeqCst);
        sensor.want(true);
        assert_eq!(next(), Event::Orientation(Orientation::RightUp));
        assert_eq!(shared.claims.load(SeqCst), 2);

        // The proxy starts again
        drop(proxy);
        assert_eq!(next(), Event::Accelerometer(false));
        let shared = Arc::new(Shared::default());
        shared.accelerometer.store(true, SeqCst);
        *shared.orientation.lock().unwrap() = "bottom-up".into();
        let _proxy = serve(&shared);
        assert_eq!(next(), Event::Accelerometer(true));
        assert_eq!(next(), Event::Orientation(Orientation::BottomUp));
        assert!(receiver.try_recv().is_err());
    }
}
