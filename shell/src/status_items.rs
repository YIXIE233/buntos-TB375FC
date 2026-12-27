// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 앱이 넣는 메뉴 막대 항목 (macOS의 menu bar extra, 리눅스의 StatusNotifierItem).
//! 셸이 StatusNotifierWatcher와 호스트를 맡아, 앱(메신저, 동기화 도구 등)이 등록한 항목을
//! 시스템 항목 왼쪽에 아이콘으로 보인다. 누르면 앱이 com.canonical.dbusmenu로 내보낸 메뉴가
//! 열리고, 메뉴가 없는 항목은 앱에 Activate를 보낸다. 사용자는 시스템 설정의 메뉴 막대
//! 페이지에서 앱 항목을 모두 숨길 수 있다(show-status-items).

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use gtk4::{self as gtk, gdk, gio, glib, prelude::*};

use crate::{dbus_menu::DbusMenu, extras::Visibility};

const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";
const DEFAULT_ITEM_PATH: &str = "/StatusNotifierItem";
/// 셸이 따로 그리는 항목 (fcitx5 입력기는 입력 소스 항목이 맡는다)
const HIDDEN_IDS: &[&str] = &["Fcitx"];
const ICON_SIZE: i32 = 16;

const WATCHER_XML: &str = r#"
<node>
  <interface name="org.kde.StatusNotifierWatcher">
    <method name="RegisterStatusNotifierItem">
      <arg name="service" type="s" direction="in"/>
    </method>
    <method name="RegisterStatusNotifierHost">
      <arg name="service" type="s" direction="in"/>
    </method>
    <property name="RegisteredStatusNotifierItems" type="as" access="read"/>
    <property name="IsStatusNotifierHostRegistered" type="b" access="read"/>
    <property name="ProtocolVersion" type="i" access="read"/>
    <signal name="StatusNotifierItemRegistered"><arg type="s"/></signal>
    <signal name="StatusNotifierItemUnregistered"><arg type="s"/></signal>
    <signal name="StatusNotifierHostRegistered"/>
    <signal name="StatusNotifierHostUnregistered"/>
  </interface>
</node>
"#;

/// 등록된 항목 하나: 앱의 버스 이름과 객체 경로
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Address {
    bus: String,
    path: String,
}

impl Address {
    /// RegisterStatusNotifierItem의 인자는 버스 이름이거나(경로는 기본값) 객체 경로다(버스는 보낸 쪽)
    fn parse(service: &str, sender: &str) -> Self {
        if service.starts_with('/') {
            Self {
                bus: sender.to_owned(),
                path: service.to_owned(),
            }
        } else {
            Self {
                bus: service.to_owned(),
                path: DEFAULT_ITEM_PATH.to_owned(),
            }
        }
    }

    fn id(&self) -> String {
        format!("{}{}", self.bus, self.path)
    }
}

struct Inner {
    container: gtk::Box,
    items: RefCell<HashMap<Address, gtk::Widget>>,
    connection: RefCell<Option<gio::DBusConnection>>,
}

/// 메뉴 막대에 넣는 항목 상자를 만들고 Watcher를 연다
pub fn build() -> gtk::Box {
    let container = gtk::Box::builder().spacing(2).build();
    let visibility = Visibility::new(&container, "show-status-items");
    visibility.set_available(true);
    let inner = Rc::new(Inner {
        container: container.clone(),
        items: RefCell::default(),
        connection: RefCell::default(),
    });
    let (acquired, keep) = (inner.clone(), visibility);
    gio::bus_own_name(
        gio::BusType::Session,
        WATCHER_NAME,
        gio::BusNameOwnerFlags::NONE,
        move |connection, _| {
            let _ = &keep;
            register_watcher(&acquired, &connection);
        },
        |_, _| {},
        |_, name| eprintln!("bunt-shell: could not own {name}; app menu bar items are off"),
    );
    container
}

fn register_watcher(inner: &Rc<Inner>, connection: &gio::DBusConnection) {
    inner.connection.replace(Some(connection.clone()));
    let info = gio::DBusNodeInfo::for_xml(WATCHER_XML)
        .ok()
        .and_then(|node| node.lookup_interface(WATCHER_NAME));
    let Some(info) = info else {
        return;
    };
    let (calls, props) = (Rc::downgrade(inner), Rc::downgrade(inner));
    let registered = connection
        .register_object(WATCHER_PATH, &info)
        .method_call(
            move |connection, sender, _, _, method, params, invocation| {
                let Some(inner) = calls.upgrade() else {
                    return;
                };
                match method {
                    "RegisterStatusNotifierItem" => {
                        let service: String = params.child_value(0).get().unwrap_or_default();
                        let address = Address::parse(&service, sender.unwrap_or_default());
                        invocation.return_value(None);
                        add_item(&inner, &connection, address);
                    }
                    "RegisterStatusNotifierHost" => invocation.return_value(None),
                    _ => invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        "unknown method",
                    ),
                }
            },
        )
        .property(move |_, _, _, _, name| match name {
            "RegisteredStatusNotifierItems" => {
                let ids: Vec<String> = props
                    .upgrade()
                    .map(|inner| inner.items.borrow().keys().map(Address::id).collect())
                    .unwrap_or_default();
                ids.to_variant()
            }
            "ProtocolVersion" => 0i32.to_variant(),
            // IsStatusNotifierHostRegistered: 셸이 호스트다
            _ => true.to_variant(),
        })
        .build();
    if let Err(err) = registered {
        eprintln!("bunt-shell: StatusNotifierWatcher: {err}");
        return;
    }
    // 셸이 호스트이기도 하다고 알린다 (앱은 호스트가 생기면 다시 등록한다)
    emit(connection, "StatusNotifierHostRegistered", None);
}

fn emit(connection: &gio::DBusConnection, signal: &str, args: Option<&glib::Variant>) {
    // 버스가 끊겨 항목을 모두 치울 때는 알릴 곳이 없다
    if connection.is_closed() {
        return;
    }
    if let Err(err) = connection.emit_signal(None, WATCHER_PATH, WATCHER_NAME, signal, args) {
        eprintln!("bunt-shell: {signal}: {err}");
    }
}

fn add_item(inner: &Rc<Inner>, connection: &gio::DBusConnection, address: Address) {
    if inner.items.borrow().contains_key(&address) {
        return;
    }
    let weak = Rc::downgrade(inner);
    let connection = connection.clone();
    glib::spawn_future_local(async move {
        let Ok(proxy) = gio::DBusProxy::new_future(
            &connection,
            gio::DBusProxyFlags::NONE,
            None,
            Some(&address.bus),
            &address.path,
            ITEM_INTERFACE,
        )
        .await
        else {
            return;
        };
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let id: String = proxy
            .cached_property("Id")
            .and_then(|value| value.get())
            .unwrap_or_default();
        if HIDDEN_IDS.contains(&id.as_str()) {
            return;
        }
        let widget = item_widget(&proxy, &connection, &address);
        inner.container.append(&widget);
        inner.items.borrow_mut().insert(address.clone(), widget);
        emit(
            &connection,
            "StatusNotifierItemRegistered",
            Some(&(address.id(),).to_variant()),
        );

        // 앱이 끝나면 항목을 치운다. gio-rs의 이름 감시를 그대로 쓰면 버스 데몬이 갑자기 끝날 때 GLib이
        // 사라짐 처리기에 준 NULL 연결을 unwrap해 셸이 죽었다. 그 일을 막는 dbus::watch_name으로 옮겼다
        let weak = Rc::downgrade(&inner);
        let (gone, bus) = (address.clone(), connection.clone());
        let watch = crate::dbus::watch_name(
            &connection,
            &address.bus,
            |_| {},
            move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if let Some(widget) = inner.items.borrow_mut().remove(&gone) {
                    inner.container.remove(&widget);
                    emit(
                        &bus,
                        "StatusNotifierItemUnregistered",
                        Some(&(gone.id(),).to_variant()),
                    );
                }
            },
        );
        // 이름 감시는 항목이 사라질 때 함께 멈춘다
        if let Some(widget) = inner.items.borrow().get(&address) {
            widget.connect_destroy(move |_| watch.stop());
        }
    });
}

/// 아이콘: 테마 이름이 있으면 그것(기호 아이콘이 있으면 흰 메뉴 막대에 맞게 그것), 없으면 픽스맵
fn update_icon(image: &gtk::Image, proxy: &gio::DBusProxy) {
    let text = |name: &str| -> String {
        proxy
            .cached_property(name)
            .and_then(|value| value.get())
            .unwrap_or_default()
    };
    let status = text("Status");
    let name = if status == "NeedsAttention" && !text("AttentionIconName").is_empty() {
        text("AttentionIconName")
    } else {
        text("IconName")
    };
    if !name.is_empty() {
        if let Some(display) = gdk::Display::default() {
            let theme = gtk::IconTheme::for_display(&display);
            let path = text("IconThemePath");
            if !path.is_empty()
                && !theme
                    .search_path()
                    .iter()
                    .any(|p| p.to_str() == Some(&path))
            {
                theme.add_search_path(&path);
            }
            let symbolic = format!("{name}-symbolic");
            if theme.has_icon(&symbolic) {
                image.set_icon_name(Some(&symbolic));
                return;
            }
        }
        image.set_icon_name(Some(&name));
        return;
    }
    if let Some(texture) = pixmap(proxy) {
        image.set_paintable(Some(&texture));
    }
}

/// IconPixmap: a(iiay), ARGB32 (네트워크 바이트 순서). 메뉴 막대 크기에 가장 가까운 것을 고른다
fn pixmap(proxy: &gio::DBusProxy) -> Option<gdk::Texture> {
    let pixmaps: Vec<(i32, i32, Vec<u8>)> = proxy.cached_property("IconPixmap")?.get()?;
    let (width, height, argb) = pixmaps
        .into_iter()
        .filter(|(w, h, data)| *w > 0 && *h > 0 && data.len() == (*w * *h * 4) as usize)
        .min_by_key(|(w, _, _)| (w - ICON_SIZE * 2).abs())?;
    let rgba: Vec<u8> = argb
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|[a, r, g, b]| [*r, *g, *b, *a])
        .collect();
    Some(
        gdk::MemoryTexture::new(
            width,
            height,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(rgba),
            (width * 4) as usize,
        )
        .upcast(),
    )
}

fn item_widget(
    proxy: &gio::DBusProxy,
    connection: &gio::DBusConnection,
    address: &Address,
) -> gtk::Widget {
    let image = gtk::Image::new();
    image.set_pixel_size(ICON_SIZE);
    update_icon(&image, proxy);
    let menu_path: Option<glib::variant::ObjectPath> = proxy
        .cached_property("Menu")
        .and_then(|value| value.get())
        .filter(|path: &glib::variant::ObjectPath| path.as_str() != "/");

    let widget: gtk::Widget = match menu_path {
        Some(menu_path) => {
            let button = gtk::MenuButton::builder()
                .child(&image)
                .css_classes(["status-item"])
                .build();
            let menu = DbusMenu::new(connection, &address.bus, menu_path.as_str(), "sni");
            let popover = gtk::PopoverMenu::from_model(Some(&menu.model()));
            // 동작 묶음은 단추가 아니라 메뉴에 단다. 단추에 달면 GTK가 메뉴 항목의 동작을 단추의 접근성
            // 동작으로 내보내, 에이전트가 단추를 누를 때 메뉴를 여는 대신 그 가운데 첫 항목을 실행했다
            popover.insert_action_group("sni", Some(menu.actions()));
            popover.set_has_arrow(false);
            // 항목에 접근성 이름을 단다(GTK 4.24의 GtkModelButton은 이름이 비어 있다)
            crate::menu_names::follow(&popover);
            button.set_popover(Some(&popover));
            crate::popups::guard(&button);
            // 열기 직전에 앱에 알린다 (앱이 메뉴를 고칠 수 있다)
            let opening = menu.clone();
            popover.connect_show(move |_| opening.about_to_show());
            // 메뉴 객체가 단추와 함께 산다
            let keep = menu;
            button.connect_destroy(move |_| {
                let _ = &keep;
            });
            button.upcast()
        }
        None => {
            let button = gtk::Button::builder()
                .child(&image)
                .css_classes(["status-item"])
                .build();
            let target = proxy.clone();
            button.connect_clicked(move |_| {
                crate::dbus::call(&target, "Activate", Some(&(0i32, 0i32).to_variant()));
            });
            button.upcast()
        }
    };

    // 아이콘·상태가 바뀌면 다시 그린다. 신호를 받으면 캐시된 속성을 새로 읽는다
    let (shown, target) = (widget.clone(), proxy.clone());
    proxy.connect_local("g-signal", false, move |values| {
        let signal: String = values.get(2)?.get().ok()?;
        let target = target.clone();
        let (shown, image) = (shown.clone(), image.clone());
        if signal.starts_with("New") {
            glib::spawn_future_local(async move {
                for name in [
                    "IconName",
                    "IconPixmap",
                    "AttentionIconName",
                    "Status",
                    "Title",
                ] {
                    if let Ok(reply) = target
                        .connection()
                        .call_future(
                            target.name().as_deref(),
                            &target.object_path(),
                            "org.freedesktop.DBus.Properties",
                            "Get",
                            Some(&(ITEM_INTERFACE, name).to_variant()),
                            None,
                            gio::DBusCallFlags::NONE,
                            -1,
                        )
                        .await
                        && let Some(value) = reply.child_value(0).as_variant()
                    {
                        target.set_cached_property(name, Some(&value));
                    }
                }
                update_icon(&image, &target);
                update_title(&shown, &target);
                update_status(&shown, &target);
            });
        }
        None
    });
    update_title(&widget, proxy);
    update_status(&widget, proxy);
    widget
}

/// 앱이 정한 제목을 툴팁과 접근성 이름으로 단다. 접근성 이름을 정하지 않으면 GTK가 아이콘이나 열린 메뉴의 글을
/// 이어 붙여 이름을 만들어, 메뉴를 연 동안 이름이 메뉴 항목 글이 되었다(다른 메뉴 막대 단추 extras::button과
/// 같다). 제목이 없으면 툴팁만 비운다
fn update_title(widget: &gtk::Widget, proxy: &gio::DBusProxy) {
    let title: String = proxy
        .cached_property("Title")
        .and_then(|value| value.get())
        .unwrap_or_default();
    widget.set_tooltip_text(Some(title.as_str()).filter(|title| !title.is_empty()));
    if !title.is_empty() {
        widget.update_property(&[gtk::accessible::Property::Label(&title)]);
    }
}

/// Passive 항목은 숨긴다 (명세: 지금 알릴 것이 없는 항목)
fn update_status(widget: &gtk::Widget, proxy: &gio::DBusProxy) {
    let status: String = proxy
        .cached_property("Status")
        .and_then(|value| value.get())
        .unwrap_or_default();
    widget.set_visible(status != "Passive");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_register_by_bus_name_or_path() {
        assert_eq!(
            Address::parse("org.kde.StatusNotifierItem-42-1", ":1.7"),
            Address {
                bus: "org.kde.StatusNotifierItem-42-1".into(),
                path: "/StatusNotifierItem".into()
            }
        );
        assert_eq!(
            Address::parse("/org/ayatana/NotificationItem/app", ":1.9"),
            Address {
                bus: ":1.9".into(),
                path: "/org/ayatana/NotificationItem/app".into()
            }
        );
    }
}
