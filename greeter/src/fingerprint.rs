// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The fingerprint reader, for the login screen and the lock screen. The service that owns the
//! sensor listens on a stream socket: one request, then one event per line. Without the service,
//! or without a stored finger, nothing happens and the password works as before.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Match,
    NoMatch,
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
        self.stop();
        let cancel = gio::Cancellable::new();
        self.cancel.replace(cancel.clone());
        let watch = self.watch.get();
        let weak = Rc::downgrade(self);
        let user = user.to_owned();
        glib::spawn_future_local(async move {
            loop {
                match verify(&weak, watch, &user, &cancel).await {
                    Next::Again => glib::timeout_future(AGAIN).await,
                    Next::Stop => return,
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

enum Next {
    Again,
    Stop,
}

fn is_current(weak: &Weak<Fingerprint>, watch: u64) -> bool {
    weak.upgrade().is_some_and(|this| this.watch.get() == watch)
}

/// One connection to the service
async fn verify(
    weak: &Weak<Fingerprint>,
    watch: u64,
    user: &str,
    cancel: &gio::Cancellable,
) -> Next {
    let address = gio::UnixSocketAddress::new(std::path::Path::new(SOCKET));
    let Ok(connection) = gio::SocketClient::new().connect_future(&address).await else {
        return Next::Again;
    };
    let request = format!("verify {user}\n").into_bytes();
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
        if ends(&line) {
            next = Next::Stop;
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
        _ => None,
    }
}

/// Another try would give the same answer
fn ends(line: &str) -> bool {
    matches!(line, "match" | "blocked" | "none" | "denied")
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
    fn a_busy_sensor_is_tried_again() {
        assert!(!ends("busy"));
        assert!(!ends("scan"));
        assert!(!ends("nomatch"));
        assert!(ends("blocked"));
        assert!(ends("none"));
    }
}
