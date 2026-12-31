// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Workspaces: a fixed number of places for windows, next to each other. All screens show the same one.
//!
//! - The windows of the workspace that is shown are in the space. The others are in the list of hidden windows
//!   (windows.rs, `Hidden::Workspace`), as minimized windows are, so they get no input and draw no frames.
//! - A swipe with three fingers (gestures.rs), a shortcut, or the shell (SwitchWorkspace) goes to another one. A window
//!   that gets the keyboard (Dock, ⌘⇥) brings its own workspace with it.
//! - Only the windows slide. The wallpaper, the bars and the agent terminal stay where they are. The other workspace
//!   counts at once; the slide is only a picture, so a quick click never lands on the old one.
//! - A window that comes along (⇧⌘1…, or one that is dragged while the person goes to another workspace) does not slide.
//!
//! The number of workspaces is in the saved settings. The one that is shown is not: a login starts on the first. A new
//! account has all of them, but nothing says so until another one than the first is in use (`workspaces_in_use`): a person who works on one
//! workspace sees none of this, and one who got to an empty one by a swipe sees all of them and the way back.

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::element::AsRenderElements,
    backend::renderer::{
        element::{Element, Id, surface::WaylandSurfaceRenderElement},
        gles::GlesRenderer,
    },
    desktop::{Window, layer_map_for_output, space::SpaceRenderElements},
    output::Output,
    reexports::wayland_server::Resource,
    utils::{Logical, Point, Rectangle, Scale},
    wayland::shell::wlr_layer::Layer,
};

use crate::{
    dbus::Command,
    grabs::{MoveSurfaceGrab, TouchMoveSurfaceGrab},
    render::{self, SpaceElement},
    screenshot,
    spring::Spring,
    state::BuntState,
    windows::Hidden,
};

/// One workspace: the desktop works as if there were none. The swipe and the shortcuts do nothing
pub const FEWEST: u32 = 1;
/// ⇧⌘4 and ⇧⌘5 take a screenshot, so a fourth workspace would have no shortcut
pub const MOST: u32 = 3;
/// A new account can swipe to all of them. The menu bar says nothing until another one than the first is in use
/// (BuntState::workspaces_in_use), and then shows all
pub const DEFAULT: u32 = MOST;

/// How far a swipe has to come until the other workspace stays, as a part of the width of the screen
const STAYS_AT: f64 = 0.35;
/// A swipe that is still fast goes on in the mind of the person: it counts as if it moved for this long
const LOOK_AHEAD: f64 = 0.15;
/// The speed of the fingers is measured over this time
const RECENT: Duration = Duration::from_millis(80);
/// Beyond the first and the last workspace the windows follow the fingers only a little
const RESISTANCE: f64 = 0.12;

/// State of the workspaces (BuntState::workspaces). They count from 0 here, and from 1 for people and on D-Bus
pub struct Workspaces {
    pub count: u32,
    pub current: u32,
    /// What the shell knows of `workspaces_in_use`
    in_use: bool,
    slide: Option<Slide>,
}

/// Two workspaces side by side on their way. Positions are parts of the width of the screen, to the right
struct Slide {
    /// The workspace next to the current one. None beyond the first and the last
    other: Option<u32>,
    motion: Motion,
    /// Windows that belong to the current workspace and do not slide
    carried: Vec<Window>,
}

enum Motion {
    /// The fingers hold it
    Held {
        /// Where the current workspace was when the fingers took it. 0 is its place
        start: f64,
        /// Where it is now
        at: f64,
        trail: Vec<(Instant, f64)>,
    },
    /// Goes to its place
    Free(Spring),
}

impl Default for Workspaces {
    fn default() -> Self {
        Self {
            count: DEFAULT,
            current: 0,
            in_use: false,
            slide: None,
        }
    }
}

/// On which side of the current workspace the other one is
fn side(current: u32, other: u32) -> f64 {
    if other > current { 1.0 } else { -1.0 }
}

/// The fingers moved the current workspace to `at`: the one that comes into view, and where the current one is drawn
fn pulled(current: u32, count: u32, at: f64) -> (Option<u32>, f64) {
    let at = at.clamp(-1.0, 1.0);
    let other = if at < 0.0 {
        Some(current + 1).filter(|next| *next < count)
    } else if at > 0.0 {
        current.checked_sub(1)
    } else {
        None
    };
    (other, if other.is_some() { at } else { at * RESISTANCE })
}

/// The fingers lift at `at` with `speed` (widths in a second): whether the other workspace stays
fn stays(at: f64, speed: f64) -> bool {
    let ahead = at + speed * LOOK_AHEAD;
    ahead * at > 0.0 && ahead.abs() > STAYS_AT
}

/// Widths in a second over the last part of the way
pub fn speed(trail: &[(Instant, f64)], now: Instant) -> f64 {
    let recent = trail
        .iter()
        .find(|(at, _)| now.saturating_duration_since(*at) <= RECENT);
    let (Some((start, from)), Some((_, to))) = (recent, trail.last()) else {
        return 0.0;
    };
    let time = now.saturating_duration_since(*start).as_secs_f64();
    if time < 0.001 {
        0.0
    } else {
        (to - from) / time
    }
}

/// The fingers are at `at` now. Only the last part of the way counts
pub fn note(trail: &mut Vec<(Instant, f64)>, now: Instant, at: f64) {
    trail.retain(|(when, _)| now.saturating_duration_since(*when) <= RECENT);
    trail.push((now, at));
}

impl Slide {
    /// Where the current workspace is
    fn at(&self, now: Instant) -> f64 {
        match &self.motion {
            Motion::Held { at, .. } => *at,
            Motion::Free(spring) => spring.left(now),
        }
    }

    /// How fast it moves, in widths in a second
    fn speed(&self, now: Instant) -> f64 {
        match &self.motion {
            Motion::Held { trail, .. } if self.other.is_none() => speed(trail, now) * RESISTANCE,
            Motion::Held { trail, .. } => speed(trail, now),
            Motion::Free(spring) => spring.speed(now),
        }
    }

    fn arrived(&self, now: Instant) -> bool {
        matches!(self.motion, Motion::Free(spring) if spring.arrived(now))
    }
}

impl Workspaces {
    pub fn new(count: Option<u32>) -> Self {
        Self {
            count: count.unwrap_or(DEFAULT).clamp(FEWEST, MOST),
            ..Self::default()
        }
    }

    /// The workspaces that are on the screen now, and how far each is from its place, in widths of the screen to the right
    pub fn shown(&self, now: Instant) -> Vec<(u32, f64)> {
        let Some(slide) = &self.slide else {
            return vec![(self.current, 0.0)];
        };
        let at = slide.at(now);
        let other = slide
            .other
            .map(|other| (other, at + side(self.current, other)));
        [(self.current, at)].into_iter().chain(other).collect()
    }

    /// The fingers move them
    pub fn held(&self) -> bool {
        self.slide
            .as_ref()
            .is_some_and(|slide| matches!(slide.motion, Motion::Held { .. }))
    }

    /// Goes to `to`. What is on the screen now stays in its place and moves on from there, as fast as it was
    fn go(&mut self, to: u32, carried: Vec<Window>, now: Instant) {
        let left = self.current;
        let (at, speed) = self
            .slide
            .as_ref()
            .map_or((0.0, 0.0), |slide| (slide.at(now), slide.speed(now)));
        self.current = to;
        self.slide = Some(Slide {
            other: Some(left),
            motion: Motion::Free(Spring::new(at + side(left, to), speed, now)),
            carried,
        });
    }

    fn hold(&mut self, moved: f64, now: Instant) {
        let at = self.slide.as_ref().map_or(0.0, |slide| slide.at(now));
        let (start, mut trail) = match self.slide.take().map(|slide| slide.motion) {
            Some(Motion::Held { start, trail, .. }) => (start, trail),
            // From here on the speed counts: a quick swipe has only one or two reports
            _ => (at, vec![(now, at)]),
        };
        let (other, at) = pulled(self.current, self.count, start + moved);
        note(&mut trail, now, start + moved);
        self.slide = Some(Slide {
            other,
            motion: Motion::Held { start, at, trail },
            carried: Vec::new(),
        });
    }

    /// The fingers lift. The workspace to go to, if the swipe came far enough; else the current one goes back
    fn release(&mut self, now: Instant) -> Option<u32> {
        let slide = self.slide.as_mut()?;
        if !matches!(slide.motion, Motion::Held { .. }) {
            return None;
        }
        let (at, speed) = (slide.at(now), slide.speed(now));
        let next = slide.other.filter(|_| stays(at, speed));
        slide.motion = Motion::Free(Spring::new(at, speed, now));
        next
    }
}

/// The windows on one screen during a slide, from front to back
pub struct Scene {
    /// Windows that the space draws in their place, and that are drawn here instead
    moving: HashSet<Id>,
    /// Each window with the place of its surface on this screen
    windows: Vec<(Window, Point<f64, Logical>)>,
}

/// Takes the windows that slide out of what the space drew, and puts them and the windows of the other workspace over the
/// wallpaper at their place on the way. The IDs of the elements come from the surfaces, so damage and blur follow
pub fn place_windows(
    renderer: &mut GlesRenderer,
    elements: &mut Vec<SpaceElement>,
    scene: &Scene,
    output: &Output,
    scale: Scale<f64>,
) {
    elements.retain(|element| match element {
        SpaceRenderElements::Element(window) => !scene.moving.contains(window.id()),
        _ => true,
    });
    let lower: HashSet<Id> = layer_map_for_output(output)
        .layers()
        .filter(|layer| matches!(layer.layer(), Layer::Background | Layer::Bottom))
        .flat_map(render::surface_ids)
        .collect();
    let under = elements
        .iter()
        .position(|element| match element {
            SpaceRenderElements::Surface(surface) => lower.contains(surface.id()),
            _ => false,
        })
        .unwrap_or(elements.len());
    let mut windows = Vec::new();
    for (window, at) in &scene.windows {
        let drawn = window.render_elements::<WaylandSurfaceRenderElement<GlesRenderer>>(
            renderer,
            at.to_physical_precise_round(scale),
            scale,
            1.0,
        );
        windows.extend(
            drawn
                .into_iter()
                .map(|element| SpaceRenderElements::Element(element.into())),
        );
    }
    elements.splice(under..under, windows);
}

impl BuntState {
    /// The new number of workspaces. The windows of those that go away move to the last one that is left
    pub fn set_workspace_count(&mut self, count: u32) {
        let count = count.clamp(FEWEST, MOST);
        self.prefs.workspaces = Some(count);
        self.prefs.save();
        self.workspaces.count = count;
        self.shortcuts.workspaces = count;
        self.workspaces.slide = None;
        for hidden in &mut self.hidden {
            hidden.workspace = hidden.workspace.min(count - 1);
        }
        if self.workspaces.current >= count {
            self.workspaces.current = count - 1;
        }
        let front = self.active_window();
        self.show_current_workspace();
        if let Some(front) = front.filter(|front| self.space.elements().last() != Some(front)) {
            self.space.raise_element(&front, false);
        }
        self.publish_workspaces();
    }

    pub fn publish_workspaces(&mut self) {
        let now = (self.workspaces.count, self.workspaces.current + 1);
        self.dbus.update(|snapshot| snapshot.workspaces = now);
        self.dbus.send(Command::WorkspacesChanged(now.0, now.1));
        self.publish_workspaces_in_use();
    }

    /// Whether the person has to know that there is more than one: another one than the first is shown, a window is on
    /// one that is not shown, or the person chose the number. A minimized window comes back on the one that is shown,
    /// so it is on none
    pub(crate) fn workspaces_in_use(&self) -> bool {
        self.prefs.workspaces.is_some()
            || self.workspaces.current != 0
            || self.hidden.iter().any(|hidden| {
                matches!(hidden.kind, Hidden::Workspace | Hidden::App)
                    && hidden.workspace != self.workspaces.current
            })
    }

    /// Tells the shell, but only after a change. Before each frame, and when a window closes
    pub(crate) fn publish_workspaces_in_use(&mut self) {
        let now = self.workspaces_in_use();
        if std::mem::replace(&mut self.workspaces.in_use, now) != now {
            self.dbus
                .update(|snapshot| snapshot.workspaces_in_use = now);
            self.dbus.send(Command::WorkspacesInUseChanged(now));
        }
    }

    fn can_switch_to(&self, to: u32) -> bool {
        to < self.workspaces.count && to != self.workspaces.current && self.swipes_work()
    }

    /// ⌘1…, the menu bar and the swipe. A window that the person drags comes along
    pub fn switch_workspace(&mut self, to: u32) {
        if !self.can_switch_to(to) {
            return;
        }
        let dragged = self.dragged_window();
        let carried = dragged.as_ref().map(|window| self.family(window));
        self.go_to_workspace(to, carried.unwrap_or_default());
        // The agent terminal belongs to no workspace and keeps the keyboard
        if !self.agent_terminal_shown() && dragged.is_none() {
            self.focus_next_shown(None);
        }
    }

    /// ⇧⌘1…: the window in front and its dialogs go to the workspace, and the person goes with them
    pub fn move_to_workspace(&mut self, to: u32) {
        let Some(window) = self
            .active_window()
            .filter(|window| !self.agent_terminal.is(window))
        else {
            return;
        };
        if !self.can_switch_to(to) {
            return;
        }
        let family = self.family(&window);
        self.go_to_workspace(to, family);
        if self.dragged_window().is_none() {
            self.focus_window(&window, smithay::utils::SERIAL_COUNTER.next_serial());
        }
    }

    /// The window with its parents and all their dialogs, from back to front
    pub(crate) fn family(&self, window: &Window) -> Vec<Window> {
        let root = self.first_parent(window);
        let Some(surface) = root.toplevel().map(|root| root.wl_surface().clone()) else {
            return vec![window.clone()];
        };
        self.space
            .elements()
            .filter(|other| **other == root || self.descends_from(other, &surface))
            .cloned()
            .collect()
    }

    /// The window that the pointer or a finger moves now
    pub(crate) fn dragged_window(&self) -> Option<Window> {
        let pointer = self.seat.get_pointer().and_then(|pointer| {
            pointer
                .with_grab(|_, grab| {
                    grab.downcast_ref::<MoveSurfaceGrab>()
                        .map(|grab| grab.window.clone())
                })
                .flatten()
        });
        pointer.or_else(|| {
            self.seat.get_touch().and_then(|touch| {
                touch
                    .with_grab(|_, grab| {
                        grab.downcast_ref::<TouchMoveSurfaceGrab>()
                            .map(|grab| grab.window.clone())
                    })
                    .flatten()
            })
        })
    }

    /// Changes the workspace. `carried` windows come along. The caller gives the keyboard to a window
    pub(crate) fn go_to_workspace(&mut self, to: u32, carried: Vec<Window>) {
        // An open menu holds the keyboard, and the window that comes to the front would not get it
        self.close_menus_outside(None);
        let leaving: Vec<Window> = self
            .space
            .elements()
            .filter(|window| !self.agent_terminal.is(window) && !carried.contains(window))
            .cloned()
            .collect();
        for window in &leaving {
            self.hide_window(window, Hidden::Workspace);
        }
        self.workspaces.go(to, carried.clone(), Instant::now());
        self.show_current_workspace();
        for window in &carried {
            self.space.raise_element(window, false);
        }
        self.pointer_finds_workspace();
        self.publish_workspaces();
        self.queue_redraw_all();
    }

    /// The pointer is over another window now, though it did not move: the next click must not go to a window that is
    /// gone. After a touch the pointer is in no app and stays so (touch.rs)
    fn pointer_finds_workspace(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if pointer.is_grabbed() || pointer.current_focus().is_none() {
            return;
        }
        let time = self.start_time.elapsed().as_millis() as u32;
        self.pointer_moved(pointer.current_location(), time);
    }

    /// A new dialog of a window on another workspace goes there and does not appear over other work
    pub(crate) fn send_to_workspace(&mut self, window: &Window, workspace: u32) {
        let active = self.active_window().as_ref() == Some(window);
        self.hide_window(window, Hidden::Workspace);
        if let Some(hidden) = self
            .hidden
            .iter_mut()
            .find(|hidden| hidden.window == *window)
        {
            hidden.workspace = workspace;
        }
        if active {
            self.focus_next_shown(None);
        }
    }

    /// The workspace of a window that is not on the one that is shown
    pub(crate) fn other_workspace_of(&self, window: &Window) -> Option<u32> {
        self.hidden
            .iter()
            .find(|hidden| hidden.window == *window && hidden.kind == Hidden::Workspace)
            .map(|hidden| hidden.workspace)
    }

    /// Where the window is, or where it is when its workspace is shown
    pub(crate) fn window_geometry(&self, window: &Window) -> Option<Rectangle<i32, Logical>> {
        self.space.element_geometry(window).or_else(|| {
            self.hidden
                .iter()
                .find(|hidden| hidden.window == *window && hidden.kind == Hidden::Workspace)
                .map(|hidden| Rectangle::new(hidden.location, window.geometry().size))
        })
    }

    /// Puts the window at `location`. A window on another workspace stays there and gets the place for later
    pub(crate) fn put_window(
        &mut self,
        window: &Window,
        location: Point<i32, Logical>,
        activate: bool,
    ) {
        match self
            .hidden
            .iter_mut()
            .find(|hidden| hidden.window == *window && hidden.kind == Hidden::Workspace)
        {
            Some(hidden) => hidden.location = location,
            None => self.space.map_element(window.clone(), location, activate),
        }
    }

    /// The fingers are at `moved` now, in widths of the screen to the right from where the swipe began
    pub(crate) fn drag_workspaces(&mut self, moved: f64) {
        self.workspaces.hold(moved, Instant::now());
        self.queue_redraw_all();
    }

    /// The fingers lift. `cancel`: the swipe does not count
    pub(crate) fn release_workspaces(&mut self, cancel: bool) {
        if let Some(next) = self.workspaces.release(Instant::now()).filter(|_| !cancel) {
            self.switch_workspace(next);
        }
        self.queue_redraw_all();
    }

    /// Before each frame (udev.rs)
    pub(crate) fn update_workspaces(&mut self) {
        let now = Instant::now();
        if self
            .workspaces
            .slide
            .as_ref()
            .is_some_and(|slide| slide.arrived(now))
        {
            self.workspaces.slide = None;
        }
        self.publish_workspaces_in_use();
    }

    /// Another frame has to come (udev.rs, is_animating)
    pub(crate) fn workspaces_slide(&self) -> bool {
        self.workspaces
            .slide
            .as_ref()
            .is_some_and(|slide| matches!(slide.motion, Motion::Free(_)))
    }

    /// What to draw on this screen in place of the windows of the space, while the workspaces slide
    pub(crate) fn workspace_scene(&self, output: &Output) -> Option<Scene> {
        let slide = self.workspaces.slide.as_ref()?;
        let screen = self.space.output_geometry(output)?;
        let at = slide.at(Instant::now());
        // A window that reaches over two screens slides on both
        let place = |window: &Window, location: Point<i32, Logical>, at: f64| {
            let surface = location - window.geometry().loc;
            let mut area = window.bbox_with_popups();
            area.loc += surface;
            // Not rounded: at a scale like 2.25 whole logical pixels would be steps of 2 or 3 on the last slow part
            let by = Point::from((at * f64::from(screen.size.w), 0.0));
            screen
                .overlaps(area)
                .then(|| (window.clone(), (surface - screen.loc).to_f64() + by))
        };
        let mut moving = HashSet::new();
        let mut windows = Vec::new();
        for window in self.space.elements().rev() {
            if self.agent_terminal.is(window) || slide.carried.contains(window) {
                continue;
            }
            let (Some(toplevel), Some(location)) =
                (window.toplevel(), self.space.element_location(window))
            else {
                continue;
            };
            moving.extend(screenshot::surface_ids(toplevel.wl_surface()));
            windows.extend(place(window, location, at));
        }
        if let Some(other) = slide.other {
            let at = at + side(self.workspaces.current, other);
            windows.extend(
                self.hidden
                    .iter()
                    .rev()
                    .filter(|hidden| hidden.kind == Hidden::Workspace && hidden.workspace == other)
                    .filter(|hidden| {
                        hidden
                            .window
                            .toplevel()
                            .is_some_and(|toplevel| toplevel.wl_surface().is_alive())
                    })
                    .filter_map(|hidden| place(&hidden.window, hidden.location, at)),
            );
        }
        Some(Scene { moving, windows })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each slide is over after this
    const LATER: Duration = Duration::from_secs(1);

    #[test]
    fn two_workspaces_are_on_the_screen_during_a_slide() {
        let now = Instant::now();
        let mut workspaces = Workspaces::new(Some(3));
        assert_eq!(workspaces.shown(now), [(0, 0.0)]);
        workspaces.hold(-0.25, now);
        assert!(workspaces.held());
        assert_eq!(workspaces.shown(now), [(0, -0.25), (1, 0.75)]);
        workspaces.go(1, Vec::new(), now);
        assert!(!workspaces.held());
        assert_eq!(workspaces.shown(now), [(1, 0.75), (0, -0.25)]);
        assert_eq!(workspaces.shown(now + LATER)[0], (1, 0.0));
    }

    #[test]
    fn the_number_stays_in_its_range() {
        assert_eq!(Workspaces::new(None).count, 3);
        assert_eq!(Workspaces::new(Some(1)).count, 1);
        assert_eq!(Workspaces::new(Some(0)).count, FEWEST);
        assert_eq!(Workspaces::new(Some(2)).count, 2);
        assert_eq!(Workspaces::new(Some(99)).count, MOST);
    }

    #[test]
    fn fingers_to_the_left_bring_the_next_workspace() {
        assert_eq!(pulled(0, 3, -0.25), (Some(1), -0.25));
        assert_eq!(pulled(1, 3, 0.25), (Some(0), 0.25));
        assert_eq!(pulled(1, 3, -4.0), (Some(2), -1.0));
        assert_eq!(pulled(1, 3, 0.0), (None, 0.0));
        // Nothing comes before the first or after the last
        assert_eq!(pulled(0, 3, 0.5), (None, 0.5 * RESISTANCE));
        assert_eq!(pulled(2, 3, -0.5), (None, -0.5 * RESISTANCE));
    }

    #[test]
    fn a_long_or_a_fast_swipe_stays() {
        assert!(stays(-0.4, 0.0));
        assert!(!stays(-0.3, 0.0));
        // A short flick
        assert!(stays(-0.1, -2.0));
        // Far, but on the way back
        assert!(!stays(-0.5, 2.0));
        assert!(!stays(-0.1, 9.0));
    }

    #[test]
    fn the_picture_does_not_jump_when_the_fingers_lift() {
        let start = Instant::now();
        let mut spaces = Workspaces::new(Some(3));
        spaces.hold(-0.2, start);
        spaces.hold(-0.5, start + Duration::from_millis(100));
        let lift = start + Duration::from_millis(400);
        // The first workspace is half of a screen to the left, the second one follows it
        assert_eq!(spaces.slide.as_ref().unwrap().at(lift), -0.5);
        assert_eq!(spaces.release(lift), Some(1));
        spaces.go(1, Vec::new(), lift);
        let slide = spaces.slide.as_ref().unwrap();
        assert_eq!(spaces.current, 1);
        assert_eq!(slide.at(lift), 0.5);
        assert_eq!(slide.at(lift) + side(1, slide.other.unwrap()), -0.5);
        assert!(!slide.arrived(lift));
        assert_eq!(slide.at(lift + LATER), 0.0);
        assert!(slide.arrived(lift + LATER));
    }

    #[test]
    fn the_windows_keep_the_speed_of_the_fingers() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        for (per_ms, next) in [(-0.001, None), (-0.01, Some(1))] {
            let mut spaces = Workspaces::new(Some(3));
            for time in 0..=60 {
                spaces.hold(per_ms * time as f64, start + ms(time));
            }
            let lift = start + ms(60);
            let before = spaces.slide.as_ref().unwrap().at(lift);
            assert_eq!(spaces.release(lift), next);
            if let Some(next) = next {
                spaces.go(next, Vec::new(), lift);
            }
            let slide = spaces.slide.as_ref().unwrap();
            let moved = slide.at(lift) - f64::from(next.unwrap_or(0)) - before;
            assert!(moved.abs() < 1e-9, "{moved}");
            let speed = slide.speed(lift) / 1000.0;
            assert!((speed - per_ms).abs() < 1e-9, "{speed} {per_ms}");
        }
        // Past the last one the windows follow only a little, and so does their speed
        let mut spaces = Workspaces::new(Some(1));
        spaces.hold(0.0, start);
        spaces.hold(0.1, start + ms(50));
        let speed = spaces.slide.as_ref().unwrap().speed(start + ms(50));
        assert!((speed - 2.0 * RESISTANCE).abs() < 1e-9, "{speed}");
    }

    #[test]
    fn a_short_swipe_goes_back() {
        let start = Instant::now();
        let mut spaces = Workspaces::new(Some(3));
        spaces.hold(-0.2, start);
        let lift = start + Duration::from_millis(500);
        assert_eq!(spaces.release(lift), None);
        assert_eq!(spaces.current, 0);
        assert_eq!(spaces.slide.as_ref().unwrap().at(lift), -0.2);
        assert_eq!(spaces.slide.as_ref().unwrap().at(lift + LATER), 0.0);
        // A second lift does nothing
        assert_eq!(spaces.release(lift), None);
    }

    #[test]
    fn new_fingers_take_a_slide_where_it_is() {
        let start = Instant::now();
        let mut spaces = Workspaces::new(Some(3));
        spaces.go(1, Vec::new(), start);
        let now = start + Duration::from_millis(70);
        let at = spaces.slide.as_ref().unwrap().at(now);
        assert!(at > 0.1 && at < 1.0);
        spaces.hold(0.0, now);
        assert_eq!(spaces.slide.as_ref().unwrap().at(now), at);
        assert_eq!(spaces.slide.as_ref().unwrap().other, Some(0));
    }
}
