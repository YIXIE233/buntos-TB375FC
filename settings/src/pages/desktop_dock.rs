// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 데스크탑 및 Dock (macOS 26과 같은 순서): Dock 크기, 투명도, 최소화된 윈도우 애니메이션,
//! 자동으로 Dock 가리기, 실행 중 표시, 데스크탑의 항목 보기, 기본 웹 브라우저. bunt-shell이 같은 설정(org.buntos.shell)을
//! 바로 따른다(최소화 효과는 셸이 컴포지터에 알린다). 투명도는 macOS에 없고 buntOS에서 더했다.
//! 자동으로 Dock 가리기는 macOS의 켜고 끄는 "자동으로 Dock 가리기와 보기" 대신 숨는 때를 고른다.
//! 기본 웹 브라우저는 기본 앱 페이지와 같은 값이다
//!
//! "Workspaces": how many there are (the compositor, GetWorkspaces and SetWorkspaceCount), and how the menu bar shows them
//! (org.buntos.shell)
//!
//! "Windows": whether a window goes to an edge of the screen that it is dragged to (the compositor, GetDragToEdges and
//! SetDragToEdges)

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gtk4::{self as gtk, gio, glib, prelude::*};

use super::{
    Context, Page, bind_choice, bind_scale, bind_switch, default_apps, has_key, shell_settings,
};
use crate::{
    dbus::{self, Remote},
    widgets::{self, BadgeSize, Tint, badge},
};

const COMPOSITOR: &str = "org.buntos.Compositor";
const COMPOSITOR_PATH: &str = "/org/buntos/Compositor";
const COMPOSITOR_INTERFACE: &str = "org.buntos.Compositor1";

/// 셸이 설치하는 아이콘 (shell/data/icons)
const ICON: &str = "org.buntos.Dock-symbolic";
/// 드롭다운 항목 순서대로의 dock-autohide 값 (항상, 전체 화면일 때, 안 함). Dock의 "전체 화면일
/// 때"는 확대 단추로 최대화한 창도 화면을 채운 것으로 보므로 maximized다
const AUTOHIDE: [&str; 3] = ["always", "maximized", "never"];
const AUTOHIDE_LABELS: [&str; 3] = [
    "autohide-always",
    "desktop-dock-autohide-fullscreen",
    "autohide-never",
];
/// dock-icon-size의 범위 (셸 스키마)
const SIZE_RANGE: (f64, f64) = (32.0, 96.0);
/// 드롭다운 항목 순서대로의 minimize-effect 값 (지니 효과, 크기 조절 효과. macOS의 차례)
const MINIMIZE_EFFECTS: [&str; 2] = ["genie", "scale"];
const MINIMIZE_LABELS: [&str; 2] = ["desktop-dock-minimize-genie", "desktop-dock-minimize-scale"];
/// The numbers of workspaces in the order of the menu (FEWEST and MOST in comp/src/workspaces.rs)
const WORKSPACE_COUNTS: [u32; 3] = [1, 2, 3];
/// The values of menu-bar-workspaces in the order of the menu (shell/src/workspaces.rs)
const WORKSPACES_IN_BAR: [&str; 2] = ["dots", "numbers"];
const WORKSPACES_IN_BAR_LABELS: [&str; 2] = [
    "workspaces-in-menu-bar-dots",
    "workspaces-in-menu-bar-numbers",
];

pub fn build(context: &Rc<Context>) -> gtk::Widget {
    let tr = &context.tr;
    let (scroller, column) = widgets::page();
    let hero = widgets::group(&column, None, None);
    hero.append(&widgets::hero_row(
        &badge(ICON, Tint::Graphite, BadgeSize::Medium),
        &tr.get("page-desktop-dock"),
        &tr.get("desktop-dock-description"),
        None,
    ));

    match shell_settings() {
        Some(settings) => {
            let dock = widgets::group(
                &column,
                Some(&tr.get("desktop-dock-dock")),
                Some(&tr.get("desktop-dock-autohide-description")),
            );
            let size = slider(SIZE_RANGE, 1.0);
            size.set_round_digits(0);
            bind_scale(&settings, "dock-icon-size", &size);
            dock.append(&widgets::slider_row(
                &tr.get("desktop-dock-size"),
                &size,
                &tr.get("desktop-dock-small"),
                &tr.get("desktop-dock-large"),
            ));
            let transparency = slider((0.0, 1.0), 0.05);
            bind_scale(&settings, "dock-transparency", &transparency);
            dock.append(&widgets::slider_row(
                &tr.get("desktop-dock-transparency"),
                &transparency,
                &tr.get("desktop-dock-opaque"),
                &tr.get("desktop-dock-clear"),
            ));
            let labels = MINIMIZE_LABELS.map(|id| tr.get(id));
            let effect = gtk::DropDown::from_strings(&labels.each_ref().map(String::as_str));
            effect.set_valign(gtk::Align::Center);
            bind_choice(&settings, "minimize-effect", &effect, &MINIMIZE_EFFECTS);
            dock.append(&widgets::row(
                &tr.get("desktop-dock-minimize-effect"),
                &effect,
            ));
            let labels = AUTOHIDE_LABELS.map(|id| tr.get(id));
            let autohide = gtk::DropDown::from_strings(&labels.each_ref().map(String::as_str));
            autohide.set_valign(gtk::Align::Center);
            bind_choice(&settings, "dock-autohide", &autohide, &AUTOHIDE);
            dock.append(&widgets::row(&tr.get("desktop-dock-autohide"), &autohide));
            let (row, indicators) = widgets::switch_row(&tr.get("desktop-dock-indicators"), None);
            bind_switch(&settings, "dock-show-indicators", &indicators);
            dock.append(&row);

            // macOS의 "데스크탑 및 스테이지 매니저" 묶음의 항목 보기(☑ 데스크탑에서). 스테이지 매니저는 없다
            let desktop = widgets::group(&column, Some(&tr.get("desktop-dock-desktop")), None);
            let on_desktop = gtk::CheckButton::with_label(&tr.get("desktop-dock-on-desktop"));
            on_desktop.set_valign(gtk::Align::Center);
            if has_key(&settings, "desktop-show-items") {
                settings
                    .bind("desktop-show-items", &on_desktop, "active")
                    .build();
            } else {
                on_desktop.set_sensitive(false);
            }
            desktop.append(&widgets::row(
                &tr.get("desktop-dock-show-items"),
                &on_desktop,
            ));

            workspaces(context, &scroller, &column, &settings);
        }
        None => column.append(&widgets::placeholder(
            ICON,
            Tint::Gray,
            &tr.get("desktop-dock-unavailable-title"),
            &tr.get("menu-bar-unavailable-description"),
        )),
    }

    drag_to_edges(context, &scroller, &column);

    // macOS처럼 기본 웹 브라우저를 여기에 두고, 나머지 종류는 기본 앱 페이지로 보낸다
    if let Some(row) =
        default_apps::category_row(context, &default_apps::DEFAULT_WEB_BROWSER, false)
    {
        let browser = widgets::group(&column, None, None);
        browser.append(&row);
        let footer = widgets::footer(&column);
        let more = gtk::Button::with_label(&tr.get("desktop-dock-default-apps"));
        let page = context.clone();
        more.connect_clicked(move |_| page.open(Page::DefaultApps));
        footer.append(&more);
    }
    scroller.upcast()
}

/// The menu with the number of workspaces
struct WorkspaceCount {
    context: Rc<Context>,
    compositor: RefCell<Option<Remote>>,
    menu: gtk::DropDown,
    /// The rows about the menu bar: grey while there is only one
    in_menu_bar: [gtk::ListBoxRow; 2],
    /// While the number of the compositor goes into the menu, it is not sent back
    loading: Cell<bool>,
}

/// The group "Workspaces"
fn workspaces(
    context: &Rc<Context>,
    page: &gtk::ScrolledWindow,
    column: &gtk::Box,
    settings: &gio::Settings,
) {
    let tr = &context.tr;
    let group = widgets::group(
        column,
        Some(&tr.get("workspaces")),
        Some(&tr.get("workspaces-description")),
    );
    let labels = WORKSPACE_COUNTS.map(|count| count.to_string());
    let menu = gtk::DropDown::from_strings(&labels.each_ref().map(String::as_str));
    menu.set_valign(gtk::Align::Center);
    // The compositor may be older than this program
    menu.set_sensitive(false);
    group.append(&widgets::row(&tr.get("workspaces-number"), &menu));

    let labels = WORKSPACES_IN_BAR_LABELS.map(|id| tr.get(id));
    let look = gtk::DropDown::from_strings(&labels.each_ref().map(String::as_str));
    look.set_valign(gtk::Align::Center);
    bind_choice(settings, "menu-bar-workspaces", &look, &WORKSPACES_IN_BAR);
    let look = widgets::row(&tr.get("workspaces-in-menu-bar"), &look);
    let (always, switch) = widgets::switch_row(
        &tr.get("workspaces-always"),
        Some(&tr.get("workspaces-always-description")),
    );
    bind_switch(settings, "menu-bar-workspaces-always", &switch);
    for row in [&look, &always] {
        row.set_sensitive(false);
        group.append(row);
    }

    let count = Rc::new(WorkspaceCount {
        context: context.clone(),
        compositor: RefCell::new(None),
        menu: menu.clone(),
        in_menu_bar: [look, always],
        loading: Cell::new(false),
    });
    let weak = Rc::downgrade(&count);
    menu.connect_selected_notify(move |_| {
        if let Some(count) = weak.upgrade() {
            count.show_in_menu_bar(count.menu.selected() > 0);
            count.apply();
        }
    });
    let weak = Rc::downgrade(&count);
    widgets::while_mapped(
        page,
        move || {
            if let Some(count) = weak.upgrade() {
                glib::spawn_future_local(async move { count.refresh().await });
            }
        },
        || {},
    );
    widgets::keep_alive(page, count);
}

impl WorkspaceCount {
    fn show_in_menu_bar(&self, more_than_one: bool) {
        for row in &self.in_menu_bar {
            row.set_sensitive(more_than_one);
        }
    }

    async fn refresh(&self) {
        let Ok(bus) = dbus::session().await else {
            return;
        };
        let compositor = Remote::new(&bus, COMPOSITOR, COMPOSITOR_PATH);
        let reply = compositor
            .call(COMPOSITOR_INTERFACE, "GetWorkspaces", None)
            .await;
        let index = reply
            .ok()
            .and_then(|reply| reply.get::<(u32, u32)>())
            .and_then(|(count, _)| WORKSPACE_COUNTS.iter().position(|known| *known == count));
        self.menu.set_sensitive(index.is_some());
        let Some(index) = index else {
            return;
        };
        self.compositor.replace(Some(compositor));
        self.loading.set(true);
        self.menu.set_selected(index as u32);
        self.show_in_menu_bar(index > 0);
        self.loading.set(false);
    }

    fn apply(self: &Rc<Self>) {
        if self.loading.get() {
            return;
        }
        let Some(compositor) = self.compositor.borrow().clone() else {
            return;
        };
        let Some(count) = WORKSPACE_COUNTS.get(self.menu.selected() as usize) else {
            return;
        };
        let (args, this) = ((*count,).to_variant(), self.clone());
        glib::spawn_future_local(async move {
            if let Err(err) = compositor
                .call(COMPOSITOR_INTERFACE, "SetWorkspaceCount", Some(args))
                .await
            {
                this.context
                    .notify_error("workspaces-error", dbus::message(&err));
            }
        });
    }
}

/// The switch for windows that are dragged to an edge of the screen
struct DragToEdges {
    context: Rc<Context>,
    compositor: RefCell<Option<Remote>>,
    switch: gtk::Switch,
    /// While the state of the compositor goes into the switch, it is not sent back
    loading: Cell<bool>,
}

/// The group "Windows"
fn drag_to_edges(context: &Rc<Context>, page: &gtk::ScrolledWindow, column: &gtk::Box) {
    let tr = &context.tr;
    let group = widgets::group(column, Some(&tr.get("desktop-dock-windows")), None);
    let (row, switch) = widgets::switch_row(
        &tr.get("desktop-dock-drag-to-edges"),
        Some(&tr.get("desktop-dock-drag-to-edges-description")),
    );
    // The compositor may be older than this program
    switch.set_sensitive(false);
    group.append(&row);

    let edges = Rc::new(DragToEdges {
        context: context.clone(),
        compositor: RefCell::new(None),
        switch: switch.clone(),
        loading: Cell::new(false),
    });
    let weak = Rc::downgrade(&edges);
    switch.connect_active_notify(move |_| {
        if let Some(edges) = weak.upgrade() {
            edges.apply();
        }
    });
    let weak = Rc::downgrade(&edges);
    widgets::while_mapped(
        page,
        move || {
            if let Some(edges) = weak.upgrade() {
                glib::spawn_future_local(async move { edges.refresh().await });
            }
        },
        || {},
    );
    widgets::keep_alive(page, edges);
}

impl DragToEdges {
    async fn refresh(&self) {
        let Ok(bus) = dbus::session().await else {
            return;
        };
        let compositor = Remote::new(&bus, COMPOSITOR, COMPOSITOR_PATH);
        let on = compositor
            .call(COMPOSITOR_INTERFACE, "GetDragToEdges", None)
            .await
            .ok()
            .and_then(|reply| reply.get::<(bool,)>());
        self.switch.set_sensitive(on.is_some());
        let Some((on,)) = on else {
            return;
        };
        self.compositor.replace(Some(compositor));
        self.loading.set(true);
        self.switch.set_active(on);
        self.loading.set(false);
    }

    fn apply(self: &Rc<Self>) {
        if self.loading.get() {
            return;
        }
        let Some(compositor) = self.compositor.borrow().clone() else {
            return;
        };
        let (args, this) = ((self.switch.is_active(),).to_variant(), self.clone());
        glib::spawn_future_local(async move {
            if let Err(err) = compositor
                .call(COMPOSITOR_INTERFACE, "SetDragToEdges", Some(args))
                .await
            {
                this.context
                    .notify_error("desktop-dock-drag-to-edges-error", dbus::message(&err));
                // The switch shows the state of the compositor again
                this.refresh().await;
            }
        });
    }
}

/// 너비는 widgets::slider_row가 정한다
fn slider((low, high): (f64, f64), step: f64) -> gtk::Scale {
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, low, high, step);
    scale.set_draw_value(false);
    scale
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 드롭다운이 고르는 값이 셸 스키마의 선택지에 있다 (없으면 GSettings가 값을 받지 않는다)
    #[test]
    fn choices_match_the_shell_schema() {
        let schema = include_str!("../../../shell/data/org.buntos.shell.gschema.xml");
        for (key, values) in [
            ("dock-autohide", &AUTOHIDE[..]),
            ("minimize-effect", &MINIMIZE_EFFECTS[..]),
            ("menu-bar-workspaces", &WORKSPACES_IN_BAR[..]),
        ] {
            let start = schema
                .find(&format!("<key name=\"{key}\""))
                .unwrap_or_else(|| panic!("{key} is not in the schema"));
            let end = start + schema[start..].find("</key>").unwrap();
            for value in values {
                assert!(
                    schema[start..end].contains(&format!("<choice value=\"{value}\"/>")),
                    "{key}: {value}"
                );
            }
        }
        assert_eq!(MINIMIZE_EFFECTS.len(), MINIMIZE_LABELS.len());
        assert_eq!(AUTOHIDE.len(), AUTOHIDE_LABELS.len());
    }

    #[test]
    fn the_menu_has_every_number_of_workspaces() {
        let source = include_str!("../../../comp/src/workspaces.rs");
        let (fewest, most) = (WORKSPACE_COUNTS[0], WORKSPACE_COUNTS[2]);
        assert!(source.contains(&format!("pub const FEWEST: u32 = {fewest};")));
        assert!(source.contains(&format!("pub const MOST: u32 = {most};")));
        assert_eq!(most - fewest + 1, WORKSPACE_COUNTS.len() as u32);
    }
}
