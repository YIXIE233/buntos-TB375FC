// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A finger instead of the password, for sudo, su and the polkit window.
//!
//! The service that owns the reader (the one of greeter/src/fingerprint.rs) starts no scan for these programs before the
//! person at the screen can see what the touch allows. It tells the shell over a connection that stays open:
//!
//! - `ask N WHAT USER PID COMMAND`: the shell shows it and answers `shown N`, or `no N` if it cannot.
//! - `scan N`, `nomatch N`, `match N`, `end N`: what the shell shows next.
//! - The shell sends `cancel N` when the person refuses, and when the screen goes dark or gets locked: a finger that only
//!   wants to wake the screen must not allow anything.
//!
//! A request of polkit appears in the window of polkit_agent.rs. The others get a panel of their own. The panel takes no
//! keyboard, so the terminal still takes the password. The panel takes it too, after a click on its button: a person can
//! wear gloves, and the command of an agent has no terminal. The password goes to the service over a connection of its
//! own: `answer N`, then `password`, `wrong`, `wait SECONDS`, `busy` or `ok`. The scan goes on meanwhile. `typed N` stands
//! for `scan N` after too many wrong fingers: only the password is left.
//!
//! Nothing here decides anything. Without the service this file does nothing.

use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
    time::Duration,
};

use bunt_i18n::{FluentArgs, Translations};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use crate::{
    clip_input_to_child, face::HUD_NAMESPACE, layer_window, polkit_agent, polkit_agent::Secret,
    service_dialog,
};

const SOCKET: &str = "/run/tb375fc-fp/socket";
const COMPOSITOR: &str = "org.buntos.Compositor";
const COMPOSITOR_PATH: &str = "/org/buntos/Compositor";
const COMPOSITOR_INTERFACE: &str = "org.buntos.Compositor1";
/// Until the next try to reach the service. Twice as long after each failure
const AGAIN: Duration = Duration::from_secs(2);
const AGAIN_MAX: Duration = Duration::from_secs(300);
/// The window of polkit says in this time that a request is its own. The service waits 2 s
const CLAIM: Duration = Duration::from_millis(1000);
/// How long the panel shows a match
const MATCH_SHOWN: Duration = Duration::from_millis(700);
/// Until the next try when the service checks another password of this user
const BUSY: Duration = Duration::from_secs(1);
const ICON: &str = "auth-fingerprint-symbolic";
/// Parents of the program that are searched for an app
const ANCESTORS: usize = 12;

thread_local! {
    static SERVICE: RefCell<Option<Rc<Service>>> = const { RefCell::new(None) };
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Ask {
    number: u64,
    what: What,
    user: String,
    pid: u32,
    command: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
    Polkit,
    Sudo,
    /// Without a terminal. After it, sudo asks nothing for more commands of the same program for some time
    SudoAlone,
    Su,
    Face,
}

/// What happens to the request that is open
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Scan,
    /// Only the password is left
    Typed,
    NoMatch,
    Match,
    End,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Ready,
    /// Another program says that it is the shell
    Rival,
    Ask(Ask),
    Step(u64, Step),
}

fn event(line: &str) -> Option<Event> {
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    let step = |step| rest.parse().ok().map(|number| Event::Step(number, step));
    match word {
        "ok" => Some(Event::Ready),
        "busy" => Some(Event::Rival),
        "scan" => step(Step::Scan),
        "typed" => step(Step::Typed),
        "nomatch" => step(Step::NoMatch),
        "match" => step(Step::Match),
        "end" => step(Step::End),
        "ask" => {
            let mut words = rest.splitn(5, ' ');
            Some(Event::Ask(Ask {
                number: words.next()?.parse().ok()?,
                what: match words.next()? {
                    "polkit" => What::Polkit,
                    "sudo" => What::Sudo,
                    "sudo-alone" => What::SudoAlone,
                    "su" => What::Su,
                    "face" => What::Face,
                    _ => return None,
                },
                user: words.next()?.to_owned(),
                pid: words.next()?.parse().ok()?,
                command: words.next().unwrap_or_default().to_owned(),
            }))
        }
        _ => None,
    }
}

/// The answers of the service to a password
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    /// It waits for the password
    Password,
    Wrong,
    Right,
    /// Too many wrong ones: not before this time
    Wait(Duration),
    /// The request ended, or the service cannot check it
    Other,
}

fn answer(line: Option<&str>) -> Answer {
    match line {
        Some("password") => Answer::Password,
        Some("wrong") => Answer::Wrong,
        Some("ok") => Answer::Right,
        Some("busy") => Answer::Wait(BUSY),
        Some(line) => line
            .strip_prefix("wait ")
            .and_then(|seconds| seconds.parse().ok())
            .map_or(Answer::Other, |seconds| {
                Answer::Wait(Duration::from_secs(seconds))
            }),
        None => Answer::Other,
    }
}

/// The number of the request in a message of the PAM module: `… (finger 7)`
pub fn number_in(message: &str) -> Option<u64> {
    let (_, number) = message.trim_end().rsplit_once("(finger ")?;
    number.strip_suffix(')')?.parse().ok()
}

struct Service {
    app: gtk::Application,
    tr: Rc<Translations>,
    /// None while there is no connection
    output: RefCell<Option<gio::OutputStream>>,
    /// Nobody can see the desktop. True until the compositor has answered
    locked: Cell<bool>,
    blanked: Cell<bool>,
    open: RefCell<Option<Ask>>,
    /// The request that the window of polkit waits for, and that window
    claimed: RefCell<Option<(u64, gtk::ApplicationWindow)>>,
    panel: RefCell<Option<Rc<Panel>>>,
}

/// Connects to the service, now and after each restart of it
pub fn start(app: &gtk::Application, tr: &Rc<Translations>) {
    let service = Rc::new(Service {
        app: app.clone(),
        tr: tr.clone(),
        output: RefCell::default(),
        locked: Cell::new(true),
        blanked: Cell::new(false),
        open: RefCell::default(),
        claimed: RefCell::default(),
        panel: RefCell::default(),
    });
    SERVICE.with(|slot| slot.replace(Some(service.clone())));
    follow_screen(&service);
    glib::spawn_future_local(async move {
        let mut pause = AGAIN;
        loop {
            if service.serve().await {
                pause = AGAIN;
            }
            service.output.replace(None);
            service.close();
            glib::timeout_future(pause).await;
            pause = (pause * 2).min(AGAIN_MAX);
        }
    });
}

fn service() -> Option<Rc<Service>> {
    SERVICE.with(|service| service.borrow().clone())
}

/// One connection to the service. It ends when this goes away
struct Link {
    connection: gio::SocketConnection,
    input: gio::DataInputStream,
}

impl Link {
    async fn open(request: String) -> Option<Self> {
        let address = gio::UnixSocketAddress::new(Path::new(SOCKET));
        let connection = gio::SocketClient::new()
            .connect_future(&address)
            .await
            .ok()?;
        let input = gio::DataInputStream::new(&connection.input_stream());
        let link = Self { connection, input };
        link.send(request).await.then_some(link)
    }

    async fn send(&self, data: impl AsRef<[u8]> + Send + 'static) -> bool {
        self.connection
            .output_stream()
            .write_all_future(data, glib::Priority::DEFAULT)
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
}

/// Whether a finger of this user can answer now. The polkit window must not start the check of a user without one:
/// PAM would go on to the face, and a face allows it without a sign of the person
pub async fn has_finger(login: &str) -> bool {
    if service().is_none_or(|service| service.output.borrow().is_none() || service.hidden()) {
        return false;
    }
    let Some(link) = Link::open(format!("has {login}\n")).await else {
        return false;
    };
    link.line().await.as_deref() == Some("yes")
}

/// The polkit window waits for this request. The scan starts when the window is on the screen
pub fn claim(number: u64, window: &gtk::ApplicationWindow) {
    if let Some(service) = service() {
        service.claimed.replace(Some((number, window.clone())));
        service.pair();
    }
}

impl Service {
    fn hidden(&self) -> bool {
        self.locked.get() || self.blanked.get()
    }

    /// One connection. Whether the service took it
    async fn serve(self: &Rc<Self>) -> bool {
        let Some(link) = Link::open("panel\n".to_owned()).await else {
            return false;
        };
        let mut ready = false;
        while let Some(line) = link.line().await {
            match event(&line) {
                Some(Event::Ready) => {
                    ready = true;
                    self.output.replace(Some(link.connection.output_stream()));
                }
                // Again soon: while this shell tries too, the service gives no finger to the other one
                Some(Event::Rival) => {
                    eprintln!("another program shows the questions of the fingerprint service");
                    return true;
                }
                Some(Event::Ask(ask)) => self.ask(ask),
                Some(Event::Step(number, step)) => self.step(number, step),
                // "denied": this session is not on the screen, or the service is older than this program
                None => break,
            }
        }
        ready
    }

    fn say(&self, word: &str, number: u64) {
        let Some(output) = self.output.borrow().clone() else {
            return;
        };
        let line = format!("{word} {number}\n").into_bytes();
        glib::spawn_future_local(async move {
            let _ = output.write_all_future(line, glib::Priority::DEFAULT).await;
        });
    }

    fn ask(self: &Rc<Self>, ask: Ask) {
        self.close();
        let number = ask.number;
        if self.hidden() {
            return self.say("no", number);
        }
        self.open.replace(Some(ask.clone()));
        if ask.what != What::Polkit {
            let panel = Rc::new(Panel::new(self, &ask));
            self.show(number, &panel.window);
            self.panel.replace(Some(panel));
            return;
        }
        self.pair();
        let service = self.clone();
        glib::timeout_add_local_once(CLAIM, move || {
            // A request of another agent, for example pkttyagent in a terminal
            if service.is_open(number) && !service.is_claimed(number) {
                service.say("no", number);
            }
        });
    }

    fn is_open(&self, number: u64) -> bool {
        self.open
            .borrow()
            .as_ref()
            .is_some_and(|ask| ask.number == number)
    }

    fn is_claimed(&self, number: u64) -> bool {
        self.claimed
            .borrow()
            .as_ref()
            .is_some_and(|(claimed, _)| *claimed == number)
    }

    /// The service and the window of polkit speak of the same request. Either can come first
    fn pair(self: &Rc<Self>) {
        let Some((number, window)) = self.claimed.borrow().clone() else {
            return;
        };
        if self
            .open
            .borrow()
            .as_ref()
            .is_some_and(|ask| ask.number == number && ask.what == What::Polkit)
        {
            self.show(number, &window);
        }
    }

    /// Answers when the compositor has drawn the window. The second tick comes only after it took the first picture, so
    /// a screen that is off gives none, and the service gives up
    fn show(self: &Rc<Self>, number: u64, window: &gtk::ApplicationWindow) {
        let service = self.clone();
        let ticks = Cell::new(0);
        window.queue_draw();
        window.add_tick_callback(move |_, _| {
            ticks.set(ticks.get() + 1);
            if ticks.get() < 3 {
                return glib::ControlFlow::Continue;
            }
            if service.is_open(number) && !service.hidden() {
                service.say("shown", number);
            }
            glib::ControlFlow::Break
        });
    }

    fn step(self: &Rc<Self>, number: u64, step: Step) {
        let Some(what) = self
            .open
            .borrow()
            .as_ref()
            .filter(|ask| ask.number == number)
            .map(|ask| ask.what)
        else {
            return;
        };
        if step == Step::End || step == Step::Match {
            self.open.replace(None);
        }
        if what == What::Polkit {
            return polkit_agent::finger(number, step);
        }
        match step {
            Step::Scan => {}
            Step::Typed => {
                if let Some(panel) = self.panel() {
                    panel.icon.set_visible(false);
                    self.type_password();
                }
            }
            Step::NoMatch => {
                if let Some(panel) = self.panel() {
                    panel.tell(&self.tr.get("finger-no-match"), "error");
                }
            }
            Step::Match => {
                if let Some(panel) = self.panel() {
                    panel.tell(&self.tr.get("auth-face-match"), "good");
                    panel.busy(true);
                    // The keyboard goes back to the program that has waited
                    panel.window.set_keyboard_mode(KeyboardMode::None);
                }
                let service = self.clone();
                glib::timeout_add_local_once(MATCH_SHOWN, move || {
                    // Not the panel of a request that came after it
                    if service.open.borrow().is_none() {
                        service.close();
                    }
                });
            }
            Step::End => self.close(),
        }
    }

    fn panel(&self) -> Option<Rc<Panel>> {
        self.panel.borrow().clone()
    }

    /// The panel of this request, if it is still open
    fn panel_of(&self, number: u64) -> Option<Rc<Panel>> {
        self.is_open(number).then(|| self.panel()).flatten()
    }

    /// The button of the panel: first it opens the field, then it sends what is in it
    fn type_password(self: &Rc<Self>) {
        let Some(number) = self.open.borrow().as_ref().map(|ask| ask.number) else {
            return;
        };
        let Some(panel) = self.panel_of(number) else {
            return;
        };
        if panel.fields.is_visible() {
            if panel.password.text().is_empty() {
                panel.password.grab_focus();
                return;
            }
            panel.busy(true);
            if let Some(link) = panel.link.take() {
                self.send_password(number, link);
            }
            return;
        }
        panel.open_field(&self.tr);
        self.connect_answer(number);
    }

    /// Tells the service that somebody types, so that the program waits longer
    fn connect_answer(self: &Rc<Self>, number: u64) {
        let service = self.clone();
        glib::spawn_future_local(async move {
            let mut waited = false;
            loop {
                let Some(link) = Link::open(format!("answer {number}\n")).await else {
                    return;
                };
                let said = link.line().await;
                let Some(panel) = service.panel_of(number) else {
                    return;
                };
                match answer(said.as_deref()) {
                    Answer::Password => {
                        if waited {
                            panel.tell_what_to_do(&service.tr);
                        }
                        if panel.is_busy() {
                            service.send_password(number, link);
                        } else {
                            panel.link.replace(Some(link));
                        }
                        return;
                    }
                    Answer::Wait(time) => {
                        if time > BUSY {
                            waited = true;
                            let mut args = FluentArgs::new();
                            args.set("count", time.as_secs() as i64);
                            let text = service.tr.get_with("finger-password-wait", &args);
                            panel.tell(&text, "error");
                        }
                        glib::timeout_future(time).await;
                    }
                    _ => return,
                }
            }
        });
    }

    fn send_password(self: &Rc<Self>, number: u64, link: Link) {
        let Some(panel) = self.panel_of(number) else {
            return;
        };
        let password = panel.take_password();
        let service = self.clone();
        glib::spawn_future_local(async move {
            link.send(password).await;
            let said = link.line().await;
            // After the right one the service says "match" to the panel
            let Some(panel) = service.panel_of(number) else {
                return;
            };
            match answer(said.as_deref()) {
                Answer::Right => return,
                Answer::Wrong => {
                    panel.tell(&service.tr.get("secret-retry"), "error");
                    service_dialog::shake(&panel.content, &panel.shakes);
                }
                _ => panel.tell(&service.tr.get("finger-password-failed"), "error"),
            }
            panel.busy(false);
            panel.password.grab_focus();
            service.connect_answer(number);
        });
    }

    /// The person refuses, or cannot see it any more
    fn cancel(&self) {
        let number = self.open.borrow().as_ref().map(|ask| ask.number);
        if let Some(number) = number {
            self.say("cancel", number);
        }
        self.close();
    }

    /// Takes away what is on the screen
    fn close(&self) {
        if let Some(ask) = self.open.take()
            && ask.what == What::Polkit
        {
            polkit_agent::finger(ask.number, Step::End);
        }
        if let Some(panel) = self.panel.take() {
            panel.window.destroy();
        }
    }
}

/// Follows the lock and the screens that go off
fn follow_screen(service: &Rc<Service>) {
    let service = service.clone();
    glib::spawn_future_local(async move {
        let Ok(bus) = gio::bus_get_future(gio::BusType::Session).await else {
            return;
        };
        for (signal, method) in [
            ("LockedChanged", "GetLocked"),
            ("BlankedChanged", "GetBlanked"),
        ] {
            let target = service.clone();
            let set = move |on: bool| {
                if signal == "LockedChanged" {
                    target.locked.set(on);
                } else {
                    target.blanked.set(on);
                }
                if on {
                    target.cancel();
                }
            };
            let heard = set.clone();
            let subscription = bus.subscribe_to_signal(
                Some(COMPOSITOR),
                Some(COMPOSITOR_INTERFACE),
                Some(signal),
                Some(COMPOSITOR_PATH),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some((on,)) = signal.parameters.get::<(bool,)>() {
                        heard(on);
                    }
                },
            );
            // Until the shell ends
            std::mem::forget(subscription);
            let answer = bus
                .call_future(
                    Some(COMPOSITOR),
                    COMPOSITOR_PATH,
                    COMPOSITOR_INTERFACE,
                    method,
                    None,
                    None,
                    gio::DBusCallFlags::NONE,
                    -1,
                )
                .await;
            if let Some((on,)) = answer.ok().and_then(|answer| answer.get::<(bool,)>()) {
                set(on);
            }
        }
    });
}

/// The question for sudo, su and the face service, below the menu bar
struct Panel {
    window: gtk::ApplicationWindow,
    content: gtk::Box,
    icon: gtk::Image,
    label: gtk::Label,
    fields: gtk::Box,
    password: gtk::PasswordEntry,
    confirm: gtk::Button,
    /// The service waits here for the password
    link: RefCell<Option<Link>>,
    shakes: Cell<u32>,
}

impl Panel {
    fn new(service: &Rc<Service>, ask: &Ask) -> Self {
        let tr = &service.tr;
        let window = layer_window(&service.app, HUD_NAMESPACE);
        window.set_layer(Layer::Overlay);
        // The middle of the screen is where the terminal waits for the password
        window.set_anchor(Edge::Top, true);
        window.set_resizable(false);
        clip_input_to_child(&window);
        if crate::interface_settings()
            .is_some_and(|settings| settings.string("color-scheme") == "prefer-dark")
        {
            window.add_css_class("dark");
        }
        let panel = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["auth-panel"])
            .build();
        let app = polkit_agent::app_of(&ancestors(ask.pid));
        panel.append(&polkit_agent::requester_icon(app.as_ref(), ""));
        panel.append(&text(
            &app.as_ref()
                .map_or_else(|| tr.get("auth-title"), |(name, _)| name.clone()),
            "auth-title",
        ));
        let mut args = FluentArgs::new();
        args.set(
            "app",
            app.map_or_else(|| tr.get("auth-someone"), |(name, _)| name),
        );
        args.set("user", ask.user.clone());
        let message = match ask.what {
            What::Sudo | What::SudoAlone => "finger-sudo",
            What::Su => "finger-su",
            What::Face | What::Polkit => "finger-face",
        };
        panel.append(&text(&tr.get_with(message, &args), "auth-message"));
        if !ask.command.is_empty() {
            panel.append(&command_view(&ask.command));
        }
        if ask.what == What::SudoAlone {
            panel.append(&text(&tr.get("finger-sudo-more"), "auth-message"));
        }
        let icon = gtk::Image::from_icon_name(ICON);
        icon.set_pixel_size(32);
        icon.add_css_class("finger-icon");
        panel.append(&icon);
        let label = text(&tr.get("finger-touch"), "auth-info");
        panel.append(&label);
        let fields = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .visible(false)
            .css_classes(["auth-fields"])
            .build();
        let password = service_dialog::password_field(&fields, &tr.get("auth-password"), None);
        panel.append(&fields);
        let buttons = gtk::Box::builder()
            .spacing(8)
            .homogeneous(true)
            .css_classes(["auth-buttons"])
            .build();
        let cancel = gtk::Button::with_label(&tr.get("auth-cancel"));
        let weak = Rc::downgrade(service);
        cancel.connect_clicked(move |_| {
            // Not inside the handler of a widget that goes away
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                if let Some(service) = weak.upgrade() {
                    service.cancel();
                }
            });
        });
        buttons.append(&cancel);
        let confirm = gtk::Button::with_label(&tr.get("finger-use-password"));
        let weak = Rc::downgrade(service);
        confirm.connect_clicked(move |_| {
            if let Some(service) = weak.upgrade() {
                service.type_password();
            }
        });
        buttons.append(&confirm);
        panel.append(&buttons);
        window.set_child(Some(&panel));
        window.set_default_widget(Some(&confirm));
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key != gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            cancel.emit_clicked();
            glib::Propagation::Stop
        });
        window.add_controller(keys);
        window.present();
        Self {
            window,
            content: panel,
            icon,
            label,
            fields,
            password,
            confirm,
            link: RefCell::default(),
            shakes: Cell::new(0),
        }
    }

    fn open_field(&self, tr: &Translations) {
        self.tell_what_to_do(tr);
        self.fields.set_visible(true);
        self.confirm.set_label(&tr.get("auth-confirm"));
        self.confirm.add_css_class("suggested-action");
        self.window.set_keyboard_mode(KeyboardMode::Exclusive);
        self.password.grab_focus();
    }

    fn tell_what_to_do(&self, tr: &Translations) {
        self.tell(
            &tr.get(if self.icon.is_visible() {
                "auth-hint-finger"
            } else {
                "finger-blocked"
            }),
            "",
        );
    }

    /// The typed password with the end of the line
    fn take_password(&self) -> Secret {
        let mut password = Secret(Vec::with_capacity(self.password.text().len() + 1));
        password.0.extend(self.password.text().as_bytes());
        password.0.push(b'\n');
        self.password.set_text("");
        password
    }

    fn busy(&self, busy: bool) {
        self.password.set_sensitive(!busy);
        self.confirm.set_sensitive(!busy);
    }

    fn is_busy(&self) -> bool {
        !self.confirm.get_sensitive()
    }

    /// CLASS: error, good or nothing
    fn tell(&self, text: &str, class: &str) {
        self.label.set_text(text);
        for widget in [
            self.label.upcast_ref::<gtk::Widget>(),
            self.icon.upcast_ref(),
        ] {
            widget.remove_css_class("error");
            if !class.is_empty() {
                widget.add_css_class(class);
            }
        }
    }
}

fn text(text: &str, class: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .justify(gtk::Justification::Center)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .max_width_chars(34)
        .css_classes([class])
        .build()
}

/// The whole command. A long one scrolls: what is cut off could be the part that matters
fn command_view(command: &str) -> gtk::ScrolledWindow {
    let label = gtk::Label::builder()
        .label(command)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .max_width_chars(38)
        .build();
    gtk::ScrolledWindow::builder()
        .child(&label)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .overlay_scrolling(false)
        .propagate_natural_height(true)
        .max_content_height(120)
        .css_classes(["finger-command"])
        .build()
}

/// The programs above this one, the nearest first: sudo runs in a shell in a terminal
fn ancestors(pid: u32) -> Vec<std::path::PathBuf> {
    let mut pid = pid;
    let mut programs = Vec::new();
    for _ in 0..ANCESTORS {
        // The program of root cannot be read, but its parent can
        programs.extend(std::fs::read_link(format!("/proc/{pid}/exe")));
        match std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .as_deref()
            .and_then(parent)
        {
            Some(above) if above > 1 => pid = above,
            _ => break,
        }
    }
    programs
}

/// `pid (name) state parent …`. The name can have spaces and brackets
fn parent(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_lines_of_the_service() {
        assert_eq!(event("ok"), Some(Event::Ready));
        assert_eq!(event("busy"), Some(Event::Rival));
        assert_eq!(event("scan 3"), Some(Event::Step(3, Step::Scan)));
        assert_eq!(event("typed 3"), Some(Event::Step(3, Step::Typed)));
        assert_eq!(event("nomatch 3"), Some(Event::Step(3, Step::NoMatch)));
        assert_eq!(event("match 3"), Some(Event::Step(3, Step::Match)));
        assert_eq!(event("end 3"), Some(Event::Step(3, Step::End)));
        let ask = |what, command: &str| {
            Some(Event::Ask(Ask {
                number: 7,
                what,
                user: "ann".into(),
                pid: 42,
                command: command.into(),
            }))
        };
        assert_eq!(
            event("ask 7 sudo ann 42 sudo sh -c 'a  b'"),
            ask(What::Sudo, "sudo sh -c 'a  b'")
        );
        assert_eq!(event("ask 7 polkit ann 42"), ask(What::Polkit, ""));
        assert_eq!(
            event("ask 7 sudo-alone ann 42 sudo id"),
            ask(What::SudoAlone, "sudo id")
        );
        // A purpose that this shell does not know is not shown as another one
        for line in [
            "denied",
            "ask 7 door ann 42",
            "ask x sudo ann 42",
            "scan",
            "",
        ] {
            assert_eq!(event(line), None, "{line}");
        }
    }

    #[test]
    fn only_ok_is_a_right_password() {
        assert_eq!(answer(Some("password")), Answer::Password);
        assert_eq!(answer(Some("ok")), Answer::Right);
        assert_eq!(answer(Some("wrong")), Answer::Wrong);
        assert_eq!(answer(Some("wait 7")), Answer::Wait(Duration::from_secs(7)));
        assert_eq!(answer(Some("busy")), Answer::Wait(BUSY));
        for line in [
            None,
            Some(""),
            Some("wait"),
            Some("wait x"),
            Some("cancelled"),
            Some("denied"),
        ] {
            assert_eq!(answer(line), Answer::Other, "{line:?}");
        }
    }

    #[test]
    fn finds_the_number_in_the_message_of_pam() {
        assert_eq!(
            number_in("Touch the fingerprint reader, or type the password. (finger 12)"),
            Some(12)
        );
        assert_eq!(number_in("Touch it (finger )"), None);
        assert_eq!(number_in("(finger 3) and more"), None);
        assert_eq!(number_in("Password:"), None);
    }

    #[test]
    fn finds_the_parent_of_a_strange_name() {
        assert_eq!(parent("42 (a) b (c) S 17 42 42 0"), Some(17));
        assert_eq!(parent("42 no name"), None);
    }
}
