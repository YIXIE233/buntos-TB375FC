// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Which menu belongs to which window.
//!
//! The shell owns the D-Bus name `com.canonical.AppMenu.Registrar`. Chromium and Electron apps export their menu only
//! while this name has an owner. There are two ways to say where the menu is:
//! - Chromium and Helium tell the compositor for each window (org_kde_kwin_appmenu). The window list has it
//!   (toplevels.rs)
//! - Electron apps call `RegisterWindow` of the registrar, on Wayland too. The number of the window there comes from X11
//!   and means nothing on Wayland, so the process of the caller leads to the window
//!
//! A program in a Flatpak talks to the bus through a proxy, which is another process. Both are in the same instance of
//! the Flatpak.

use std::{cell::RefCell, rc::Rc};

use gtk4::{gio, glib, prelude::*};

use crate::{
    dbus::NameWatch,
    extras::Listeners,
    toplevels::{Toplevel, Toplevels},
};

const NAME: &str = "com.canonical.AppMenu.Registrar";
const PATH: &str = "/com/canonical/AppMenu/Registrar";
const XML: &str = r#"
<node>
  <interface name="com.canonical.AppMenu.Registrar">
    <method name="RegisterWindow">
      <arg name="windowId" type="u" direction="in"/>
      <arg name="menuObjectPath" type="o" direction="in"/>
    </method>
    <method name="UnregisterWindow">
      <arg name="windowId" type="u" direction="in"/>
    </method>
  </interface>
</node>
"#;

/// Where on the session bus a menu is
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuAddress {
    pub service: String,
    pub path: String,
}

impl MenuAddress {
    /// None if one of them is no name or path of D-Bus: they come from the app, and GLib ends calls with wrong ones
    pub fn new(service: &str, path: &str) -> Option<Self> {
        let valid = gio::dbus_is_name(service) && glib::Variant::is_object_path(path);
        valid.then(|| Self {
            service: service.to_owned(),
            path: path.to_owned(),
        })
    }
}

/// A call of RegisterWindow
#[derive(Clone, Debug, PartialEq, Eq)]
struct Registration {
    window: u32,
    /// None until the bus has answered
    pid: Option<u32>,
    /// The Flatpak instance of that process
    instance: Option<String>,
    menu: MenuAddress,
}

/// The menus of all windows. A clone is the same list
#[derive(Clone)]
pub struct MenuRegistrar(Rc<Inner>);

#[derive(Default)]
struct Inner {
    /// In the order of the calls
    menus: RefCell<Vec<Registration>>,
    /// The end of a program takes its menus away
    programs: RefCell<Vec<(String, NameWatch)>>,
    listeners: Listeners<MenuRegistrar>,
}

impl MenuRegistrar {
    pub fn start() -> Self {
        let this = Self(Rc::default());
        let registrar = this.clone();
        gio::bus_own_name(
            gio::BusType::Session,
            NAME,
            gio::BusNameOwnerFlags::NONE,
            // Apps look for the name first, so the object is there before it
            move |connection, _| registrar.serve(&connection),
            |_, _| {},
            |_, name| eprintln!("bunt-shell: could not own {name}; apps keep their menus"),
        );
        this
    }

    pub fn subscribe(&self, listener: impl Fn(&MenuRegistrar) + 'static) {
        self.0.listeners.borrow_mut().push(Box::new(listener));
    }

    /// The menu that the app exports for this window
    pub fn menu_of(&self, toplevels: &Toplevels, window: &Toplevel) -> Option<MenuAddress> {
        if window.menu.is_some() {
            return window.menu.clone();
        }
        let siblings: Vec<Toplevel> = toplevels
            .list()
            .into_iter()
            .filter(|other| other.pid == window.pid && other.menu.is_none())
            .collect();
        let index = siblings.iter().position(|other| other.is_same(window))?;
        let menus = self.0.menus.borrow();
        let own = of_process(&menus, window.pid, || flatpak_instance(window.pid));
        pick(&own, index, siblings.len())
    }

    fn notify(&self) {
        for listener in self.0.listeners.borrow().iter() {
            listener(self);
        }
    }

    fn serve(&self, connection: &gio::DBusConnection) {
        let interface = gio::DBusNodeInfo::for_xml(XML)
            .ok()
            .and_then(|node| node.lookup_interface(NAME));
        let Some(interface) = interface else {
            return;
        };
        let weak = Rc::downgrade(&self.0);
        let registered = connection
            .register_object(PATH, &interface)
            .method_call(
                move |connection, sender, _, _, method, params, invocation| {
                    let (Some(inner), Some(sender)) = (weak.upgrade(), sender) else {
                        return;
                    };
                    let registrar = MenuRegistrar(inner);
                    let window: u32 = params.child_value(0).get().unwrap_or_default();
                    if method == "RegisterWindow" {
                        let path = params.child_value(1);
                        if let Some(menu) = MenuAddress::new(sender, path.str().unwrap_or_default())
                        {
                            registrar.register(&connection, window, menu);
                        }
                    } else {
                        registrar
                            .forget(|menu| menu.window == window && menu.menu.service == sender);
                    }
                    invocation.return_value(None);
                },
            )
            .build();
        if let Err(err) = registered {
            eprintln!("bunt-shell: {NAME}: {err}");
        }
    }

    fn register(&self, connection: &gio::DBusConnection, window: u32, menu: MenuAddress) {
        let sender = menu.service.clone();
        // An app can register a window again, with the same menu or another one
        self.0
            .menus
            .borrow_mut()
            .retain(|known| known.window != window || known.menu.service != sender);
        self.0.menus.borrow_mut().push(Registration {
            window,
            pid: None,
            instance: None,
            menu,
        });
        self.watch(connection, &sender);
        let (registrar, connection) = (self.clone(), connection.clone());
        glib::spawn_future_local(async move {
            let reply = connection
                .call_future(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "GetConnectionUnixProcessID",
                    Some(&(&sender,).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    -1,
                )
                .await;
            // An error means that the program has ended: the watch takes its menus away
            let Some(pid) = reply
                .ok()
                .and_then(|reply| reply.child_value(0).get::<u32>())
            else {
                return;
            };
            let instance = flatpak_instance(pid);
            for menu in registrar.0.menus.borrow_mut().iter_mut() {
                if menu.menu.service == sender {
                    menu.pid = Some(pid);
                    menu.instance = instance.clone();
                }
            }
            registrar.notify();
        });
    }

    fn forget(&self, gone: impl Fn(&Registration) -> bool) {
        self.0.menus.borrow_mut().retain(|menu| !gone(menu));
        self.notify();
    }

    fn watch(&self, connection: &gio::DBusConnection, sender: &str) {
        let watched = self
            .0
            .programs
            .borrow()
            .iter()
            .any(|(program, _)| program == sender);
        if watched {
            return;
        }
        let (weak, gone) = (Rc::downgrade(&self.0), sender.to_owned());
        let watch = crate::dbus::watch_name(
            connection,
            sender,
            |_| {},
            move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let program = {
                    let mut programs = inner.programs.borrow_mut();
                    let index = programs.iter().position(|(program, _)| *program == gone);
                    index.map(|index| programs.remove(index))
                };
                if let Some((_, watch)) = program {
                    watch.stop();
                }
                MenuRegistrar(inner).forget(|menu| menu.menu.service == gone);
            },
        );
        self.0
            .programs
            .borrow_mut()
            .push((sender.to_owned(), watch));
    }
}

/// The menus of the process of a window, or of its Flatpak instance
fn of_process(
    menus: &[Registration],
    pid: u32,
    instance: impl FnOnce() -> Option<String>,
) -> Vec<&Registration> {
    // 0 is a window whose process the compositor does not know
    if pid == 0 {
        return Vec::new();
    }
    let own: Vec<_> = menus.iter().filter(|menu| menu.pid == Some(pid)).collect();
    // Only a Flatpak needs the look into the files of the process
    if !own.is_empty() || menus.iter().all(|menu| menu.instance.is_none()) {
        return own;
    }
    let Some(instance) = instance() else {
        return own;
    };
    menus
        .iter()
        .filter(|menu| menu.instance.as_ref() == Some(&instance))
        .collect()
}

/// The menu for window `index` of the `count` windows of a process that has the menus `own`. With one menu for each
/// window they belong together in order. If not (a hidden window has a menu too), the last menu: an Electron app has
/// the same one for all its windows, unless it sets others
fn pick(own: &[&Registration], index: usize, count: usize) -> Option<MenuAddress> {
    let menu = if own.len() == count {
        own.get(index)
    } else {
        own.last()
    };
    menu.map(|menu| menu.menu.clone())
}

/// The Flatpak instance that a process belongs to. Flatpak puts this file into the root folder of the app and of its
/// bus proxy, and xdg-desktop-portal reads it in the same way
fn flatpak_instance(pid: u32) -> Option<String> {
    let info = std::fs::read_to_string(format!("/proc/{pid}/root/.flatpak-info")).ok()?;
    instance_id(&info)
}

fn instance_id(info: &str) -> Option<String> {
    let file = glib::KeyFile::new();
    file.load_from_data(info, glib::KeyFileFlags::NONE).ok()?;
    let id = file.string("Instance", "instance-id").ok()?;
    Some(id.to_string())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn menu(window: u32, pid: Option<u32>) -> Registration {
        Registration {
            window,
            pid,
            instance: None,
            menu: MenuAddress::new(":1.7", &format!("/com/canonical/menu/{window}")).unwrap(),
        }
    }

    #[test]
    fn the_process_leads_to_the_menu() {
        let menus = [menu(1, Some(10)), menu(2, Some(20)), menu(3, None)];
        assert_eq!(of_process(&menus, 20, || None), [&menus[1]]);
        assert!(of_process(&menus, 30, || None).is_empty());
        // The process of the window is not known
        assert!(of_process(&[menu(1, Some(0))], 0, || None).is_empty());
    }

    #[test]
    fn several_windows_of_a_process_have_their_menus_in_order() {
        let (first, second) = (menu(1, Some(10)), menu(2, Some(10)));
        let own = [&first, &second];
        assert_eq!(pick(&own, 0, 2), Some(first.menu.clone()));
        assert_eq!(pick(&own, 1, 2), Some(second.menu.clone()));
        // One of the two windows is hidden
        assert_eq!(pick(&own, 0, 1), Some(second.menu.clone()));
        assert_eq!(pick(&[], 0, 1), None);
    }

    #[test]
    fn a_flatpak_is_known_by_its_instance() {
        let info = "[Application]\nname=org.example.App\n\n[Instance]\ninstance-id=1234\n";
        assert_eq!(instance_id(info).as_deref(), Some("1234"));
        assert_eq!(instance_id("[Application]\nname=org.example.App\n"), None);
        let mut proxy = menu(1, Some(10));
        proxy.instance = Some("1234".into());
        let menus = [menu(2, Some(11)), proxy];
        assert_eq!(of_process(&menus, 20, || Some("1234".into())), [&menus[1]]);
        assert!(of_process(&menus, 20, || Some("99".into())).is_empty());
        assert!(of_process(&menus, 20, || None).is_empty());
    }

    async fn connect(address: &str) -> gio::DBusConnection {
        gio::DBusConnection::for_address_future(
            address,
            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
            None,
        )
        .await
        .unwrap()
    }

    async fn wait_until(done: impl Fn() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            glib::timeout_future(Duration::from_millis(10)).await;
        }
        panic!("it did not happen in time");
    }

    #[test]
    fn an_app_registers_and_its_end_takes_the_menu_away() {
        let Some((_serial, bus)) = crate::service_dialog::test_bus() else {
            eprintln!("dbus-daemon is missing; skipping the D-Bus test");
            return;
        };
        let address = bus.bus_address().unwrap().to_string();
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    let shell = connect(&address).await;
                    let app = connect(&address).await;
                    let registrar = MenuRegistrar(Rc::default());
                    registrar.serve(&shell);
                    let call = async |method: &str, args: glib::Variant| {
                        app.call_future(
                            shell.unique_name().as_deref(),
                            PATH,
                            NAME,
                            method,
                            Some(&args),
                            None,
                            gio::DBusCallFlags::NONE,
                            -1,
                        )
                        .await
                        .unwrap();
                    };
                    let path = |path: &str| glib::variant::ObjectPath::try_from(path).unwrap();
                    let own = || {
                        let menus = registrar.0.menus.borrow();
                        let own = of_process(&menus, std::process::id(), || None);
                        own.iter()
                            .map(|menu| menu.menu.path.clone())
                            .collect::<Vec<_>>()
                    };
                    call("RegisterWindow", (1u32, path("/menu/1")).to_variant()).await;
                    call("RegisterWindow", (2u32, path("/menu/2")).to_variant()).await;
                    wait_until(|| own() == ["/menu/1", "/menu/2"]).await;
                    // The same window with another menu
                    call("RegisterWindow", (1u32, path("/menu/3")).to_variant()).await;
                    wait_until(|| own() == ["/menu/2", "/menu/3"]).await;
                    call("UnregisterWindow", (2u32,).to_variant()).await;
                    assert_eq!(own(), ["/menu/3"]);

                    app.close_future().await.unwrap();
                    wait_until(|| registrar.0.menus.borrow().is_empty()).await;
                    assert!(registrar.0.programs.borrow().is_empty());
                    shell.close_future().await.unwrap();
                });
            })
            .unwrap();
        bus.down();
    }

    #[test]
    fn a_wrong_address_of_an_app_is_no_menu() {
        assert!(MenuAddress::new(":1.7", "/com/canonical/menu/1").is_some());
        assert!(MenuAddress::new("org.example.App", "/").is_some());
        assert!(MenuAddress::new("", "").is_none());
        assert!(MenuAddress::new("no name", "/menu").is_none());
        assert!(MenuAddress::new(":1.7", "menu").is_none());
    }
}
