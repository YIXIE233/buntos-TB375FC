// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The menus that apps export for the menu bar.
//!
//! - Apps tell with `org_kde_kwin_appmenu` where on the session bus the menu of a window is. Chromium, Helium and
//!   Electron apps export their menu only if the compositor has this protocol, and the shell the D-Bus name
//!   `com.canonical.AppMenu.Registrar` (shell/src/menu_registrar.rs). Electron only looks whether the protocol is
//!   there, and gives the address to the registrar.
//! - The shell gets the address and the pid of each window with `bunt_appmenu_v1` (protocols/bunt-appmenu-v1.xml),
//!   together with the title and the app id (toplevels.rs). Only the shell sees that protocol.
//!
//! The compositor does not read the menu and does not check the address.

use std::sync::Mutex;

use smithay::{
    reexports::{
        wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
            backend::{ClientId, ObjectId},
            protocol::wl_surface::WlSurface,
        },
    },
    wayland::compositor::with_states,
};
use wayland_protocols_plasma::appmenu::server::{
    org_kde_kwin_appmenu::{self, OrgKdeKwinAppmenu},
    org_kde_kwin_appmenu_manager::{self, OrgKdeKwinAppmenuManager},
};

use crate::state::{BuntState, ClientState};

use protocol::bunt_appmenu_v1::{self, BuntAppmenuV1};

/// The server side of bunt_appmenu_v1, made from the XML as in osk.rs
mod protocol {
    #![allow(dead_code, non_camel_case_types, unused_unsafe, unused_variables)]
    #![allow(non_upper_case_globals, non_snake_case, unused_imports)]
    #![allow(missing_docs, clippy::all)]

    use smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::*;
    use smithay::reexports::wayland_server;
    use smithay::reexports::wayland_server::protocol::*;

    pub mod __interfaces {
        use smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::__interfaces::*;
        use smithay::reexports::wayland_server::backend as wayland_backend;
        use smithay::reexports::wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/bunt-appmenu-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("protocols/bunt-appmenu-v1.xml");

    // Cargo does not know the files that a proc macro reads
    const _: &str = include_str!("../protocols/bunt-appmenu-v1.xml");
}

/// Version of org_kde_kwin_appmenu_manager
const MANAGER_VERSION: u32 = 2;
/// Version of bunt_appmenu_v1
const VERSION: u32 = 1;

/// Where on the session bus a menu is. Both are empty without a menu
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuAddress {
    pub service: String,
    pub path: String,
}

/// The address of a surface, and the object that gave it: a surface can get a new object before the old one goes
#[derive(Default)]
struct SurfaceMenu(Mutex<Option<(ObjectId, MenuAddress)>>);

/// The menu that the app gave for this surface
pub fn menu_of(surface: &WlSurface) -> MenuAddress {
    with_states(surface, |states| {
        states
            .data_map
            .get::<SurfaceMenu>()
            .and_then(|menu| menu.0.lock().unwrap().clone())
            .map(|(_, address)| address)
            .unwrap_or_default()
    })
}

/// Data of an org_kde_kwin_appmenu object: its surface
pub struct MenuData {
    surface: Weak<WlSurface>,
}

pub trait AppmenuHandler {
    /// The address of the menu of a surface changed (menu_of)
    fn menu_changed(&mut self, surface: &WlSurface);
}

/// The shells that want to know the menus (bunt_appmenu_v1)
pub struct AppmenuState {
    watchers: Vec<BuntAppmenuV1>,
}

impl AppmenuState {
    pub fn new(display: &DisplayHandle) -> Self {
        open_for_apps::<BuntState>(display);
        display.create_global::<BuntState, BuntAppmenuV1, ()>(VERSION, ());
        Self {
            watchers: Vec::new(),
        }
    }

    /// Tells the client of `handle` the menu of that window. The caller sends `done`
    pub fn send(&self, handle: &ZwlrForeignToplevelHandleV1, pid: u32, menu: &MenuAddress) {
        for watcher in self
            .watchers
            .iter()
            .filter(|watcher| watcher.id().same_client_as(&handle.id()))
        {
            watcher.window_menu(handle, pid, menu.service.clone(), menu.path.clone());
        }
    }
}

/// Opens the protocol with which apps give the address of a menu
pub fn open_for_apps<D>(display: &DisplayHandle)
where
    D: GlobalDispatch<OrgKdeKwinAppmenuManager, ()>
        + Dispatch<OrgKdeKwinAppmenuManager, ()>
        + Dispatch<OrgKdeKwinAppmenu, MenuData>
        + 'static,
{
    display.create_global::<D, OrgKdeKwinAppmenuManager, ()>(MANAGER_VERSION, ());
}

impl<D> GlobalDispatch<OrgKdeKwinAppmenuManager, (), D> for AppmenuState
where
    D: GlobalDispatch<OrgKdeKwinAppmenuManager, ()>
        + Dispatch<OrgKdeKwinAppmenuManager, ()>
        + 'static,
{
    fn bind(
        _state: &mut D,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<OrgKdeKwinAppmenuManager>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }
}

impl<D> Dispatch<OrgKdeKwinAppmenuManager, (), D> for AppmenuState
where
    D: Dispatch<OrgKdeKwinAppmenuManager, ()> + Dispatch<OrgKdeKwinAppmenu, MenuData> + 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _resource: &OrgKdeKwinAppmenuManager,
        request: org_kde_kwin_appmenu_manager::Request,
        _data: &(),
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        if let org_kde_kwin_appmenu_manager::Request::Create { id, surface } = request {
            data_init.init(
                id,
                MenuData {
                    surface: surface.downgrade(),
                },
            );
        }
    }
}

impl<D> Dispatch<OrgKdeKwinAppmenu, MenuData, D> for AppmenuState
where
    D: Dispatch<OrgKdeKwinAppmenu, MenuData> + AppmenuHandler + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        resource: &OrgKdeKwinAppmenu,
        request: org_kde_kwin_appmenu::Request,
        data: &MenuData,
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        if let org_kde_kwin_appmenu::Request::SetAddress {
            service_name,
            object_path,
        } = request
            && let Ok(surface) = data.surface.upgrade()
        {
            with_states(&surface, |states| {
                let menu = states
                    .data_map
                    .get_or_insert_threadsafe(SurfaceMenu::default);
                *menu.0.lock().unwrap() = Some((
                    resource.id(),
                    MenuAddress {
                        service: service_name,
                        path: object_path,
                    },
                ));
            });
            state.menu_changed(&surface);
        }
    }

    /// The app takes the menu back, or it ends
    fn destroyed(state: &mut D, _client: ClientId, resource: &OrgKdeKwinAppmenu, data: &MenuData) {
        let Ok(surface) = data.surface.upgrade() else {
            return;
        };
        let removed = with_states(&surface, |states| {
            states.data_map.get::<SurfaceMenu>().is_some_and(|menu| {
                menu.0
                    .lock()
                    .unwrap()
                    .take_if(|(object, _)| *object == resource.id())
                    .is_some()
            })
        });
        if removed {
            state.menu_changed(&surface);
        }
    }
}

macro_rules! delegate_appmenu {
    ($ty: ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            wayland_protocols_plasma::appmenu::server::org_kde_kwin_appmenu_manager::OrgKdeKwinAppmenuManager: ()
        ] => $crate::appmenu::AppmenuState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            wayland_protocols_plasma::appmenu::server::org_kde_kwin_appmenu_manager::OrgKdeKwinAppmenuManager: ()
        ] => $crate::appmenu::AppmenuState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            wayland_protocols_plasma::appmenu::server::org_kde_kwin_appmenu::OrgKdeKwinAppmenu: $crate::appmenu::MenuData
        ] => $crate::appmenu::AppmenuState);
    };
}
// For the state of the test server too
#[cfg(test)]
pub(crate) use delegate_appmenu;
delegate_appmenu!(BuntState);

impl AppmenuHandler for BuntState {
    fn menu_changed(&mut self, surface: &WlSurface) {
        if let Some(window) = self.window_for_surface(surface) {
            self.refresh_window_info(&window);
        }
    }
}

/// Only the shell sees the menus of other apps, as with the list of windows (toplevels.rs)
fn may_use(client: Option<&ClientState>) -> bool {
    client.is_some_and(|data| data.privileged)
}

impl GlobalDispatch<BuntAppmenuV1, ()> for BuntState {
    fn bind(
        state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<BuntAppmenuV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let watcher = data_init.init(resource, ());
        state.appmenu.watchers.push(watcher.clone());
        // The windows that the client knows already
        state.send_window_menus(&watcher.id());
    }

    fn can_view(client: Client, _global_data: &()) -> bool {
        may_use(client.get_data::<ClientState>())
    }
}

impl Dispatch<BuntAppmenuV1, ()> for BuntState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &BuntAppmenuV1,
        request: bunt_appmenu_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            bunt_appmenu_v1::Request::Destroy => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &BuntAppmenuV1, _data: &()) {
        state.appmenu.watchers.retain(|watcher| watcher != resource);
    }
}

#[cfg(test)]
mod tests {
    use wayland_client::protocol::wl_compositor::WlCompositor;
    use wayland_protocols_plasma::appmenu::client::org_kde_kwin_appmenu_manager::OrgKdeKwinAppmenuManager as ClientManager;

    use super::*;
    use crate::testing::{Server, ServerOptions};

    fn address(service: &str, path: &str) -> MenuAddress {
        MenuAddress {
            service: service.into(),
            path: path.into(),
        }
    }

    #[test]
    fn an_app_sets_changes_and_removes_the_menu_of_a_surface() {
        let mut server = Server::new(
            None,
            ServerOptions {
                dmabuf_formats: None,
                blur: false,
            },
        );
        let mut client = server.connect();
        let compositor: WlCompositor = client.bind("wl_compositor", 5).unwrap();
        let manager: ClientManager = client.bind("org_kde_kwin_appmenu_manager", 2).unwrap();
        let surface = compositor.create_surface(&client.qh, ());
        let menu = manager.create(&surface, &client.qh, ());
        menu.set_address(":1.5".into(), "/menu/1".into());
        surface.commit();
        server.pump(&mut client);
        let on_server = server.state.surfaces[0].clone();
        assert_eq!(server.state.menu_changes.len(), 1);
        assert_eq!(menu_of(&on_server), address(":1.5", "/menu/1"));

        // The app makes a new object before it lets go of the old one
        let newer = manager.create(&surface, &client.qh, ());
        newer.set_address(":1.5".into(), "/menu/2".into());
        menu.release();
        server.pump(&mut client);
        assert_eq!(menu_of(&on_server), address(":1.5", "/menu/2"));
        assert_eq!(server.state.menu_changes.len(), 2);

        newer.release();
        server.pump(&mut client);
        assert_eq!(menu_of(&on_server), MenuAddress::default());
        assert_eq!(server.state.menu_changes.len(), 3);
        assert_eq!(client.protocol_error(), None);
    }

    #[test]
    fn a_menu_without_its_surface_is_ignored() {
        let mut server = Server::new(
            None,
            ServerOptions {
                dmabuf_formats: None,
                blur: false,
            },
        );
        let mut client = server.connect();
        let compositor: WlCompositor = client.bind("wl_compositor", 5).unwrap();
        let manager: ClientManager = client.bind("org_kde_kwin_appmenu_manager", 2).unwrap();
        let surface = compositor.create_surface(&client.qh, ());
        let menu = manager.create(&surface, &client.qh, ());
        surface.destroy();
        menu.set_address(":1.5".into(), "/menu/1".into());
        menu.release();
        server.pump(&mut client);
        assert!(server.state.menu_changes.is_empty());
        assert_eq!(client.protocol_error(), None);
    }

    #[test]
    fn only_the_shell_sees_the_menus_of_other_apps() {
        assert!(!may_use(None));
        assert!(!may_use(Some(&ClientState::default())));
        let shell = ClientState {
            privileged: true,
            ..ClientState::default()
        };
        assert!(may_use(Some(&shell)));
    }
}
