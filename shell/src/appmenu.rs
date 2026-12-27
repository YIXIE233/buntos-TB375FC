// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 메뉴바의 앱 메뉴: 앞에 있는 앱의 이름과 파일·창·도움말 메뉴.
//! GNOME 앱 같은 GApplication은 창 안의 메뉴를 밖으로 내보내지 않지만, 동작(정보, 설정, 새 창,
//! 종료, 도움말)은 D-Bus로 내보낸다. 그 동작으로 메뉴를 만들고, 창 조작은 창 목록 프로토콜로 한다.
//!
//! An app that exports its whole menu (Chromium, Helium, Electron apps: menu_registrar.rs) gets that menu here. The menu
//! with the name of the app stays the one of the shell, and the items for windows are added to its Window menu.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use bunt_i18n::{FluentArgs, Translations};
use gtk4::{self as gtk, gio, prelude::*};

use crate::{
    dbus_menu::{DbusMenu, TopMenu},
    menu_registrar::{MenuAddress, MenuRegistrar},
    toplevels::{Toplevel, Toplevels},
    workspaces::{self, Workspaces},
};

/// 메뉴 모델이 앱의 원격 동작과 셸의 창 동작을 가리킬 때 쓰는 이름 앞부분
const APP_ACTIONS: &str = "focused";
const WINDOW_ACTIONS: &str = "toplevel";
/// The items of the menu that the app exports
const EXPORTED_ACTIONS: &str = "exported";

struct AppMenuState {
    tr: Rc<Translations>,
    toplevels: Toplevels,
    menubar: gtk::PopoverMenuBar,
    app_id: RefCell<Option<String>>,
    remote: RefCell<Option<gio::DBusActionGroup>>,
    /// The number of workspaces in the menu. 0 if there is only one
    offered: Cell<u32>,
    /// 지금 메뉴를 만든 창의 (앱 ID, 전체 화면). 창 제목처럼 메뉴에 없는 것만 바뀌면 다시 만들지
    /// 않는다. 메뉴 막대를 다시 만드는 일은 느려서 자동 가리기 같은 다른 처리를 늦춘다
    /// The menu that the app exports for the window counts too
    built: RefCell<Option<Shown>>,
    menus: MenuRegistrar,
    /// The exported menus of all windows that were in front. They stay while their window does, so that the menu is
    /// there at once when the window comes back to the front
    exported: RefCell<Vec<(MenuAddress, DbusMenu)>>,
}

/// 메뉴에 드러나는 창의 상태
#[derive(PartialEq, Eq)]
struct Shown {
    app_id: String,
    fullscreen: bool,
    menu: Option<MenuAddress>,
}

pub fn build(
    tr: &Rc<Translations>,
    toplevels: &Toplevels,
    workspaces: &Workspaces,
    menus: &MenuRegistrar,
) -> gtk::PopoverMenuBar {
    let menubar = gtk::PopoverMenuBar::from_model(None::<&gio::MenuModel>);
    menubar.add_css_class("app-menus");
    menubar.insert_action_group(WINDOW_ACTIONS, Some(&window_actions(toplevels, workspaces)));

    let state = Rc::new(AppMenuState {
        tr: tr.clone(),
        toplevels: toplevels.clone(),
        menubar: menubar.clone(),
        app_id: RefCell::new(None),
        remote: RefCell::new(None),
        offered: Cell::new(0),
        built: RefCell::new(None),
        menus: menus.clone(),
        exported: RefCell::default(),
    });
    let weak = Rc::downgrade(&state);
    workspaces.subscribe(move |workspaces| {
        let count = workspaces.visible().map_or(0, |(count, _)| count);
        if let Some(state) = weak.upgrade()
            && state.offered.replace(count) != count
        {
            rebuild(&state, state.toplevels.active());
        }
    });
    let weak = Rc::downgrade(&state);
    menus.subscribe(move |_| {
        if let Some(state) = weak.upgrade() {
            update(&state, state.toplevels.active());
        }
    });
    toplevels.subscribe(move |toplevels| update(&state, toplevels.active()));
    menubar
}

/// 앞에 있는 창을 다루는 동작
fn window_actions(toplevels: &Toplevels, workspaces: &Workspaces) -> gio::SimpleActionGroup {
    let group = gio::SimpleActionGroup::new();
    let add = |name: &str, run: fn(&Toplevels, &Toplevel)| {
        let action = gio::SimpleAction::new(name, None);
        let toplevels = toplevels.clone();
        action.connect_activate(move |_, _| {
            if let Some(active) = toplevels.active() {
                run(&toplevels, &active);
            }
        });
        group.add_action(&action);
    };
    add("close", |toplevels, active| toplevels.close(active));
    add("quit-app", |toplevels, active| {
        toplevels.close_app(&active.app_id)
    });
    add("zoom", |toplevels, active| {
        toplevels.set_maximized(active, !active.maximized)
    });
    add("fullscreen", |toplevels, active| {
        toplevels.set_fullscreen(active, !active.fullscreen)
    });
    for number in 1..=workspaces::MOST {
        let action = gio::SimpleAction::new(&workspace_action(number), None);
        let target = workspaces.clone();
        action.connect_activate(move |_, _| target.move_window(number));
        // The window is on the workspace that is shown: that item is grey
        let weak = action.downgrade();
        workspaces.subscribe(move |workspaces| {
            if let Some(action) = weak.upgrade() {
                action.set_enabled(
                    workspaces
                        .visible()
                        .is_some_and(|(_, current)| current != number),
                );
            }
        });
        group.add_action(&action);
    }
    group
}

fn workspace_action(number: u32) -> String {
    format!("move-to-workspace-{number}")
}

fn update(state: &Rc<AppMenuState>, active: Option<Toplevel>) {
    let app_id = active.as_ref().map(|toplevel| toplevel.app_id.clone());
    if *state.app_id.borrow() != app_id {
        let remote = app_id.as_deref().and_then(remote_actions);
        state
            .menubar
            .insert_action_group(APP_ACTIONS, remote.as_ref());
        if let Some(remote) = &remote {
            // 원격 동작 목록은 나중에 도착하므로 도착할 때마다 메뉴를 다시 만든다
            let weak = Rc::downgrade(state);
            let rebuild = move || {
                if let Some(state) = weak.upgrade() {
                    rebuild(&state, state.toplevels.active());
                }
            };
            let added = rebuild.clone();
            remote.connect_action_added(None, move |_, _| added());
            remote.connect_action_removed(None, move |_, _| rebuild());
            remote.list_actions();
        }
        *state.app_id.borrow_mut() = app_id;
        *state.remote.borrow_mut() = remote;
    }
    let shown = shown_in_menu(state, active.as_ref());
    if *state.built.borrow() != shown {
        follow_exported(state, shown.and_then(|shown| shown.menu));
        rebuild(state, active);
    }
}

fn shown_in_menu(state: &AppMenuState, active: Option<&Toplevel>) -> Option<Shown> {
    active.map(|active| Shown {
        app_id: active.app_id.clone(),
        fullscreen: active.fullscreen,
        menu: state.menus.menu_of(&state.toplevels, active),
    })
}

/// Reads the menu at `address`, if it is not known yet, and lets go of the menus of closed windows
fn follow_exported(state: &Rc<AppMenuState>, address: Option<MenuAddress>) {
    let used: Vec<MenuAddress> = state
        .toplevels
        .list()
        .iter()
        .filter_map(|window| state.menus.menu_of(&state.toplevels, window))
        .collect();
    state
        .exported
        .borrow_mut()
        .retain(|(address, _)| used.contains(address));
    let Some(address) = address else {
        state
            .menubar
            .insert_action_group(EXPORTED_ACTIONS, None::<&gio::ActionGroup>);
        return;
    };
    let known = exported_menu(state, &address);
    let menu = known.or_else(|| {
        let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
        let menu = DbusMenu::new(
            &connection,
            &address.service,
            &address.path,
            EXPORTED_ACTIONS,
        );
        // The menu comes later. Until then the simple menu of the shell is there
        let (weak, changed) = (Rc::downgrade(state), address.clone());
        menu.on_change(move || {
            if let Some(state) = weak.upgrade() {
                let active = state.toplevels.active();
                let shown = shown_in_menu(&state, active.as_ref());
                if shown.and_then(|shown| shown.menu).as_ref() == Some(&changed) {
                    rebuild(&state, active);
                }
            }
        });
        state.exported.borrow_mut().push((address, menu.clone()));
        Some(menu)
    });
    state
        .menubar
        .insert_action_group(EXPORTED_ACTIONS, menu.as_ref().map(DbusMenu::actions));
}

fn exported_menu(state: &AppMenuState, address: &MenuAddress) -> Option<DbusMenu> {
    let exported = state.exported.borrow();
    let (_, menu) = exported.iter().find(|(known, _)| known == address)?;
    Some(menu.clone())
}

/// GApplication은 앱 ID를 버스 이름으로 쓰고, 동작을 앱 ID에서 만든 경로에 내보낸다
fn remote_actions(app_id: &str) -> Option<gio::DBusActionGroup> {
    if !gio::Application::id_is_valid(app_id) {
        return None;
    }
    let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
    Some(gio::DBusActionGroup::get(
        &connection,
        Some(app_id),
        &object_path(app_id),
    ))
}

/// g_application_get_dbus_object_path와 같은 변환: 점은 /로, -는 _로
fn object_path(app_id: &str) -> String {
    format!("/{}", app_id.replace('.', "/").replace('-', "_"))
}

/// .desktop 파일의 (지역화된) 이름. 없으면 앱 ID를 쓴다
pub fn app_name(app_id: &str) -> String {
    crate::apps::name(app_id)
}

fn rebuild(state: &AppMenuState, active: Option<Toplevel>) {
    let shown = shown_in_menu(state, active.as_ref());
    let exported = shown
        .as_ref()
        .and_then(|shown| exported_menu(state, shown.menu.as_ref()?));
    *state.built.borrow_mut() = shown;
    let menus = exported
        .as_ref()
        .map(DbusMenu::top_menus)
        .unwrap_or_default();
    let model = active.map(|active| {
        let remote = state.remote.borrow();
        let has = |action: &str| remote.as_ref().is_some_and(|r| r.has_action(action));
        menu_model(
            &state.tr,
            active.fullscreen,
            &app_name(&active.app_id),
            state.offered.get(),
            &has,
            &menus,
        )
    });
    state.menubar.set_menu_model(model.as_ref());
    // 펼친 메뉴의 항목도 로고 메뉴처럼 이름 없이 나왔다(GTK 4.24의 GtkModelButton). 막대는 모델을 바꿀 때마다
    // 메뉴를 새로 만든다
    crate::menu_names::follow_bar(&state.menubar);
    if let Some(exported) = exported {
        tell_openings(&state.menubar, &exported, &menus);
    }
}

/// The app hears when a menu opens: it brings the items up to date then (Electron)
fn tell_openings(menubar: &gtk::PopoverMenuBar, exported: &DbusMenu, menus: &[TopMenu]) {
    crate::menu_names::for_each_descendant(menubar.upcast_ref(), &mut |widget| {
        let Some(popover) = widget.downcast_ref::<gtk::PopoverMenu>() else {
            return;
        };
        let Some(shown) = popover.menu_model() else {
            return;
        };
        // The Window menu has the one of the app as its first section
        let inside = (shown.n_items() > 0)
            .then(|| shown.item_link(0, gio::MENU_LINK_SECTION))
            .flatten();
        let top = menus.iter().find(|top| {
            let model: &gio::MenuModel = top.model.upcast_ref();
            *model == shown || inside.as_ref() == Some(model)
        });
        if let Some(top) = top {
            let (exported, model) = (exported.clone(), top.model.clone());
            popover.connect_map(move |_| exported.top_menu_about_to_show(&model));
        }
    });
}

fn menu_model(
    tr: &Translations,
    is_fullscreen: bool,
    name: &str,
    workspaces: u32,
    has: &dyn Fn(&str) -> bool,
    exported: &[TopMenu],
) -> gio::Menu {
    let mut args = FluentArgs::new();
    args.set("app", name);
    let item = |label: String, action: &str| gio::MenuItem::new(Some(&label), Some(action));
    let section = |items: &[gio::MenuItem]| {
        let section = gio::Menu::new();
        items.iter().for_each(|item| section.append_item(item));
        section
    };
    let menubar = gio::Menu::new();

    let app = gio::Menu::new();
    if has("about") {
        app.append_section(
            None,
            &section(&[item(tr.get_with("app-menu-about", &args), "focused.about")]),
        );
    }
    if has("preferences") {
        app.append_section(
            None,
            &section(&[item(tr.get("app-menu-preferences"), "focused.preferences")]),
        );
    }
    // 종료 동작을 내보내지 않는 앱은 창을 모두 닫아 끝낸다
    let quit = if has("quit") {
        "focused.quit"
    } else {
        "toplevel.quit-app"
    };
    app.append_section(
        None,
        &section(&[item(tr.get_with("app-menu-quit", &args), quit)]),
    );
    menubar.append_submenu(Some(name), &app);

    let file = gio::Menu::new();
    if has("new-window") {
        file.append_item(&item(tr.get("app-menu-new-window"), "focused.new-window"));
    }
    file.append_item(&item(tr.get("app-menu-close"), "toplevel.close"));
    // The label is in the language of the app, which can be another one than that of the shell
    let is = |top: &TopMenu, key: &str, english: &str| {
        top.label == english || top.label == tr.get(key).as_str()
    };
    if !exported.iter().any(|top| is(top, "app-menu-file", "File")) {
        menubar.append_submenu(Some(&tr.get("app-menu-file")), &file);
    }

    let window = gio::Menu::new();
    window.append_item(&item(tr.get("app-menu-zoom"), "toplevel.zoom"));
    let fullscreen = if is_fullscreen {
        "app-menu-fullscreen-leave"
    } else {
        "app-menu-fullscreen-enter"
    };
    window.append_item(&item(tr.get(fullscreen), "toplevel.fullscreen"));
    if workspaces > 0 {
        let moves: Vec<gio::MenuItem> = (1..=workspaces)
            .map(|number| {
                let mut args = FluentArgs::new();
                args.set("number", number.to_string());
                item(
                    tr.get_with("app-menu-move-to-workspace", &args),
                    &format!("{WINDOW_ACTIONS}.{}", workspace_action(number)),
                )
            })
            .collect();
        window.append_section(None, &section(&moves));
    }
    let is_help = |top: &TopMenu| is(top, "app-menu-help", "Help");
    let mut window_is_in = false;
    for top in exported {
        if is(top, "app-menu-window", "Window") {
            let both = gio::Menu::new();
            both.append_section(None, &top.model);
            both.append_section(None, &window);
            menubar.append_submenu(Some(&top.label), &both);
            window_is_in = true;
            continue;
        }
        // Help is the last menu
        if is_help(top) && !window_is_in {
            menubar.append_submenu(Some(&tr.get("app-menu-window")), &window);
            window_is_in = true;
        }
        menubar.append_submenu(Some(&top.label), &top.model);
    }
    if !window_is_in {
        menubar.append_submenu(Some(&tr.get("app-menu-window")), &window);
    }

    if has("help") && !exported.iter().any(is_help) {
        let help = gio::Menu::new();
        help.append_item(&item(
            tr.get_with("app-menu-help-app", &args),
            "focused.help",
        ));
        menubar.append_submenu(Some(&tr.get("app-menu-help")), &help);
    }
    menubar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_path_follows_gapplication_rules() {
        assert_eq!(object_path("org.gnome.TextEditor"), "/org/gnome/TextEditor");
        assert_eq!(object_path("org.example.my-app"), "/org/example/my_app");
    }

    #[test]
    fn apps_without_an_application_id_have_no_remote_actions() {
        // foot처럼 GApplication이 아닌 앱의 app_id는 D-Bus 이름이 될 수 없다
        assert!(remote_actions("foot").is_none());
    }

    fn top(label: &str) -> TopMenu {
        let model = gio::Menu::new();
        model.append(Some("One"), Some("exported.item-0-0"));
        TopMenu {
            label: label.into(),
            model,
        }
    }

    /// The labels of the menu bar of an app that exports `exported`
    fn bar(exported: &[TopMenu], has: &dyn Fn(&str) -> bool) -> (gio::Menu, Vec<String>) {
        let en = include_str!("../../i18n/en/bunt-shell.ftl");
        let tr = Translations::from_source("en", en);
        let model = menu_model(&tr, false, "App", 2, has, exported);
        let labels = (0..model.n_items())
            .map(|index| {
                model
                    .item_attribute_value(index, gio::MENU_ATTRIBUTE_LABEL, None)
                    .and_then(|label| label.get::<String>())
                    .unwrap()
            })
            .collect();
        (model, labels)
    }

    #[test]
    fn an_app_without_a_menu_gets_the_simple_one() {
        assert_eq!(bar(&[], &|_| false).1, ["App", "File", "Window"]);
        assert_eq!(bar(&[], &|_| true).1, ["App", "File", "Window", "Help"]);
    }

    #[test]
    fn the_menus_of_the_app_take_the_place_of_the_simple_ones() {
        let chromium = ["File", "Edit", "View", "History", "Help"].map(top);
        let (model, labels) = bar(&chromium, &|_| true);
        assert_eq!(
            labels,
            ["App", "File", "Edit", "View", "History", "Window", "Help"]
        );
        let file = model.item_link(1, gio::MENU_LINK_SUBMENU).unwrap();
        assert_eq!(file, chromium[0].model);
        // An app without File and Help
        let (_, labels) = bar(&[top("Edit")], &|_| true);
        assert_eq!(labels, ["App", "File", "Edit", "Window", "Help"]);
    }

    #[test]
    fn the_window_menu_of_the_app_gets_the_items_for_windows() {
        let electron = ["File", "Window", "Help"].map(top);
        let (model, labels) = bar(&electron, &|_| false);
        assert_eq!(labels, ["App", "File", "Window", "Help"]);
        let window = model.item_link(2, gio::MENU_LINK_SUBMENU).unwrap();
        let section = |index| window.item_link(index, gio::MENU_LINK_SECTION).unwrap();
        assert_eq!(window.n_items(), 2);
        assert_eq!(section(0), electron[1].model);
        let zoom = section(1)
            .item_attribute_value(0, gio::MENU_ATTRIBUTE_ACTION, None)
            .and_then(|action| action.get::<String>());
        assert_eq!(zoom.as_deref(), Some("toplevel.zoom"));
    }
}
