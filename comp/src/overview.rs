// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The overview: all windows of the workspace side by side, and the workspaces in a row above them, as in Mission Control.
//!
//! - A swipe with three fingers opens it (System Settings > Trackpad, "Overview"), and one up or down closes it. The
//!   windows follow the fingers on the way (gestures.rs).
//! - A window that is clicked comes to the front, and a workspace that is clicked is shown: both close the overview. So do
//!   Escape, a click on an empty place, and each window that gets the keyboard in another way (the Dock, a new app).
//! - A window that is dragged onto a workspace goes there with its dialogs. The overview stays, for the next one.
//! - The windows are not really moved: only the picture is (overview_scene.rs). While the overview is open no app gets the
//!   pointer, the fingers or the keys. The menu bar and the Dock show and work.
//! - Minimized windows stay in the Dock. The agent terminal belongs to no workspace and goes away.
//! - The names are a window of the shell. It gets their places from the signal OverviewChanged.

use std::time::{Duration, Instant};

use smithay::{
    backend::input::TouchSlot,
    desktop::{Window, layer_map_for_output},
    input::pointer::{CursorIcon, CursorImageStatus},
    output::Output,
    reexports::wayland_server::Resource,
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Size},
};

use crate::{
    dbus::{Command, OverviewScreen},
    overview_scene::{Mark, Painter, Placed, Scene, Thumb},
    panels::Bar,
    screenshot,
    shortcuts::Builtin,
    spring::Spring,
    state::BuntState,
    toplevels::title_and_app_id,
    windows::Hidden,
    workspaces,
};

type Rect = Rectangle<f64, Logical>;

/// A window goes to another place because the others changed
const MOVE: Duration = Duration::from_millis(260);
/// A swipe that is still fast goes on in the mind of the person, as with the workspaces
const LOOK_AHEAD: f64 = 0.15;
/// How far a swipe has to come, as a part of its whole way
const COUNTS_AT: f64 = 0.35;

/// Logical pixels: around the row of workspaces, between windows, and the room for a name under a window
const STRIP_TOP: f64 = 14.0;
const STRIP_GAP: f64 = 26.0;
const STRIP_BELOW: f64 = 50.0;
const SIDE: f64 = 50.0;
const GAP: f64 = 34.0;
const NAME: f64 = 34.0;
const BOTTOM: f64 = 14.0;
/// A workspace in the row, as a part of the screen
const THUMB: f64 = 0.139;
/// A window alone does not fill the screen: the person sees that this is the overview
const LARGEST: f64 = 0.8;
/// The pointer or a finger moves this far until it drags
const SLOP: f64 = 6.0;
const TOUCH_SLOP: f64 = 12.0;
/// Above this distance under the row a dragged window gets smaller
const SHRINK_OVER: f64 = 150.0;
/// A dragged window may miss the picture of the workspace by this much
const NEAR: f64 = 8.0;
/// Between a window and its name
const NAME_GAP: f64 = 9.0;

const BTN_LEFT: u32 = 0x110;

fn lerp(from: f64, to: f64, t: f64) -> f64 {
    from + (to - from) * t
}

fn lerp_rect(from: Rect, to: Rect, t: f64) -> Rect {
    Rectangle::new(
        (lerp(from.loc.x, to.loc.x, t), lerp(from.loc.y, to.loc.y, t)).into(),
        (
            lerp(from.size.w, to.size.w, t),
            lerp(from.size.h, to.size.h, t),
        )
            .into(),
    )
}

/// Fast at first, slow at the end. 0 to 1
fn eased(since: Instant, now: Instant, time: Duration) -> f64 {
    let t = now.saturating_duration_since(since).as_secs_f64() / time.as_secs_f64();
    1.0 - (1.0 - t.min(1.0)).powi(3)
}

/// How far the overview is open: 0 is the desktop, 1 the overview
enum Motion {
    /// The fingers hold it
    Held {
        start: f64,
        at: f64,
        trail: Vec<(Instant, f64)>,
    },
    /// Goes to the overview or back to the desktop
    Free { open: bool, spring: Spring },
}

impl Motion {
    fn at(&self, now: Instant) -> f64 {
        match self {
            Self::Held { at, .. } => *at,
            Self::Free { open, spring } => f64::from(u8::from(*open)) + spring.left(now),
        }
    }

    /// Whole ways in a second
    fn speed(&self, now: Instant) -> f64 {
        match self {
            Self::Held { trail, .. } => workspaces::speed(trail, now),
            Self::Free { spring, .. } => spring.speed(now),
        }
    }

    /// The fingers lift, or a click or a key opens or closes it. It moves on as fast as it was
    fn go(&self, open: bool, now: Instant) -> Self {
        let left = self.at(now) - f64::from(u8::from(open));
        Self::Free {
            open,
            spring: Spring::new(left, self.speed(now), now),
        }
    }

    fn arrived(&self, now: Instant) -> bool {
        matches!(self, Self::Free { spring, .. } if spring.arrived(now))
    }
}

/// The fingers lift at `at` with `speed` (whole ways in a second), and it was at `start`: whether it is open then
fn opens(start: f64, at: f64, speed: f64) -> bool {
    let ahead = at + speed * LOOK_AHEAD;
    if start > 0.5 {
        ahead > 1.0 - COUNTS_AT
    } else {
        ahead > COUNTS_AT
    }
}

/// A swipe starts, `down` or up: whether the way down is the one that opens. From the desktop its own way opens the
/// overview, and from the open overview its own way closes it. So up and down both close it, and back is back
fn opens_down(is_open: bool, down: bool) -> bool {
    down != is_open
}

/// How far it is open after the fingers moved by `by`, a part of the whole way down
fn came_to(start: f64, opens_down: bool, by: f64) -> f64 {
    start + if opens_down { by } else { -by }
}

/// The place of a window in the overview, on all screens together. It goes there from `from`
struct Tile {
    window: Window,
    workspace: u32,
    from: Rect,
    to: Rect,
    since: Option<Instant>,
}

impl Tile {
    fn at(&self, now: Instant) -> Rect {
        self.since.map_or(self.to, |since| {
            lerp_rect(self.from, self.to, eased(since, now, MOVE))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Pointer,
    Finger(TouchSlot),
}

#[derive(Clone, Debug, PartialEq)]
enum Target {
    Window(Window),
    Workspace(u32),
}

struct Press {
    source: Source,
    start: Point<f64, Logical>,
    at: Point<f64, Logical>,
    target: Option<Target>,
    drag: Option<Drag>,
}

/// A window that follows the pointer or a finger
struct Drag {
    /// Where it is held, as a part of its size
    grip: (f64, f64),
    size: Size<f64, Logical>,
    /// The lower end of the row, and how much smaller the window is there
    strip: Option<(f64, f64)>,
}

impl Drag {
    fn at(&self, pos: Point<f64, Logical>) -> Rect {
        let by = self.strip.map_or(1.0, |(bottom, small)| {
            lerp(small, 1.0, ((pos.y - bottom) / SHRINK_OVER).clamp(0.0, 1.0))
        });
        let size = Size::from((self.size.w * by, self.size.h * by));
        Rectangle::new(
            (pos.x - self.grip.0 * size.w, pos.y - self.grip.1 * size.h).into(),
            size,
        )
    }
}

/// State of the overview (BuntState::overview)
#[derive(Default)]
pub struct Overview {
    /// None while it is closed
    motion: Option<Motion>,
    /// For the swipe that holds it: the way down opens it further, so the way up closes it (opens_down)
    down: bool,
    /// From left to right and from top to bottom
    tiles: Vec<Tile>,
    press: Option<Press>,
    hovered: Option<Target>,
    /// The keyboard goes to a window by itself, not because the person chose it. The overview stays
    keeps: bool,
    /// The last places of the names that the shell got
    published: Vec<OverviewScreen>,
    pub painter: Painter,
}

/// Where the parts of the overview are on one screen
struct Plan {
    strip: Vec<Rect>,
    /// For the windows
    area: Rect,
}

fn plan(screen: Rect, menu_bar: f64, dock: Option<f64>, workspaces: u32) -> Plan {
    let strip = strip(screen, menu_bar + STRIP_TOP, workspaces);
    let top = strip.first().map_or(menu_bar + BOTTOM, |thumb| {
        thumb.loc.y + thumb.size.h + STRIP_BELOW
    });
    let bottom = dock.unwrap_or(screen.loc.y + screen.size.h) - BOTTOM;
    let side = SIDE.min(screen.size.w * 0.05);
    Plan {
        strip,
        area: Rectangle::new(
            (screen.loc.x + side, top).into(),
            (
                (screen.size.w - 2.0 * side).max(1.0),
                (bottom - top).max(1.0),
            )
                .into(),
        ),
    }
}

/// The workspaces in a row in the middle. Nothing with only one
fn strip(screen: Rect, top: f64, count: u32) -> Vec<Rect> {
    if count < 2 {
        return Vec::new();
    }
    let n = f64::from(count);
    let gaps = STRIP_GAP * (n - 1.0);
    let part = THUMB.min((screen.size.w - 2.0 * STRIP_GAP - gaps) / n / screen.size.w);
    let size = Size::<f64, Logical>::from((screen.size.w * part, screen.size.h * part));
    let left = screen.loc.x + (screen.size.w - size.w * n - gaps) / 2.0;
    (0..count)
        .map(|index| {
            let x = left + f64::from(index) * (size.w + STRIP_GAP);
            Rectangle::new((x, top).into(), size)
        })
        .collect()
}

/// Puts windows of these sizes side by side in as many rows as make them largest. All get smaller by the same amount, so a
/// small window stays small next to a large one
fn layout(area: Rect, sizes: &[Size<f64, Logical>]) -> Vec<Rect> {
    let mut best: Option<(f64, usize)> = None;
    for rows in 1..=sizes.len() {
        let in_row = sizes.len().div_ceil(rows);
        let rows: Vec<_> = sizes.chunks(in_row).collect();
        let heights: f64 = rows.iter().map(|row| height(row)).sum();
        let room = area.size.h - NAME * rows.len() as f64 - GAP * (rows.len() - 1) as f64;
        let mut scale = LARGEST.min(room / heights);
        for row in &rows {
            let widths: f64 = row.iter().map(|size| size.w).sum();
            scale = scale.min((area.size.w - GAP * (row.len() - 1) as f64) / widths);
        }
        // More windows than fit: they get very small and lie over each other, but none is gone
        let scale = scale.max(0.02);
        if best.is_none_or(|(other, _)| scale > other) {
            best = Some((scale, in_row));
        }
    }
    let Some((scale, in_row)) = best else {
        return Vec::new();
    };
    let rows: Vec<_> = sizes.chunks(in_row).collect();
    let all: f64 = rows
        .iter()
        .map(|row| height(row) * scale + NAME)
        .sum::<f64>()
        + GAP * (rows.len() - 1) as f64;
    let mut y = area.loc.y + (area.size.h - all) / 2.0;
    let mut places = Vec::with_capacity(sizes.len());
    for row in rows {
        let widths: f64 = row.iter().map(|size| size.w * scale).sum();
        let mut x = area.loc.x + (area.size.w - widths - GAP * (row.len() - 1) as f64) / 2.0;
        let tallest = height(row) * scale;
        for size in row {
            let (w, h) = (size.w * scale, size.h * scale);
            places.push(Rectangle::new(
                (x, y + (tallest - h) / 2.0).into(),
                (w, h).into(),
            ));
            x += w + GAP;
        }
        y += tallest + NAME + GAP;
    }
    places
}

fn height(row: &[Size<f64, Logical>]) -> f64 {
    row.iter().map(|size| size.h).fold(1.0, f64::max)
}

fn differ(one: Rect, other: Rect) -> bool {
    (one.loc.x - other.loc.x).abs() > 0.5
        || (one.loc.y - other.loc.y).abs() > 0.5
        || (one.size.w - other.size.w).abs() > 0.5
        || (one.size.h - other.size.h).abs() > 0.5
}

impl Overview {
    /// It is open or on its way there. False on the way back
    fn wanted(&self) -> bool {
        match &self.motion {
            None => false,
            Some(Motion::Held { .. }) => true,
            Some(Motion::Free { open, .. }) => *open,
        }
    }

    fn open(&self, now: Instant) -> f64 {
        self.motion.as_ref().map_or(0.0, |motion| motion.at(now))
    }

    /// Takes the new places. A window that was somewhere else goes there
    fn place(&mut self, places: Vec<(Window, u32, Rect)>, now: Instant) {
        let mut old = std::mem::take(&mut self.tiles);
        for (window, workspace, to) in places {
            let known = old.iter().position(|tile| tile.window == window);
            let mut tile = match known {
                Some(index) => old.swap_remove(index),
                None => Tile {
                    window,
                    workspace,
                    from: to,
                    to,
                    since: None,
                },
            };
            tile.workspace = workspace;
            if differ(tile.to, to) {
                tile.from = tile.at(now);
                tile.since = Some(now);
                tile.to = to;
            }
            self.tiles.push(tile);
        }
    }

    fn tile(&self, window: &Window) -> Option<&Tile> {
        self.tiles.iter().find(|tile| tile.window == *window)
    }

    /// Where a window is drawn now that is at `real` on the desktop
    fn drawn(&self, window: &Window, real: Rect, now: Instant) -> Rect {
        self.tile(window)
            .map_or(real, |tile| lerp_rect(real, tile.at(now), self.open(now)))
    }

    fn dragged(&self) -> Option<(&Window, Rect)> {
        let press = self.press.as_ref()?;
        let (Some(drag), Some(Target::Window(window))) = (&press.drag, &press.target) else {
            return None;
        };
        Some((window, drag.at(press.at)))
    }
}

/// Shortcuts that work on the system and not on a window. The overview stays open
fn keeps_open(builtin: Builtin) -> bool {
    matches!(
        builtin,
        Builtin::SwitchWorkspace(_)
            | Builtin::Screenshot { .. }
            | Builtin::ScreenshotToolbar
            | Builtin::CancelScreenshot
            | Builtin::ScreenshotWindowMode
            | Builtin::SwitchInputSource
            | Builtin::Volume(_)
            | Builtin::Brightness(_)
            | Builtin::MicMute
            | Builtin::Media(_)
            | Builtin::LockScreen
            | Builtin::SwitchVt(_)
            | Builtin::LogOut { .. }
            | Builtin::Quit
            | Builtin::ToggleAgentPause
    )
}

impl BuntState {
    /// The pointer, the fingers and the keys are for the overview, except on the bars of the shell
    pub(crate) fn overview_takes_input(&self) -> bool {
        self.overview.wanted() && !self.session_lock.is_locked()
    }

    pub(crate) fn overview_visible(&self) -> bool {
        self.overview.motion.is_some()
    }

    /// No panel of the shell opened over the overview, and no menu. The Dock keeps the keyboard after its menu closed
    pub(crate) fn overview_takes_keys(&self) -> bool {
        let menu = self
            .seat
            .get_keyboard()
            .is_some_and(|keyboard| keyboard.is_grabbed());
        self.overview_takes_input()
            && !menu
            && self
                .keyboard_focus()
                .is_none_or(|surface| self.bar_of_surface(&surface).is_some())
    }

    fn overview_can_open(&self) -> bool {
        self.swipes_work()
            && self.exclusive_layer().is_none()
            && self.dragged_window().is_none()
            && self.dnd_icon.is_none()
    }

    /// A swipe starts to open it, or to close it if it is open. False if it cannot open now
    pub(crate) fn lift_overview(&mut self, down: bool) -> bool {
        let now = Instant::now();
        if !self.overview.wanted() {
            if !self.overview_can_open() {
                return false;
            }
            // An open menu holds the pointer and the keyboard
            self.close_menus_outside(None);
            self.agent_terminal_leaves();
        }
        self.overview.down = opens_down(self.overview.wanted(), down);
        let start = self.overview.open(now);
        self.overview.press = None;
        self.overview.motion = Some(Motion::Held {
            start,
            at: start,
            // From here on the speed counts: a quick swipe on the trackpad has only one or two reports
            trail: vec![(now, start)],
        });
        // The window still looks active. Without the keyboard its cursor stops, and the on-screen keyboard goes away
        if let Some(keyboard) = self.seat.get_keyboard() {
            self.commit_preedit_before_focus(None);
            keyboard.set_focus(self, None, SERIAL_COUNTER.next_serial());
        }
        self.overview_changed();
        true
    }

    /// The fingers moved by `by`, a part of the whole way down
    pub(crate) fn drag_overview(&mut self, by: f64) {
        let now = Instant::now();
        let down = self.overview.down;
        if let Some(Motion::Held { start, at, trail }) = &mut self.overview.motion {
            let to = came_to(*start, down, by);
            *at = to.clamp(0.0, 1.0);
            workspaces::note(trail, now, to);
            self.queue_redraw_all();
        }
    }

    /// The fingers lift. `cancel`: the swipe does not count
    pub(crate) fn release_overview(&mut self, cancel: bool) {
        let now = Instant::now();
        let Some(motion @ Motion::Held { start, at, .. }) = &self.overview.motion else {
            return;
        };
        let open = if cancel {
            *start > 0.5
        } else {
            opens(*start, *at, motion.speed(now))
        };
        if open {
            self.overview.motion = Some(motion.go(true, now));
            self.overview_changed();
        } else {
            self.close_overview();
        }
    }

    /// Back to the desktop. The window that looks active gets the keyboard again
    pub(crate) fn close_overview(&mut self) {
        if !self.overview.wanted() {
            return;
        }
        self.overview_leaves();
        if let Some(window) = self.active_window() {
            self.focus_window(&window, SERIAL_COUNTER.next_serial());
        }
    }

    /// Starts to go back. The caller gives the keyboard to a window
    pub(crate) fn overview_leaves(&mut self) {
        if !self.overview.wanted() || self.overview.keeps {
            return;
        }
        let now = Instant::now();
        self.overview.motion = self
            .overview
            .motion
            .as_ref()
            .map(|motion| motion.go(false, now));
        // A window that was dragged goes back from where it is
        self.drop_dragged(now);
        self.overview.press = None;
        self.overview.hovered = None;
        self.publish_overview();
        self.overview_changed();
    }

    /// `run` gives the keyboard to the next window by itself, and the overview stays open
    pub(crate) fn overview_keeps(&mut self, keeps: bool) -> bool {
        std::mem::replace(&mut self.overview.keeps, keeps)
    }

    /// What is under the pointer is something else now, and the hidden bars come or go
    fn overview_changed(&mut self) {
        self.update_bars(None);
        if !self.touch.pointer_idle()
            && let Some(pointer) = self.seat.get_pointer()
        {
            let time = self.start_time.elapsed().as_millis() as u32;
            self.pointer_moved(pointer.current_location(), time);
        }
        self.queue_redraw_all();
    }

    fn forget_overview(&mut self) {
        self.overview.motion = None;
        self.overview.tiles.clear();
        self.overview.press = None;
        self.overview.hovered = None;
        self.overview.painter.forget();
        self.publish_overview();
        self.queue_redraw_all();
    }

    /// Before a shortcut runs (input.rs): it works on the window in front, so the person has to see it
    pub(crate) fn overview_before(&mut self, builtin: Builtin) {
        if self.overview_takes_input() && !keeps_open(builtin) {
            self.close_overview();
        }
    }

    /// The windows of a workspace from back to front, and where they are on the desktop
    fn windows_on(&self, workspace: u32) -> Vec<(Window, Rectangle<i32, Logical>)> {
        let windows: Vec<Window> = if workspace == self.workspaces.current {
            self.space
                .elements()
                .filter(|window| !self.agent_terminal.is(window))
                .cloned()
                .collect()
        } else {
            self.hidden
                .iter()
                .filter(|hidden| hidden.kind == Hidden::Workspace && hidden.workspace == workspace)
                .map(|hidden| hidden.window.clone())
                .collect()
        };
        windows
            .into_iter()
            .filter(|window| {
                window
                    .toplevel()
                    .is_some_and(|toplevel| toplevel.wl_surface().is_alive())
            })
            .filter_map(|window| {
                let at = self.window_geometry(&window)?;
                (!at.is_empty()).then_some((window, at))
            })
            .collect()
    }

    fn overview_plan(&self, output: &Output) -> Option<Plan> {
        let screen = self.space.output_geometry(output)?;
        let map = layer_map_for_output(output);
        let bar = |bar: Bar| {
            map.layers()
                .find(|layer| self.bar_of(layer) == Some(bar))
                .and_then(|layer| map.layer_geometry(layer))
        };
        let top = f64::from(screen.loc.y);
        let menu_bar = bar(Bar::MenuBar).map_or(0, |bar| bar.loc.y + bar.size.h);
        let dock = bar(Bar::Dock).map(|bar| top + f64::from(bar.loc.y));
        Some(plan(
            screen.to_f64(),
            top + f64::from(menu_bar),
            dock,
            self.workspaces.count,
        ))
    }

    /// Before each frame (udev.rs)
    pub(crate) fn update_overview(&mut self) {
        let now = Instant::now();
        let Some(motion) = &self.overview.motion else {
            return;
        };
        if self.session_lock.is_locked() || (motion.arrived(now) && !self.overview.wanted()) {
            return self.forget_overview();
        }
        // On the way back the windows leave from where they are
        if !self.overview.wanted() {
            return;
        }
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let mut places = Vec::new();
        for (workspace, _) in self.workspaces.shown(now) {
            let windows = self.windows_on(workspace);
            for output in &outputs {
                let Some(plan) = self.overview_plan(output) else {
                    continue;
                };
                let mut here: Vec<_> = windows
                    .iter()
                    .filter(|(window, _)| self.window_screen(window).as_ref() == Some(output))
                    .map(|(window, at)| {
                        let known = self
                            .overview
                            .tiles
                            .iter()
                            .position(|tile| tile.window == *window);
                        let middle = 2 * at.loc.x + at.size.w;
                        ((middle, known.unwrap_or(usize::MAX)), window, at.size)
                    })
                    .collect();
                here.sort_by_key(|(order, ..)| *order);
                let sizes: Vec<_> = here.iter().map(|(.., size)| size.to_f64()).collect();
                places.extend(
                    here.iter()
                        .zip(layout(plan.area, &sizes))
                        .map(|((_, window, _), at)| ((*window).clone(), workspace, at)),
                );
            }
        }
        self.overview.place(places, now);
        self.publish_overview();
    }

    /// Another frame has to come (udev.rs, is_animating)
    pub(crate) fn overview_moves(&self) -> bool {
        let now = Instant::now();
        let Some(motion) = &self.overview.motion else {
            return false;
        };
        (matches!(motion, Motion::Free { .. }) && !(self.overview.wanted() && motion.arrived(now)))
            || self.overview.tiles.iter().any(|tile| {
                tile.since
                    .is_some_and(|since| now.saturating_duration_since(since) < MOVE)
            })
    }

    /// The windows from front to back as they are drawn, on all screens together. While the workspaces slide each has the
    /// part of the width of the screen that it is away
    fn overview_windows(&self, now: Instant) -> Vec<(Window, Rect, f64)> {
        let mut windows = Vec::new();
        for (workspace, away) in self.workspaces.shown(now) {
            windows.extend(
                self.windows_on(workspace)
                    .into_iter()
                    .rev()
                    .map(|(window, real)| {
                        let at = self.overview.drawn(&window, real.to_f64(), now);
                        (window, at, away)
                    }),
            );
        }
        windows
    }

    /// What to draw on this screen in place of the windows. None while the overview is closed
    pub(crate) fn overview_scene(&self, output: &Output) -> Option<Scene> {
        self.overview.motion.as_ref()?;
        let now = Instant::now();
        let screen = self.space.output_geometry(output)?;
        let here = screen.loc.to_f64();
        let open = self.overview.open(now);
        let dragged = self.overview.dragged();
        let hovered = match &self.overview.hovered {
            Some(Target::Window(window)) if dragged.is_none() => Some(window),
            _ => None,
        };
        let mut outline = None;
        let mut windows = Vec::new();
        for (window, mut at, away) in self.overview_windows(now) {
            at.loc -= here;
            at.loc.x += away * f64::from(screen.size.w);
            if dragged.is_some_and(|(dragged, _)| *dragged == window) {
                continue;
            }
            if hovered == Some(&window) {
                outline = Some(at);
            }
            // With room for the shadow
            let mut seen = at;
            seen.loc -= Point::from((100.0, 100.0));
            seen.size += Size::from((200.0, 200.0));
            if seen.overlaps(Rectangle::from_size(screen.size.to_f64())) {
                windows.push(Placed { window, at });
            }
        }
        let strip = self
            .overview_plan(output)?
            .strip
            .into_iter()
            .zip(0..)
            .map(|(mut at, workspace)| {
                at.loc -= here;
                // It comes from above the screen
                at.loc.y -= (at.loc.y + at.size.h + STRIP_BELOW) * (1.0 - open);
                let drop = dragged.is_some()
                    && self.overview.hovered == Some(Target::Workspace(workspace));
                Thumb {
                    workspace,
                    at,
                    mark: if drop && workspace != self.workspaces.current {
                        Mark::Drop
                    } else if workspace == self.workspaces.current {
                        Mark::Current
                    } else {
                        Mark::None
                    },
                    windows: self
                        .windows_on(workspace)
                        .into_iter()
                        .rev()
                        .filter(|(window, _)| self.window_screen(window).as_ref() == Some(output))
                        .map(|(window, at)| (window, at.loc - screen.loc))
                        .collect(),
                }
            })
            .collect();
        let keep = self
            .space
            .elements()
            .filter(|window| self.agent_terminal.is(window))
            .filter_map(Window::toplevel)
            .flat_map(|toplevel| screenshot::surface_ids(toplevel.wl_surface()))
            .collect();
        Some(Scene {
            open,
            dragged: dragged.map(|(window, at)| Placed {
                window: window.clone(),
                at: Rectangle::new(at.loc - here, at.size),
            }),
            hovered: outline,
            strip,
            windows,
            keep,
        })
    }

    fn overview_target(&self, pos: Point<f64, Logical>, near: f64) -> Option<Target> {
        let now = Instant::now();
        let output = self.space.output_under(pos).next()?;
        let width = f64::from(self.space.output_geometry(output)?.size.w);
        let strip = self.overview_plan(output)?.strip;
        let over = |thumb: &Rect| {
            let mut thumb = *thumb;
            thumb.loc -= Point::from((near, near));
            thumb.size += Size::from((2.0 * near, 2.0 * near));
            thumb.contains(pos)
        };
        if let Some(index) = strip.iter().position(over) {
            return Some(Target::Workspace(index as u32));
        }
        self.overview_windows(now)
            .into_iter()
            .find(|(_, at, away)| {
                let mut at = *at;
                at.loc.x += away * width;
                at.contains(pos)
            })
            .map(|(window, ..)| Target::Window(window))
    }

    /// The pointer moved. True if it is for the overview, and no app or panel gets it
    pub(crate) fn overview_pointer_moved(&mut self, pos: Point<f64, Logical>) -> bool {
        if !self.overview_takes_input() {
            return false;
        }
        let pressed = self
            .overview
            .press
            .as_ref()
            .is_some_and(|press| press.source == Source::Pointer);
        if pressed {
            self.overview_dragged(pos, SLOP);
        } else if self.is_over_top_layer(pos)
            || self
                .seat
                .get_pointer()
                .is_some_and(|pointer| pointer.is_grabbed())
        {
            self.overview.hovered = None;
            return false;
        } else {
            self.overview.hovered = self.overview_target(pos, 0.0);
        }
        self.cursor_status = CursorImageStatus::Named(if self.overview.dragged().is_some() {
            CursorIcon::Grabbing
        } else {
            CursorIcon::Default
        });
        true
    }

    /// A button of the pointer. True if it is for the overview
    pub(crate) fn overview_button(
        &mut self,
        button: u32,
        pressed: bool,
        pos: Point<f64, Logical>,
    ) -> bool {
        let ours = self
            .overview
            .press
            .as_ref()
            .is_some_and(|press| press.source == Source::Pointer);
        if !pressed {
            // An app that got the press gets the release too
            if ours && button == BTN_LEFT {
                self.overview_released(pos);
            }
            return ours;
        }
        if !self.overview_takes_input()
            || self.is_over_top_layer(pos)
            || self
                .seat
                .get_pointer()
                .is_some_and(|pointer| pointer.is_grabbed())
        {
            return false;
        }
        if button == BTN_LEFT && self.overview.press.is_none() {
            self.overview_pressed(Source::Pointer, pos);
        }
        true
    }

    /// A finger landed. True if it is for the overview. A second finger makes it a gesture, and nothing is pressed
    pub(crate) fn overview_touch_down(
        &mut self,
        slot: TouchSlot,
        pos: Point<f64, Logical>,
        first: bool,
    ) -> bool {
        if !self.overview_takes_input() || self.is_over_top_layer(pos) {
            return false;
        }
        self.overview.hovered = None;
        if first {
            self.overview_pressed(Source::Finger(slot), pos);
        } else if self.overview.dragged().is_none() {
            self.overview.press = None;
        }
        true
    }

    pub(crate) fn overview_touch_moved(&mut self, slot: TouchSlot, pos: Point<f64, Logical>) {
        if self.overview_pressed_by(slot) {
            self.overview_dragged(pos, TOUCH_SLOP);
            self.queue_redraw_all();
        }
    }

    pub(crate) fn overview_touch_up(&mut self, slot: TouchSlot, pos: Point<f64, Logical>) {
        if self.overview_pressed_by(slot) {
            self.overview_released(pos);
            self.overview.hovered = None;
        }
    }

    /// The device took the finger back, or it is part of a swipe: a window that it dragged goes back
    pub(crate) fn overview_touch_cancelled(&mut self) {
        if self
            .overview
            .press
            .as_ref()
            .is_some_and(|press| press.source != Source::Pointer)
        {
            self.drop_dragged(Instant::now());
            self.overview.press = None;
            self.overview.hovered = None;
            self.queue_redraw_all();
        }
    }

    fn overview_pressed_by(&self, slot: TouchSlot) -> bool {
        self.overview
            .press
            .as_ref()
            .is_some_and(|press| press.source == Source::Finger(slot))
    }

    fn overview_pressed(&mut self, source: Source, pos: Point<f64, Logical>) {
        self.overview.press = Some(Press {
            source,
            start: pos,
            at: pos,
            target: self.overview_target(pos, 0.0),
            drag: None,
        });
    }

    fn overview_dragged(&mut self, pos: Point<f64, Logical>, slop: f64) {
        let Some(press) = &mut self.overview.press else {
            return;
        };
        press.at = pos;
        let far = (pos.x - press.start.x).hypot(pos.y - press.start.y) >= slop;
        let (start, dragging) = (press.start, press.drag.is_some());
        if !dragging {
            let Some(Target::Window(window)) = press.target.clone().filter(|_| far) else {
                return;
            };
            let Some(drag) = self.start_drag(&window, start) else {
                return;
            };
            if let Some(press) = &mut self.overview.press {
                press.drag = Some(drag);
            }
            self.publish_overview();
        }
        self.overview.hovered = self
            .overview_target(pos, NEAR)
            .filter(|target| matches!(target, Target::Workspace(_)));
    }

    fn start_drag(&self, window: &Window, from: Point<f64, Logical>) -> Option<Drag> {
        let tile = self.overview.tile(window)?.at(Instant::now());
        let output = self.space.output_under(from).next()?;
        let screen = self.space.output_geometry(output)?.size.to_f64();
        let strip = self.overview_plan(output)?.strip;
        let full = f64::from(self.window_geometry(window)?.size.w);
        Some(Drag {
            grip: (
                ((from.x - tile.loc.x) / tile.size.w).clamp(0.0, 1.0),
                ((from.y - tile.loc.y) / tile.size.h).clamp(0.0, 1.0),
            ),
            size: tile.size,
            strip: strip.first().map(|thumb| {
                // Over the row it is a little larger than its picture there
                let small = thumb.size.w / screen.w * 1.2 * full / tile.size.w;
                (thumb.loc.y + thumb.size.h, small.min(1.0))
            }),
        })
    }

    /// A window that is dragged is let go where it is, and goes to its place from there
    fn drop_dragged(&mut self, now: Instant) {
        let Some((window, at)) = self
            .overview
            .dragged()
            .map(|(window, at)| (window.clone(), at))
        else {
            return;
        };
        if let Some(tile) = self
            .overview
            .tiles
            .iter_mut()
            .find(|tile| tile.window == window)
        {
            tile.from = at;
            tile.since = Some(now);
        }
    }

    fn overview_released(&mut self, pos: Point<f64, Logical>) {
        let over = self.overview_target(pos, NEAR);
        self.drop_dragged(Instant::now());
        let Some(press) = self.overview.press.take() else {
            return;
        };
        self.queue_redraw_all();
        if press.drag.is_some() {
            self.overview.hovered = None;
            if let (Some(Target::Window(window)), Some(Target::Workspace(to))) =
                (press.target, over)
                && to != self.workspaces.current
            {
                // The dialogs of a window go with it
                for window in self.family(&window) {
                    self.send_to_workspace(&window, to);
                }
            }
            return self.publish_overview();
        }
        // The fingers of a swipe that closes it, or a window that went away
        if !self.overview_takes_input() || self.overview_target(pos, 0.0) != press.target {
            return;
        }
        match press.target {
            Some(Target::Window(window)) => {
                self.focus_window(&window, SERIAL_COUNTER.next_serial());
            }
            Some(Target::Workspace(to)) => {
                self.switch_workspace(to);
                self.close_overview();
            }
            None => self.close_overview(),
        }
    }

    /// Tells the shell where the names go. None while the overview is not open or the fingers move it
    fn publish_overview(&mut self) {
        let settled = matches!(self.overview.motion, Some(Motion::Free { open: true, .. }))
            && !self.workspaces.held();
        let screens = if settled {
            self.space
                .outputs()
                .filter_map(|output| self.overview_names(output))
                .collect()
        } else {
            Vec::new()
        };
        if screens != self.overview.published {
            self.overview.published.clone_from(&screens);
            self.dbus.send(Command::OverviewChanged(screens));
        }
    }

    fn overview_names(&self, output: &Output) -> Option<OverviewScreen> {
        let screen = self.space.output_geometry(output)?.to_f64();
        let plan = self.overview_plan(output)?;
        let dragged = self.overview.dragged().map(|(window, _)| window);
        let mut empty = true;
        let mut windows = Vec::new();
        for tile in &self.overview.tiles {
            let middle = Point::from((
                tile.to.loc.x + tile.to.size.w / 2.0,
                tile.to.loc.y + tile.to.size.h / 2.0,
            ));
            if tile.workspace != self.workspaces.current || !screen.contains(middle) {
                continue;
            }
            empty = false;
            if dragged == Some(&tile.window) {
                continue;
            }
            let (title, app_id) = title_and_app_id(&tile.window);
            windows.push((
                app_id,
                title,
                (middle.x - screen.loc.x).round() as i32,
                (tile.to.loc.y + tile.to.size.h + NAME_GAP - screen.loc.y).round() as i32,
                tile.to.size.w.round() as i32,
            ));
        }
        let workspaces = plan
            .strip
            .iter()
            .map(|thumb| {
                (
                    (thumb.loc.x + thumb.size.w / 2.0 - screen.loc.x).round() as i32,
                    (thumb.loc.y + thumb.size.h - screen.loc.y).round() as i32,
                )
            })
            .collect();
        let middle = (plan.area.loc.y + plan.area.size.h / 2.0 - screen.loc.y).round() as i32;
        Some((
            output.name(),
            windows,
            workspaces,
            if empty { middle } else { -1 },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gestures::{TRACKPAD, TRACKPAD_LIFT, Tracker};

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// The screen of the TB375FC at the scale 2.25
    fn screen() -> Rect {
        rect(0.0, 0.0, 1309.0, 818.0)
    }

    fn sizes(sizes: &[(f64, f64)]) -> Vec<Size<f64, Logical>> {
        sizes.iter().map(|size| Size::from(*size)).collect()
    }

    fn end(at: Rect) -> (f64, f64) {
        (at.loc.x + at.size.w, at.loc.y + at.size.h)
    }

    #[test]
    fn the_row_of_workspaces_is_in_the_middle() {
        assert!(strip(screen(), 42.0, 1).is_empty());
        let row = strip(screen(), 42.0, 3);
        assert_eq!(row.len(), 3);
        let left = row[0].loc.x;
        let right = 1309.0 - end(row[2]).0;
        assert!((left - right).abs() < 0.01, "{left} {right}");
        assert!((row[0].size.w - 182.0).abs() < 0.1);
        // A narrow screen, turned
        let narrow = rect(1309.0, 0.0, 400.0, 1000.0);
        let row = strip(narrow, 42.0, 3);
        assert!(row[0].loc.x >= 1309.0 && end(row[2]).0 <= 1709.0);
        assert!(row[1].loc.x > end(row[0]).0);
    }

    #[test]
    fn the_windows_get_the_room_between_the_row_and_the_dock() {
        let with_row = plan(screen(), 28.0, Some(720.0), 3);
        let area = with_row.area;
        assert!(area.loc.y > end(with_row.strip[0]).1 + 20.0);
        assert!(end(area).1 < 720.0);
        let alone = plan(screen(), 28.0, Some(720.0), 1);
        assert!(alone.strip.is_empty());
        assert!(alone.area.loc.y < area.loc.y && end(alone.area).1 == end(area).1);
        assert!(end(plan(screen(), 28.0, None, 1).area).1 > 800.0);
    }

    #[test]
    fn windows_do_not_overlap_and_stay_in_the_area() {
        let area = plan(screen(), 28.0, Some(720.0), 3).area;
        let many = [
            vec![(680.0, 450.0)],
            vec![(680.0, 450.0), (480.0, 560.0), (760.0, 530.0)],
            vec![(1309.0, 790.0); 4],
            vec![(1309.0, 790.0); 9],
            vec![
                (300.0, 700.0),
                (1309.0, 790.0),
                (200.0, 100.0),
                (900.0, 300.0),
                (640.0, 480.0),
            ],
        ];
        for windows in many {
            let places = layout(area, &sizes(&windows));
            assert_eq!(places.len(), windows.len());
            let scale = places[0].size.w / windows[0].0;
            for (index, at) in places.iter().enumerate() {
                assert!(at.loc.x >= area.loc.x - 0.01 && at.loc.y >= area.loc.y - 0.01);
                assert!(end(*at).0 <= end(area).0 + 0.01, "{at:?}");
                assert!(end(*at).1 + NAME <= end(area).1 + 0.01, "{at:?}");
                // All get smaller by the same amount, and keep their shape
                assert!((at.size.w / windows[index].0 - scale).abs() < 1e-9);
                assert!((at.size.h / windows[index].1 - scale).abs() < 1e-9);
                for other in &places[index + 1..] {
                    assert!(!at.overlaps(*other), "{at:?} {other:?}");
                }
            }
            assert!(scale <= LARGEST);
        }
        assert!(layout(area, &[]).is_empty());
    }

    #[test]
    fn a_hundred_windows_are_all_there() {
        let area = plan(screen(), 28.0, Some(720.0), 3).area;
        let places = layout(area, &sizes(&[(1309.0, 790.0); 100]));
        assert_eq!(places.len(), 100);
        assert!(places.iter().all(|at| at.size.w > 0.0 && at.size.h > 0.0));
    }

    #[test]
    fn a_swipe_counts_when_it_came_far_or_was_fast() {
        // From the desktop
        assert!(opens(0.0, 0.5, 0.0));
        assert!(!opens(0.0, 0.2, 0.0));
        assert!(opens(0.0, 0.2, 2.0));
        assert!(!opens(0.0, 0.5, -3.0));
        // From the overview
        assert!(!opens(1.0, 0.5, 0.0));
        assert!(opens(1.0, 0.8, 0.0));
        assert!(!opens(1.0, 0.8, -2.0));
    }

    /// Swipes up of a person on the trackpad of the TB375FC (2026-12-27): when libinput reported how far (ms, units), and
    /// when the fingers were up. All of them were meant to open it
    #[test]
    fn quick_swipes_on_the_trackpad_open_it() {
        let opened = |reports: &[(u64, f64)], up: u64| {
            let begin = Instant::now();
            let mut tracker = Tracker::new(TRACKPAD);
            let (mut at, mut trail) = (0.0, Vec::new());
            for (ms, way) in reports {
                let now = begin + Duration::from_millis(*ms);
                if tracker.moved_by((0.0, -way).into()).is_some() {
                    trail = vec![(now, 0.0)];
                }
                if let Some(y) = tracker.vertical() {
                    at = -y / TRACKPAD_LIFT;
                    workspaces::note(&mut trail, now, at);
                }
            }
            let up = begin + Duration::from_millis(up);
            opens(0.0, at, workspaces::speed(&trail, up))
        };
        assert!(opened(&[(12, 55.7)], 29));
        assert!(opened(&[(16, 36.8), (36, 45.5)], 76));
        assert!(opened(&[(35, 47.1), (51, 28.2)], 110));
        let slow = [16.4, 19.0, 21.3, 23.3, 25.6, 27.0, 24.7];
        let slow: Vec<_> = (1..).map(|n| n * 17).zip(slow).collect();
        assert!(opened(&slow, 161));
        // Fingers that rest and move a little do not
        assert!(!opened(&[(100, 20.0), (200, 20.0)], 400));
    }

    #[test]
    fn up_and_down_both_close_it_and_back_is_back() {
        // `by` is the way down, so a swipe up is negative
        for (down, by) in [(false, -0.6), (true, 0.6)] {
            let to = came_to(0.0, opens_down(false, down), by);
            assert!(opens(0.0, to, 0.0), "opens: down {down}");
            let to = came_to(1.0, opens_down(true, down), by);
            assert!(!opens(1.0, to, 0.0), "closes: down {down}");
            // The fingers went there and came back before they lifted
            let to = came_to(1.0, opens_down(true, down), by * 0.1);
            assert!(opens(1.0, to, 0.0), "stays: down {down}");
        }
    }

    #[test]
    fn it_opens_and_closes_from_where_it_is() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        let opening = Motion::Held {
            start: 0.0,
            at: 0.4,
            trail: vec![(now - ms(50), 0.3), (now, 0.4)],
        }
        .go(true, now);
        assert_eq!(opening.at(now), 0.4);
        // As fast as the fingers were
        assert!((opening.speed(now) - 2.0).abs() < 1e-6);
        assert!(opening.at(now + ms(100)) > 0.7 && !opening.arrived(now + ms(100)));
        assert!(opening.arrived(now + ms(700)));
        assert!((opening.at(now + ms(700)) - 1.0).abs() < 1e-3);
        // A click while it still opens
        let later = now + ms(50);
        let closing = opening.go(false, later);
        assert!((closing.at(later) - opening.at(later)).abs() < 1e-9);
        assert!((closing.speed(later) - opening.speed(later)).abs() < 1e-9);
        let closing = closing.go(false, later);
        assert!(closing.at(now + ms(800)) < 1e-3 && closing.arrived(now + ms(800)));
        let mut overview = Overview::default();
        assert!(!overview.wanted());
        overview.motion = Some(closing);
        assert!(!overview.wanted());
        overview.motion = Some(opening);
        assert!(overview.wanted());
    }

    #[test]
    fn a_dragged_window_gets_smaller_near_the_row_and_stays_under_the_finger() {
        let drag = Drag {
            grip: (0.25, 0.5),
            size: (400.0, 300.0).into(),
            strip: Some((156.0, 0.3)),
        };
        let far = drag.at((600.0, 500.0).into());
        assert_eq!(far, rect(500.0, 350.0, 400.0, 300.0));
        let near = drag.at((600.0, 100.0).into());
        assert_eq!(near.size, Size::from((120.0, 90.0)));
        assert_eq!(near.loc, Point::from((570.0, 55.0)));
        let between = drag.at((600.0, 231.0).into()).size.w;
        assert!(between > 120.0 && between < 400.0);
        let alone = Drag {
            strip: None,
            ..drag
        };
        assert_eq!(alone.at((600.0, 100.0).into()).size.w, 400.0);
    }

    #[test]
    fn shortcuts_of_a_window_close_it() {
        assert!(keeps_open(Builtin::SwitchWorkspace(1)));
        assert!(keeps_open(Builtin::LockScreen));
        assert!(!keeps_open(Builtin::CloseOverview));
        assert!(!keeps_open(Builtin::Minimize));
        assert!(!keeps_open(Builtin::MoveToWorkspace(1)));
    }
}
