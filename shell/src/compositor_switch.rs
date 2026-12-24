// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A switch that the compositor holds: Stay Awake (stay_awake.rs) and the automatic rotation. The control center,
//! the menu bar and System Settings show the same state. For a switch with the name X the compositor has the methods
//! GetX and SetX and the signal XChanged.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gtk4::{gio, glib, prelude::*};

use crate::extras::Listeners;

const NAME: &str = "org.buntos.Compositor";
const PATH: &str = "/org/buntos/Compositor";
const INTERFACE: &str = "org.buntos.Compositor1";

/// 스위치의 상태. 복제해도 같은 상태를 가리킨다
#[derive(Clone)]
pub struct CompositorSwitch(Rc<Inner>);

struct Inner {
    name: &'static str,
    /// 컴포지터가 이 스위치를 모르거나(예전 컴포지터) 아직 답하지 않았거나, 이 기기에 쓸 곳이 없으면 None
    on: Cell<Option<bool>>,
    proxy: RefCell<Option<gio::DBusProxy>>,
    /// XChanged 구독. 셸이 끝날 때까지 둔다
    subscription: RefCell<Option<gio::SignalSubscription>>,
    listeners: Listeners<CompositorSwitch>,
}

impl CompositorSwitch {
    pub fn start(name: &'static str) -> Self {
        let state = Self(Rc::new(Inner {
            name,
            on: Cell::new(None),
            proxy: RefCell::default(),
            subscription: RefCell::default(),
            listeners: Listeners::default(),
        }));
        let this = state.clone();
        gio::DBusProxy::for_bus(
            gio::BusType::Session,
            gio::DBusProxyFlags::DO_NOT_LOAD_PROPERTIES
                | gio::DBusProxyFlags::DO_NOT_CONNECT_SIGNALS,
            None,
            NAME,
            PATH,
            INTERFACE,
            gio::Cancellable::NONE,
            move |result| match result {
                Ok(proxy) => this.follow(proxy),
                Err(err) => eprintln!("bunt-shell: {NAME}: {err}"),
            },
        );
        state
    }

    /// 켜져 있는지. 없으면 None
    pub fn current(&self) -> Option<bool> {
        self.0.on.get()
    }

    /// 켜고 끈다. 바뀐 상태는 컴포지터가 알린다(XChanged)
    pub fn set(&self, on: bool) {
        let Some(proxy) = self.0.proxy.borrow().clone() else {
            return;
        };
        let this = self.clone();
        glib::spawn_future_local(async move {
            let args = (on,).to_variant();
            let method = format!("Set{}", this.0.name);
            let reply = proxy
                .call_future(
                    &method,
                    Some(&args),
                    gio::DBusCallFlags::NO_AUTO_START,
                    2000,
                )
                .await;
            if let Err(err) = reply {
                eprintln!("bunt-shell: {method}: {err}");
                // 눌러 바뀐 단추를 실제 상태로 되돌린다
                this.notify();
            }
        });
    }

    pub fn subscribe(&self, listener: impl Fn(&CompositorSwitch) + 'static) {
        listener(self);
        self.0.listeners.borrow_mut().push(Box::new(listener));
    }

    fn follow(&self, proxy: gio::DBusProxy) {
        let weak = Rc::downgrade(&self.0);
        // 프록시의 g-signal로는 컴포지터의 신호가 오지 않아(menubar.rs) 연결에 직접 구독한다
        let subscription = proxy.connection().subscribe_to_signal(
            Some(NAME),
            Some(INTERFACE),
            Some(&format!("{}Changed", self.0.name)),
            Some(PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(inner) = weak.upgrade() {
                    CompositorSwitch(inner).update(state(signal.parameters));
                }
            },
        );
        self.0.subscription.replace(Some(subscription));
        // 컴포지터가 (다시) 뜨면 다시 읽는다
        let weak = Rc::downgrade(&self.0);
        proxy.connect_notify_local(Some("g-name-owner"), move |_, _| {
            if let Some(inner) = weak.upgrade() {
                CompositorSwitch(inner).read();
            }
        });
        self.0.proxy.replace(Some(proxy));
        self.read();
    }

    fn read(&self) {
        let Some(proxy) = self.0.proxy.borrow().clone() else {
            return;
        };
        let this = self.clone();
        glib::spawn_future_local(async move {
            let reply = proxy
                .call_future(
                    &format!("Get{}", this.0.name),
                    None,
                    gio::DBusCallFlags::NO_AUTO_START,
                    2000,
                )
                .await;
            this.update(reply.ok().and_then(|reply| state(&reply)));
        });
    }

    fn update(&self, on: Option<bool>) {
        if self.0.on.replace(on) != on {
            self.notify();
        }
    }

    fn notify(&self) {
        for listener in self.0.listeners.borrow().iter() {
            listener(self);
        }
    }
}

/// The answer of GetX and the content of XChanged: "on", or "on" and "there is a use for it on this device"
fn state(reply: &glib::Variant) -> Option<bool> {
    match reply.get::<(bool, bool)>() {
        Some((on, available)) => available.then_some(on),
        None => reply.get::<(bool,)>().map(|(on,)| on),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_switch_without_a_use_has_no_state() {
        assert_eq!(state(&(true,).to_variant()), Some(true));
        assert_eq!(state(&(false,).to_variant()), Some(false));
        assert_eq!(state(&(true, true).to_variant()), Some(true));
        assert_eq!(state(&(false, true).to_variant()), Some(false));
        assert_eq!(state(&(true, false).to_variant()), None);
        assert_eq!(state(&("on",).to_variant()), None);
    }
}
