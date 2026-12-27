// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Tells a client of GTK's Wayland connection at once when events wait for it.
//!
//! GTK reads the socket. Events for objects that are not GTK's go to a queue of the wayland-client crate, and GTK does not
//! say that something is there. A timer looked every 50 ms: up to 50 ms late, and 20 wake-ups a second with nothing to
//! do. This GLib source looks at the queue each time the main loop is about to sleep and each time it wakes, which costs no
//! wake-up of its own. To watch the socket is not enough: GTK or the graphics driver can empty it first.
//!
//! All objects of a connection share that one queue, and the first `dispatch_pending` empties it for all of them into queues
//! of their own. So there is one source for the thread, and it calls every listener.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use gtk4::glib::{self, ffi};
use wayland_client::Connection;

/// Something else can also empty the shared queue (a roundtrip when a client starts). This slow look finds what is left
const SAFETY_NET: Duration = Duration::from_secs(5);

/// Handles the events of one client. false: the client is gone
type Listener = Rc<dyn Fn() -> bool>;

thread_local! {
    static CONNECTION: RefCell<Option<Connection>> = const { RefCell::new(None) };
    static LISTENERS: RefCell<Vec<Listener>> = const { RefCell::new(Vec::new()) };
    static WATCHING: Cell<bool> = const { Cell::new(false) };
}

/// Calls `listener` on this thread each time events may wait for it. It has to call `dispatch_pending` on its queue and
/// return false when it is not needed any more. All callers use GTK's own connection
pub fn watch(connection: &Connection, listener: impl Fn() -> bool + 'static) {
    LISTENERS.with_borrow_mut(|listeners| listeners.push(Rc::new(listener)));
    if WATCHING.replace(true) {
        return;
    }
    CONNECTION.set(Some(connection.clone()));
    // Safe: the functions match the types of GSourceFuncs and live as long as the program, and the source has no data.
    // GLib keeps the source after the unref
    unsafe {
        let source = ffi::g_source_new(
            (&raw const FUNCTIONS).cast_mut(),
            size_of::<ffi::GSource>() as u32,
        );
        ffi::g_source_set_name(source, c"bunt-wayland-events".as_ptr());
        ffi::g_source_attach(source, ffi::g_main_context_get_thread_default());
        ffi::g_source_unref(source);
    }
    glib::timeout_add_local(SAFETY_NET, || {
        call_listeners();
        glib::ControlFlow::Continue
    });
}

static FUNCTIONS: ffi::GSourceFuncs = ffi::GSourceFuncs {
    prepare: Some(prepare),
    check: Some(check),
    dispatch: Some(dispatch),
    finalize: None,
    closure_callback: None,
    closure_marshal: None,
};

/// Whether events wait in the shared queue. `prepare_read` gives nothing exactly then. The guard is dropped at once: GTK
/// reads the socket. Without a listener nothing would empty the queue, and the source would never rest
fn waiting() -> bool {
    if LISTENERS.with_borrow(Vec::is_empty) {
        return false;
    }
    CONNECTION.with_borrow(|connection| {
        connection
            .as_ref()
            .is_some_and(|connection| connection.prepare_read().is_none())
    })
}

/// Before the main loop sleeps
unsafe extern "C" fn prepare(_source: *mut ffi::GSource, timeout: *mut i32) -> ffi::gboolean {
    // Safe: GLib passes a place for the timeout. -1: this source needs no wake-up
    unsafe { *timeout = -1 };
    waiting().into()
}

/// After it woke
unsafe extern "C" fn check(_source: *mut ffi::GSource) -> ffi::gboolean {
    waiting().into()
}

unsafe extern "C" fn dispatch(
    _source: *mut ffi::GSource,
    _callback: ffi::GSourceFunc,
    _data: ffi::gpointer,
) -> ffi::gboolean {
    call_listeners();
    ffi::G_SOURCE_CONTINUE
}

fn call_listeners() {
    // A listener may add another one
    let listeners = LISTENERS.with_borrow(Clone::clone);
    let gone: Vec<Listener> = listeners
        .into_iter()
        .filter(|listener| !listener())
        .collect();
    if !gone.is_empty() {
        LISTENERS.with_borrow_mut(|listeners| {
            listeners.retain(|listener| !gone.iter().any(|gone| Rc::ptr_eq(listener, gone)));
        });
    }
}
