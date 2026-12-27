// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 메뉴 막대: 자동으로 가리기와 배경(macOS 26과 같은 이름과 순서), 메뉴 막대 오른쪽에 보일
//! 항목(macOS의 메뉴 막대 컨트롤)과 앱이 넣는 메뉴 막대 항목(StatusNotifierItem) 허용.
//! bunt-shell이 같은 설정(org.buntos.shell)을 바로 따른다. "최대화하거나 전체 화면일 때"는
//! macOS의 "데스크탑에서만" 대신 buntOS가 둔 값이다
//!
//! The command and the folder of the agent terminal are settings of the compositor (GetAgentTerminal and
//! SetAgentTerminal, comp/src/agent_terminal.rs)

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use gtk4::{self as gtk, glib, prelude::*};

use super::{Context, bind_choice, bind_switch, shell_settings};
use crate::{
    dbus::{self, Debounce, Remote},
    widgets::{self, BadgeSize, Tint, badge},
};

const COMPOSITOR: &str = "org.buntos.Compositor";
const COMPOSITOR_PATH: &str = "/org/buntos/Compositor";
const COMPOSITOR_INTERFACE: &str = "org.buntos.Compositor1";
/// After the last letter, so that not every letter is written to the disk
const APPLY_DELAY: Duration = Duration::from_millis(500);

/// 드롭다운 항목 순서대로의 menu-bar-autohide 값 (macOS와 같은 순서)
const AUTOHIDE: [&str; 4] = ["always", "maximized", "fullscreen", "never"];
const AUTOHIDE_LABELS: [&str; 4] = [
    "autohide-always",
    "autohide-maximized",
    "autohide-fullscreen",
    "autohide-never",
];

/// The values of the menu-bar-swipe keys in the order of the menu (shell/src/bar_swipe.rs)
const SWIPE: [&str; 4] = [
    "notification-center",
    "control-center",
    "agent-terminal",
    "off",
];
const SWIPE_LABELS: [&str; 4] = [
    "menu-bar-swipe-notification-center",
    "menu-bar-swipe-control-center",
    "menu-bar-swipe-agent-terminal",
    "menu-bar-swipe-off",
];

/// (설정 키, 아이콘, 배지 색, 이름 메시지 ID)
const CONTROLS: [(&str, &str, Tint, &str); 5] = [
    (
        "show-wifi",
        "network-wireless-symbolic",
        Tint::Blue,
        "page-wifi",
    ),
    (
        "show-bluetooth",
        "bluetooth-active-symbolic",
        Tint::Blue,
        "page-bluetooth",
    ),
    (
        "show-sound",
        "audio-volume-high-symbolic",
        Tint::Pink,
        "menu-bar-sound",
    ),
    (
        "show-battery",
        "battery-full-symbolic",
        Tint::Green,
        "page-battery",
    ),
    (
        "show-input-source",
        "input-keyboard-symbolic",
        Tint::Gray,
        "menu-bar-input-source",
    ),
];

pub fn build(context: &Rc<Context>) -> gtk::Widget {
    let tr = &context.tr;
    let (scroller, column) = widgets::page();
    let Some(settings) = shell_settings() else {
        column.append(&widgets::placeholder(
            "open-menu-symbolic",
            Tint::Gray,
            &tr.get("menu-bar-unavailable-title"),
            &tr.get("menu-bar-unavailable-description"),
        ));
        return scroller.upcast();
    };

    let hero = widgets::group(&column, None, None);
    hero.append(&widgets::hero_row(
        &badge("open-menu-symbolic", Tint::Graphite, BadgeSize::Medium),
        &tr.get("page-menu-bar"),
        &tr.get("menu-bar-description"),
        None,
    ));

    let behavior = widgets::group(
        &column,
        None,
        Some(&tr.get("menu-bar-autohide-description")),
    );
    let labels = AUTOHIDE_LABELS.map(|id| tr.get(id));
    let autohide = gtk::DropDown::from_strings(&labels.each_ref().map(String::as_str));
    autohide.set_valign(gtk::Align::Center);
    bind_choice(&settings, "menu-bar-autohide", &autohide, &AUTOHIDE);
    behavior.append(&widgets::row(&tr.get("menu-bar-autohide"), &autohide));
    let (row, background) = widgets::switch_row(&tr.get("menu-bar-background"), None);
    bind_switch(&settings, "menu-bar-background", &background);
    behavior.append(&row);

    let swipe = widgets::group(
        &column,
        Some(&tr.get("menu-bar-swipe")),
        Some(&tr.get("menu-bar-swipe-description")),
    );
    // The keys and their Fluent messages have the same names
    for key in ["menu-bar-swipe-middle", "menu-bar-swipe-right"] {
        let labels = SWIPE_LABELS.map(|id| tr.get(id));
        let panel = gtk::DropDown::from_strings(&labels.each_ref().map(String::as_str));
        panel.set_valign(gtk::Align::Center);
        bind_choice(&settings, key, &panel, &SWIPE);
        swipe.append(&widgets::row(&tr.get(key), &panel));
    }

    agent_terminal(context, &scroller, &column);

    let controls = widgets::group(
        &column,
        Some(&tr.get("menu-bar-controls")),
        Some(&tr.get("menu-bar-controls-description")),
    );
    for (key, icon, tint, title) in CONTROLS {
        let leading = badge(icon, tint, BadgeSize::Small);
        let switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
        let (row, accessories) =
            widgets::rich_row(Some(leading.upcast_ref()), &tr.get(title), None);
        accessories.append(&switch);
        bind_switch(&settings, key, &switch);
        controls.append(&row);
        if key == "show-battery" {
            // 배터리 아래에 남은 양 보기를 들여 놓는다
            let (row, percentage) = widgets::switch_row(&tr.get("battery-show-percentage"), None);
            row.add_css_class("indented-row");
            bind_switch(&settings, "show-battery-percentage", &percentage);
            switch
                .bind_property("active", &percentage, "sensitive")
                .sync_create()
                .build();
            controls.append(&row);
        }
    }

    let apps = widgets::group(
        &column,
        Some(&tr.get("menu-bar-apps")),
        Some(&tr.get("menu-bar-apps-description")),
    );
    let (row, switch) = widgets::switch_row(&tr.get("menu-bar-allow-apps"), None);
    bind_switch(&settings, "show-status-items", &switch);
    apps.append(&row);
    scroller.upcast()
}

/// The group "Agent Terminal"
struct AgentTerminal {
    context: Rc<Context>,
    compositor: RefCell<Option<Remote>>,
    command: gtk::Entry,
    folder: gtk::Entry,
    /// While the values of the compositor go into the entries, they are not sent back
    loading: Cell<bool>,
    debounce: Debounce,
}

fn agent_terminal(context: &Rc<Context>, page: &gtk::ScrolledWindow, column: &gtk::Box) {
    let tr = &context.tr;
    let group = widgets::group(
        column,
        Some(&tr.get("agent-terminal")),
        Some(&tr.get("agent-terminal-description")),
    );
    let entry = |title: &str| {
        let entry = gtk::Entry::builder()
            .width_chars(24)
            .valign(gtk::Align::Center)
            // The compositor may be older than this program
            .sensitive(false)
            .build();
        group.append(&widgets::row(&tr.get(title), &entry));
        entry
    };
    let terminal = Rc::new(AgentTerminal {
        context: context.clone(),
        compositor: RefCell::new(None),
        command: entry("agent-terminal-command"),
        folder: entry("agent-terminal-folder"),
        loading: Cell::new(false),
        debounce: Debounce::default(),
    });
    for entry in [&terminal.command, &terminal.folder] {
        let weak = Rc::downgrade(&terminal);
        entry.connect_changed(move |_| {
            if let Some(terminal) = weak.upgrade() {
                terminal.schedule_apply();
            }
        });
    }
    let weak = Rc::downgrade(&terminal);
    widgets::while_mapped(
        page,
        move || {
            if let Some(terminal) = weak.upgrade() {
                glib::spawn_future_local(async move { terminal.refresh().await });
            }
        },
        || {},
    );
    widgets::keep_alive(page, terminal);
}

impl AgentTerminal {
    async fn refresh(&self) {
        let Ok(bus) = dbus::session().await else {
            return;
        };
        let compositor = Remote::new(&bus, COMPOSITOR, COMPOSITOR_PATH);
        let reply = compositor
            .call(COMPOSITOR_INTERFACE, "GetAgentTerminal", None)
            .await;
        let values = reply.ok().and_then(|reply| reply.get::<(String, String)>());
        for entry in [&self.command, &self.folder] {
            entry.set_sensitive(values.is_some());
        }
        let Some((command, folder)) = values else {
            return;
        };
        self.compositor.replace(Some(compositor));
        self.loading.set(true);
        self.command.set_text(&command);
        self.folder.set_text(&folder);
        self.loading.set(false);
    }

    fn schedule_apply(self: &Rc<Self>) {
        if self.loading.get() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.debounce.run(APPLY_DELAY, move || {
            let Some(terminal) = weak.upgrade() else {
                return;
            };
            let Some(compositor) = terminal.compositor.borrow().clone() else {
                return;
            };
            let (command, folder) = (terminal.command.text(), terminal.folder.text());
            let args = (command.as_str(), folder.as_str()).to_variant();
            glib::spawn_future_local(async move {
                if let Err(err) = compositor
                    .call(COMPOSITOR_INTERFACE, "SetAgentTerminal", Some(args))
                    .await
                {
                    terminal
                        .context
                        .notify_error("agent-terminal-error", dbus::message(&err));
                }
            });
        });
    }
}
