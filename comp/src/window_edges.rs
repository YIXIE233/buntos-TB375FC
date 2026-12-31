// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A window that the person drags to an edge of the screen: left and right put it on that half, the top maximizes it, the
//! bottom minimizes it.
//!
//! - At the edge a blue pane shows where the window goes. It is the drop color of the overview (overview_scene.rs). For the
//!   bottom the Dock opens an empty slot, and the pane is around it. Letting go does it; away from the edge, or with
//!   Escape, nothing happens.
//! - The mouse must touch the edge, a finger must be near it, because it cannot get to the last pixel. Between two screens
//!   the mouse goes on to the other one, so there it must wait in a strip for a moment.
//! - The grabs (grabs.rs) only say where the drag is. What changes the window is done after the grab is gone: smithay
//!   calls a grab with the lock of the pointer held (see window_top in state.rs).
//! - The window glides to its new place with the spring of the workspaces. Until the app has drawn the new size its last
//!   picture is stretched.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::{
        element::{
            AsRenderElements, Element, Id, Kind, surface::WaylandSurfaceRenderElement,
            utils::RescaleRenderElement,
        },
        gles::{
            GlesPixelProgram, GlesRenderer, Uniform, UniformName, UniformType,
            element::PixelShaderElement,
        },
    },
    desktop::{Window, space::SpaceRenderElements},
    output::Output,
    reexports::{
        calloop::{
            RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::xdg::shell::server::xdg_toplevel,
    },
    utils::{IsAlive, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Scale, Size},
};

use crate::{
    grabs::size_limits,
    minimize,
    panels::Fill,
    render::OutputRenderElements,
    spring::Spring,
    state::BuntState,
    windows::{self, Side},
};

type Rect = Rectangle<f64, Logical>;

/// How near the drag must be to an edge, in logical pixels. The mouse stops at the edge
const MOUSE: f64 = 2.0;
/// The same as for the bars that a finger pulls in (touch.rs)
const FINGER: f64 = 20.0;
const FINGER_TOP: f64 = 24.0;
/// An edge with another screen behind it, for the mouse, and how long it must stay there
const SHARED: f64 = 20.0;
const HOLD: Duration = Duration::from_millis(300);
/// The pane stays until the drag is this much farther away, so it does not flicker
const KEEP: f64 = 10.0;

/// The pane is this much smaller than the place of the window on each side
const INSET: f64 = 8.0;
/// Around the picture in the slot of the Dock
const AROUND_SLOT: f64 = 3.0;
/// It starts a little smaller than the window
const START: f64 = 0.94;
const CORNER: f64 = 14.0;
const SLOT_CORNER: f64 = 8.0;
const RING: f32 = 3.0;
/// --blue of the shell (theme/tokens.css). The compositor does not know light and dark, so it is always the light one
const COLOR: [f32; 3] = [0.0, 0.533, 1.0];
const FILL: f32 = 0.22;
/// --duration-fast, and the time to go away (docs/design/DESIGN-SPEC.md, 2.5)
const APPEAR: Duration = Duration::from_millis(120);
const VANISH: Duration = Duration::from_millis(140);
/// An app that does not draw its new size in this time keeps the old one
const SLOW_APP: Duration = Duration::from_millis(600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    /// In a corner the sides come first
    const ALL: [Self; 4] = [Self::Left, Self::Right, Self::Top, Self::Bottom];

    /// How far `at` is from this edge of `screen`. Negative behind it
    fn distance(self, screen: Rect, at: Point<f64, Logical>) -> f64 {
        match self {
            Self::Left => at.x - screen.loc.x,
            Self::Right => screen.loc.x + screen.size.w - at.x,
            Self::Top => at.y - screen.loc.y,
            Self::Bottom => screen.loc.y + screen.size.h - at.y,
        }
    }

    /// The point next to `at` behind this edge
    fn behind(self, screen: Rect, at: Point<f64, Logical>) -> Point<f64, Logical> {
        let (right, bottom) = (screen.loc.x + screen.size.w, screen.loc.y + screen.size.h);
        match self {
            Self::Left => (screen.loc.x - 1.0, at.y).into(),
            Self::Right => (right + 1.0, at.y).into(),
            Self::Top => (at.x, screen.loc.y - 1.0).into(),
            Self::Bottom => (at.x, bottom + 1.0).into(),
        }
    }
}

/// The edge that the drag is at. `shared` says whether another screen is behind an edge, `now` is the edge until now
fn edge_at(
    screen: Rect,
    at: Point<f64, Logical>,
    finger: bool,
    shared: impl Fn(Edge) -> bool,
    now: Option<Edge>,
) -> Option<Edge> {
    Edge::ALL.into_iter().find(|&edge| {
        let reach = match (finger, edge) {
            (true, Edge::Top) => FINGER_TOP,
            (true, _) => FINGER,
            (false, _) if shared(edge) => SHARED,
            (false, _) => MOUSE,
        };
        let keep = if now == Some(edge) { KEEP } else { 0.0 };
        edge.distance(screen, at) <= reach + keep
    })
}

struct Waiting {
    edge: Edge,
    output: Output,
    timer: RegistrationToken,
}

/// The window that a pointer or a finger moves
struct Drag {
    window: Window,
    /// Its place before the drag. After a maximized window or a half: the place that it remembers
    before: Option<Rectangle<i32, Logical>>,
    /// The edge where the drag began does nothing until the drag has left it once
    began_at: Option<Edge>,
    moved: bool,
    armed: Option<(Edge, Output)>,
    waiting: Option<Waiting>,
}

/// The blue pane
struct Pane {
    window: Window,
    edge: Edge,
    output: Output,
    from: Rect,
    to: Rect,
    corners: (f64, f64),
    since: Instant,
    /// How visible it was, whether it comes or goes, and since when
    fade: (f64, bool, Instant),
}

impl Pane {
    fn way(&self, now: Instant) -> f64 {
        1.0 - Spring::new(1.0, 0.0, self.since).left(now)
    }

    fn rect(&self, now: Instant) -> Rect {
        mix(self.from, self.to, self.way(now))
    }

    fn corner(&self, now: Instant) -> f64 {
        self.corners.0 + (self.corners.1 - self.corners.0) * self.way(now)
    }

    fn alpha(&self, now: Instant) -> f64 {
        let (from, comes, since) = self.fade;
        let gone = now.saturating_duration_since(since).as_secs_f64();
        if comes {
            (from + gone / APPEAR.as_secs_f64()).min(1.0)
        } else {
            (from - gone / VANISH.as_secs_f64()).max(0.0)
        }
    }

    fn go(&mut self, to: Rect, corner: f64, now: Instant) {
        self.corners = (self.corner(now), corner);
        self.from = self.rect(now);
        self.to = to;
        self.since = now;
    }

    fn fade(&mut self, comes: bool, now: Instant) {
        if self.fade.1 != comes {
            self.fade = (self.alpha(now), comes, now);
        }
    }

    fn gone(&self, now: Instant) -> bool {
        !self.fade.1 && self.alpha(now) == 0.0
    }

    fn moves(&self, now: Instant) -> bool {
        self.way(now) < 1.0 || !self.fade.1 || self.alpha(now) < 1.0
    }
}

/// The window on its way to its new place
struct Glide {
    window: Window,
    from: Rect,
    /// The size that the window gets, and the one that it had
    size: Size<i32, Logical>,
    old: Size<i32, Logical>,
    since: Instant,
}

struct Drawn {
    rect: Rect,
    corner: f64,
    alpha: f64,
    scale: f64,
    element: PixelShaderElement,
}

#[derive(Default)]
pub struct WindowEdges {
    drag: Option<Drag>,
    pane: Option<Pane>,
    glide: Option<Glide>,
    /// The window that would go into the empty slot of the Dock, and the number of that slot
    slot: Option<(Window, u32)>,
    /// None before the first use, Some(None) if the driver refused it
    program: Option<Option<GlesPixelProgram>>,
    /// By the name of the screen. A pane that rests is the same element, so nothing is drawn again
    drawn: HashMap<String, Drawn>,
}

impl WindowEdges {
    /// The renderer draws frame after frame
    pub fn moves(&self) -> bool {
        let now = Instant::now();
        self.glide.is_some() || self.pane.as_ref().is_some_and(|pane| pane.moves(now))
    }

    /// A pane shows what letting go does
    pub fn is_armed(&self) -> bool {
        self.drag.as_ref().is_some_and(|drag| drag.armed.is_some())
    }

    /// A hidden Dock comes out for its slot
    pub fn reveals_dock(&self) -> bool {
        self.slot.is_some()
    }

    /// The number of the empty slot in the Dock (publish_minimized)
    pub fn empty_slot(&self) -> Option<u32> {
        self.slot.as_ref().map(|(_, id)| *id)
    }

    /// The window goes into the slot that is open for it
    pub fn take_slot(&mut self, window: &Window) -> Option<u32> {
        self.slot
            .take_if(|(other, _)| other == window)
            .map(|(_, id)| id)
    }

    /// The window that glides now. Its picture is not where the space has it
    pub fn gliding(&self) -> Option<&Window> {
        self.glide.as_ref().map(|glide| &glide.window)
    }

    /// The pane as an element of one screen
    fn pane_on(
        &mut self,
        renderer: &mut GlesRenderer,
        output: &Output,
        screen: Rectangle<i32, Logical>,
        scale: f64,
    ) -> Option<PixelShaderElement> {
        let now = Instant::now();
        let name = output.name();
        let shown = self.pane.as_ref().and_then(|pane| {
            let mut rect = pane.rect(now);
            rect.loc -= screen.loc.to_f64();
            let alpha = pane.alpha(now);
            let on_screen = rect.overlaps(Rect::from_size(screen.size.to_f64()));
            (on_screen && alpha > 0.0).then_some((rect, pane.corner(now), alpha))
        });
        let Some((rect, corner, alpha)) = shown else {
            self.drawn.remove(&name);
            return None;
        };
        if let Some(old) = self.drawn.get(&name).filter(|old| {
            old.rect == rect && old.corner == corner && old.alpha == alpha && old.scale == scale
        }) {
            return Some(old.element.clone());
        }
        let program = self
            .program
            .get_or_insert_with(|| compile(renderer))
            .clone()?;
        let element = pane_element(program, rect, corner, alpha, scale);
        self.drawn.insert(
            name,
            Drawn {
                rect,
                corner,
                alpha,
                scale,
                element: element.clone(),
            },
        );
        Some(element)
    }

    /// Puts the pane right under the dragged window, or over the Dock, and draws a window that glides on its way.
    /// `glide` is glide_rect. The windows are in `elements` from `start` on
    pub fn place(
        &mut self,
        renderer: &mut GlesRenderer,
        elements: &mut Vec<OutputRenderElements>,
        start: usize,
        glide: Option<(Window, Rect)>,
        output: &Output,
        screen: Rectangle<i32, Logical>,
        scale: Scale<f64>,
    ) {
        if let Some((window, mut rect)) = glide {
            rect.loc -= screen.loc.to_f64();
            let ids = surfaces(&window);
            if let Some(at) = position(elements, start, &ids) {
                let mut index = 0;
                elements.retain(|element| {
                    index += 1;
                    index <= start || !ids.contains(element.id())
                });
                elements.splice(at..at, stretched(renderer, &window, rect, scale));
            }
        }
        let Some(element) = self.pane_on(renderer, output, screen, scale.x) else {
            return;
        };
        let Some(pane) = &self.pane else {
            return;
        };
        let at = if pane.edge == Edge::Bottom {
            start
        } else {
            let ids = surfaces(&pane.window);
            elements[start..]
                .iter()
                .rposition(|element| ids.contains(element.id()))
                .map(|index| start + index + 1)
                .or_else(|| {
                    // The window is not on this screen: over the other windows, under the bars
                    elements
                        .iter()
                        .skip(start)
                        .position(is_window)
                        .map(|i| start + i)
                })
                .unwrap_or(elements.len())
        };
        elements.insert(at, OutputRenderElements::Highlight(element));
    }
}

fn pane_element(
    program: GlesPixelProgram,
    rect: Rect,
    corner: f64,
    alpha: f64,
    scale: f64,
) -> PixelShaderElement {
    // The element has whole pixels, the pane in it moves smoothly
    let area = around(rect);
    let inner = rect.loc - area.loc.to_f64();
    PixelShaderElement::new(
        program,
        area,
        None,
        alpha as f32,
        vec![
            Uniform::new(
                "rect",
                [
                    inner.x as f32,
                    inner.y as f32,
                    rect.size.w as f32,
                    rect.size.h as f32,
                ],
            ),
            Uniform::new("corner", corner as f32),
            Uniform::new("ring", RING),
            Uniform::new("fill", FILL),
            Uniform::new("scale", scale as f32),
            Uniform::new("color", COLOR),
        ],
        Kind::Unspecified,
    )
}

fn is_window(element: &OutputRenderElements) -> bool {
    matches!(
        element,
        OutputRenderElements::Space(SpaceRenderElements::Element(_))
    )
}

fn position(elements: &[OutputRenderElements], start: usize, ids: &HashSet<Id>) -> Option<usize> {
    elements
        .iter()
        .skip(start)
        .position(|element| ids.contains(element.id()))
        .map(|index| start + index)
}

fn surfaces(window: &Window) -> HashSet<Id> {
    minimize::window_surfaces(window).into_iter().collect()
}

/// The surfaces of the window, with its frame in `rect` of the screen
fn stretched(
    renderer: &mut GlesRenderer,
    window: &Window,
    rect: Rect,
    scale: Scale<f64>,
) -> Vec<OutputRenderElements> {
    let frame = window.geometry();
    if frame.is_empty() {
        return Vec::new();
    }
    let by = Scale::from((
        rect.size.w / f64::from(frame.size.w),
        rect.size.h / f64::from(frame.size.h),
    ));
    let corner: Point<i32, Physical> = rect.loc.to_physical(scale).to_i32_round();
    let shadow: Point<i32, Physical> = frame.loc.to_physical_precise_round(scale);
    window
        .render_elements::<WaylandSurfaceRenderElement<GlesRenderer>>(
            renderer,
            corner - shadow,
            scale,
            1.0,
        )
        .into_iter()
        .map(|element| {
            OutputRenderElements::Smaller(RescaleRenderElement::from_element(element, corner, by))
        })
        .collect()
}

fn mix(from: Rect, to: Rect, way: f64) -> Rect {
    let part = |from: f64, to: f64| from + (to - from) * way;
    Rect::new(
        (part(from.loc.x, to.loc.x), part(from.loc.y, to.loc.y)).into(),
        (part(from.size.w, to.size.w), part(from.size.h, to.size.h)).into(),
    )
}

/// `by` smaller on each side, or larger if it is negative
fn inset(rect: Rect, by: f64) -> Rect {
    Rect::new(
        (rect.loc.x + by, rect.loc.y + by).into(),
        (
            (rect.size.w - 2.0 * by).max(0.0),
            (rect.size.h - 2.0 * by).max(0.0),
        )
            .into(),
    )
}

/// Whole logical pixels around `rect`, with one more for the smooth line
fn around(rect: Rect) -> Rectangle<i32, Logical> {
    let (left, top) = (rect.loc.x.floor() - 1.0, rect.loc.y.floor() - 1.0);
    let right = (rect.loc.x + rect.size.w).ceil() + 1.0;
    let bottom = (rect.loc.y + rect.size.h).ceil() + 1.0;
    Rectangle::new(
        (left as i32, top as i32).into(),
        ((right - left) as i32, (bottom - top) as i32).into(),
    )
}

/// `size` in the middle of `area`, not larger than it
fn centered(size: Size<i32, Logical>, area: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
    let size = Size::from((size.w.min(area.size.w), size.h.min(area.size.h)));
    Rectangle::new(
        (
            area.loc.x + (area.size.w - size.w) / 2,
            area.loc.y + (area.size.h - size.h) / 2,
        )
            .into(),
        size,
    )
}

const SHADER: &str = r#"
#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif

varying vec2 v_coords;
uniform vec2 size;
uniform float alpha;
#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform vec4 rect;
uniform float corner;
uniform float ring;
uniform float fill;
uniform float scale;
uniform vec3 color;

void main() {
    vec2 half_size = rect.zw * 0.5;
    float r = min(corner, min(half_size.x, half_size.y));
    vec2 q = abs(v_coords * size - rect.xy - half_size) - half_size + vec2(r);
    float d = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - r;
    float outer = clamp(0.5 - d * scale, 0.0, 1.0);
    float inner = clamp(0.5 - (d + ring) * scale, 0.0, 1.0);
    float a = ((outer - inner) + inner * fill) * alpha;
    gl_FragColor = vec4(color * a, a);
#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        gl_FragColor = vec4(0.0, 0.2, 0.0, 0.2) + gl_FragColor * 0.8;
#endif
}
"#;

fn compile(renderer: &mut GlesRenderer) -> Option<GlesPixelProgram> {
    renderer
        .compile_custom_pixel_shader(
            SHADER,
            &[
                UniformName::new("rect", UniformType::_4f),
                UniformName::new("corner", UniformType::_1f),
                UniformName::new("ring", UniformType::_1f),
                UniformName::new("fill", UniformType::_1f),
                UniformName::new("scale", UniformType::_1f),
                UniformName::new("color", UniformType::_3f),
            ],
        )
        .inspect_err(|err| tracing::warn!("no pane at the edges of the screen: {err}"))
        .ok()
}

impl BuntState {
    pub fn set_drag_to_edges(&mut self, on: bool) {
        self.prefs.drag_to_edges = Some(on);
        self.prefs.save();
        self.dbus.update(|snapshot| snapshot.drag_to_edges = on);
        tracing::info!("windows dragged to the edges of the screen: {on}");
    }

    /// The person starts to move the window (start_moving). `before` is where it goes back to
    pub(crate) fn begin_edge_drag(
        &mut self,
        window: &Window,
        before: Option<Rectangle<i32, Logical>>,
    ) {
        self.end_edge_drag();
        self.window_edges
            .glide
            .take_if(|glide| glide.window == *window);
        self.window_edges.drag = Some(Drag {
            window: window.clone(),
            before,
            began_at: None,
            moved: false,
            armed: None,
            waiting: None,
        });
    }

    /// The drag that began at `start` is at `at`. The grabs call this with the lock of the pointer held
    pub(crate) fn drag_near_edge(
        &mut self,
        window: &Window,
        start: Point<f64, Logical>,
        at: Point<f64, Logical>,
        finger: bool,
    ) {
        let now = match &self.window_edges.drag {
            Some(drag) if drag.window == *window => drag.armed.clone(),
            _ => return,
        };
        let found = self
            .space
            .output_under(at)
            .next()
            .cloned()
            .and_then(|output| {
                let on_it = now.as_ref().filter(|(_, other)| *other == output);
                let edge = self.edge_of(&output, at, finger, on_it.map(|(edge, _)| *edge))?;
                Some((edge, output))
            });
        let began = self
            .window_edges
            .drag
            .as_ref()
            .is_some_and(|drag| !drag.moved);
        let start_edge = began
            .then(|| self.space.output_under(start).next().cloned())
            .flatten()
            .and_then(|output| self.edge_of(&output, start, finger, None));
        let Some(drag) = &mut self.window_edges.drag else {
            return;
        };
        if began {
            drag.moved = true;
            drag.began_at = start_edge;
        }
        let edge = found.as_ref().map(|(edge, _)| *edge);
        if drag.began_at.is_some() && drag.began_at != edge {
            drag.began_at = None;
        }
        let found = found
            .filter(|_| drag.began_at.is_none())
            .filter(|(edge, _)| self.may_go_to(window, *edge));
        let Some((edge, output)) = found else {
            self.stop_waiting();
            self.disarm_edge();
            return;
        };
        if now.as_ref() == Some(&(edge, output.clone())) {
            return;
        }
        if !finger && self.is_shared(&output, edge, at) {
            self.wait_at_edge(edge, output);
        } else {
            self.stop_waiting();
            self.arm_edge(edge, output);
        }
    }

    fn edge_of(
        &self,
        output: &Output,
        at: Point<f64, Logical>,
        finger: bool,
        now: Option<Edge>,
    ) -> Option<Edge> {
        let screen = self.space.output_geometry(output)?.to_f64();
        let shared = |edge: Edge| self.is_shared(output, edge, at);
        edge_at(screen, at, finger, shared, now)
    }

    /// Another screen is behind this edge, next to `at`
    fn is_shared(&self, output: &Output, edge: Edge, at: Point<f64, Logical>) -> bool {
        self.space.output_geometry(output).is_some_and(|screen| {
            let behind = edge.behind(screen.to_f64(), at);
            self.space.output_under(behind).any(|other| other != output)
        })
    }

    fn may_go_to(&self, window: &Window, edge: Edge) -> bool {
        let Some(toplevel) = window.toplevel() else {
            return false;
        };
        let (min, max) = size_limits(toplevel);
        let fixed = !max.is_empty() && min == max;
        self.prefs.drag_to_edges.unwrap_or(true)
            && !self.session_lock.is_locked()
            && !self.overview_visible()
            && !Self::has_state(toplevel, xdg_toplevel::State::Fullscreen)
            && (edge == Edge::Bottom || !fixed)
    }

    /// The mouse is at an edge between two screens
    fn wait_at_edge(&mut self, edge: Edge, output: Output) {
        let waits = self
            .window_edges
            .drag
            .as_ref()
            .and_then(|drag| drag.waiting.as_ref())
            .is_some_and(|waiting| waiting.edge == edge && waiting.output == output);
        if waits {
            return;
        }
        self.stop_waiting();
        self.disarm_edge();
        let timer = self
            .loop_handle
            .insert_source(Timer::from_duration(HOLD), |_, _, state| {
                let waiting = state
                    .window_edges
                    .drag
                    .as_mut()
                    .and_then(|drag| drag.waiting.take());
                if let Some(waiting) = waiting {
                    state.arm_edge(waiting.edge, waiting.output);
                }
                TimeoutAction::Drop
            });
        match (timer, &mut self.window_edges.drag) {
            (Ok(timer), Some(drag)) => {
                drag.waiting = Some(Waiting {
                    edge,
                    output,
                    timer,
                });
            }
            (Ok(timer), None) => self.loop_handle.remove(timer),
            (Err(err), _) => tracing::warn!("cannot wait at the edge: {}", err.error),
        }
    }

    fn stop_waiting(&mut self) {
        if let Some(waiting) = self
            .window_edges
            .drag
            .as_mut()
            .and_then(|drag| drag.waiting.take())
        {
            self.loop_handle.remove(waiting.timer);
        }
    }

    /// Letting go here does something from now on: the pane comes
    fn arm_edge(&mut self, edge: Edge, output: Output) {
        let Some(drag) = &mut self.window_edges.drag else {
            return;
        };
        drag.armed = Some((edge, output.clone()));
        let window = drag.window.clone();
        if edge == Edge::Bottom {
            self.open_dock_slot(&window);
        } else {
            self.close_dock_slot();
        }
        let (Some(to), Some(frame)) = (
            self.pane_place(&window, edge, &output),
            self.space.element_geometry(&window),
        ) else {
            return;
        };
        let now = Instant::now();
        let corner = corner_for(edge);
        match &mut self.window_edges.pane {
            Some(pane) if pane.window == window => {
                pane.go(to, corner, now);
                pane.fade(true, now);
                (pane.edge, pane.output) = (edge, output);
            }
            pane => {
                let frame = frame.to_f64();
                let small = (
                    frame.size.w * (1.0 - START) / 2.0,
                    frame.size.h * (1.0 - START) / 2.0,
                );
                let from = Rect::new(
                    (frame.loc.x + small.0, frame.loc.y + small.1).into(),
                    (frame.size.w * START, frame.size.h * START).into(),
                );
                *pane = Some(Pane {
                    window,
                    edge,
                    output,
                    from,
                    to,
                    corners: (CORNER, corner),
                    since: now,
                    fade: (0.0, true, now),
                });
            }
        }
        self.queue_redraw_all();
    }

    /// The drag left the edge: letting go only leaves the window where it is
    fn disarm_edge(&mut self) {
        let armed = self
            .window_edges
            .drag
            .as_mut()
            .and_then(|drag| drag.armed.take());
        if armed.is_some() {
            self.close_dock_slot();
            self.fade_pane();
        }
    }

    fn fade_pane(&mut self) {
        if let Some(pane) = &mut self.window_edges.pane {
            pane.fade(false, Instant::now());
            self.queue_redraw_all();
        }
    }

    fn open_dock_slot(&mut self, window: &Window) {
        if self.window_edges.slot.is_none() {
            self.window_edges.slot = Some((window.clone(), windows::next_minimized_id()));
            self.publish_minimized();
        }
    }

    fn close_dock_slot(&mut self) {
        if self.window_edges.slot.take().is_some() {
            self.publish_minimized();
        }
    }

    /// Where the pane goes (global coordinates)
    fn pane_place(&self, window: &Window, edge: Edge, output: &Output) -> Option<Rect> {
        if edge == Edge::Bottom {
            let id = self.window_edges.empty_slot()?;
            let frame = self.space.element_geometry(window)?;
            let picture = minimize::fit(frame, self.slot_area(id, frame));
            return Some(inset(picture, -AROUND_SLOT));
        }
        let place = self.place_at_edge(window, edge, output)?;
        Some(inset(place.to_f64(), INSET))
    }

    /// Where the window goes, for all edges but the bottom
    fn place_at_edge(
        &self,
        window: &Window,
        edge: Edge,
        output: &Output,
    ) -> Option<Rectangle<i32, Logical>> {
        let half = |side| {
            let area = self.window_area_on(output, Fill::Normal)?;
            let limits = size_limits(window.toplevel()?);
            Some(windows::half(area, side, limits))
        };
        match edge {
            Edge::Left => half(Side::Left),
            Edge::Right => half(Side::Right),
            Edge::Top => self.window_area_on(output, Fill::Maximized),
            Edge::Bottom => None,
        }
    }

    /// The button or the finger is up. The grab still has the lock of the pointer, so the rest comes after it
    pub(crate) fn release_at_edge(&mut self) {
        self.stop_waiting();
        let Some(drag) = self.window_edges.drag.take() else {
            return;
        };
        let Some((edge, output)) = drag.armed else {
            return;
        };
        self.fade_pane();
        self.loop_handle.insert_idle(move |state| {
            state.go_to_edge(&drag.window, edge, &output, drag.before);
            state.close_dock_slot();
            state.queue_redraw_all();
        });
    }

    /// The drag ended without letting go: the screen was locked, a finger was taken away
    pub(crate) fn end_edge_drag(&mut self) {
        self.stop_waiting();
        self.disarm_edge();
        self.window_edges.drag = None;
    }

    /// Escape while a pane is shown: the window goes back to where it was. The keyboard has its lock, so later
    pub(crate) fn cancel_edge_drag(&mut self) {
        let Some(drag) = &self.window_edges.drag else {
            return;
        };
        let (window, before) = (drag.window.clone(), drag.before);
        self.end_edge_drag();
        self.loop_handle.insert_idle(move |state| {
            if state.dragged_window().as_ref() == Some(&window) {
                if let Some(touch) = state.seat.get_touch() {
                    touch.unset_grab(state);
                }
                if let Some(pointer) = state.seat.get_pointer()
                    && pointer.is_grabbed()
                {
                    let time = state.start_time.elapsed().as_millis() as u32;
                    pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), time);
                }
            }
            if let Some(before) = before
                && state.space.element_location(&window).is_some()
            {
                state.space.map_element(window, before.loc, true);
            }
            state.queue_redraw_all();
        });
    }

    fn go_to_edge(
        &mut self,
        window: &Window,
        edge: Edge,
        output: &Output,
        before: Option<Rectangle<i32, Logical>>,
    ) {
        let (Some(frame), Some(toplevel)) = (
            self.space.element_geometry(window),
            window
                .toplevel()
                .filter(|toplevel| toplevel.alive())
                .cloned(),
        ) else {
            return;
        };
        if !self.may_go_to(window, edge) {
            return;
        }
        let home = self.home_on(output, before.unwrap_or(frame));
        if edge == Edge::Bottom {
            self.minimize(window);
            if let Some(home) = home {
                self.return_hidden_to(window, home.loc);
            }
            return;
        }
        let Some(place) = self.place_at_edge(window, edge, output) else {
            return;
        };
        self.change_placement_on(&toplevel, Some(output), |states| {
            Side::unset(states);
            states.unset(xdg_toplevel::State::Maximized);
            match edge {
                Edge::Left => Side::Left.set(states),
                Edge::Right => Side::Right.set(states),
                _ => {
                    states.set(xdg_toplevel::State::Maximized);
                }
            }
        });
        if let Some(home) = home {
            Self::remember_place(window, home);
        }
        self.window_edges.glide = Some(Glide {
            window: window.clone(),
            from: frame.to_f64(),
            size: place.size,
            old: frame.size,
            since: Instant::now(),
        });
    }

    /// Where a window from `before` goes back to on this screen. If it came from another one: in the middle
    fn home_on(
        &self,
        output: &Output,
        before: Rectangle<i32, Logical>,
    ) -> Option<Rectangle<i32, Logical>> {
        if self.output_for(before).as_ref() == Some(output) {
            return Some(before);
        }
        let area = self.window_area_on(output, Fill::Normal)?;
        Some(centered(before.size, area))
    }

    /// Before each frame (udev.rs): the Dock may have moved its slot, and what is done goes away
    pub fn update_window_edges(&mut self) {
        let now = Instant::now();
        let place = self
            .window_edges
            .pane
            .as_ref()
            .filter(|pane| pane.fade.1)
            .and_then(|pane| self.pane_place(&pane.window, pane.edge, &pane.output));
        if let (Some(pane), Some(place)) = (&mut self.window_edges.pane, place)
            && pane.to != place
        {
            pane.go(place, corner_for(pane.edge), now);
        }
        if self
            .window_edges
            .pane
            .take_if(|pane| pane.gone(now) || !pane.window.alive())
            .is_some()
        {
            self.queue_redraw_all();
        }
        let ends = self.window_edges.glide.as_ref().is_some_and(|glide| {
            let arrived = Spring::new(1.0, 0.0, glide.since).arrived(now);
            let drew = glide.window.geometry().size != glide.old || glide.size == glide.old;
            let slow = now.saturating_duration_since(glide.since) > SLOW_APP;
            (arrived && (drew || slow))
                || self.space.element_location(&glide.window).is_none()
                || self.overview_visible()
        });
        if ends {
            self.window_edges.glide = None;
            self.queue_redraw_all();
        }
    }

    /// The window that glides, and where its picture is now (global coordinates)
    pub fn glide_rect(&self) -> Option<(Window, Rect)> {
        let glide = self.window_edges.glide.as_ref()?;
        let real = self.space.element_geometry(&glide.window)?;
        // As soon as the app drew its new size, that one counts: a terminal can be a little smaller
        let size = if real.size == glide.old {
            glide.size
        } else {
            real.size
        };
        let to = Rectangle::new(real.loc, size).to_f64();
        let way = 1.0 - Spring::new(1.0, 0.0, glide.since).left(Instant::now());
        Some((glide.window.clone(), mix(glide.from, to, way)))
    }
}

fn corner_for(edge: Edge) -> f64 {
    if edge == Edge::Bottom {
        SLOT_CORNER
    } else {
        CORNER
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect::new((x, y).into(), (w, h).into())
    }

    /// The tablet in landscape, with a monitor above it
    fn tablet(x: f64, y: f64, finger: bool, now: Option<Edge>) -> Option<Edge> {
        let at = Point::from((x, 1000.0 + y));
        let screen = rect(0.0, 1000.0, 1309.0, 818.0);
        edge_at(screen, at, finger, |edge| edge == Edge::Top, now)
    }

    #[test]
    fn the_mouse_must_touch_the_edge() {
        assert_eq!(tablet(0.0, 400.0, false, None), Some(Edge::Left));
        assert_eq!(tablet(3.0, 400.0, false, None), None);
        // The pointer stops one pixel before the right and the lower end
        assert_eq!(tablet(1308.0, 400.0, false, None), Some(Edge::Right));
        assert_eq!(tablet(600.0, 817.0, false, None), Some(Edge::Bottom));
        assert_eq!(tablet(600.0, 810.0, false, None), None);
        // Behind the upper edge is the monitor: a strip
        assert_eq!(tablet(600.0, 20.0, false, None), Some(Edge::Top));
        assert_eq!(tablet(600.0, 21.0, false, None), None);
    }

    #[test]
    fn a_finger_is_enough_near_the_edge() {
        assert_eq!(tablet(20.0, 400.0, true, None), Some(Edge::Left));
        assert_eq!(tablet(21.0, 400.0, true, None), None);
        assert_eq!(tablet(1290.0, 400.0, true, None), Some(Edge::Right));
        assert_eq!(tablet(600.0, 24.0, true, None), Some(Edge::Top));
        assert_eq!(tablet(600.0, 799.0, true, None), Some(Edge::Bottom));
    }

    #[test]
    fn the_sides_win_in_a_corner() {
        assert_eq!(tablet(0.0, 0.0, false, None), Some(Edge::Left));
        assert_eq!(tablet(1308.0, 817.0, false, None), Some(Edge::Right));
        assert_eq!(tablet(5.0, 815.0, true, None), Some(Edge::Left));
    }

    /// A hand that shakes at the border does not make the pane flicker
    #[test]
    fn the_edge_stays_a_little_longer_than_it_takes_to_get_there() {
        assert_eq!(
            tablet(25.0, 400.0, true, Some(Edge::Left)),
            Some(Edge::Left)
        );
        assert_eq!(tablet(31.0, 400.0, true, Some(Edge::Left)), None);
        assert_eq!(tablet(25.0, 400.0, true, Some(Edge::Right)), None);
    }

    #[test]
    fn behind_an_edge_is_the_other_screen() {
        let screen = rect(0.0, 1000.0, 1309.0, 818.0);
        let at = Point::from((600.0, 1005.0));
        assert_eq!(Edge::Top.behind(screen, at), (600.0, 999.0).into());
        assert_eq!(Edge::Bottom.behind(screen, at), (600.0, 1819.0).into());
        assert_eq!(Edge::Left.behind(screen, at), (-1.0, 1005.0).into());
        assert_eq!(Edge::Right.behind(screen, at), (1310.0, 1005.0).into());
    }

    #[test]
    fn places_are_mixed_made_smaller_and_centered() {
        let (from, to) = (rect(0.0, 0.0, 100.0, 50.0), rect(10.0, 20.0, 200.0, 100.0));
        assert_eq!(mix(from, to, 0.0), from);
        assert_eq!(mix(from, to, 0.5), rect(5.0, 10.0, 150.0, 75.0));
        assert_eq!(mix(from, to, 1.0), to);
        assert_eq!(inset(to, 8.0), rect(18.0, 28.0, 184.0, 84.0));
        assert_eq!(inset(to, -3.0), rect(7.0, 17.0, 206.0, 106.0));
        assert_eq!(
            inset(rect(0.0, 0.0, 10.0, 10.0), 8.0).size,
            (0.0, 0.0).into()
        );
        assert_eq!(
            around(rect(10.5, 20.0, 30.0, 40.0)),
            Rectangle::new((9, 19).into(), (33, 42).into())
        );
        let area = Rectangle::new((0, 28).into(), (1000, 700).into());
        assert_eq!(
            centered((600, 500).into(), area),
            Rectangle::new((200, 128).into(), (600, 500).into())
        );
        // A window from a larger screen
        assert_eq!(centered((1600, 900).into(), area), area);
    }

    /// The ring and the light fill, in the real shader. Skipped without a software EGL device
    #[test]
    fn the_pane_is_a_blue_ring_with_a_light_fill() {
        let _gl = testing::gl_lock();
        let Some(mut renderer) = testing::software_renderer() else {
            eprintln!("no software EGL device; skipping");
            return;
        };
        let size = (120, 80);
        let mut frames = testing::Frames::new(&mut renderer, size.into(), 1.0);
        let program = compile(&mut renderer).expect("the shader of the pane compiles");
        let mut draw = |alpha| {
            let pane = rect(20.0, 20.0, 80.0, 40.0);
            let element = pane_element(program.clone(), pane, CORNER, alpha, 1.0);
            let pixels = frames.render(&mut renderer, &[OutputRenderElements::Highlight(element)]);
            move |x, y| testing::pixel(&pixels, size.0 as usize, x, y)
        };
        let near = |got: [u8; 4], want: [u8; 3]| {
            let close = got
                .iter()
                .zip(want)
                .all(|(got, want)| got.abs_diff(want) <= 4);
            assert!(close, "{got:?}, not {want:?}");
        };
        let at = draw(1.0);
        near(at(60, 21), [0, 136, 255]);
        near(at(21, 40), [0, 136, 255]);
        near(at(60, 40), [0, 30, 56]);
        // Outside, and in the round corner
        near(at(60, 17), [0, 0, 0]);
        near(at(20, 20), [0, 0, 0]);
        // Half visible
        near(draw(0.5)(60, 21), [0, 68, 128]);
    }
}
