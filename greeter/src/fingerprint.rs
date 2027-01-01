// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The fingerprint reader, for the login screen and the lock screen. The service that owns the
//! sensor listens on a stream socket: one request, then one event per line. Without the service,
//! or without a stored finger, nothing happens and the password works as before.
//!
//! The lock screen asks for the finger of one user ("verify"). The login screen asks whose finger it
//! is when there are several users ("identify").
//!
//! The answer is trusted because only root can create a socket in /run/tb375fc-fp.

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    time::Duration,
};

use gtk4::{gio, glib, prelude::*};

const SOCKET: &str = "/run/tb375fc-fp/socket";
/// The service starts late in a boot, and another program can take the sensor for a moment
const AGAIN: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A finger of the user that was asked for
    Match,
    /// Only after [`Fingerprint::start_any`]: the user of the finger
    User(String),
    /// Only after [`Fingerprint::start_any`]: a finger of this user, who is not the shown one. The
    /// touch let nobody in. One more, with this user shown, also opens the login keyring
    Again(String),
    /// A finger of this user, but the first login needs the password: it makes the login keyring
    First(String),
    NoMatch,
    /// Too many strange fingers: a pause for all users
    Wait,
    /// Too many wrong fingers: the service wants the password first
    Blocked,
}

pub struct Fingerprint {
    on_event: Box<dyn Fn(Event)>,
    /// Counts the watches, so that an old one can see that it is old
    watch: Cell<u64>,
    cancel: RefCell<gio::Cancellable>,
}

impl Fingerprint {
    pub fn new(on_event: impl Fn(Event) + 'static) -> Rc<Self> {
        Rc::new(Self {
            on_event: Box::new(on_event),
            watch: Cell::new(0),
            cancel: RefCell::default(),
        })
    }

    /// Watch the sensor for a finger of this user, until a match or `stop`
    pub fn start(self: &Rc<Self>, user: &str) {
        self.watch_for(user, false);
    }

    /// Watch the sensor for a finger of any user. `shown` is the user that the screen shows: a
    /// touch can open the login keyring of this one only. For the login screen, never for the lock
    /// screen: there the session belongs to one user
    #[allow(dead_code)]
    pub fn start_any(self: &Rc<Self>, shown: &str) {
        self.watch_for(shown, true);
    }

    fn watch_for(self: &Rc<Self>, user: &str, any: bool) {
        self.stop();
        let cancel = gio::Cancellable::new();
        self.cancel.replace(cancel.clone());
        let watch = self.watch.get();
        let weak = Rc::downgrade(self);
        let user = user.to_owned();
        // "again": this login screen can ask for one more touch
        let mut ask = if any { Ask::IdentifyAgain } else { Ask::Verify };
        glib::spawn_future_local(async move {
            loop {
                match scan(&weak, watch, ask, &user, &cancel).await {
                    // the service is older than this program and does not know this request
                    Next::Refused if ask.older().is_some() => {
                        ask = ask.older().unwrap_or(Ask::Verify);
                    }
                    Next::Again => glib::timeout_future(AGAIN).await,
                    Next::After(pause) => glib::timeout_future(pause).await,
                    Next::Refused | Next::Stop => return,
                }
                if !is_current(&weak, watch) {
                    return;
                }
            }
        });
    }

    pub fn stop(&self) {
        self.watch.set(self.watch.get() + 1);
        self.cancel.borrow().cancel();
    }
}

impl Drop for Fingerprint {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The user gave the right password: the service forgets the wrong fingers. The lock screen
/// calls this; the login screen leaves it to PAM
#[allow(dead_code)]
pub fn password_accepted(user: &str) {
    use std::io::{Read, Write};
    let Ok(mut socket) = std::os::unix::net::UnixStream::connect(SOCKET) else {
        return;
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = socket.write_all(format!("password {user}\n").as_bytes());
    let _ = socket.read(&mut [0; 16]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    Verify,
    Identify,
    IdentifyAgain,
}

impl Ask {
    /// What an older service could know instead
    fn older(self) -> Option<Self> {
        match self {
            Self::IdentifyAgain => Some(Self::Identify),
            Self::Identify => Some(Self::Verify),
            Self::Verify => None,
        }
    }

    fn request(self, user: &str) -> String {
        match self {
            Self::Verify => format!("verify {user}\n"),
            Self::Identify => format!("identify {user}\n"),
            Self::IdentifyAgain => format!("identify {user} again\n"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Again,
    After(Duration),
    Refused,
    Stop,
}

fn is_current(weak: &Weak<Fingerprint>, watch: u64) -> bool {
    weak.upgrade().is_some_and(|this| this.watch.get() == watch)
}

/// One connection to the service
async fn scan(
    weak: &Weak<Fingerprint>,
    watch: u64,
    ask: Ask,
    user: &str,
    cancel: &gio::Cancellable,
) -> Next {
    let address = gio::UnixSocketAddress::new(std::path::Path::new(SOCKET));
    let Ok(connection) = gio::SocketClient::new().connect_future(&address).await else {
        return Next::Again;
    };
    let request = ask.request(user).into_bytes();
    if connection
        .output_stream()
        .write_all_future(request, glib::Priority::DEFAULT)
        .await
        .is_err()
    {
        return Next::Again;
    }
    // Closing the connection is how a client gives the sensor back
    let closer = connection.clone();
    let handler = cancel.connect_cancelled_local(move |_| {
        let _ = closer.close(gio::Cancellable::NONE);
    });
    let input = gio::DataInputStream::new(&connection.input_stream());
    let mut next = Next::Again;
    while let Ok(Some(line)) = input.read_line_utf8_future(glib::Priority::DEFAULT).await {
        if !is_current(weak, watch) {
            next = Next::Stop;
            break;
        }
        let event = event(&line);
        if let (Some(event), Some(this)) = (event, weak.upgrade()) {
            (this.on_event)(event);
        }
        if let Some(end) = end(&line, ask != Ask::Verify) {
            next = end;
            break;
        }
    }
    if let Some(handler) = handler {
        cancel.disconnect_cancelled(handler);
    }
    let _ = connection.close(gio::Cancellable::NONE);
    next
}

fn event(line: &str) -> Option<Event> {
    match line {
        "match" => Some(Event::Match),
        "nomatch" => Some(Event::NoMatch),
        "blocked" => Some(Event::Blocked),
        _ => match line.split_once(' ')? {
            ("match", user) if one_word(user) => Some(Event::User(user.to_owned())),
            ("again", user) if one_word(user) => Some(Event::Again(user.to_owned())),
            ("first", user) if one_word(user) => Some(Event::First(user.to_owned())),
            ("wait", _) => Some(Event::Wait),
            _ => None,
        },
    }
}

fn one_word(user: &str) -> bool {
    !user.is_empty() && !user.contains(char::is_whitespace)
}

/// What to do after this line, if it is the last one. With `any`, "blocked" is about the shown
/// user, and the scan goes on for the others
fn end(line: &str, any: bool) -> Option<Next> {
    match line {
        "blocked" if any => None,
        "match" | "blocked" | "none" => Some(Next::Stop),
        "denied" => Some(Next::Refused),
        _ => match line.split_once(' ')? {
            ("match" | "first" | "again", _) => Some(Next::Stop),
            ("wait", seconds) => {
                // the service gives at most an hour
                let seconds = seconds.parse().unwrap_or(60).clamp(1, 3600);
                Some(Next::After(Duration::from_secs(seconds)))
            }
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_word_is_a_match() {
        assert_eq!(event("match"), Some(Event::Match));
        for line in ["", "nomatch", "match 1", "Match", "scan", "matchx"] {
            assert_ne!(event(line), Some(Event::Match), "{line}");
        }
    }

    #[test]
    fn the_finger_of_any_user_names_the_user() {
        assert_eq!(event("match ann"), Some(Event::User("ann".into())));
        assert_eq!(event("first bob"), Some(Event::First("bob".into())));
        assert_eq!(event("again bob"), Some(Event::Again("bob".into())));
        assert_eq!(event("wait 60"), Some(Event::Wait));
        for line in [
            "match ",
            "match a b",
            "first ",
            "again ",
            "again",
            "again a b",
            "nomatch ann",
            "matchx ann",
        ] {
            assert_eq!(event(line), None, "{line}");
        }
    }

    #[test]
    fn a_busy_sensor_is_tried_again() {
        for any in [false, true] {
            for line in ["busy", "scan", "nomatch", "acquired 1"] {
                assert_eq!(end(line, any), None, "{line}");
            }
            for line in ["none", "match", "match ann", "first ann", "again ann"] {
                assert_eq!(end(line, any), Some(Next::Stop), "{line}");
            }
            assert_eq!(end("denied", any), Some(Next::Refused));
        }
    }

    #[test]
    fn a_blocked_user_does_not_end_the_scan_for_the_others() {
        assert_eq!(end("blocked", false), Some(Next::Stop));
        assert_eq!(end("blocked", true), None);
    }

    #[test]
    fn an_older_service_gets_an_older_request() {
        let mut ask = Ask::IdentifyAgain;
        let mut requests = vec![ask.request("ann")];
        while let Some(older) = ask.older() {
            ask = older;
            requests.push(ask.request("ann"));
        }
        assert_eq!(
            requests,
            ["identify ann again\n", "identify ann\n", "verify ann\n"]
        );
    }

    #[test]
    fn a_pause_has_an_end() {
        let after = |seconds| Some(Next::After(Duration::from_secs(seconds)));
        assert_eq!(end("wait 90", true), after(90));
        assert_eq!(end("wait 0", true), after(1));
        assert_eq!(end("wait 99999999", true), after(3600));
        assert_eq!(end("wait x", true), after(60));
    }
}
