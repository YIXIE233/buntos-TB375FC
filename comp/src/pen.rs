// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The active pen (zwp_tablet_v2).
//!
//! - An app that knows the tablet protocol (GTK 4, Chromium) receives the pen itself: position, pressure, distance,
//!   tilt and buttons. For every other surface, and for the parts of the compositor that take the pointer (the
//!   screenshot selection, moving a window, drag and drop), the pen acts as the pointer: the tip is the left button,
//!   the first button of the pen the right one and the second the middle one. sway and KWin do the same.
//! - The surface is found in the same way as for the pointer and the fingers (surface_under), so a locked screen gives
//!   the pen nothing but the lock surfaces.
//! - The pen belongs to the built-in screen and uses the mapping of the touch screen (touch_location). The tilt turns
//!   with the screen too.
//! - From the first press to the last release all events go to the surface that was pressed. During that time
//!   [`PenGrab`] holds the pointer with the serial of the press, so that a move, a resize, a popup or a drag that the
//!   app asks for with that serial starts as it does for the pointer. When such a grab takes the pointer, the pen
//!   leaves the app and drives the grab.
//! - While the pen is near, the cursor is shown in its place. The app can set its image (set_cursor, cursor shape).
//! - Palm: the touch controller of the TB375FC drops the palm, and libinput ignores fingers around a pen that is near.
//!   There is nothing to do for it here.
//! - 144 Hz: at that rate the controller of the TB375FC sends no pen data, and the kernel driver reports nothing to
//!   user space (docs/tb375fc/pen-investigation.md). So the compositor cannot lower the rate when the pen comes near.
//!   The pen needs a rate of 120 Hz or less, and 120 Hz is the default. A change to that has to start in the driver.

use std::time::Instant;

use smithay::{
    backend::input::{
        ButtonState, Device, InputBackend, TabletToolCapabilities, TabletToolDescriptor,
        TabletToolEvent,
    },
    desktop::PopupPointerGrab,
    input::{
        Seat, SeatHandler,
        pointer::{
            AxisFrame, ButtonEvent, CursorImageStatus, Focus, GestureHoldBeginEvent,
            GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent,
            GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, GrabStartData, MotionEvent, PointerGrab, PointerHandle,
            PointerInnerHandle, RelativeMotionEvent,
        },
    },
    reexports::{
        wayland_protocols::wp::tablet::zv2::server::{
            zwp_tablet_tool_v2::ZwpTabletToolV2, zwp_tablet_v2::ZwpTabletV2,
        },
        wayland_server::{Dispatch, DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Point, SERIAL_COUNTER, Serial, Size, Transform},
    wayland::{
        compositor::CompositorHandler,
        tablet_manager::{
            TabletDescriptor, TabletHandle, TabletSeatHandler, TabletSeatTrait, TabletToolHandle,
            TabletToolUserData, TabletUserData,
        },
    },
};

use crate::state::BuntState;

/// linux/input-event-codes.h
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
/// The tip, in the list of what is pressed
pub(crate) const BTN_TOUCH: u32 = 0x14a;
const BTN_STYLUS: u32 = 0x14b;

/// What an event of the pen says, next to its position
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// It came near or moved
    Moved,
    /// It went out of reach
    Left,
    /// The tip ([`BTN_TOUCH`]) or a button
    Pressed(u32),
    Released(u32),
}

/// The values of the axes that the pen has. The others are None
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Axes {
    pub pressure: Option<f64>,
    pub distance: Option<f64>,
    /// In degrees, as seen on the screen
    pub tilt: Option<(f64, f64)>,
    pub rotation: Option<f64>,
    pub slider: Option<f64>,
    /// Degrees and clicks since the last event
    pub wheel: Option<(f64, i32)>,
}

/// One event of the pen
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reading {
    /// In global logical coordinates
    pub pos: Point<f64, Logical>,
    /// The time of the device (ms)
    pub time: u32,
    pub axes: Axes,
}

/// Who receives the pen
#[derive(Clone, Debug, PartialEq)]
enum Route {
    /// The surface, over the tablet protocol, and its global position
    App(WlSurface, Point<f64, Logical>),
    /// The pen acts as the pointer
    Pointer,
    /// Nobody, until all is released
    Nobody,
}

/// The tip or a button is pressed
#[derive(Debug)]
struct Held {
    route: Route,
    /// The tip and the buttons, in the order in which they were pressed
    down: Vec<u32>,
    /// A grab of the pointer (a move, a drag) took the pen from the app. The last release ends it
    taken: bool,
}

/// The pen that is near the screen
#[derive(Debug)]
struct Near {
    /// The input device
    device: String,
    descriptor: TabletToolDescriptor,
    tool: TabletToolHandle,
    tablet: TabletHandle,
    pos: Point<f64, Logical>,
    /// The surface that has the pen over the tablet protocol, and the axes that it knows
    focus: Option<(WlSurface, Axes)>,
    /// Where the last event went
    route: Route,
}

/// The state of the pen (BuntState::pen)
#[derive(Debug, Default)]
pub struct Pen {
    /// The input devices that are attached
    devices: Vec<(String, TabletDescriptor)>,
    near: Option<Near>,
    held: Option<Held>,
    /// The pen woke the screen: until it leaves, its events go nowhere (udev.rs, idle_event)
    swallowed: bool,
}

impl Pen {
    /// Whether the cursor is shown in the place of the pen
    pub fn is_near(&self) -> bool {
        self.near.is_some()
    }

    /// Whether an event belongs to a pen that woke the screen. `leaves`: the pen goes out of reach with it
    pub fn swallows(&mut self, leaves: bool) -> bool {
        let swallowed = self.swallowed;
        if leaves {
            self.swallowed = false;
        }
        swallowed
    }

    /// The surface that has the pen over the tablet protocol
    fn focus(&self) -> Option<&WlSurface> {
        self.near
            .as_ref()?
            .focus
            .as_ref()
            .map(|(surface, _)| surface)
    }
}

/// What the pen needs from the compositor. The tests have their own small one, because BuntState needs a GPU
pub(crate) trait PenHost:
    SeatHandler<KeyboardFocus = WlSurface, PointerFocus = WlSurface>
    + TabletSeatHandler
    + CompositorHandler
    + Dispatch<ZwpTabletV2, TabletUserData>
    + Dispatch<ZwpTabletToolV2, TabletToolUserData>
    + 'static
{
    fn pen(&mut self) -> &mut Pen;
    fn pen_seat(&self) -> Seat<Self>;
    fn pen_display(&self) -> DisplayHandle;

    /// The surface at `pos` and its global position
    fn pen_target(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)>;
    /// The compositor itself wants the pointer now (the screenshot selection)
    fn pen_wants_pointer(&self) -> bool;

    /// The pen moves the pointer or presses a button of it
    fn pen_moves_pointer(&mut self, pos: Point<f64, Logical>, time: u32);
    fn pen_clicks(&mut self, button: u32, state: ButtonState, time: u32);

    /// The pen moved, was pressed or was released on a surface that receives it over the tablet protocol. With
    /// `focus`, the press gives the keyboard to what is at `pos`
    fn pen_moved(&mut self, pos: Point<f64, Logical>);
    fn pen_pressed(&mut self, pos: Point<f64, Logical>, serial: Serial, focus: bool);
    fn pen_released(&mut self, pos: Point<f64, Logical>);
    /// The pen went out of reach
    fn pen_left(&mut self);
}

/// Holds the pointer while the pen is pressed on a surface that receives it over the tablet protocol. The app gets
/// nothing from the pointer in that time. `start_data` and the serial let the app start a move, a resize, a popup or
/// a drag (state.rs, check_grab)
pub(crate) struct PenGrab<D: SeatHandler> {
    start_data: GrabStartData<D>,
}

/// Events that go nowhere during a [`PenGrab`]
macro_rules! drop_events {
    ($($name:ident: $event:ty),* $(,)?) => {
        $(fn $name(&mut self, _: &mut D, _: &mut PointerInnerHandle<'_, D>, _: $event) {})*
    };
}

impl<D: SeatHandler + 'static> PointerGrab<D> for PenGrab<D> {
    fn motion(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        _focus: Option<(D::PointerFocus, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
    }

    fn relative_motion(
        &mut self,
        _data: &mut D,
        _handle: &mut PointerInnerHandle<'_, D>,
        _focus: Option<(D::PointerFocus, Point<f64, Logical>)>,
        _event: &RelativeMotionEvent,
    ) {
    }

    fn frame(&mut self, data: &mut D, handle: &mut PointerInnerHandle<'_, D>) {
        handle.frame(data);
    }

    drop_events! {
        button: &ButtonEvent,
        axis: AxisFrame,
        gesture_swipe_begin: &GestureSwipeBeginEvent,
        gesture_swipe_update: &GestureSwipeUpdateEvent,
        gesture_swipe_end: &GestureSwipeEndEvent,
        gesture_pinch_begin: &GesturePinchBeginEvent,
        gesture_pinch_update: &GesturePinchUpdateEvent,
        gesture_pinch_end: &GesturePinchEndEvent,
        gesture_hold_begin: &GestureHoldBeginEvent,
        gesture_hold_end: &GestureHoldEndEvent,
    }

    fn start_data(&self) -> &GrabStartData<D> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut D) {}
}

/// The button of the pointer for the tip or a button of the pen
fn pointer_button(button: u32) -> u32 {
    match button {
        BTN_TOUCH => BTN_LEFT,
        BTN_STYLUS => BTN_RIGHT,
        _ => BTN_MIDDLE,
    }
}

/// Turn the tilt from the panel to the screen, as to_global (touch.rs) turns the position
fn turn_tilt(tilt: (f64, f64), transform: Transform) -> (f64, f64) {
    let area: Size<f64, Logical> = Size::default();
    let turned = transform.transform_point_in(Point::<f64, Logical>::from(tilt), &area);
    (turned.x, turned.y)
}

fn pointer_of<D: PenHost>(state: &D) -> Option<PointerHandle<D>> {
    state.pen_seat().get_pointer()
}

/// A pen was attached
pub(crate) fn device_added<D: PenHost>(state: &mut D, id: String, tablet: TabletDescriptor) {
    let display = state.pen_display();
    state
        .pen_seat()
        .tablet_seat()
        .add_tablet::<D>(&display, &tablet);
    let devices = &mut state.pen().devices;
    devices.retain(|(known, _)| *known != id);
    devices.push((id, tablet));
}

/// A pen was removed. libinput lets a pen that is near leave first, but do not depend on it
pub(crate) fn device_removed<D: PenHost>(state: &mut D, id: &str, time: u32) {
    if state
        .pen()
        .near
        .as_ref()
        .is_some_and(|near| near.device == id)
    {
        leave(state, time);
    }
    let pen = state.pen();
    pen.swallowed = false;
    let Some(index) = pen.devices.iter().position(|(known, _)| known == id) else {
        return;
    };
    let (_, tablet) = pen.devices.swap_remove(index);
    let none_left = pen.devices.is_empty();
    let seat = state.pen_seat().tablet_seat();
    seat.remove_tablet(&tablet);
    if none_left {
        seat.clear_tools();
    }
}

/// Handle one event of the pen `tool` of the input device `device`
pub(crate) fn feed<D: PenHost>(
    state: &mut D,
    device: &str,
    tool: &TabletToolDescriptor,
    reading: &Reading,
    step: Step,
) {
    let is_near = state
        .pen()
        .near
        .as_ref()
        .is_some_and(|near| near.device == device);
    match step {
        Step::Left => {
            if is_near {
                leave(state, reading.time);
            }
            return;
        }
        // The press did not come here (a closed lid, a pen that woke the screen)
        Step::Released(_) if !is_near => return,
        _ => {}
    }
    if !arrive(state, device, tool, reading) {
        return;
    }
    follow_taken_grab(state, reading.time);
    moved(state, reading);
    match step {
        Step::Pressed(button) => pressed(state, button, reading.time),
        Step::Released(button) => released(state, button, reading.time),
        Step::Moved | Step::Left => {}
    }
}

/// Make the pen the one that is near. False if another one is, or if the device is not known
fn arrive<D: PenHost>(
    state: &mut D,
    device: &str,
    descriptor: &TabletToolDescriptor,
    reading: &Reading,
) -> bool {
    match &state.pen().near {
        Some(near) if near.device != device => return false,
        Some(near) if near.descriptor == *descriptor => return true,
        // The pen was turned around to its eraser
        Some(_) => leave(state, reading.time),
        None => {}
    }
    let seat = state.pen_seat().tablet_seat();
    let Some(tablet) = state
        .pen()
        .devices
        .iter()
        .find(|(id, _)| id == device)
        .and_then(|(_, tablet)| seat.get_tablet(tablet))
    else {
        return false;
    };
    let display = state.pen_display();
    let tool = seat.add_tool::<D>(state, &display, descriptor);
    state.pen().near = Some(Near {
        device: device.to_owned(),
        descriptor: descriptor.clone(),
        tool,
        tablet,
        pos: reading.pos,
        focus: None,
        route: Route::Pointer,
    });
    true
}

/// Who receives a pen that is not pressed, at `pos`
fn route_at<D: PenHost>(state: &mut D, pos: Point<f64, Logical>) -> Route {
    if state.pen_wants_pointer() {
        return Route::Pointer;
    }
    let Some((surface, origin)) = state.pen_target(pos) else {
        return Route::Pointer;
    };
    // An open menu holds the pointer. Its own app still receives the pen; for the others the pointer closes the menu.
    // Any other grab (the mouse moves a window) belongs to the pointer
    let held = pointer_of(state).and_then(|pointer| {
        pointer.with_grab(|_, grab| {
            !grab.is::<PopupPointerGrab<D>>()
                || !grab
                    .start_data()
                    .focus
                    .as_ref()
                    .is_some_and(|(root, _)| root.id().same_client_as(&surface.id()))
        })
    });
    if held == Some(true) {
        return Route::Pointer;
    }
    match &state.pen().near {
        Some(near) if near.tool.accepted_by(&surface, &near.tablet) => Route::App(surface, origin),
        _ => Route::Pointer,
    }
}

/// The app started a move, a resize or a drag with the press of the pen: take the pen from the app. From now on it
/// moves the pointer, and with it the grab
fn follow_taken_grab<D: PenHost>(state: &mut D, time: u32) {
    if !matches!(&state.pen().held, Some(held) if matches!(held.route, Route::App(..))) {
        return;
    }
    let taken = pointer_of(state).and_then(|pointer| {
        pointer.with_grab(|_, grab| !(grab.is::<PenGrab<D>>() || grab.is::<PopupPointerGrab<D>>()))
    });
    if taken != Some(true) {
        return;
    }
    leave_app(state, time);
    if let Some(held) = &mut state.pen().held {
        held.route = Route::Pointer;
        held.taken = true;
    }
}

/// The app loses the pen: up if the tip is down, and proximity_out
fn leave_app<D: PenHost>(state: &mut D, time: u32) {
    let Some(near) = &mut state.pen().near else {
        return;
    };
    if near.focus.take().is_none() {
        return;
    }
    near.tool.proximity_out(time);
    let descriptor = near.descriptor.clone();
    // Not the image of the app that the pen left
    state.tablet_tool_image(&descriptor, CursorImageStatus::default_named());
}

/// Put the pointer at `pos`, on no surface
fn park_pointer<D: PenHost>(state: &mut D, pos: Point<f64, Logical>, time: u32) {
    let Some(pointer) = pointer_of(state) else {
        return;
    };
    // The grab of a menu that is closed ends with the next motion and drops it (input.rs, pointer_moved)
    for _ in 0..2 {
        pointer.motion(
            state,
            None,
            &MotionEvent {
                location: pos,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        if pointer.current_location() == pos {
            break;
        }
    }
    pointer.frame(state);
}

fn moved<D: PenHost>(state: &mut D, reading: &Reading) {
    let Reading { pos, time, axes } = *reading;
    let held = state.pen().held.as_ref().map(|held| held.route.clone());
    let route = match held {
        // The surface is gone while the pen is pressed on it
        Some(Route::App(surface, _)) if !surface.is_alive() => {
            leave_app(state, time);
            Route::Nobody
        }
        Some(route) => route,
        None => route_at(state, pos),
    };
    if let Some(held) = &mut state.pen().held {
        held.route = route.clone();
    }
    if let Some(near) = &mut state.pen().near {
        near.pos = pos;
        near.route = route.clone();
    }
    match route {
        Route::App(surface, origin) => {
            state.pen_moved(pos);
            park_pointer(state, pos, time);
            send_motion(state, surface, origin, pos, axes, time);
        }
        Route::Pointer => {
            leave_app(state, time);
            state.pen_moves_pointer(pos, time);
        }
        Route::Nobody => park_pointer(state, pos, time),
    }
}

/// Send the position and the axes that changed to `surface`. If the pen comes from another surface, this sends the
/// proximity events first and then all axes
fn send_motion<D: PenHost>(
    state: &mut D,
    surface: WlSurface,
    origin: Point<f64, Logical>,
    pos: Point<f64, Logical>,
    axes: Axes,
    time: u32,
) {
    if state.pen().focus().is_some_and(|focus| *focus != surface) {
        leave_app(state, time);
    }
    let Some(near) = &mut state.pen().near else {
        return;
    };
    let motion = |near: &Near| {
        near.tool.motion(
            pos,
            Some((surface.clone(), origin)),
            &near.tablet,
            SERIAL_COUNTER.next_serial(),
            time,
        );
    };
    let known = match &near.focus {
        Some((_, known)) => *known,
        None => {
            // smithay sends proximity_in without the axes
            motion(near);
            Axes::default()
        }
    };
    let tool = &near.tool;
    if let Some(pressure) = axes.pressure.filter(|_| axes.pressure != known.pressure) {
        tool.pressure(pressure);
    }
    if let Some(distance) = axes.distance.filter(|_| axes.distance != known.distance) {
        tool.distance(distance);
    }
    if let Some(tilt) = axes.tilt.filter(|_| axes.tilt != known.tilt) {
        tool.tilt(tilt);
    }
    if let Some(rotation) = axes.rotation.filter(|_| axes.rotation != known.rotation) {
        tool.rotation(rotation);
    }
    if let Some(slider) = axes.slider.filter(|_| axes.slider != known.slider) {
        tool.slider_position(slider);
    }
    if let Some((degrees, clicks)) = axes.wheel {
        tool.wheel(degrees, clicks);
    }
    motion(near);
    near.focus = Some((surface, axes));
}

fn pressed<D: PenHost>(state: &mut D, button: u32, time: u32) {
    let Some((route, pos, tool)) = state
        .pen()
        .near
        .as_ref()
        .map(|near| (near.route.clone(), near.pos, near.tool.clone()))
    else {
        return;
    };
    let held = state.pen().held.get_or_insert_with(|| Held {
        route: route.clone(),
        down: Vec::new(),
        taken: false,
    });
    held.down.push(button);
    let taken = held.taken;
    match route {
        Route::App(surface, origin) => {
            let Some(pointer) = pointer_of(state) else {
                return;
            };
            let serial = SERIAL_COUNTER.next_serial();
            let free = !pointer.is_grabbed();
            state.pen_pressed(pos, serial, free);
            if free {
                let start_data = GrabStartData {
                    focus: Some((surface, origin)),
                    button: BTN_LEFT,
                    location: pos,
                };
                pointer.set_grab(state, PenGrab { start_data }, serial, Focus::Clear);
            }
            if button == BTN_TOUCH {
                tool.tip_down(serial, time);
            } else {
                tool.button(button, ButtonState::Pressed, serial, time);
            }
        }
        // A grab that took the pen from an app ends with the last release and needs no other button
        Route::Pointer if !taken => {
            state.pen_clicks(pointer_button(button), ButtonState::Pressed, time)
        }
        Route::Pointer | Route::Nobody => {}
    }
}

fn released<D: PenHost>(state: &mut D, button: u32, time: u32) {
    let pen = state.pen();
    let (Some(held), Some(near)) = (&mut pen.held, &pen.near) else {
        return;
    };
    let Some(index) = held.down.iter().position(|down| *down == button) else {
        return;
    };
    held.down.remove(index);
    let last = held.down.is_empty();
    let (route, taken) = (held.route.clone(), held.taken);
    let (pos, tool) = (near.pos, near.tool.clone());
    if last {
        pen.held = None;
    }
    match route {
        Route::App(..) => {
            if button == BTN_TOUCH {
                tool.tip_up(time);
            } else {
                let serial = SERIAL_COUNTER.next_serial();
                tool.button(button, ButtonState::Released, serial, time);
            }
            if last {
                state.pen_released(pos);
            }
        }
        Route::Pointer if taken => {
            if last {
                state.pen_clicks(BTN_LEFT, ButtonState::Released, time);
            }
        }
        Route::Pointer => state.pen_clicks(pointer_button(button), ButtonState::Released, time),
        Route::Nobody => {}
    }
    if last {
        end_pen_grab(state, time);
    }
}

fn end_pen_grab<D: PenHost>(state: &mut D, time: u32) {
    if let Some(pointer) = pointer_of(state)
        && pointer.with_grab(|_, grab| grab.is::<PenGrab<D>>()) == Some(true)
    {
        pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), time);
    }
}

/// The pen goes out of reach: release what is pressed, and leave the app
pub(crate) fn leave<D: PenHost>(state: &mut D, time: u32) {
    follow_taken_grab(state, time);
    let down = state
        .pen()
        .held
        .as_ref()
        .map(|held| held.down.clone())
        .unwrap_or_default();
    for button in down {
        released(state, button, time);
    }
    leave_app(state, time);
    let Some(near) = state.pen().near.take() else {
        return;
    };
    // The app under the pointer must not keep the hover of the pen. A grab of the mouse stays
    let free = pointer_of(state).is_some_and(|pointer| {
        pointer.with_grab(|_, grab| grab.is::<PopupPointerGrab<D>>()) != Some(false)
    });
    if free {
        park_pointer(state, near.pos, time);
    }
    state.pen_left();
}

/// Take the pen from the app (the screen locks). What is pressed goes nowhere until it is released
pub(crate) fn cancel<D: PenHost>(state: &mut D, time: u32) {
    leave_app(state, time);
    if let Some(held) = &mut state.pen().held
        && matches!(held.route, Route::App(..))
    {
        held.route = Route::Nobody;
    }
    end_pen_grab(state, time);
}

impl BuntState {
    /// An event of a pen (input.rs)
    pub(crate) fn on_pen<I: InputBackend, E: TabletToolEvent<I>>(&mut self, event: &E, step: Step) {
        let now = Instant::now();
        // This also keeps the frame rate up while the pen is used (udev.rs, frame_floor_frame)
        match step {
            Step::Pressed(button) => self.agent_guard.human.button(button, true, now),
            Step::Released(button) => self.agent_guard.human.button(button, false, now),
            Step::Moved | Step::Left => self.agent_guard.human.pointer(now),
        }
        let Some(pos) = self.touch_location::<I, E>(event) else {
            return;
        };
        let tool = event.tool();
        let has = |capability| tool.capabilities.contains(capability);
        let tilt = || turn_tilt(event.tilt(), self.touch_transform());
        let wheel = || (event.wheel_delta(), event.wheel_delta_discrete());
        let axes = Axes {
            pressure: has(TabletToolCapabilities::PRESSURE).then(|| event.pressure()),
            distance: has(TabletToolCapabilities::DISTANCE).then(|| event.distance()),
            tilt: has(TabletToolCapabilities::TILT).then(tilt),
            rotation: has(TabletToolCapabilities::ROTATION).then(|| event.rotation()),
            slider: has(TabletToolCapabilities::SLIDER).then(|| event.slider_position()),
            wheel: event.wheel_has_changed().then(wheel),
        };
        let reading = Reading {
            pos,
            time: event.time_msec(),
            axes,
        };
        feed(self, &event.device().id(), &tool, &reading, step);
    }

    pub(crate) fn pen_device_added<T: Device>(&mut self, device: &T) {
        tracing::info!("a pen is attached: {}", device.name());
        device_added(self, device.id(), TabletDescriptor::from(device));
    }

    pub(crate) fn pen_device_removed<T: Device>(&mut self, device: &T) {
        for button in self.pen.held.iter().flat_map(|held| &held.down) {
            self.agent_guard
                .human
                .button(*button, false, Instant::now());
        }
        let time = self.start_time.elapsed().as_millis() as u32;
        device_removed(self, &device.id(), time);
    }

    /// Next to cancel_touches (touch.rs): the screen locks
    pub(crate) fn cancel_pen(&mut self) {
        let time = self.start_time.elapsed().as_millis() as u32;
        cancel(self, time);
    }

    /// Next to cancel_touches: the built-in screen goes off. Do not wait for the pen to leave, because the touch
    /// controller goes off with the screen
    pub(crate) fn end_pen(&mut self) {
        let time = self.start_time.elapsed().as_millis() as u32;
        leave(self, time);
    }

    /// The pen woke the screen. Until it leaves, its events go nowhere, as with the finger that wakes the screen
    pub(crate) fn swallow_pen(&mut self) {
        self.end_pen();
        self.pen.swallowed = true;
    }
}

impl PenHost for BuntState {
    fn pen(&mut self) -> &mut Pen {
        &mut self.pen
    }

    fn pen_seat(&self) -> Seat<Self> {
        self.seat.clone()
    }

    fn pen_display(&self) -> DisplayHandle {
        self.display_handle.clone()
    }

    fn pen_target(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.surface_under(pos)
    }

    fn pen_wants_pointer(&self) -> bool {
        self.screenshot_area.is_some() || self.overview_takes_input()
    }

    fn pen_moves_pointer(&mut self, pos: Point<f64, Logical>, time: u32) {
        self.pointer_moved(pos, time);
    }

    fn pen_clicks(&mut self, button: u32, state: ButtonState, time: u32) {
        let _ = self.press_button(button, state, time);
    }

    fn pen_moved(&mut self, pos: Point<f64, Logical>) {
        // As pointer_moved (input.rs). During a stroke the hidden bars stay hidden (pen_pressed)
        if self.pen.held.is_none() {
            self.touch.pointer_moved();
        }
        self.update_bars(Some(pos));
    }

    fn pen_pressed(&mut self, pos: Point<f64, Logical>, serial: Serial, focus: bool) {
        // As press_button (input.rs)
        let focus_before = self.keyboard_focus();
        if self.session_lock.is_locked() {
            self.focus_lock_surface_at(pos);
        }
        if focus {
            self.focus_at(pos, serial);
        }
        let surface = self.surface_under(pos).map(|(surface, _)| surface);
        self.note_press(pos, surface.as_ref(), focus_before.as_ref());
        // A stroke that reaches the edge of the screen does not bring out a hidden bar
        if surface.is_some_and(|surface| self.bar_of_surface(&surface).is_none()) {
            self.touch.pointer_rests();
        }
    }

    fn pen_released(&mut self, pos: Point<f64, Logical>) {
        self.note_release(pos);
    }

    fn pen_left(&mut self) {
        // As after a finger: the pointer keeps its place, but it holds no bar and shows no cursor until it is used
        self.touch.pointer_rests();
        self.input_devices.touched();
        self.queue_redraw_all();
    }
}

/// The pen with real Wayland clients. The server is small: windows at fixed places, and the pointer as in input.rs.
/// It runs the same functions as BuntState (feed, cancel and the device functions), but not BuntState itself, because
/// that needs a GPU and a seat
#[cfg(test)]
mod tests {
    use std::{os::unix::net::UnixStream, sync::Arc};

    use smithay::{
        delegate_compositor, delegate_data_device, delegate_seat, delegate_tablet_manager,
        delegate_xdg_shell,
        desktop::{PopupKind, PopupManager, find_popup_root_surface},
        input::SeatState,
        reexports::wayland_server::{
            Client, Display,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_seat::WlSeat,
        },
        utils::Rectangle,
        wayland::{
            compositor::{CompositorClientState, CompositorState},
            selection::{
                SelectionHandler,
                data_device::{
                    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                },
            },
            shell::xdg::{
                PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            },
            tablet_manager::TabletManagerState,
        },
    };
    use wayland_client::{
        Connection, EventQueue, QueueHandle, WEnum, delegate_noop, event_created_child,
        protocol::{
            wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer, wl_pointer,
            wl_registry, wl_seat, wl_surface,
        },
    };
    use wayland_protocols::{
        wp::tablet::zv2::client::{
            zwp_tablet_manager_v2, zwp_tablet_pad_v2, zwp_tablet_seat_v2, zwp_tablet_tool_v2,
            zwp_tablet_v2,
        },
        xdg::shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base},
    };

    use super::*;
    use crate::touch::{native_size, to_global};

    const BTN_STYLUS2: u32 = 0x14c;
    const PEN: &str = "event7";

    struct Server {
        display: DisplayHandle,
        compositor: CompositorState,
        seat_state: SeatState<Server>,
        seat: Seat<Server>,
        shell: XdgShellState,
        data_device: DataDeviceState,
        popups: PopupManager,
        pen: Pen,
        /// In the order of creation
        surfaces: Vec<WlSurface>,
        /// The place of each surface, the top one first
        places: Vec<(WlSurface, Rectangle<f64, Logical>)>,
        /// While this is set, there is nothing else on the screen
        lock: Option<WlSurface>,
        wants_pointer: bool,
        /// The surfaces that got the keyboard with a press of the pen
        focused: Vec<WlSurface>,
        cursor: CursorImageStatus,
        /// Where the pointer was during a move of a window
        moves: Vec<(f64, f64)>,
        move_ended: bool,
        left: u32,
    }

    #[derive(Default)]
    struct ServerClient {
        compositor: CompositorClientState,
    }

    impl ClientData for ServerClient {
        fn initialized(&self, _client_id: ClientId) {}
        fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
    }

    impl CompositorHandler for Server {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor
        }

        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client.get_data::<ServerClient>().unwrap().compositor
        }

        fn new_surface(&mut self, surface: &WlSurface) {
            self.surfaces.push(surface.clone());
        }

        fn commit(&mut self, _surface: &WlSurface) {}
    }

    impl SeatHandler for Server {
        type KeyboardFocus = WlSurface;
        type PointerFocus = WlSurface;
        type TouchFocus = WlSurface;

        fn seat_state(&mut self) -> &mut SeatState<Self> {
            &mut self.seat_state
        }

        fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
            self.cursor = image;
        }
    }

    impl TabletSeatHandler for Server {
        fn tablet_tool_image(&mut self, _tool: &TabletToolDescriptor, image: CursorImageStatus) {
            self.cursor = image;
        }
    }

    impl SelectionHandler for Server {
        type SelectionUserData = ();
    }
    impl ClientDndGrabHandler for Server {}
    impl ServerDndGrabHandler for Server {}
    impl DataDeviceHandler for Server {
        fn data_device_state(&self) -> &DataDeviceState {
            &self.data_device
        }
    }

    impl XdgShellHandler for Server {
        fn xdg_shell_state(&mut self) -> &mut XdgShellState {
            &mut self.shell
        }

        fn new_toplevel(&mut self, _surface: ToplevelSurface) {}

        fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
            self.popups
                .track_popup(PopupKind::Xdg(surface))
                .expect("track the popup");
        }

        fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}

        /// As state.rs does it, without the keyboard
        fn grab(&mut self, surface: PopupSurface, _seat: WlSeat, serial: Serial) {
            let kind = PopupKind::Xdg(surface);
            let root = find_popup_root_surface(&kind).expect("a root");
            let seat = self.seat.clone();
            let grab = self
                .popups
                .grab_popup(root, kind, &seat, serial)
                .expect("a popup grab");
            let pointer = seat.get_pointer().unwrap();
            assert!(!pointer.is_grabbed() || pointer.has_grab(serial));
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }

        /// The checks of check_grab in state.rs, and a grab that ends as MoveSurfaceGrab does
        fn move_request(&mut self, surface: ToplevelSurface, _seat: WlSeat, serial: Serial) {
            let pointer = self.seat.get_pointer().unwrap();
            if !pointer.has_grab(serial) {
                return;
            }
            let start_data = pointer.grab_start_data().unwrap();
            let (focus, _) = start_data.focus.as_ref().unwrap();
            assert!(focus.id().same_client_as(&surface.wl_surface().id()));
            pointer.set_grab(self, MoveGrab { start_data }, serial, Focus::Clear);
        }
    }

    delegate_compositor!(Server);
    delegate_seat!(Server);
    delegate_xdg_shell!(Server);
    delegate_data_device!(Server);
    delegate_tablet_manager!(Server);

    struct MoveGrab {
        start_data: GrabStartData<Server>,
    }

    impl PointerGrab<Server> for MoveGrab {
        fn motion(
            &mut self,
            data: &mut Server,
            handle: &mut PointerInnerHandle<'_, Server>,
            _focus: Option<(WlSurface, Point<f64, Logical>)>,
            event: &MotionEvent,
        ) {
            handle.motion(data, None, event);
            data.moves.push((event.location.x, event.location.y));
        }

        fn button(
            &mut self,
            data: &mut Server,
            handle: &mut PointerInnerHandle<'_, Server>,
            event: &ButtonEvent,
        ) {
            handle.button(data, event);
            if !handle.current_pressed().contains(&BTN_LEFT) {
                data.move_ended = true;
                handle.unset_grab(self, data, event.serial, event.time, true);
            }
        }

        fn relative_motion(
            &mut self,
            _: &mut Server,
            _: &mut PointerInnerHandle<'_, Server>,
            _: Option<(WlSurface, Point<f64, Logical>)>,
            _: &RelativeMotionEvent,
        ) {
        }

        fn frame(&mut self, data: &mut Server, handle: &mut PointerInnerHandle<'_, Server>) {
            handle.frame(data);
        }

        fn axis(&mut self, _: &mut Server, _: &mut PointerInnerHandle<'_, Server>, _: AxisFrame) {}
        fn gesture_swipe_begin(
            &mut self,
            _: &mut Server,
            _: &mut PointerInnerHandle<'_, Server>,
            _: &GestureSwipeBeginEvent,
        ) {
        }
        fn gesture_swipe_update(
            &mut self,
            _: &mut Server,
            _: &mut PointerInnerHandle<'_, Server>,
            _: &GestureSwipeUpdateEvent,
        ) {
        }
        fn gesture_swipe_end(
            &mut self,
            _: &mut Server,
            _: &mut PointerInnerHandle<'_, Server>,
            _: &GestureSwipeEndEvent,
        ) {
        }
        fn gesture_pinch_begin(
            &mut self,
            _: &mut Server,
            _: &mut PointerInnerHandle<'_, Server>,
            _: &GesturePinchBeginEvent,
        ) {
        }
        fn gesture_pinch_update(
            &mut self,
            _: &mut Server,
            _: &mut PointerInnerHandle<'_, Server>,
            _: &GesturePinchUpdateEvent,
        ) {
        }
        fn gesture_pinch_end(
            &mut self,
            _: &mut Server,
            _: &mut PointerInnerHandle<'_, Server>,
            _: &GesturePinchEndEvent,
        ) {
        }
        fn gesture_hold_begin(
            &mut self,
            _: &mut Server,
            _: &mut PointerInnerHandle<'_, Server>,
            _: &GestureHoldBeginEvent,
        ) {
        }
        fn gesture_hold_end(
            &mut self,
            _: &mut Server,
            _: &mut PointerInnerHandle<'_, Server>,
            _: &GestureHoldEndEvent,
        ) {
        }

        fn start_data(&self) -> &GrabStartData<Server> {
            &self.start_data
        }

        fn unset(&mut self, _data: &mut Server) {}
    }

    impl PenHost for Server {
        fn pen(&mut self) -> &mut Pen {
            &mut self.pen
        }

        fn pen_seat(&self) -> Seat<Self> {
            self.seat.clone()
        }

        fn pen_display(&self) -> DisplayHandle {
            self.display.clone()
        }

        fn pen_target(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
            self.places
                .iter()
                .filter(|(surface, _)| self.lock.as_ref().is_none_or(|lock| lock == surface))
                .find(|(surface, place)| surface.is_alive() && place.contains(pos))
                .map(|(surface, place)| (surface.clone(), place.loc))
        }

        fn pen_wants_pointer(&self) -> bool {
            self.wants_pointer
        }

        fn pen_moves_pointer(&mut self, pos: Point<f64, Logical>, time: u32) {
            let pointer = self.seat.get_pointer().unwrap();
            let under = self.pen_target(pos);
            let event = MotionEvent {
                location: pos,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            };
            pointer.motion(self, under, &event);
            pointer.frame(self);
        }

        fn pen_clicks(&mut self, button: u32, state: ButtonState, time: u32) {
            let pointer = self.seat.get_pointer().unwrap();
            let serial = SERIAL_COUNTER.next_serial();
            pointer.button(
                self,
                &ButtonEvent {
                    button,
                    state,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
        }

        fn pen_moved(&mut self, _pos: Point<f64, Logical>) {}

        fn pen_pressed(&mut self, pos: Point<f64, Logical>, _serial: Serial, focus: bool) {
            if focus && let Some((surface, _)) = self.pen_target(pos) {
                self.focused.push(surface);
            }
        }

        fn pen_released(&mut self, _pos: Point<f64, Logical>) {}

        fn pen_left(&mut self) {
            self.left += 1;
        }
    }

    /// What a client got, one line for each event. Frames of the pointer are left out
    #[derive(Default)]
    struct Recorded {
        globals: Vec<(u32, String, u32)>,
        log: Vec<String>,
        /// The serial of the last press of the pen
        serial: u32,
        enter_serial: u32,
        tool: Option<zwp_tablet_tool_v2::ZwpTabletToolV2>,
    }

    impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Recorded {
        fn event(
            state: &mut Self,
            _: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                state.globals.push((name, interface, version));
            }
        }
    }

    impl wayland_client::Dispatch<wl_pointer::WlPointer, ()> for Recorded {
        fn event(
            state: &mut Self,
            _: &wl_pointer::WlPointer,
            event: wl_pointer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use wl_pointer::Event;
            state.log.push(match event {
                Event::Enter {
                    surface_x,
                    surface_y,
                    ..
                } => format!("pointer enter {surface_x},{surface_y}"),
                Event::Leave { .. } => "pointer leave".into(),
                Event::Motion {
                    surface_x,
                    surface_y,
                    ..
                } => format!("pointer motion {surface_x},{surface_y}"),
                Event::Button {
                    button,
                    state: WEnum::Value(pressed),
                    ..
                } => format!("pointer {pressed:?} {button:#x}"),
                _ => return,
            });
        }
    }

    impl wayland_client::Dispatch<zwp_tablet_seat_v2::ZwpTabletSeatV2, ()> for Recorded {
        fn event(
            state: &mut Self,
            _: &zwp_tablet_seat_v2::ZwpTabletSeatV2,
            event: zwp_tablet_seat_v2::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zwp_tablet_seat_v2::Event::ToolAdded { id } = event {
                state.tool = Some(id);
            }
        }

        event_created_child!(Recorded, zwp_tablet_seat_v2::ZwpTabletSeatV2, [
            zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (zwp_tablet_v2::ZwpTabletV2, ()),
            zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (zwp_tablet_tool_v2::ZwpTabletToolV2, ()),
            zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (zwp_tablet_pad_v2::ZwpTabletPadV2, ()),
        ]);
    }

    impl wayland_client::Dispatch<zwp_tablet_v2::ZwpTabletV2, ()> for Recorded {
        fn event(
            state: &mut Self,
            tablet: &zwp_tablet_v2::ZwpTabletV2,
            event: zwp_tablet_v2::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwp_tablet_v2::Event::Name { name } => state.log.push(format!("tablet {name}")),
                zwp_tablet_v2::Event::Removed => {
                    state.log.push("tablet removed".into());
                    tablet.destroy();
                }
                _ => {}
            }
        }
    }

    impl wayland_client::Dispatch<zwp_tablet_tool_v2::ZwpTabletToolV2, ()> for Recorded {
        fn event(
            state: &mut Self,
            tool: &zwp_tablet_tool_v2::ZwpTabletToolV2,
            event: zwp_tablet_tool_v2::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use zwp_tablet_tool_v2::Event;
            state.log.push(match event {
                Event::Type {
                    tool_type: WEnum::Value(kind),
                } => format!("tool {kind:?}"),
                Event::Capability {
                    capability: WEnum::Value(capability),
                } => format!("has {capability:?}"),
                Event::ProximityIn { serial, .. } => {
                    state.enter_serial = serial;
                    "in".into()
                }
                Event::ProximityOut => "out".into(),
                Event::Down { serial } => {
                    state.serial = serial;
                    "down".into()
                }
                Event::Up => "up".into(),
                Event::Motion { x, y } => format!("motion {x},{y}"),
                Event::Pressure { pressure } => format!("pressure {pressure}"),
                Event::Distance { distance } => format!("distance {distance}"),
                Event::Tilt { tilt_x, tilt_y } => format!("tilt {tilt_x},{tilt_y}"),
                Event::Button {
                    serial,
                    button,
                    state: WEnum::Value(pressed),
                } => {
                    state.serial = serial;
                    format!("{pressed:?} {button:#x}")
                }
                Event::Frame { .. } => "frame".into(),
                Event::Removed => {
                    tool.destroy();
                    "removed".into()
                }
                _ => return,
            });
        }
    }

    impl wayland_client::Dispatch<wl_data_device::WlDataDevice, ()> for Recorded {
        fn event(
            state: &mut Self,
            _: &wl_data_device::WlDataDevice,
            event: wl_data_device::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use wl_data_device::Event;
            state.log.push(match event {
                Event::Enter { x, y, .. } => format!("drag enter {x},{y}"),
                Event::Motion { x, y, .. } => format!("drag motion {x},{y}"),
                Event::Leave => "drag leave".into(),
                Event::Drop => "drop".into(),
                _ => return,
            });
        }

        event_created_child!(Recorded, wl_data_device::WlDataDevice, [
            wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
        ]);
    }

    impl wayland_client::Dispatch<xdg_popup::XdgPopup, ()> for Recorded {
        fn event(
            state: &mut Self,
            _: &xdg_popup::XdgPopup,
            event: xdg_popup::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_popup::Event::PopupDone = event {
                state.log.push("popup done".into());
            }
        }
    }

    delegate_noop!(Recorded: wl_compositor::WlCompositor);
    delegate_noop!(Recorded: wl_data_device_manager::WlDataDeviceManager);
    delegate_noop!(Recorded: xdg_positioner::XdgPositioner);
    delegate_noop!(Recorded: zwp_tablet_manager_v2::ZwpTabletManagerV2);
    delegate_noop!(Recorded: ignore wl_data_offer::WlDataOffer);
    delegate_noop!(Recorded: ignore wl_surface::WlSurface);
    delegate_noop!(Recorded: ignore wl_seat::WlSeat);
    delegate_noop!(Recorded: ignore xdg_wm_base::XdgWmBase);
    delegate_noop!(Recorded: ignore xdg_surface::XdgSurface);
    delegate_noop!(Recorded: ignore xdg_toplevel::XdgToplevel);
    delegate_noop!(Recorded: ignore zwp_tablet_pad_v2::ZwpTabletPadV2);

    struct App {
        conn: Connection,
        queue: EventQueue<Recorded>,
        data: Recorded,
        compositor: wl_compositor::WlCompositor,
        seat: wl_seat::WlSeat,
        shell: xdg_wm_base::XdgWmBase,
        drags: wl_data_device::WlDataDevice,
        /// The window of the app
        surface: wl_surface::WlSurface,
        xdg: xdg_surface::XdgSurface,
        toplevel: xdg_toplevel::XdgToplevel,
    }

    struct World {
        display: Display<Server>,
        server: Server,
        apps: Vec<App>,
        time: u32,
    }

    fn pen() -> TabletToolDescriptor {
        TabletToolDescriptor {
            tool_type: smithay::backend::input::TabletToolType::Pen,
            hardware_serial: 0,
            hardware_id_wacom: 0,
            capabilities: TabletToolCapabilities::PRESSURE
                | TabletToolCapabilities::DISTANCE
                | TabletToolCapabilities::TILT,
        }
    }

    fn tablet() -> TabletDescriptor {
        TabletDescriptor {
            name: "Novatek NT36532 Stylus".into(),
            usb_id: None,
            syspath: None,
        }
    }

    impl World {
        fn new() -> Self {
            let display = Display::<Server>::new().expect("wayland display");
            let dh = display.handle();
            let mut seat_state = SeatState::new();
            let mut seat = seat_state.new_wl_seat(&dh, "seat0");
            seat.add_pointer();
            TabletManagerState::new::<Server>(&dh);
            let server = Server {
                compositor: CompositorState::new::<Server>(&dh),
                seat_state,
                seat,
                shell: XdgShellState::new::<Server>(&dh),
                data_device: DataDeviceState::new::<Server>(&dh),
                popups: PopupManager::default(),
                pen: Pen::default(),
                surfaces: Vec::new(),
                places: Vec::new(),
                lock: None,
                wants_pointer: false,
                focused: Vec::new(),
                cursor: CursorImageStatus::default_named(),
                moves: Vec::new(),
                move_ended: false,
                left: 0,
                display: dh,
            };
            Self {
                display,
                server,
                apps: Vec::new(),
                time: 0,
            }
        }

        fn with_pen() -> Self {
            let mut world = Self::new();
            device_added(&mut world.server, PEN.into(), tablet());
            world
        }

        fn pump(&mut self) {
            for _ in 0..6 {
                for app in &mut self.apps {
                    let _ = app.conn.flush();
                }
                self.display
                    .dispatch_clients(&mut self.server)
                    .expect("server dispatch");
                self.server.popups.cleanup();
                self.display.flush_clients().expect("server flush");
                for app in &mut self.apps {
                    if let Some(guard) = app.conn.prepare_read() {
                        // WouldBlock if there is nothing
                        let _ = guard.read();
                    }
                    app.queue
                        .dispatch_pending(&mut app.data)
                        .expect("client dispatch");
                    assert!(app.conn.protocol_error().is_none());
                }
            }
        }

        /// Start an app with one window at `place`, over the others. With `knows_pens` it binds the tablet protocol
        fn app(&mut self, place: (f64, f64, f64, f64), knows_pens: bool) -> usize {
            let (ours, theirs) = UnixStream::pair().expect("socket pair");
            ours.set_nonblocking(true).unwrap();
            theirs.set_nonblocking(true).unwrap();
            self.display
                .handle()
                .insert_client(ours, Arc::new(ServerClient::default()))
                .expect("insert client");
            let conn = Connection::from_socket(theirs).expect("client connection");
            let mut queue = conn.new_event_queue();
            let qh = queue.handle();
            let registry = conn.display().get_registry(&qh, ());
            let mut data = Recorded::default();
            conn.flush().unwrap();
            self.display.dispatch_clients(&mut self.server).unwrap();
            self.display.flush_clients().unwrap();
            conn.prepare_read().unwrap().read().unwrap();
            queue.dispatch_pending(&mut data).unwrap();
            let name = |interface: &str| {
                let found = data.globals.iter().find(|(_, name, _)| name == interface);
                found.unwrap_or_else(|| panic!("no {interface}")).0
            };
            let compositor: wl_compositor::WlCompositor =
                registry.bind(name("wl_compositor"), 4, &qh, ());
            let seat: wl_seat::WlSeat = registry.bind(name("wl_seat"), 7, &qh, ());
            let shell: xdg_wm_base::XdgWmBase = registry.bind(name("xdg_wm_base"), 3, &qh, ());
            let manager: wl_data_device_manager::WlDataDeviceManager =
                registry.bind(name("wl_data_device_manager"), 3, &qh, ());
            let drags = manager.get_data_device(&seat, &qh, ());
            seat.get_pointer(&qh, ());
            if knows_pens {
                let tablets: zwp_tablet_manager_v2::ZwpTabletManagerV2 =
                    registry.bind(name("zwp_tablet_manager_v2"), 1, &qh, ());
                tablets.get_tablet_seat(&seat, &qh, ());
            }
            let surface = compositor.create_surface(&qh, ());
            let xdg = shell.get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg.get_toplevel(&qh, ());
            self.apps.push(App {
                conn,
                queue,
                data,
                compositor,
                seat,
                shell,
                drags,
                surface,
                xdg,
                toplevel,
            });
            self.pump();
            self.place(place);
            self.apps.len() - 1
        }

        /// Put the surface that was created last at `place`, over the others
        fn place(&mut self, (x, y, w, h): (f64, f64, f64, f64)) {
            let surface = self.server.surfaces.last().cloned().expect("a surface");
            let place = Rectangle::new((x, y).into(), (w, h).into());
            self.server.places.insert(0, (surface, place));
        }

        /// The app opens a menu at `place` with the serial of its last press
        fn menu(&mut self, app: usize, place: (f64, f64, f64, f64)) {
            let App {
                queue,
                data,
                compositor,
                seat,
                shell,
                xdg,
                ..
            } = &self.apps[app];
            let qh = queue.handle();
            let surface = compositor.create_surface(&qh, ());
            let positioner = shell.create_positioner(&qh, ());
            positioner.set_size(10, 10);
            positioner.set_anchor_rect(0, 0, 1, 1);
            let popup =
                shell
                    .get_xdg_surface(&surface, &qh, ())
                    .get_popup(Some(xdg), &positioner, &qh, ());
            popup.grab(seat, data.serial);
            self.pump();
            self.place(place);
        }

        fn feed(&mut self, at: (f64, f64), axes: Axes, step: Step) {
            self.time += 5;
            let reading = Reading {
                pos: at.into(),
                time: self.time,
                axes,
            };
            feed(&mut self.server, PEN, &pen(), &reading, step);
            self.pump();
        }

        fn hover(&mut self, x: f64, y: f64) {
            self.feed((x, y), Axes::default(), Step::Moved);
        }

        fn press(&mut self, x: f64, y: f64, button: u32) {
            self.feed((x, y), Axes::default(), Step::Pressed(button));
        }

        fn release(&mut self, x: f64, y: f64, button: u32) {
            self.feed((x, y), Axes::default(), Step::Released(button));
        }

        fn leave(&mut self) {
            self.feed((0.0, 0.0), Axes::default(), Step::Left);
        }

        /// What the app got since the last call
        fn take(&mut self, app: usize) -> Vec<String> {
            std::mem::take(&mut self.apps[app].data.log)
        }

        /// The same without frames
        fn got(&mut self, app: usize) -> Vec<String> {
            let mut log = self.take(app);
            log.retain(|line| line != "frame");
            log
        }

        fn grabbed(&self) -> bool {
            self.server.seat.get_pointer().unwrap().is_grabbed()
        }

        fn surface(&self, app: usize) -> WlSurface {
            self.server.surfaces[app].clone()
        }
    }

    const LEFT_HALF: (f64, f64, f64, f64) = (0.0, 0.0, 500.0, 800.0);
    const RIGHT_HALF: (f64, f64, f64, f64) = (500.0, 0.0, 500.0, 800.0);

    #[test]
    fn an_app_receives_the_whole_stroke() {
        let mut world = World::with_pen();
        let app = world.app((100.0, 50.0, 500.0, 500.0), true);
        assert_eq!(world.take(app), ["tablet Novatek NT36532 Stylus"]);

        let hover = Axes {
            pressure: Some(0.0),
            distance: Some(1.0),
            tilt: Some((30.0, -10.0)),
            ..Axes::default()
        };
        world.feed((110.5, 70.25), hover, Step::Moved);
        assert_eq!(
            world.take(app),
            [
                "tool Pen",
                "has Pressure",
                "has Distance",
                "has Tilt",
                "in",
                "motion 10.5,20.25",
                "frame",
                "motion 10.5,20.25",
                "pressure 0",
                "distance 65535",
                "tilt 30,-10",
                "frame",
            ]
        );

        // Only the axes that changed
        let contact = Axes {
            pressure: Some(0.5),
            distance: Some(0.0),
            ..hover
        };
        world.feed((111.0, 71.0), contact, Step::Pressed(BTN_TOUCH));
        assert_eq!(
            world.take(app),
            [
                "motion 11,21",
                "pressure 32768",
                "distance 0",
                "frame",
                "down",
                "frame"
            ]
        );
        assert!(world.grabbed());
        assert_eq!(world.server.focused, [world.surface(app)]);

        world.feed((120.0, 80.0), contact, Step::Moved);
        assert_eq!(world.take(app), ["motion 20,30", "frame"]);
        world.feed((120.0, 80.0), hover, Step::Released(BTN_TOUCH));
        assert_eq!(
            world.take(app),
            [
                "motion 20,30",
                "pressure 0",
                "distance 65535",
                "frame",
                "up",
                "frame"
            ]
        );
        assert!(!world.grabbed());

        world.feed((120.0, 80.0), hover, Step::Pressed(BTN_STYLUS2));
        world.feed((120.0, 80.0), hover, Step::Released(BTN_STYLUS2));
        assert_eq!(
            world.got(app),
            [
                "motion 20,30",
                "Pressed 0x14c",
                "motion 20,30",
                "Released 0x14c"
            ]
        );
        assert!(world.server.pen.is_near());
        world.leave();
        assert_eq!(world.take(app), ["out", "frame"]);
        assert!(!world.server.pen.is_near());
        assert_eq!(world.server.left, 1);
    }

    /// The built-in screen (2944x1840 at 225 %, next to another screen) in the four rotations: the app gets the point
    /// that the screen shows under the pen, and the tilt in the direction that the screen shows
    #[test]
    fn the_pen_follows_the_rotation_of_the_screen() {
        // A point of the panel, as a part of its width and height
        let (u, v) = (0.25, 0.4);
        type Shown = fn(f64, f64, f64, f64) -> (f64, f64);
        let turns: [(Transform, Shown, &str); 4] = [
            (Transform::Normal, |u, v, w, h| (u * w, v * h), "tilt 30,10"),
            (
                Transform::_90,
                |u, v, w, h| ((1.0 - v) * w, u * h),
                "tilt -10,30",
            ),
            (
                Transform::_180,
                |u, v, w, h| ((1.0 - u) * w, (1.0 - v) * h),
                "tilt -30,-10",
            ),
            (
                Transform::_270,
                |u, v, w, h| (v * w, (1.0 - u) * h),
                "tilt 10,-30",
            ),
        ];
        for (transform, shown, tilt) in turns {
            let mut world = World::with_pen();
            let app = world.app((1950.0, 30.0, 1400.0, 1400.0), true);
            world.take(app);
            let visible: Size<i32, Logical> = transform.transform_size(Size::from((1309, 818)));
            let screen = Rectangle::new((1920, 0).into(), visible);
            // As touch_location (touch.rs)
            let native = native_size(transform, visible).to_f64();
            let pos = to_global((u * native.w, v * native.h).into(), transform, screen);
            let axes = Axes {
                tilt: Some(turn_tilt((30.0, 10.0), transform)),
                ..Axes::default()
            };
            world.feed((pos.x, pos.y), axes, Step::Moved);
            let log = world.got(app);
            let (x, y) = shown(u, v, f64::from(visible.w), f64::from(visible.h));
            let (x, y) = (x + 1920.0 - 1950.0, y - 30.0);
            let motion = log[log.len() - 2].strip_prefix("motion ").unwrap();
            let (got_x, got_y) = motion.split_once(',').unwrap();
            let near = |got: &str, want: f64| (got.parse::<f64>().unwrap() - want).abs() < 0.01;
            assert!(
                near(got_x, x) && near(got_y, y),
                "{transform:?}: {motion} is not {x},{y}"
            );
            assert_eq!(log[log.len() - 1], tilt, "{transform:?}");
        }
    }

    #[test]
    fn an_app_without_the_protocol_gets_the_pointer() {
        let mut world = World::with_pen();
        let old = world.app(LEFT_HALF, false);
        let new = world.app(RIGHT_HALF, true);
        world.take(new);

        world.hover(10.0, 20.0);
        world.press(10.0, 20.0, BTN_TOUCH);
        // The implicit grab of the pointer: the drag goes on over the other window
        world.hover(600.0, 30.0);
        world.release(600.0, 30.0, BTN_TOUCH);
        assert_eq!(
            world.take(old),
            [
                "pointer enter 10,20",
                "pointer motion 10,20",
                "pointer Pressed 0x110",
                "pointer motion 600,30",
                "pointer motion 600,30",
                "pointer Released 0x110",
            ]
        );
        // The tool was announced to the other app, but it got no event of it
        assert!(!world.take(new).contains(&"in".to_owned()));

        world.hover(610.0, 40.0);
        assert_eq!(world.take(old), ["pointer leave"]);
        assert_eq!(world.got(new), ["in", "motion 110,40", "motion 110,40"]);
        world.hover(20.0, 30.0);
        assert_eq!(world.take(new), ["out", "frame"]);
        assert_eq!(world.take(old), ["pointer enter 20,30"]);

        for (button, name) in [(BTN_STYLUS, "0x111"), (BTN_STYLUS2, "0x112")] {
            world.press(20.0, 30.0, button);
            world.release(20.0, 30.0, button);
            let log = world.take(old);
            assert!(log.contains(&format!("pointer Pressed {name}")), "{log:?}");
            assert!(log.contains(&format!("pointer Released {name}")), "{log:?}");
        }
        // No hover stays behind
        world.leave();
        assert_eq!(world.take(old), ["pointer leave"]);
    }

    #[test]
    fn a_stroke_stays_with_the_window_where_it_began() {
        let mut world = World::with_pen();
        let left = world.app(LEFT_HALF, true);
        let right = world.app(RIGHT_HALF, true);
        world.press(490.0, 10.0, BTN_TOUCH);
        world.take(left);
        world.take(right);

        world.hover(700.0, 10.0);
        world.press(700.0, 10.0, BTN_STYLUS);
        world.release(700.0, 10.0, BTN_TOUCH);
        // The button is still down
        world.hover(710.0, 10.0);
        world.release(710.0, 10.0, BTN_STYLUS);
        assert_eq!(
            world.got(left),
            [
                "motion 700,10",
                "motion 700,10",
                "Pressed 0x14b",
                "motion 700,10",
                "up",
                "motion 710,10",
                "motion 710,10",
                "Released 0x14b",
            ]
        );
        assert_eq!(world.got(right), [""; 0]);
        assert_eq!(world.server.focused, [world.surface(left)]);

        world.hover(710.0, 10.0);
        assert_eq!(world.got(left), ["out"]);
        assert_eq!(world.got(right), ["in", "motion 210,10", "motion 210,10"]);
    }

    #[test]
    fn a_locked_screen_takes_the_pen_from_the_apps() {
        for knows_pens in [true, false] {
            let mut world = World::with_pen();
            let app = world.app(LEFT_HALF, knows_pens);
            let lock = world.app((0.0, 0.0, 1000.0, 800.0), true);
            // The window is over the place of the lock surface, so only the lock keeps the pen from it
            world.server.places.reverse();
            world.press(10.0, 10.0, BTN_TOUCH);
            world.take(app);

            // As enter_locked (session_lock.rs)
            let pointer = world.server.seat.get_pointer().unwrap();
            pointer.unset_grab(&mut world.server, SERIAL_COUNTER.next_serial(), 0);
            cancel(&mut world.server, 0);
            let surface = world.surface(lock);
            world.server.lock = Some(surface.clone());
            world.server.pen_moves_pointer((10.0, 10.0).into(), 0);
            world.pump();
            let log = world.got(app);
            if knows_pens {
                assert_eq!(log, ["up", "out"]);
            } else {
                assert_eq!(log.last().unwrap(), "pointer leave");
            }
            world.take(lock);

            world.hover(20.0, 20.0);
            world.release(20.0, 20.0, BTN_TOUCH);
            let log = world.take(lock);
            assert!(!log.contains(&"down".to_owned()), "{log:?}");
            world.press(30.0, 30.0, BTN_TOUCH);
            world.release(30.0, 30.0, BTN_TOUCH);
            let log = world.take(lock);
            assert!(log.contains(&"in".to_owned()), "{log:?}");
            assert!(log.contains(&"down".to_owned()), "{log:?}");
            assert_eq!(world.take(app), [""; 0], "events under the lock");
            assert_eq!(world.server.focused.last(), Some(&surface));
        }
    }

    #[test]
    fn removing_the_pen_ends_the_stroke() {
        let mut world = World::new();
        // This app is there before the pen, the other one comes later
        let first = world.app(LEFT_HALF, true);
        assert_eq!(world.take(first), [""; 0]);
        device_added(&mut world.server, PEN.into(), tablet());
        world.pump();
        assert_eq!(world.take(first), ["tablet Novatek NT36532 Stylus"]);
        world.press(10.0, 10.0, BTN_TOUCH);
        let second = world.app(RIGHT_HALF, true);
        assert_eq!(
            world.take(second)[..2],
            ["tablet Novatek NT36532 Stylus", "tool Pen"]
        );
        world.take(first);

        device_removed(&mut world.server, PEN, 50);
        world.pump();
        assert_eq!(world.got(first), ["up", "out", "tablet removed", "removed"]);
        assert_eq!(world.got(second), ["tablet removed", "removed"]);
        assert!(!world.server.pen.is_near());
        assert!(!world.grabbed());

        // Events that come after it do nothing, and the pen works again when it is back
        world.press(10.0, 10.0, BTN_TOUCH);
        assert_eq!(world.take(first), [""; 0]);
        device_added(&mut world.server, PEN.into(), tablet());
        world.press(10.0, 10.0, BTN_TOUCH);
        let log = world.got(first);
        assert_eq!(log[0], "tablet Novatek NT36532 Stylus");
        assert_eq!(log.last().unwrap(), "down");
    }

    #[test]
    fn a_window_that_closes_under_the_pen_gives_it_up() {
        let mut world = World::with_pen();
        let below = world.app(LEFT_HALF, true);
        let above = world.app(LEFT_HALF, true);
        world.press(10.0, 10.0, BTN_TOUCH);
        world.take(above);
        let close = |world: &mut World, app: usize| {
            world.apps[app].toplevel.destroy();
            world.apps[app].xdg.destroy();
            world.apps[app].surface.destroy();
            world.pump();
        };
        close(&mut world, above);
        world.take(below);
        world.hover(20.0, 20.0);
        assert_eq!(world.got(above), ["up", "out"]);
        world.release(20.0, 20.0, BTN_TOUCH);
        assert!(!world.grabbed());
        // The rest of the stroke does not go to the window below
        assert_eq!(world.got(below), [""; 0]);
        world.hover(30.0, 30.0);
        assert_eq!(world.got(below), ["in", "motion 30,30", "motion 30,30"]);
        close(&mut world, below);
        world.hover(40.0, 40.0);
        assert_eq!(world.got(below), ["out"]);
    }

    #[test]
    fn a_menu_opens_and_closes_with_the_pen() {
        for (other_knows, closes_with) in [(true, BTN_TOUCH), (false, BTN_STYLUS)] {
            let mut world = World::with_pen();
            let other = world.app(RIGHT_HALF, other_knows);
            let app = world.app(LEFT_HALF, true);
            world.press(10.0, 10.0, BTN_STYLUS);
            world.menu(app, (20.0, 20.0, 100.0, 100.0));
            assert!(world.grabbed());
            assert_eq!(world.got(app).last().unwrap(), "Pressed 0x14b");
            world.release(10.0, 10.0, BTN_STYLUS);
            assert!(world.grabbed(), "the menu keeps the pointer");
            assert_eq!(world.got(app), ["motion 10,10", "Released 0x14b"]);

            world.press(30.0, 40.0, BTN_TOUCH);
            world.release(30.0, 40.0, BTN_TOUCH);
            assert_eq!(
                world.got(app),
                [
                    "out",
                    "in",
                    "motion 10,20",
                    "motion 10,20",
                    "down",
                    "motion 10,20",
                    "up"
                ]
            );
            assert!(world.grabbed());

            // A press on another app closes it, as with the mouse
            world.take(other);
            world.press(600.0, 10.0, closes_with);
            world.release(600.0, 10.0, closes_with);
            assert_eq!(world.got(app), ["out", "popup done"]);
            assert!(!world.grabbed());
            world.take(other);
            world.hover(610.0, 10.0);
            assert_eq!(world.got(other).contains(&"in".to_owned()), other_knows);
        }
    }

    #[test]
    fn an_app_moves_its_window_with_the_pen() {
        let mut world = World::with_pen();
        let app = world.app(LEFT_HALF, true);
        world.press(10.0, 10.0, BTN_TOUCH);
        world.take(app);
        let App {
            toplevel,
            seat,
            data,
            ..
        } = &world.apps[app];
        toplevel._move(seat, data.serial);
        world.pump();
        world.server.moves.clear();
        world.hover(50.0, 60.0);
        assert_eq!(world.got(app), ["up", "out"]);
        world.release(70.0, 80.0, BTN_TOUCH);
        assert_eq!(world.server.moves, [(50.0, 60.0), (70.0, 80.0)]);
        assert!(world.server.move_ended);
        assert!(!world.grabbed());
        // smithay gives the pointer back to the window when the grab ends. The next event of the pen takes it away
        assert_eq!(world.got(app), ["pointer enter 70,80"]);
        world.hover(70.0, 80.0);
        assert_eq!(
            world.got(app),
            ["pointer leave", "in", "motion 70,80", "motion 70,80"]
        );

        // The serial of a stroke that ended starts nothing
        let App {
            toplevel,
            seat,
            data,
            ..
        } = &world.apps[app];
        toplevel._move(seat, data.serial);
        world.pump();
        assert!(!world.grabbed());
    }

    #[test]
    fn a_drag_follows_the_pen() {
        let mut world = World::with_pen();
        let app = world.app(LEFT_HALF, true);
        world.press(10.0, 10.0, BTN_TOUCH);
        world.take(app);
        let App {
            drags,
            surface,
            data,
            ..
        } = &world.apps[app];
        drags.start_drag(None, surface, None, data.serial);
        world.pump();
        world.hover(50.0, 60.0);
        world.hover(51.0, 61.0);
        world.release(51.0, 61.0, BTN_TOUCH);
        let mut log = world.got(app);
        log.dedup();
        assert_eq!(
            log,
            [
                "up",
                "out",
                "drag enter 50,60",
                "drag motion 51,61",
                "drag leave",
                "pointer enter 51,61"
            ]
        );
        assert!(!world.grabbed());
    }

    #[test]
    fn the_app_with_the_pen_sets_the_cursor() {
        let mut world = World::with_pen();
        let left = world.app(LEFT_HALF, true);
        let right = world.app(RIGHT_HALF, true);
        world.hover(10.0, 10.0);
        let hide = |world: &mut World, app: usize| {
            let data = &world.apps[app].data;
            let tool = data.tool.as_ref().unwrap();
            tool.set_cursor(data.enter_serial, None, 0, 0);
            world.pump();
        };
        hide(&mut world, right);
        assert_eq!(world.server.cursor, CursorImageStatus::default_named());
        hide(&mut world, left);
        assert_eq!(world.server.cursor, CursorImageStatus::Hidden);
        world.hover(600.0, 10.0);
        assert_eq!(world.server.cursor, CursorImageStatus::default_named());
        hide(&mut world, right);
        assert_eq!(world.server.cursor, CursorImageStatus::Hidden);
        world.leave();
        assert_eq!(world.server.cursor, CursorImageStatus::default_named());
    }

    #[test]
    fn the_screenshot_selection_and_a_second_pen_do_not_reach_the_app() {
        let mut world = World::with_pen();
        let app = world.app(LEFT_HALF, true);
        // The press was dropped (a closed lid, a screen that was off)
        world.release(10.0, 10.0, BTN_TOUCH);
        assert!(!world.server.pen.is_near());
        world.hover(10.0, 10.0);
        world.take(app);

        world.server.wants_pointer = true;
        world.hover(20.0, 20.0);
        assert_eq!(world.got(app), ["out", "pointer enter 20,20"]);
        world.server.wants_pointer = false;
        world.hover(20.0, 20.0);
        world.take(app);

        let other = TabletDescriptor {
            name: "Another tablet".into(),
            ..tablet()
        };
        device_added(&mut world.server, "event9".into(), other);
        let reading = Reading {
            pos: (30.0, 30.0).into(),
            time: 0,
            axes: Axes::default(),
        };
        feed(
            &mut world.server,
            "event9",
            &pen(),
            &reading,
            Step::Pressed(BTN_TOUCH),
        );
        world.pump();
        assert_eq!(world.take(app), ["tablet Another tablet"]);
        // The tool stays while a tablet is left
        device_removed(&mut world.server, PEN, 0);
        world.pump();
        assert_eq!(world.got(app), ["out", "tablet removed"]);
    }

    #[test]
    fn a_pen_that_wakes_the_screen_is_swallowed_until_it_leaves() {
        let mut pen = Pen::default();
        assert!(!pen.swallows(false));
        pen.swallowed = true;
        assert!(pen.swallows(false));
        assert!(pen.swallows(true));
        assert!(!pen.swallows(false));
    }
}
