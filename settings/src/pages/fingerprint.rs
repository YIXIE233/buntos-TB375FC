// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Fingerprints in Users & Groups: list, add, name and remove, for the own account and, for an administrator, for
//! another one. The group is not there without a reader.
//!
//! This program decides nothing. The service that owns the reader runs as root. Before each finger that is added or
//! removed it wants a finger of the caller that it knows, or the password of the caller, and checks it itself. The first
//! finger after the first login needs no second password. The password goes to the service only after the question, on
//! the connection of this one request. Closing the connection cancels the request.
//!
//! The service is the one of the login and lock screens (greeter/src/fingerprint.rs): a stream socket, one request, then
//! one event per line.

use std::{
    cell::{Cell, RefCell},
    f64::consts::PI,
    future::poll_fn,
    rc::Rc,
    task::{Poll, Waker},
    time::{Duration, Instant},
};

use bunt_i18n::{FluentArgs, Translations};
use gtk4::{self as gtk, gio, glib, prelude::*};

use super::{
    Context,
    face::{buttons_row, centered_label, finish_page, page_box, sheet_window, suggested},
};
use crate::widgets::{
    BadgeSize, Notice, Sheet, Tint, badge, clear, group, rich_row, set_group_visible, switch_row,
};

const SOCKET: &str = "/run/tb375fc-fp/socket";
/// The service reads no longer password
const PASSWORD_MAX_BYTES: usize = 512;
/// What the service keeps as the name of a finger, in the order of the list. fingerprint-… in the translations
const FINGERS: [&str; 10] = [
    "right-thumb",
    "right-index",
    "right-middle",
    "right-ring",
    "right-little",
    "left-thumb",
    "left-index",
    "left-middle",
    "left-ring",
    "left-little",
];
/// The service waits for the password for 120 s. An error after this time means only that nobody was there
const QUESTION: Duration = Duration::from_secs(110);

// --- the service

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    /// The service asks for the password of the caller
    Password,
    /// A finger that it knows is good too. The scan is on
    Finger,
    /// No longer: only the password
    Typed,
    Scan,
    /// What the reader thinks of a touch: 0 is good
    Acquired(u32),
    /// Touches that are still necessary
    Progress(u32),
    Enrolled(String),
    /// A touch for the login keyring: the first or the second
    Touch(u32),
    NoMatch,
    Blocked,
    Ok,
    Trouble(Trouble),
}

/// Why a request ended without a result
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trouble {
    WrongPassword,
    /// Too many wrong passwords: seconds to wait
    Wait(u32),
    Busy,
    /// A lock or login screen took the reader, or the system slept
    Cancelled,
    /// This user has all fingers
    Full,
    /// The reader has no room, for all users together
    NoSpace,
    /// Nobody touched the reader
    Timeout,
    Denied,
    /// The service is gone, or an answer that is not for people
    Failed,
}

fn event(line: &str) -> Option<Event> {
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    let number = || rest.parse().ok();
    Some(match word {
        "password" => Event::Password,
        "finger" => Event::Finger,
        "typed" => Event::Typed,
        "scan" => Event::Scan,
        "acquired" => Event::Acquired(number()?),
        "progress" => Event::Progress(number()?),
        "enrolled" => Event::Enrolled(rest.to_owned()),
        "touch" => Event::Touch(number()?),
        "nomatch" => Event::NoMatch,
        "blocked" => Event::Blocked,
        "ok" => Event::Ok,
        "wrong" => Event::Trouble(Trouble::WrongPassword),
        "wait" => Event::Trouble(Trouble::Wait(number().unwrap_or(60))),
        "busy" => Event::Trouble(Trouble::Busy),
        "cancelled" => Event::Trouble(Trouble::Cancelled),
        "full" => Event::Trouble(Trouble::Full),
        "denied" => Event::Trouble(Trouble::Denied),
        "error" => Event::Trouble(match number() {
            Some(3) => Trouble::Timeout,
            Some(4) => Trouble::NoSpace,
            _ => Trouble::Failed,
        }),
        _ => return None,
    })
}

fn trouble_text(tr: &Translations, trouble: Trouble) -> String {
    tr.get(match trouble {
        Trouble::WrongPassword => "fingerprint-password-wrong",
        Trouble::Wait(seconds) => {
            let mut args = FluentArgs::new();
            args.set("minutes", i64::from(seconds.div_ceil(60)));
            return tr.get_with("fingerprint-wait", &args);
        }
        Trouble::Busy => "fingerprint-busy",
        Trouble::Cancelled => "fingerprint-cancelled",
        Trouble::Full => "fingerprint-full",
        Trouble::NoSpace => "fingerprint-no-space",
        Trouble::Timeout => "fingerprint-timeout",
        Trouble::Denied => "fingerprint-denied",
        Trouble::Failed => "fingerprint-failed",
    })
}

/// One request. The request ends when this goes away
struct Link {
    connection: gio::SocketConnection,
    input: gio::DataInputStream,
}

impl Link {
    async fn open(request: &str) -> Option<Self> {
        let address = gio::UnixSocketAddress::new(std::path::Path::new(SOCKET));
        let connection = gio::SocketClient::new()
            .connect_future(&address)
            .await
            .ok()?;
        let input = gio::DataInputStream::new(&connection.input_stream());
        let link = Self { connection, input };
        link.say(request).await.then_some(link)
    }

    async fn say(&self, line: &str) -> bool {
        self.connection
            .output_stream()
            .write_all_future(format!("{line}\n").into_bytes(), glib::Priority::DEFAULT)
            .await
            .is_ok()
    }

    async fn line(&self) -> Option<String> {
        let line = self
            .input
            .read_line_utf8_future(glib::Priority::DEFAULT)
            .await;
        line.ok().flatten().map(|line| line.to_string())
    }

    /// The next event. A connection that ended is a failure: each request ends with an event
    async fn event(&self) -> Event {
        while let Some(line) = self.line().await {
            if let Some(event) = event(&line) {
                return event;
            }
        }
        Event::Trouble(Trouble::Failed)
    }

    fn close(&self) {
        // also wakes the reader of the last line
        let _ = self.connection.socket().shutdown(true, true);
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.close();
    }
}

/// The question before a change: a finger that the service knows, or the password. The caller puts the widgets in its
/// sheet, and calls `submit` for its button
struct Proof {
    tr: Rc<Translations>,
    target: Target,
    hint: gtk::Label,
    password: gtk::PasswordEntry,
    error: gtk::Label,
    confirm: gtk::Button,
    /// The request that is on. The service has asked for the password
    link: RefCell<Option<Rc<Link>>>,
    asked: Cell<bool>,
    /// The password that no request has taken yet
    typed: RefCell<Option<String>>,
    waker: RefCell<Option<Waker>>,
    closed: Cell<bool>,
    /// Shows the page with these widgets, if there is another one
    show: RefCell<Option<Box<dyn Fn()>>>,
    /// A finger answered, so the next touch is for another one
    touched: Cell<bool>,
}

impl Proof {
    fn new(tr: &Rc<Translations>, target: &Target, confirm: &gtk::Button) -> Rc<Self> {
        let password = gtk::PasswordEntry::builder()
            .placeholder_text(tr.get("fingerprint-password"))
            .activates_default(true)
            .halign(gtk::Align::Center)
            .width_request(260)
            .build();
        password.update_property(&[gtk::accessible::Property::Label(
            &tr.get("fingerprint-password"),
        )]);
        let proof = Rc::new(Self {
            tr: tr.clone(),
            target: target.clone(),
            hint: centered_label("face-sheet-text", ""),
            password,
            error: error_label(),
            confirm: confirm.clone(),
            link: RefCell::default(),
            asked: Cell::new(false),
            typed: RefCell::default(),
            waker: RefCell::default(),
            closed: Cell::new(false),
            show: RefCell::default(),
            touched: Cell::new(false),
        });
        proof.offer_finger(false);
        proof
    }

    fn append_to(&self, page: &gtk::Box) {
        page.append(&self.hint);
        page.append(&self.password);
        page.append(&self.error);
    }

    fn offer_finger(&self, finger: bool) {
        let (own, other) = if finger {
            ("fingerprint-finger-needed", "fingerprint-finger-other")
        } else {
            ("fingerprint-password-needed", "fingerprint-password-other")
        };
        self.hint.set_text(&self.target.text(&self.tr, own, other));
    }

    fn show(&self) {
        if let Some(show) = self.show.borrow().as_ref() {
            show();
        }
    }

    fn tell(&self, text: Option<String>) {
        self.error.set_text(text.as_deref().unwrap_or_default());
        self.error.set_visible(text.is_some());
    }

    fn busy(&self, busy: bool) {
        self.password.set_sensitive(!busy);
        self.confirm.set_sensitive(!busy);
        if !busy {
            self.password.grab_focus();
        }
    }

    fn submit(&self) {
        let text = self.password.text().to_string();
        if text.is_empty() {
            self.password.grab_focus();
            return;
        }
        self.password.set_text("");
        self.tell(None);
        if text.len() > PASSWORD_MAX_BYTES {
            return self.tell(Some(trouble_text(&self.tr, Trouble::WrongPassword)));
        }
        self.busy(true);
        let link = self.link.borrow().clone();
        match link.filter(|_| self.asked.replace(false)) {
            Some(link) => {
                glib::spawn_future_local(async move { link.say(&text).await });
            }
            None => {
                self.typed.replace(Some(text));
                if let Some(waker) = self.waker.take() {
                    waker.wake();
                }
            }
        }
    }

    /// The sheet closed
    fn close(&self) {
        self.closed.set(true);
        self.password.set_text("");
        self.typed.take();
        if let Some(link) = self.link.take() {
            link.close();
        }
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }

    /// Until somebody has typed a password, or the sheet closed
    async fn wait(&self) {
        poll_fn(|context| {
            if self.closed.get() || self.typed.borrow().is_some() {
                return Poll::Ready(());
            }
            self.waker.replace(Some(context.waker().clone()));
            Poll::Pending
        })
        .await;
    }

    /// Makes the request and asks until the service allows it. Returns its first event after that
    async fn run(&self, request: &str) -> Result<(Rc<Link>, Event), Trouble> {
        loop {
            if self.closed.get() {
                return Err(Trouble::Cancelled);
            }
            let started = Instant::now();
            let trouble = match self.attempt(request).await {
                Ok(done) => return Ok(done),
                Err(trouble) => trouble,
            };
            self.asked.set(false);
            self.link.replace(None);
            if self.closed.get() {
                return Err(Trouble::Cancelled);
            }
            self.show();
            self.offer_finger(false);
            let nobody = trouble == Trouble::Failed && started.elapsed() > QUESTION;
            if !nobody {
                self.tell(Some(trouble_text(&self.tr, trouble)));
            }
            self.busy(false);
            // After a wrong one the service asks again. All others would only fail again at once
            if trouble != Trouble::WrongPassword {
                self.wait().await;
            }
        }
    }

    async fn attempt(&self, request: &str) -> Result<(Rc<Link>, Event), Trouble> {
        let link = Rc::new(Link::open(request).await.ok_or(Trouble::Failed)?);
        if self.closed.get() {
            return Err(Trouble::Cancelled);
        }
        self.link.replace(Some(link.clone()));
        let mut finger = false;
        loop {
            match link.event().await {
                Event::Password => match self.typed.take() {
                    Some(text) => {
                        link.say(&text).await;
                    }
                    None => {
                        self.asked.set(true);
                        self.show();
                    }
                },
                Event::Finger => {
                    finger = true;
                    self.offer_finger(true);
                }
                Event::Typed => {
                    finger = false;
                    self.offer_finger(false);
                }
                Event::NoMatch => self.tell(Some(self.tr.get("fingerprint-no-match"))),
                Event::Trouble(trouble) => return Err(trouble),
                event => {
                    // Still nothing typed: it was the finger
                    self.touched.set(finger && self.asked.get());
                    return Ok((link, event));
                }
            }
        }
    }
}

/// The login keyring opens with a finger at the login screen (fingerprint/keyring)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Keyring {
    /// The part for it is not installed
    #[default]
    Unavailable,
    Off,
    On,
    /// On, after the next login with the password
    Renew,
    /// It was on, and a new finger ended it
    Again,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Finger {
    id: String,
    /// One of FINGERS, or a name that the user typed in an older version. Empty: a finger of the command line
    name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fingers {
    max: usize,
    /// The first finger of a user who has just logged in with the password for the first time: no question
    first: bool,
    keyring: Keyring,
    list: Vec<Finger>,
}

impl Fingers {
    fn parse(lines: &[String]) -> Option<Self> {
        let (last, lines) = lines.split_last()?;
        if last != "ok" {
            return None;
        }
        let mut fingers = Self::default();
        for line in lines {
            if line == "first" {
                fingers.first = true;
                continue;
            }
            let mut words = line.splitn(4, ' ');
            match (words.next()?, words.next()?) {
                ("max", number) => fingers.max = number.parse().ok()?,
                ("keyring", state) => {
                    fingers.keyring = match state {
                        "off" => Keyring::Off,
                        "on" => Keyring::On,
                        "renew" => Keyring::Renew,
                        "again" => Keyring::Again,
                        _ => Keyring::Unavailable,
                    }
                }
                ("finger", _) => fingers.list.push(Finger {
                    id: words.next()?.to_owned(),
                    name: words.next().unwrap_or_default().to_owned(),
                }),
                _ => {}
            }
        }
        Some(fingers)
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    fn label(&self, tr: &Translations, index: usize) -> String {
        match self.list.get(index) {
            Some(finger) if !finger.name.is_empty() => shown(tr, &finger.name),
            _ => numbered(tr, index + 1),
        }
    }

    /// The first finger of the list that is not set up yet
    fn next_name(&self) -> &'static str {
        FINGERS
            .into_iter()
            .find(|name| !self.list.iter().any(|finger| finger.name == *name))
            .unwrap_or(FINGERS[0])
    }
}

fn shown(tr: &Translations, name: &str) -> String {
    if FINGERS.contains(&name) {
        tr.get(&format!("fingerprint-{name}"))
    } else {
        name.to_owned()
    }
}

/// The list of all fingers. A name from an older version stays as the last choice
struct FingerMenu {
    menu: gtk::DropDown,
    names: Vec<String>,
}

impl FingerMenu {
    fn new(tr: &Translations, name: &str) -> Self {
        let mut names: Vec<String> = FINGERS.map(str::to_owned).into();
        if !name.is_empty() && !FINGERS.contains(&name) {
            names.push(name.to_owned());
        }
        let labels: Vec<String> = names.iter().map(|name| shown(tr, name)).collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let menu = gtk::DropDown::from_strings(&labels);
        menu.update_property(&[gtk::accessible::Property::Label(
            &tr.get("fingerprint-name"),
        )]);
        let menu = Self { menu, names };
        menu.select(name);
        menu
    }

    fn select(&self, name: &str) {
        let place = self.names.iter().position(|it| it == name).unwrap_or(0);
        self.menu.set_selected(place as u32);
    }

    fn selected(&self) -> &str {
        let place = self.menu.selected() as usize;
        self.names.get(place).map_or(FINGERS[0], String::as_str)
    }
}

fn numbered(tr: &Translations, number: usize) -> String {
    let mut args = FluentArgs::new();
    args.set("number", number as i64);
    tr.get_with("fingerprint-finger", &args)
}

/// The fingers of a user. None: no reader, no service, or not for this caller
pub async fn fingers(user: &str) -> Option<Fingers> {
    let link = Link::open(&format!("fingers {user}")).await?;
    let mut lines = Vec::new();
    while let Some(line) = link.line().await {
        lines.push(line);
    }
    Fingers::parse(&lines)
}

// --- the group

/// For the card of the first login
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Unavailable,
    Empty,
    Enrolled,
}

type StateWatch = Box<dyn Fn(State)>;

/// Whose fingers
#[derive(Clone, Debug)]
pub struct Target {
    pub user: String,
    /// The shown name of another user. None: the own account
    pub other: Option<String>,
}

impl Target {
    pub fn me() -> Self {
        Self {
            user: glib::user_name().to_string_lossy().into_owned(),
            other: None,
        }
    }

    /// `own`, or `other` with the name of the other user
    fn text(&self, tr: &Translations, own: &str, other: &str) -> String {
        match &self.other {
            Some(name) => {
                let mut args = FluentArgs::new();
                args.set("name", name.clone());
                tr.get_with(other, &args)
            }
            None => tr.get(own),
        }
    }
}

pub struct FingerprintSection {
    context: Rc<Context>,
    target: Target,
    list: gtk::ListBox,
    fingers: RefCell<Fingers>,
    /// Two answers at the same time: the newest question wins
    asked: Cell<u64>,
    watch: RefCell<Option<StateWatch>>,
}

/// Adds the group to the column. It stays hidden until the service answers. The page keeps the returned value
pub fn build(context: &Rc<Context>, column: &gtk::Box, target: Target) -> Rc<FingerprintSection> {
    let tr = &context.tr;
    let title = target
        .other
        .is_none()
        .then(|| tr.get("fingerprint-heading"));
    let list = group(
        column,
        title.as_deref(),
        Some(&target.text(tr, "fingerprint-footnote", "fingerprint-footnote-other")),
    );
    set_group_visible(&list, false);
    let section = Rc::new(FingerprintSection {
        context: context.clone(),
        target,
        list,
        fingers: RefCell::default(),
        asked: Cell::new(0),
        watch: RefCell::default(),
    });
    // the page is shown again: another window or the command line can have changed something
    let weak = Rc::downgrade(&section);
    column.connect_map(move |_| {
        if let Some(section) = weak.upgrade() {
            section.refresh();
        }
    });
    // a sheet closed: a finger of another user turns off the keyring link of this one too
    let weak = Rc::downgrade(&section);
    if let Some(window) = context.window() {
        window.connect_is_active_notify(move |window| {
            if let Some(section) = weak.upgrade().filter(|_| window.is_active()) {
                section.refresh();
            }
        });
    }
    section.refresh();
    section
}

impl FingerprintSection {
    fn tr(&self) -> &Translations {
        &self.context.tr
    }

    pub fn on_state(&self, watch: impl Fn(State) + 'static) {
        self.watch.replace(Some(Box::new(watch)));
    }

    pub fn refresh(self: &Rc<Self>) {
        let asked = self.asked.get() + 1;
        self.asked.set(asked);
        let weak = Rc::downgrade(self);
        let user = self.target.user.clone();
        glib::spawn_future_local(async move {
            let fingers = fingers(&user).await;
            let Some(section) = weak.upgrade().filter(|it| it.asked.get() == asked) else {
                return;
            };
            set_group_visible(&section.list, fingers.is_some());
            let state = match &fingers {
                None => State::Unavailable,
                Some(fingers) if fingers.is_empty() => State::Empty,
                Some(_) => State::Enrolled,
            };
            section.show(fingers.unwrap_or_default());
            if let Some(watch) = section.watch.borrow().as_ref() {
                watch(state);
            }
        });
    }

    fn show(self: &Rc<Self>, fingers: Fingers) {
        let tr = self.tr();
        clear(&self.list);
        for (index, finger) in fingers.list.iter().enumerate() {
            let name = fingers.label(tr, index);
            let glyph = Glyph::new(28);
            let (row, accessories) = rich_row(Some(glyph.area.upcast_ref()), &name, None);
            let mut args = FluentArgs::new();
            args.set("name", name.clone());
            let rename = gtk::Button::builder()
                .icon_name("document-edit-symbolic")
                .tooltip_text(tr.get_with("fingerprint-rename", &args))
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            let label = tr.get_with("fingerprint-rename", &args);
            rename.update_property(&[gtk::accessible::Property::Label(&label)]);
            self.on_click(&rename, {
                let (id, name) = (finger.id.clone(), finger.name.clone());
                move |section| section.open_rename(&id, &name)
            });
            let remove = gtk::Button::with_label(&tr.get("fingerprint-remove"));
            let label = tr.get_with("fingerprint-remove-named", &args);
            remove.update_property(&[gtk::accessible::Property::Label(&label)]);
            self.on_click(&remove, {
                let (id, name) = (finger.id.clone(), name.clone());
                move |section| section.open_remove(&id, &name)
            });
            accessories.append(&rename);
            accessories.append(&remove);
            self.list.append(&row);
        }

        let full = fingers.list.len() >= fingers.max;
        let mut args = FluentArgs::new();
        args.set("max", fingers.max as i64);
        let (title, subtitle) = if full {
            ("fingerprint-add-row", tr.get_with("fingerprint-max", &args))
        } else if fingers.is_empty() {
            let text = self
                .target
                .text(tr, "fingerprint-none-text", "fingerprint-none-text-other");
            ("fingerprint-none", text)
        } else {
            (
                "fingerprint-add-row",
                tr.get_with("fingerprint-add-text", &args),
            )
        };
        let glyph = fingers.is_empty().then(|| Glyph::new(36));
        let glyph = glyph.as_ref().map(|glyph| glyph.area.upcast_ref());
        let (row, accessories) = rich_row(glyph, &tr.get(title), Some(&subtitle));
        let add = gtk::Button::with_label(&tr.get("fingerprint-add"));
        add.set_sensitive(!full);
        self.on_click(&add, |section| section.open_enroll(false));
        accessories.append(&add);
        self.list.append(&row);

        if self.target.other.is_none()
            && !fingers.is_empty()
            && fingers.keyring != Keyring::Unavailable
        {
            self.list.append(&self.keyring_row(fingers.keyring));
        }
        self.fingers.replace(fingers);
    }

    fn keyring_row(self: &Rc<Self>, state: Keyring) -> gtk::ListBoxRow {
        let tr = self.tr();
        let (row, switch) = switch_row(
            &tr.get("fingerprint-keyring"),
            Some(&tr.get(match state {
                Keyring::Again => "fingerprint-keyring-again",
                Keyring::Renew => "fingerprint-keyring-renew",
                _ => "fingerprint-keyring-text",
            })),
        );
        switch.set_active(matches!(state, Keyring::On | Keyring::Renew));
        let weak = Rc::downgrade(self);
        switch.connect_state_set(move |_, on| {
            if let Some(section) = weak.upgrade() {
                if on {
                    section.open(Work::Keyring);
                } else {
                    section.keyring_off();
                }
            }
            // the service decides: the row comes again with the new state
            glib::Propagation::Stop
        });
        row
    }

    fn on_click(self: &Rc<Self>, button: &gtk::Button, run: impl Fn(&Rc<Self>) + 'static) {
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(section) = weak.upgrade() {
                run(&section);
            }
        });
    }

    /// `later`: a step of another task, and the user can leave it out
    pub fn open_enroll(self: &Rc<Self>, later: bool) {
        self.open(Work::Add { later });
    }

    fn open(self: &Rc<Self>, work: Work) {
        FingerSheet::new(self, work).window.present();
    }

    fn keyring_off(self: &Rc<Self>) {
        let section = self.clone();
        glib::spawn_future_local(async move {
            let request = format!("keyring {} off", section.target.user);
            section.simple(&request).await;
            section.refresh();
        });
    }

    /// A request without a password. A failure becomes a notice
    async fn simple(&self, request: &str) {
        let event = match Link::open(request).await {
            Some(link) => link.event().await,
            None => Event::Trouble(Trouble::Failed),
        };
        if event != Event::Ok {
            let trouble = match event {
                Event::Trouble(trouble) => trouble,
                _ => Trouble::Failed,
            };
            self.context.notify(&trouble_text(self.tr(), trouble));
        }
    }

    fn open_rename(self: &Rc<Self>, id: &str, name: &str) {
        let tr = self.tr();
        let sheet = Sheet::new(
            self.context.window().as_ref(),
            None,
            &tr.get("fingerprint-rename-title"),
            None,
            Some(&tr.get("fingerprint-cancel")),
            &tr.get("fingerprint-save"),
        );
        let menu = FingerMenu::new(tr, name);
        menu.menu.set_halign(gtk::Align::Center);
        sheet.content.append(&menu.menu);
        let request = format!("name {} {id}", self.target.user);
        let window = sheet.window.clone();
        let section = Rc::downgrade(self);
        sheet.confirm.connect_clicked(move |_| {
            let Some(section) = section.upgrade() else {
                return;
            };
            let request = format!("{request} {}", menu.selected());
            window.close();
            glib::spawn_future_local(async move {
                section.simple(&request).await;
                section.refresh();
            });
        });
        sheet.present();
    }

    fn open_remove(self: &Rc<Self>, id: &str, name: &str) {
        let tr = self.tr();
        let mut args = FluentArgs::new();
        args.set("name", name.to_owned());
        let sheet = Sheet::new(
            self.context.window().as_ref(),
            Some(&badge("user-trash-symbolic", Tint::Red, BadgeSize::Medium)),
            &tr.get("fingerprint-remove-title"),
            Some(&tr.get_with("fingerprint-remove-text", &args)),
            Some(&tr.get("fingerprint-cancel")),
            &tr.get("fingerprint-remove"),
        );
        sheet.confirm.remove_css_class("suggested-action");
        sheet.confirm.add_css_class("destructive-action");
        let proof = Proof::new(&self.context.tr, &self.target, &sheet.confirm);
        proof.append_to(&sheet.content);
        let asks = proof.clone();
        sheet.confirm.connect_clicked(move |_| asks.submit());
        let asks = proof.clone();
        sheet.window.connect_close_request(move |_| {
            asks.close();
            glib::Propagation::Proceed
        });
        let request = format!("delete {} {id}", self.target.user);
        let window = sheet.window.clone();
        let section = self.clone();
        sheet.present();
        proof.password.grab_focus();
        glib::spawn_future_local(async move {
            let done = proof.run(&request).await;
            if done.is_ok() {
                window.close();
                section
                    .context
                    .notify(&section.tr().get("fingerprint-removed"));
            }
            section.refresh();
        });
    }
}

/// The fingers of another user, in a sheet of its own
pub fn open_other(context: &Rc<Context>, user: &str, name: &str) {
    let window = sheet_window(context, 520);
    let notice = Notice::new();
    let page = page_box();
    let target = Target {
        user: user.to_owned(),
        other: Some(name.to_owned()),
    };
    page.append(&centered_label(
        "face-sheet-title",
        &target.text(
            &context.tr,
            "fingerprint-heading",
            "fingerprint-heading-other",
        ),
    ));
    let inner = Rc::new(Context::new(
        context.tr.clone(),
        notice.clone(),
        window.upcast_ref(),
    ));
    let section = build(&inner, &page, target);
    let buttons = buttons_row();
    let done = suggested(&context.tr.get("fingerprint-done"));
    buttons.append(&done);
    page.append(notice.widget());
    page.append(&buttons);
    window.set_child(Some(&page));
    window.set_default_widget(Some(&done));
    let weak = window.downgrade();
    done.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    window.connect_destroy(move |_| {
        let _ = &section;
    });
    window.present();
}

/// After "Add User": the step for a finger of the new user, or later
pub fn open_for_new_user(context: &Rc<Context>, user: &str, name: &str) {
    let hidden = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let target = Target {
        user: user.to_owned(),
        other: Some(name.to_owned()),
    };
    let section = build(context, &hidden, target);
    section.on_state({
        let shown = Cell::new(false);
        let weak = Rc::downgrade(&section);
        move |state| {
            if let Some(section) = weak.upgrade()
                && state == State::Empty
                && !shown.replace(true)
            {
                section.open_enroll(true);
            }
        }
    });
    // the first answer must find the group; then the sheet holds it
    glib::timeout_add_local_once(std::time::Duration::from_secs(5), move || {
        let _ = (&section, &hidden);
    });
}

fn error_label() -> gtk::Label {
    let label = centered_label("password-error", "");
    label.set_visible(false);
    label
}

// --- the sheet that adds a finger, or links the login keyring

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Add { later: bool },
    Keyring,
}

/// Password, scan, perhaps the login keyring, done
struct FingerSheet {
    /// The sheet holds the group, because the group of a new user has no page
    section: Rc<FingerprintSection>,
    work: Work,
    window: gtk::Window,
    stack: gtk::Stack,
    proof: Rc<Proof>,
    next: gtk::Button,
    glyph: Glyph,
    main: gtk::Label,
    sub: gtk::Label,
    skip: gtk::Button,
    done_glyph: Glyph,
    done_title: gtk::Label,
    done_text: gtk::Label,
    name_row: gtk::Box,
    name: FingerMenu,
    again: gtk::Button,
    done: gtk::Button,
    closed: Cell<bool>,
    /// The finger that was added and the name that it has
    added: RefCell<Option<Finger>>,
}

impl FingerSheet {
    fn new(section: &Rc<FingerprintSection>, work: Work) -> Rc<Self> {
        let tr = section.tr();
        let target = &section.target;
        let window = sheet_window(&section.context, 460);
        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .vhomogeneous(true)
            .build();
        let title = match work {
            Work::Add { .. } => {
                target.text(tr, "fingerprint-add-title", "fingerprint-add-title-other")
            }
            Work::Keyring => tr.get("fingerprint-keyring-title"),
        };
        let cancel_label = tr.get(match work {
            Work::Add { later: true } => "fingerprint-later",
            _ => "fingerprint-cancel",
        });

        let page = page_box();
        page.append(&Glyph::new(72).area);
        page.append(&centered_label("face-sheet-title", &title));
        if work == Work::Keyring {
            page.append(&centered_label(
                "face-sheet-text",
                &tr.get("fingerprint-keyring-intro"),
            ));
        }
        let next = suggested(&tr.get("fingerprint-continue"));
        let proof = Proof::new(&section.context.tr, target, &next);
        proof.append_to(&page);
        let buttons = buttons_row();
        let cancel = gtk::Button::with_label(&cancel_label);
        buttons.append(&cancel);
        buttons.append(&next);
        finish_page(&page, &buttons);
        stack.add_named(&page, Some("password"));

        let page = page_box();
        page.append(&centered_label("face-sheet-title", &title));
        let glyph = Glyph::new(168);
        glyph.ring();
        page.append(&glyph.area);
        let main = centered_label("face-guide", "");
        page.append(&main);
        // two lines, so that a longer hint does not move the picture
        let sub = centered_label("face-guide-sub", "");
        sub.add_css_class("fingerprint-hint");
        page.append(&sub);
        let buttons = buttons_row();
        let skip = gtk::Button::with_label(&tr.get("fingerprint-cancel"));
        buttons.append(&skip);
        finish_page(&page, &buttons);
        stack.add_named(&page, Some("scan"));

        let page = page_box();
        let done_glyph = Glyph::new(96);
        page.append(&done_glyph.area);
        let done_title = centered_label("face-sheet-heading", "");
        page.append(&done_title);
        let done_text = centered_label("face-sheet-text", "");
        page.append(&done_text);
        let name_row = gtk::Box::builder()
            .spacing(10)
            .halign(gtk::Align::Center)
            .build();
        name_row.append(&gtk::Label::new(Some(&tr.get("fingerprint-name"))));
        let name = FingerMenu::new(tr, FINGERS[0]);
        name_row.append(&name.menu);
        page.append(&name_row);
        let buttons = buttons_row();
        let again = gtk::Button::with_label(&tr.get("fingerprint-again"));
        let done = suggested(&tr.get("fingerprint-done"));
        buttons.append(&again);
        buttons.append(&done);
        finish_page(&page, &buttons);
        stack.add_named(&page, Some("done"));

        window.set_child(Some(&stack));
        window.set_default_widget(Some(&next));
        let sheet = Rc::new(Self {
            section: section.clone(),
            work,
            window,
            stack,
            proof,
            next,
            glyph,
            main,
            sub,
            skip,
            done_glyph,
            done_title,
            done_text,
            name_row,
            name,
            again,
            done,
            closed: Cell::new(false),
            added: RefCell::default(),
        });
        for button in [&cancel, &sheet.skip, &sheet.done] {
            let window = sheet.window.downgrade();
            button.connect_clicked(move |_| {
                if let Some(window) = window.upgrade() {
                    window.close();
                }
            });
        }
        let weak = Rc::downgrade(&sheet);
        sheet.next.connect_clicked(move |_| {
            if let Some(sheet) = weak.upgrade() {
                sheet.proof.submit();
            }
        });
        let weak = Rc::downgrade(&sheet);
        sheet.again.connect_clicked(move |_| {
            if let Some(sheet) = weak.upgrade() {
                sheet.start();
            }
        });
        // the window holds the sheet until it closes
        let held: RefCell<Option<Rc<Self>>> = RefCell::new(Some(sheet.clone()));
        sheet.window.connect_close_request(move |_| {
            if let Some(sheet) = held.take() {
                sheet.close();
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(&sheet);
        sheet.proof.show.replace(Some(Box::new(move || {
            if let Some(sheet) = weak.upgrade() {
                sheet.show_question();
            }
        })));
        sheet.start();
        sheet
    }

    fn tr(&self) -> &Translations {
        self.section.tr()
    }

    fn user(&self) -> &str {
        &self.section.target.user
    }

    /// Asks the service at once, because it can wait for a finger
    fn start(self: &Rc<Self>) {
        // No question comes, so do not show the page for it. If it comes after all, the page comes too
        if self.section.fingers.borrow().first && self.work != Work::Keyring {
            self.show_scan("fingerprint-scan-start", "fingerprint-scan-start-sub");
        } else {
            self.proof.tell(None);
            self.show_question();
        }
        let sheet = self.clone();
        glib::spawn_future_local(async move {
            let result = match sheet.work {
                Work::Add { .. } => sheet.add().await,
                Work::Keyring => sheet
                    .keyring()
                    .await
                    .map(|()| ("fingerprint-keyring-done", "fingerprint-keyring-done-text")),
            };
            sheet.proof.link.replace(None);
            if sheet.closed.get() {
                return;
            }
            match result {
                Ok((title, text)) => sheet.finish(true, title, &sheet.tr().get(text)),
                Err(trouble) => sheet.finish(
                    false,
                    "fingerprint-failed-title",
                    &trouble_text(sheet.tr(), trouble),
                ),
            }
        });
    }

    fn show_question(&self) {
        self.stack.set_visible_child_name("password");
        self.window.set_default_widget(Some(&self.next));
        self.proof.password.grab_focus();
    }

    /// Returns the title and the text of the last page
    async fn add(&self) -> Result<(&'static str, &'static str), Trouble> {
        let name = self.section.fingers.borrow().next_name();
        let request = format!("add {} {name}", self.user());
        let (link, first) = self.proof.run(&request).await?;
        let mut next = Some(first);
        let mut total = 0;
        let id = loop {
            let event = match next.take() {
                Some(event) => event,
                None => link.event().await,
            };
            match event {
                Event::Scan => {
                    let title = if self.proof.touched.get() {
                        "fingerprint-scan-new"
                    } else {
                        "fingerprint-scan-start"
                    };
                    self.show_scan(title, "fingerprint-scan-start-sub");
                }
                Event::Acquired(code) => {
                    if let Some(hint) = hint(code) {
                        self.sub.set_text(&self.tr().get(hint));
                    }
                }
                Event::Progress(left) => {
                    total = total.max(left + 1);
                    self.glyph.set(fraction(total, left), Tone::Active);
                    self.main.set_text(&self.tr().get("fingerprint-scan-again"));
                    let mut args = FluentArgs::new();
                    args.set("count", i64::from(left));
                    self.sub
                        .set_text(&self.tr().get_with("fingerprint-scan-left", &args));
                }
                Event::Enrolled(id) => break id,
                Event::Trouble(trouble) => return Err(trouble),
                _ => {}
            }
        };
        self.glyph.set(1.0, Tone::Good);
        self.added.replace(Some(Finger {
            id,
            name: name.to_owned(),
        }));
        Ok((
            "fingerprint-added",
            if self.section.target.other.is_none() {
                "fingerprint-added-text"
            } else {
                "fingerprint-added-other"
            },
        ))
    }

    /// Two touches that let a finger open the login keyring
    async fn keyring(&self) -> Result<(), Trouble> {
        let request = format!("keyring {} on", self.user());
        let (link, first) = self.proof.run(&request).await?;
        let mut next = Some(first);
        loop {
            let event = match next.take() {
                Some(event) => event,
                None => link.event().await,
            };
            match event {
                Event::Touch(1) => {
                    self.glyph.set(0.0, Tone::Active);
                    self.show_scan(
                        "fingerprint-keyring-touch1",
                        "fingerprint-keyring-touch1-sub",
                    );
                }
                Event::Touch(_) => {
                    self.glyph.set(0.5, Tone::Active);
                    self.show_scan(
                        "fingerprint-keyring-touch2",
                        "fingerprint-keyring-touch2-sub",
                    );
                }
                Event::NoMatch => self.sub.set_text(&self.tr().get("fingerprint-no-match")),
                Event::Ok => return Ok(()),
                Event::Trouble(trouble) => return Err(trouble),
                _ => {}
            }
        }
    }

    fn show_scan(&self, main: &str, sub: &str) {
        self.main.set_text(&self.tr().get(main));
        self.sub.set_text(&self.tr().get(sub));
        self.stack.set_visible_child_name("scan");
        self.window.set_default_widget(None::<&gtk::Widget>);
    }

    fn finish(&self, good: bool, title: &str, text: &str) {
        self.glyph.set(0.0, Tone::Active);
        self.done_glyph
            .set(1.0, if good { Tone::Good } else { Tone::Bad });
        self.done_title.set_text(&self.tr().get(title));
        self.done_text.set_text(text);
        let added = self.added.borrow();
        self.name_row.set_visible(good && added.is_some());
        if let Some(finger) = added.as_ref() {
            self.name.select(&finger.name);
        }
        self.again.set_visible(!good);
        self.stack.set_visible_child_name("done");
        self.window.set_default_widget(Some(&self.done));
        self.done.grab_focus();
    }

    fn close(self: &Rc<Self>) {
        self.closed.set(true);
        // This cancels a request that is on. A finger that is complete stays
        self.proof.close();
        let sheet = self.clone();
        let rename = self.added.take().and_then(|finger| {
            let name = self.name.selected();
            (name != finger.name).then(|| format!("name {} {} {name}", self.user(), finger.id))
        });
        glib::spawn_future_local(async move {
            if let Some(request) = rename {
                sheet.section.simple(&request).await;
            }
            sheet.section.refresh();
        });
    }
}

/// The part of the touches that are done
fn fraction(total: u32, left: u32) -> f64 {
    if total == 0 {
        return 0.0;
    }
    f64::from(total.saturating_sub(left)) / f64::from(total)
}

/// What to do better, from the codes of the reader
fn hint(code: u32) -> Option<&'static str> {
    Some(match code {
        1 => "fingerprint-hint-partial",
        2 => "fingerprint-hint-unclear",
        3 => "fingerprint-hint-dirty",
        4 => "fingerprint-hint-slow",
        5 => "fingerprint-hint-fast",
        _ => return None,
    })
}

// --- the picture

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tone {
    Active,
    Good,
    Bad,
}

/// A fingerprint that fills with colour from the bottom, with a ring if it shows progress
#[derive(Clone)]
pub(crate) struct Glyph {
    pub(crate) area: gtk::DrawingArea,
    fill: Rc<Cell<f64>>,
    ring: Rc<Cell<bool>>,
}

impl Glyph {
    pub(crate) fn new(size: i32) -> Self {
        let area = gtk::DrawingArea::builder()
            .content_width(size)
            .content_height(size)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .css_classes(["fingerprint-glyph"])
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build();
        let fill = Rc::new(Cell::new(0.0));
        let ring = Rc::new(Cell::new(false));
        area.set_draw_func({
            let (fill, ring) = (fill.clone(), ring.clone());
            move |area, cr, width, height| {
                let size = f64::from(width.min(height));
                cr.translate(
                    (f64::from(width) - size) / 2.0,
                    (f64::from(height) - size) / 2.0,
                );
                cr.scale(size / 100.0, size / 100.0);
                let _ = draw(cr, &area.color(), fill.get(), ring.get());
            }
        });
        Self { area, fill, ring }
    }

    fn ring(&self) {
        self.ring.set(true);
        self.area.queue_draw();
    }

    fn set(&self, fill: f64, tone: Tone) {
        self.fill.set(fill.clamp(0.0, 1.0));
        for (class, of) in [("good", Tone::Good), ("bad", Tone::Bad)] {
            if tone == of {
                self.area.add_css_class(class);
            } else {
                self.area.remove_css_class(class);
            }
        }
        self.area.queue_draw();
    }
}

/// Ridges: radius, where the left and the right end stop
const RIDGES: [(f64, f64, f64); 5] = [
    (6.0, 78.0, 66.0),
    (14.0, 72.0, 82.0),
    (22.0, 84.0, 74.0),
    (30.0, 70.0, 80.0),
    (38.0, 62.0, 66.0),
];

/// In a square of 100
fn draw(
    cr: &gtk::cairo::Context,
    color: &gtk::gdk::RGBA,
    fill: f64,
    ring: bool,
) -> Result<(), gtk::cairo::Error> {
    let paint = |alpha: f64| {
        cr.set_source_rgba(
            f64::from(color.red()),
            f64::from(color.green()),
            f64::from(color.blue()),
            f64::from(color.alpha()) * alpha,
        );
    };
    cr.set_line_cap(gtk::cairo::LineCap::Round);
    if ring {
        cr.set_line_width(4.0);
        paint(0.18);
        cr.arc(50.0, 50.0, 47.0, 0.0, 2.0 * PI);
        cr.stroke()?;
        if fill > 0.0 {
            paint(1.0);
            cr.arc(50.0, 50.0, 47.0, -PI / 2.0, -PI / 2.0 + 2.0 * PI * fill);
            cr.stroke()?;
        }
        cr.translate(50.0, 50.0);
        cr.scale(0.66, 0.66);
        cr.translate(-50.0, -50.0);
    }
    let ridges = || {
        cr.new_path();
        for (radius, left, right) in RIDGES {
            cr.new_sub_path();
            cr.move_to(50.0 - radius, left);
            cr.line_to(50.0 - radius, 48.0);
            cr.arc(50.0, 48.0, radius, PI, 0.0);
            cr.line_to(50.0 + radius, right);
        }
        cr.set_line_width(4.4);
    };
    // without progress it is a symbol in one colour
    paint(if ring { 0.28 } else { 1.0 });
    ridges();
    cr.stroke()?;
    if ring && fill > 0.0 {
        let (top, bottom) = (6.0, 90.0);
        cr.rectangle(0.0, bottom - (bottom - top) * fill, 100.0, 100.0);
        cr.clip();
        paint(1.0);
        ridges();
        cr.stroke()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_owned).collect()
    }

    #[test]
    fn reads_the_list_of_the_service() {
        let fingers = Fingers::parse(&lines(
            "max 5\nkeyring again\nfinger 1 77\nfinger 2 9001 Left thumb\nok",
        ))
        .unwrap();
        assert_eq!((fingers.max, fingers.keyring), (5, Keyring::Again));
        assert_eq!(fingers.list[0].name, "");
        assert_eq!(
            fingers.list[1],
            Finger {
                id: "9001".into(),
                name: "Left thumb".into()
            }
        );
        assert_eq!(
            Fingers::parse(&lines("max 5\nkeyring none\nok"))
                .unwrap()
                .keyring,
            Keyring::Unavailable
        );
    }

    #[test]
    fn the_first_finger_needs_no_password() {
        let first = |text| Fingers::parse(&lines(text)).unwrap().first;
        assert!(first("max 5\nkeyring off\nfirst\nok"));
        assert!(!first("max 5\nkeyring off\nok"));
        assert!(!first("max 5\nkeyring off\nfinger 1 7 first\nok"));
    }

    #[test]
    fn an_answer_that_is_not_complete_is_no_reader() {
        // no service, an old service, a service that ended in the middle
        for text in ["", "denied", "error", "max 5\nkeyring off", "max x\nok"] {
            assert_eq!(Fingers::parse(&lines(text)), None, "{text:?}");
        }
    }

    #[test]
    fn only_the_exact_words_are_events() {
        assert_eq!(event("enrolled 12"), Some(Event::Enrolled("12".into())));
        assert_eq!(event("progress 7"), Some(Event::Progress(7)));
        assert_eq!(event("finger"), Some(Event::Finger));
        assert_eq!(event("typed"), Some(Event::Typed));
        assert_eq!(event("touch 2"), Some(Event::Touch(2)));
        assert_eq!(event("error 3"), Some(Event::Trouble(Trouble::Timeout)));
        assert_eq!(event("error 4"), Some(Event::Trouble(Trouble::NoSpace)));
        assert_eq!(event("error"), Some(Event::Trouble(Trouble::Failed)));
        assert_eq!(event("wait 90"), Some(Event::Trouble(Trouble::Wait(90))));
        for line in ["", "okay", "Ok", "progress", "progress x", "match"] {
            assert_eq!(event(line), None, "{line:?}");
        }
    }

    #[test]
    fn progress_ends_at_one() {
        assert_eq!(fraction(20, 19), 0.05);
        assert_eq!(fraction(20, 0), 1.0);
        assert_eq!(fraction(0, 0), 0.0);
        assert_eq!(fraction(3, 9), 0.0);
    }

    #[test]
    fn a_new_finger_is_the_first_one_that_is_free() {
        let named = |names: &[&str]| Fingers {
            list: names
                .iter()
                .map(|name| Finger {
                    id: "1".into(),
                    name: (*name).into(),
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(named(&[]).next_name(), "right-thumb");
        assert_eq!(named(&["", "Thumb"]).next_name(), "right-thumb");
        assert_eq!(
            named(&["right-index", "right-thumb"]).next_name(),
            "right-middle"
        );
        assert_eq!(named(&FINGERS).next_name(), "right-thumb");
    }

    #[test]
    fn each_finger_has_a_name_in_each_language() {
        for language in ["en", "ko", "zh-Hans"] {
            let tr = Translations::for_language(crate::TRANSLATIONS, language);
            let mut names: Vec<String> = FINGERS.iter().map(|name| shown(&tr, name)).collect();
            assert!(names.iter().all(|name| !name.contains('-')), "{names:?}");
            names.sort();
            names.dedup();
            assert_eq!(names.len(), FINGERS.len());
        }
        let tr = Translations::for_language(crate::TRANSLATIONS, "en");
        assert_eq!(shown(&tr, "right-thumb"), "Right thumb");
        assert_eq!(
            shown(&tr, "Left \u{2013} my own name"),
            "Left \u{2013} my own name"
        );
    }
}
