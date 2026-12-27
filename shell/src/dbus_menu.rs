// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A menu that an app exports with `com.canonical.dbusmenu`, as a GMenu. The items of apps in the menu bar
//! (status_items.rs) and the app menus (appmenu.rs) use it.
//!
//! Apps send a new layout often: Electron at each opening of a menu, Chromium at each page. An open menu must stay
//! open then, so a level of the menu is only made anew if its labels changed. The actions have the place of the item as
//! their name, because the new layout can have new numbers for the same items.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    time::Duration,
};

use gtk4::{gio, glib, prelude::*};

const INTERFACE: &str = "com.canonical.dbusmenu";
/// The properties that the menu shows. Without the list, apps send the icons too
const PROPERTIES: &[&str] = &[
    "type",
    "label",
    "enabled",
    "visible",
    "toggle-state",
    "children-display",
];
/// The wait before the app gets a click. While a menu is open, the menu has the keyboard, and an app without the
/// keyboard drops commands such as Copy or Minimize
const FOCUS_BACK: Duration = Duration::from_millis(100);

/// The menu of an app. A clone is the same menu
#[derive(Clone)]
pub struct DbusMenu(Rc<Inner>);

struct Inner {
    connection: gio::DBusConnection,
    bus: String,
    path: String,
    /// The name of the action group in the menu
    group: &'static str,
    root: RefCell<Level>,
    actions: gio::SimpleActionGroup,
    /// Action name → number of the item in the app
    ids: RefCell<HashMap<String, i32>>,
    /// The empty submenus that the app was asked to fill (fill_empty)
    asked: RefCell<HashSet<i32>>,
    /// Called when the first level changed (its labels, or it came for the first time)
    changed: RefCell<Option<Box<dyn Fn()>>>,
    loading: Cell<bool>,
    /// The app changed the menu during the loading
    stale: Cell<bool>,
    /// 메뉴가 바뀌었다는 신호 구독. 메뉴와 함께 사라진다
    subscription: RefCell<Option<gio::SignalSubscription>>,
}

/// One level of the menu as it is shown
#[derive(Default)]
struct Level {
    model: gio::Menu,
    entries: Vec<Shown>,
}

struct Shown {
    id: i32,
    label: String,
    separator: bool,
    submenu: Option<Level>,
}

/// A visible item of the layout of the app
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    id: i32,
    label: String,
    enabled: bool,
    kind: Kind,
}

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Item,
    Separator,
    Submenu(Vec<Entry>),
}

/// A menu of the first level
pub struct TopMenu {
    pub label: String,
    pub model: gio::Menu,
}

/// dbusmenu 레이아웃의 한 항목: (id, 속성, 자식들)
type Layout = (i32, HashMap<String, glib::Variant>, Vec<glib::Variant>);

/// GetLayout의 자식 항목들을 읽는다. 숨긴 항목은 뺀다
fn parse(children: &[glib::Variant]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for child in children {
        // 자식(av)은 glib-rs가 Vec<Variant>로 읽을 때 상자(v)를 이미 벗겼다(FromVariant for Variant). 한 번 더
        // 벗기면(as_variant) GLib이 항목마다 g_variant_get_variant 경고를 내고 None을 돌려줘, 메뉴가 대체
        // 길로만 채워졌다. 그대로 읽는다
        let Some((id, props, grandchildren)) = child.get::<Layout>() else {
            continue;
        };
        let text = |name: &str| props.get(name).and_then(|value| value.get::<String>());
        let flag = |name: &str| {
            props
                .get(name)
                .and_then(|value| value.get::<bool>())
                .unwrap_or(true)
        };
        if !flag("visible") {
            continue;
        }
        let kind = if text("type").as_deref() == Some("separator") {
            Kind::Separator
        } else if text("children-display").as_deref() == Some("submenu") {
            Kind::Submenu(parse(&grandchildren))
        } else {
            Kind::Item
        };
        let mut label = menu_label(&text("label").unwrap_or_default());
        let toggled = props
            .get("toggle-state")
            .and_then(|value| value.get::<i32>())
            == Some(1);
        if toggled {
            label = format!("✓ {label}");
        }
        entries.push(Entry {
            id,
            label,
            enabled: flag("enabled"),
            kind,
        });
    }
    entries
}

/// 메뉴 글자의 니모닉 밑줄을 뺀다 ("_Open" → "Open"). "__" is one underscore of the text and stays, because GTK
/// reads the label the same way
fn menu_label(label: &str) -> String {
    let mut out = String::new();
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '_' {
            out.push(c);
        } else if chars.next_if_eq(&'_').is_some() {
            out.push_str("__");
        }
    }
    out
}

/// 항목의 동작 이름: the place of the item in the menu ("item-2-0": the first item of the third one)
fn action_name(parent: &str, index: usize) -> String {
    format!("{parent}-{index}")
}

const ROOT: &str = "item";

/// The actions of all items: name, number in the app, and if the app takes a click
fn actions_of(parent: &str, entries: &[Entry], actions: &mut Vec<(String, i32, bool)>) {
    for (index, entry) in entries.iter().enumerate() {
        let name = action_name(parent, index);
        match &entry.kind {
            Kind::Item => actions.push((name, entry.id, entry.enabled)),
            Kind::Submenu(children) => actions_of(&name, children, actions),
            Kind::Separator => {}
        }
    }
}

/// The numbers of the submenus without items
fn empty_submenus(entries: &[Entry], ids: &mut HashSet<i32>) {
    for entry in entries {
        if let Kind::Submenu(children) = &entry.kind {
            if children.is_empty() {
                ids.insert(entry.id);
            }
            empty_submenus(children, ids);
        }
    }
}

impl Level {
    /// Shows these items. Returns whether this level had to be made anew. The levels below it do not count
    fn show(&mut self, entries: &[Entry], parent: &str, group: &str) -> bool {
        let same = self.entries.len() == entries.len()
            && self.entries.iter().zip(entries).all(|(shown, entry)| {
                shown.label == entry.label
                    && shown.separator == (entry.kind == Kind::Separator)
                    && shown.submenu.is_some() == matches!(entry.kind, Kind::Submenu(_))
            });
        if !same {
            self.entries = entries
                .iter()
                .map(|entry| Shown {
                    id: entry.id,
                    label: entry.label.clone(),
                    separator: entry.kind == Kind::Separator,
                    submenu: matches!(entry.kind, Kind::Submenu(_)).then(Level::default),
                })
                .collect();
        }
        for (index, (shown, entry)) in self.entries.iter_mut().zip(entries).enumerate() {
            shown.id = entry.id;
            if let (Some(level), Kind::Submenu(children)) = (&mut shown.submenu, &entry.kind) {
                level.show(children, &action_name(parent, index), group);
            }
        }
        if !same {
            self.fill(parent, group);
        }
        !same
    }

    /// 항목들을 model에 넣는다. 구분선이 나오면 새 묶음(section)을 연다
    fn fill(&self, parent: &str, group: &str) {
        self.model.remove_all();
        let mut section = gio::Menu::new();
        for (index, shown) in self.entries.iter().enumerate() {
            if shown.separator {
                if section.n_items() > 0 {
                    self.model.append_section(None, &section);
                    section = gio::Menu::new();
                }
            } else if let Some(level) = &shown.submenu {
                section.append_submenu(Some(&shown.label), &level.model);
            } else {
                let action = format!("{group}.{}", action_name(parent, index));
                section.append(Some(&shown.label), Some(&action));
            }
        }
        if section.n_items() > 0 {
            self.model.append_section(None, &section);
        }
    }

    /// The numbers of all submenus below this level
    fn submenus(&self, ids: &mut Vec<i32>) {
        for shown in &self.entries {
            if let Some(level) = &shown.submenu {
                ids.push(shown.id);
                level.submenus(ids);
            }
        }
    }
}

impl DbusMenu {
    /// The menu that the program `bus` has at `path`. `group` is the name under which the caller puts `actions` into
    /// the widget
    pub fn new(
        connection: &gio::DBusConnection,
        bus: &str,
        path: &str,
        group: &'static str,
    ) -> Self {
        let menu = Self(Rc::new(Inner {
            connection: connection.clone(),
            bus: bus.to_owned(),
            path: path.to_owned(),
            group,
            root: RefCell::default(),
            actions: gio::SimpleActionGroup::new(),
            ids: RefCell::default(),
            asked: RefCell::default(),
            changed: RefCell::default(),
            loading: Cell::new(false),
            stale: Cell::new(false),
            subscription: RefCell::default(),
        }));
        menu.reload();
        // 앱이 메뉴를 바꾸면 다시 읽는다
        let weak = Rc::downgrade(&menu.0);
        let subscription = connection.subscribe_to_signal(
            Some(bus),
            Some(INTERFACE),
            None,
            Some(path),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                let changed = matches!(
                    signal.signal_name,
                    "LayoutUpdated" | "ItemsPropertiesUpdated"
                );
                if changed && let Some(inner) = weak.upgrade() {
                    DbusMenu(inner).reload();
                }
            },
        );
        menu.0.subscription.replace(Some(subscription));
        menu
    }

    /// The whole menu. It stays the same object when the app changes the menu
    pub fn model(&self) -> gio::Menu {
        self.0.root.borrow().model.clone()
    }

    pub fn actions(&self) -> &gio::SimpleActionGroup {
        &self.0.actions
    }

    /// Calls `changed` when the menus of the first level are others
    pub fn on_change(&self, changed: impl Fn() + 'static) {
        self.0.changed.replace(Some(Box::new(changed)));
    }

    /// The menus of the first level, for a menu bar. Empty until the app has answered
    pub fn top_menus(&self) -> Vec<TopMenu> {
        self.0
            .root
            .borrow()
            .entries
            .iter()
            .filter_map(|shown| {
                Some(TopMenu {
                    label: shown.label.clone(),
                    model: shown.submenu.as_ref()?.model.clone(),
                })
            })
            .collect()
    }

    /// 메뉴를 열기 직전에 앱에 알린다 (앱이 메뉴를 고칠 수 있다)
    pub fn about_to_show(&self) {
        self.tell_about_to_show(0);
    }

    /// The same for one menu of the first level (top_menus) and all menus in it
    pub fn top_menu_about_to_show(&self, model: &gio::Menu) {
        let mut ids = Vec::new();
        for shown in &self.0.root.borrow().entries {
            if let Some(level) = &shown.submenu
                && level.model == *model
            {
                ids.push(shown.id);
                level.submenus(&mut ids);
            }
        }
        for id in ids {
            self.tell_about_to_show(id);
        }
    }

    fn tell_about_to_show(&self, id: i32) {
        let menu = self.clone();
        glib::spawn_future_local(async move {
            let changed = menu
                .call("AboutToShow", &(id,).to_variant())
                .await
                .and_then(|reply| reply.child_value(0).get::<bool>())
                .unwrap_or(false);
            if changed {
                menu.reload();
            }
        });
    }

    /// Reads the menu of the app. Signals during the reading lead to one more reading, not to one each
    fn reload(&self) {
        if self.0.loading.replace(true) {
            self.0.stale.set(true);
            return;
        }
        let menu = self.clone();
        glib::spawn_future_local(async move {
            loop {
                menu.0.stale.set(false);
                let reply = menu
                    .call("GetLayout", &(0i32, -1i32, PROPERTIES).to_variant())
                    .await;
                let layout = reply.and_then(|reply| reply.child_value(1).get::<Layout>());
                if let Some((_, _, children)) = layout {
                    let entries = parse(&children);
                    menu.show(&entries);
                    menu.fill_empty(&entries);
                }
                if !menu.0.stale.get() {
                    break;
                }
            }
            menu.0.loading.set(false);
        });
    }

    /// Electron fills a submenu only when the app hears that it opens, and makes all of them empty when the app sets
    /// another menu. Asking for the items here has them ready before the submenu opens, and fills one that is open
    fn fill_empty(&self, entries: &[Entry]) {
        let mut empty = HashSet::new();
        empty_submenus(entries, &mut empty);
        // Once for each: a submenu can have no items at all
        let asked = self.0.asked.replace(empty.clone());
        for id in empty.difference(&asked) {
            self.tell_about_to_show(*id);
        }
    }

    /// 항목들을 메뉴 모델에 넣고, 누를 수 있는 항목마다 동작을 단다
    fn show(&self, entries: &[Entry]) {
        let inner = &self.0;
        let mut wanted = Vec::new();
        actions_of(ROOT, entries, &mut wanted);
        let old = inner.ids.replace(
            wanted
                .iter()
                .map(|(name, id, _)| (name.clone(), *id))
                .collect(),
        );
        for name in old.keys() {
            if !inner.ids.borrow().contains_key(name) {
                inner.actions.remove_action(name);
            }
        }
        for (name, _, enabled) in wanted {
            if let Some(action) = inner
                .actions
                .lookup_action(&name)
                .and_downcast::<gio::SimpleAction>()
            {
                action.set_enabled(enabled);
                continue;
            }
            let action = gio::SimpleAction::new(&name, None);
            action.set_enabled(enabled);
            let weak = Rc::downgrade(inner);
            action.connect_activate(move |action, _| {
                if let Some(inner) = weak.upgrade() {
                    DbusMenu(inner).clicked(&action.name());
                }
            });
            inner.actions.add_action(&action);
        }
        let changed = inner.root.borrow_mut().show(entries, ROOT, inner.group);
        if changed && let Some(changed) = &*inner.changed.borrow() {
            changed();
        }
    }

    fn clicked(&self, action: &str) {
        let Some(id) = self.0.ids.borrow().get(action).copied() else {
            return;
        };
        let menu = self.clone();
        glib::timeout_add_local_once(FOCUS_BACK, move || {
            let timestamp = (glib::monotonic_time() / 1000) as u32;
            let data = glib::Variant::from_variant(&0i32.to_variant());
            let event = (id, "clicked", data, timestamp).to_variant();
            glib::spawn_future_local(async move {
                menu.call("Event", &event).await;
            });
        });
    }

    async fn call(&self, method: &str, args: &glib::Variant) -> Option<glib::Variant> {
        let reply = self
            .0
            .connection
            .call_future(
                Some(&self.0.bus),
                &self.0.path,
                INTERFACE,
                method,
                Some(args),
                None,
                // The program that has the menu runs. Do not start another one
                gio::DBusCallFlags::NO_AUTO_START,
                -1,
            )
            .await;
        reply
            .inspect_err(|err| eprintln!("bunt-shell: {method} of the menu of an app: {err}"))
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// dbusmenu 항목 하나 (ia{sv}av). 속성 값과 자식은 앱이 보내듯 상자(v)에 넣는다
    fn entry(
        id: i32,
        props: &[(&str, glib::Variant)],
        children: &[glib::Variant],
    ) -> glib::Variant {
        let props: HashMap<String, glib::Variant> = props
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect();
        (id, props, children.to_vec()).to_variant()
    }

    /// 메뉴 모델의 묶음마다 항목 (레이블, 동작). 하위 메뉴는 동작 대신 "submenu: <항목 레이블들>"
    fn sections(menu: &gio::Menu) -> Vec<Vec<(String, String)>> {
        let label = |model: &gio::MenuModel, item| {
            model
                .item_attribute_value(item, gio::MENU_ATTRIBUTE_LABEL, None)
                .and_then(|value| value.get::<String>())
                .unwrap_or_default()
        };
        let action = |model: &gio::MenuModel, item| {
            if let Some(submenu) = model.item_link(item, gio::MENU_LINK_SUBMENU) {
                let labels: Vec<String> = (0..submenu.n_items())
                    .filter_map(|section| submenu.item_link(section, gio::MENU_LINK_SECTION))
                    .flat_map(|section| {
                        (0..section.n_items())
                            .map(|item| label(&section, item))
                            .collect::<Vec<_>>()
                    })
                    .collect();
                return format!("submenu: {}", labels.join(", "));
            }
            model
                .item_attribute_value(item, gio::MENU_ATTRIBUTE_ACTION, None)
                .and_then(|value| value.get::<String>())
                .unwrap_or_default()
        };
        (0..menu.n_items())
            .filter_map(|index| menu.item_link(index, gio::MENU_LINK_SECTION))
            .map(|section| {
                (0..section.n_items())
                    .map(|item| (label(&section, item), action(&section, item)))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn app_menus_are_read_without_unboxing_twice() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        // 이미 벗긴 값을 다시 벗기면 GLib이 g_variant_get_variant 경고(critical)를 낸다
        let warnings = Arc::new(AtomicUsize::new(0));
        let counter = warnings.clone();
        let handler = glib::log_set_handler(
            Some("GLib"),
            glib::LogLevels::LEVEL_CRITICAL | glib::LogLevels::LEVEL_WARNING,
            false,
            false,
            move |_, _, message| {
                if message.contains("g_variant_get_variant") {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            },
        );
        let text = |value: &str| value.to_variant();
        let root = entry(
            0,
            &[("children-display", text("submenu"))],
            &[
                entry(1, &[("label", text("_Open"))], &[]),
                entry(
                    2,
                    &[("label", text("Hidden")), ("visible", false.to_variant())],
                    &[],
                ),
                entry(3, &[("type", text("separator"))], &[]),
                entry(
                    4,
                    &[
                        ("label", text("Sync")),
                        ("toggle-type", text("checkmark")),
                        ("toggle-state", 1i32.to_variant()),
                        ("enabled", false.to_variant()),
                    ],
                    &[],
                ),
                entry(
                    5,
                    &[
                        ("label", text("More")),
                        ("children-display", text("submenu")),
                    ],
                    &[entry(6, &[("label", text("About"))], &[])],
                ),
                entry(7, &[("type", text("separator"))], &[]),
            ],
        );
        // GetLayout의 답 (u(ia{sv}av))을 reload와 같은 길로 읽는다
        let reply = glib::Variant::tuple_from_iter([7u32.to_variant(), root]);
        let layout = reply.child_value(1).get::<Layout>().unwrap();
        let entries = parse(&layout.2);
        let mut level = Level::default();
        assert!(level.show(&entries, ROOT, "sni"));
        let mut items = Vec::new();
        actions_of(ROOT, &entries, &mut items);
        glib::log_remove_handler(Some("GLib"), handler);

        assert_eq!(warnings.load(Ordering::SeqCst), 0);
        let owned = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(label, action)| ((*label).to_owned(), (*action).to_owned()))
                .collect()
        };
        // 숨긴 항목은 빠지고, 구분선이 묶음을 나누고, 끝의 구분선은 빈 묶음을 만들지 않는다
        assert_eq!(
            sections(&level.model),
            [
                owned(&[("Open", "sni.item-0")]),
                owned(&[("✓ Sync", "sni.item-2"), ("More", "submenu: About")]),
            ]
        );
        // 누를 수 있는 항목마다 동작이 하나다. 꺼진 항목은 꺼진 동작이다
        let named = |name: &str, id, enabled| (name.to_owned(), id, enabled);
        assert_eq!(
            items,
            [
                named("item-0", 1, true),
                named("item-2", 4, false),
                named("item-3-0", 6, true),
            ]
        );
    }

    fn item(id: i32, label: &str) -> Entry {
        Entry {
            id,
            label: label.into(),
            enabled: true,
            kind: Kind::Item,
        }
    }

    fn submenu(id: i32, label: &str, children: Vec<Entry>) -> Entry {
        Entry {
            kind: Kind::Submenu(children),
            ..item(id, label)
        }
    }

    #[test]
    fn only_a_changed_level_is_made_anew() {
        let mut level = Level::default();
        level.show(
            &[
                submenu(1, "File", vec![item(2, "Open")]),
                submenu(3, "History", vec![item(4, "One")]),
            ],
            ROOT,
            "exported",
        );
        type Counts = (i32, i32, i32);
        type Add = fn(Counts) -> Counts;
        let changes: Rc<Cell<Counts>> = Rc::default();
        let count = |model: &gio::Menu, add: Add| {
            let changes = changes.clone();
            model.connect_items_changed(move |_, _, _, _| changes.set(add(changes.get())));
        };
        let below = |index: usize| level.entries[index].submenu.as_ref().unwrap().model.clone();
        count(&level.model, |(a, b, c)| (a + 1, b, c));
        count(&below(0), |(a, b, c)| (a, b + 1, c));
        count(&below(1), |(a, b, c)| (a, b, c + 1));

        // The app sends the same menu with new numbers, and a new page in the history
        let changed = level.show(
            &[
                submenu(11, "File", vec![item(12, "Open")]),
                submenu(13, "History", vec![item(14, "One"), item(15, "Two")]),
            ],
            ROOT,
            "exported",
        );
        assert!(!changed);
        let (top, file, history) = changes.get();
        assert_eq!((top, file), (0, 0));
        assert!(history > 0);
        let mut ids = Vec::new();
        level.submenus(&mut ids);
        assert_eq!(ids, [11, 13]);
        assert!(level.show(&[item(1, "Quit")], ROOT, "exported"));
    }

    #[test]
    fn empty_submenus_are_found_at_all_levels() {
        let mut ids = HashSet::new();
        empty_submenus(
            &[
                submenu(
                    1,
                    "File",
                    vec![item(2, "Open"), submenu(3, "Recent", vec![])],
                ),
                submenu(4, "Edit", vec![]),
            ],
            &mut ids,
        );
        assert_eq!(ids, HashSet::from([3, 4]));
    }

    #[test]
    fn mnemonics_are_removed() {
        assert_eq!(menu_label("_Open"), "Open");
        // GTK shows "__" as one underscore
        assert_eq!(menu_label("Save__As"), "Save__As");
        assert_eq!(menu_label("Quit"), "Quit");
    }
}
