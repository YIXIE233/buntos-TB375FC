// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The agent terminal: the terminal of the person (foot) with the coding agent of their choice, in a window that drops
//! from the top of the screen over the other windows. Omarchy has the same as its "Quake console".
//!
//! - It opens with a swipe down from the middle of the menu bar (ShowAgentTerminal, shell/src/bar_swipe.rs) or with a
//!   swipe of three fingers (gestures.rs). The first time starts the agent. After that the window only hides, so the
//!   agent keeps working. When the agent ends, the window closes and the next swipe starts a new one.
//! - A press outside hides it, and so do a swipe up from the handle at its lower edge, ⌘M, ⌘H, and any other window that
//!   gets the keyboard. Escape stays free: agents use it.
//! - The window is in the space like the others, so input, menus and the scale work as usual. It is not in the Dock, not
//!   in ⌘⇥ and does not count for hiding the bars. Its place is fixed: no move, no resize, no full screen.
//! - The window is known by the process that this file started, not by its app ID: any app can pick an app ID.

use std::{
    path::PathBuf,
    process::Child,
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                Element, Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                solid::{SolidColorBuffer, SolidColorRenderElement},
            },
            gles::GlesRenderer,
        },
    },
    desktop::Window,
    output::Output,
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Scale, Size, Transform},
    wayland::shell::xdg::ToplevelSurface,
};

use crate::{
    panels::{Fill, Reveal},
    prefs::AgentTerminalPrefs,
    render::OutputRenderElements,
    screenshot,
    state::BuntState,
    windows::Hidden,
};

/// Shortcuts treat the window as a terminal by this ID (shortcuts.rs)
pub const APP_ID: &str = "org.buntos.AgentTerminal";
const WIDTH: i32 = 980;
/// The strip at the lower edge with the handle. foot keeps it free of text (the padding in `command_line`)
const HANDLE_STRIP: i32 = 28;
/// Width and height of the handle
const HANDLE: (i32, i32) = (40, 4);
/// How far up a finger goes from the handle until the window hides
const SWIPE: f64 = 24.0;
/// How dark the desktop behind the window gets
const DIM: f32 = 0.4;
/// Without a window after this time, a swipe starts the terminal again
const START_WAIT: Duration = Duration::from_secs(10);

/// `$1` is the command, run by a login shell, because that one knows the folder ~/.local/bin. A command that fails at
/// once (a wrong name, for example) leaves a shell, so the person can read the message and try another
const SCRIPT: &str = r#"SHELL=${SHELL:-/bin/sh}
[ -n "$1" ] || exec "$SHELL" -l
started=$(date +%s)
"$SHELL" -lc "$1"
code=$?
if [ "$code" -ne 0 ] && [ $(($(date +%s) - started)) -lt 5 ]; then
    exec "$SHELL" -l
fi"#;

/// State of the agent terminal (BuntState::agent_terminal)
pub struct AgentTerminal {
    process: Option<(Child, Instant)>,
    window: Option<Window>,
    /// The window has drawn itself once. Before that there is nothing to slide in
    drawn: bool,
    slide: Reveal,
    /// The mouse button that hid the window. Its release goes to no app
    swallowed: Option<u32>,
    dim: SolidColorBuffer,
    handle: Option<(Size<i32, Logical>, MemoryRenderBuffer)>,
}

impl Default for AgentTerminal {
    fn default() -> Self {
        Self {
            process: None,
            window: None,
            drawn: false,
            slide: Reveal::hidden(),
            swallowed: None,
            dim: SolidColorBuffer::new((0, 0), [0.0; 4]),
            handle: None,
        }
    }
}

/// Where a finger or the pointer presses while the window is there
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    Handle,
    Outside,
}

/// The place of the window: under the menu bar, in the middle, half of what is left of the screen. `area` is where windows
/// go. It ends above the on-screen keyboard, and the window does too
fn place(
    screen: Rectangle<i32, Logical>,
    area: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let width = WIDTH.min(area.size.w);
    let below = screen.loc.y + screen.size.h - area.loc.y;
    let height = (below / 2).min(area.size.h).max(1);
    let x = area.loc.x + (area.size.w - width) / 2;
    Rectangle::new((x, area.loc.y).into(), (width, height).into())
}

/// The place while the window slides: `shown` goes from 0 (above its place) to 1
fn slid(place: Rectangle<i32, Logical>, shown: f64) -> Point<i32, Logical> {
    let up = f64::from(place.size.h - 1) * (1.0 - shown);
    place.loc - Point::from((0, up.round() as i32))
}

/// Whether a finger that started on the handle went up far enough
pub fn pushed_up(start: Point<f64, Logical>, now: Point<f64, Logical>) -> bool {
    start.y - now.y >= SWIPE
}

/// The folder of the settings. `~` is the home folder, and a folder that does not exist becomes the home folder
fn folder(name: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
    let path = match name.strip_prefix('~') {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(name),
    };
    if path.is_absolute() && path.is_dir() {
        path
    } else {
        tracing::warn!("agent terminal: no folder {name:?}; starting in the home folder");
        home
    }
}

fn command_line(command: &str, folder: &str) -> Vec<String> {
    let padding = format!("pad=16x12x16x{HANDLE_STRIP}");
    [
        "foot",
        "--app-id",
        APP_ID,
        "--working-directory",
        folder,
        "-o",
        "csd.preferred=none",
        "-o",
        &padding,
        "sh",
        "-c",
        SCRIPT,
        "agent-terminal",
        command,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Waits for the end of a process, so that no zombie stays
fn reap(mut child: Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

/// A gray pill with smooth ends, readable on a light and a dark terminal (premultiplied, B G R A)
fn pill(size: (i32, i32)) -> Vec<u8> {
    const GRAY: f32 = 0.55;
    const ALPHA: f32 = 0.8;
    let (width, height) = size;
    let radius = height as f32 / 2.0;
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
            let dx = (radius - x).max(x - (width as f32 - radius)).max(0.0);
            let inside = (radius - dx.hypot(y - radius) + 0.5).clamp(0.0, 1.0);
            let alpha = inside * ALPHA;
            let gray = (alpha * GRAY * 255.0).round() as u8;
            pixels.extend([gray, gray, gray, (alpha * 255.0).round() as u8]);
        }
    }
    pixels
}

impl AgentTerminal {
    pub fn is(&self, window: &Window) -> bool {
        self.window.as_ref() == Some(window)
    }

    fn owns(&self, toplevel: &ToplevelSurface) -> bool {
        self.window
            .as_ref()
            .and_then(Window::toplevel)
            .is_some_and(|own| own == toplevel)
    }

    /// Puts the dark layer under the window and the handle over it. `elements` go from front to back; the windows start at
    /// `first`
    pub fn draw(
        &mut self,
        renderer: &mut GlesRenderer,
        elements: &mut Vec<OutputRenderElements>,
        first: usize,
        window: Rectangle<i32, Logical>,
        output: Rectangle<i32, Logical>,
        scale: Scale<f64>,
    ) {
        let Some(toplevel) = self.window.as_ref().and_then(Window::toplevel) else {
            return;
        };
        let ids = screenshot::surface_ids(toplevel.wl_surface());
        let ours = |element: &OutputRenderElements| ids.contains(element.id());
        let Some(front) = elements[first..].iter().position(ours) else {
            return;
        };
        let front = first + front;
        let back = elements.iter().rposition(ours).unwrap_or(front);

        let shown = self.slide.value(Instant::now()) as f32;
        self.dim.update(output.size, [0.0, 0.0, 0.0, DIM * shown]);
        let dim =
            SolidColorRenderElement::from_buffer(&self.dim, (0, 0), scale, 1.0, Kind::Unspecified);
        elements.insert(back + 1, OutputRenderElements::Solid(dim));

        let handle = Size::<i32, Logical>::from(HANDLE);
        let pixels = handle.to_f64().to_physical(scale).to_i32_round::<i32>();
        let pixels = Size::<i32, Logical>::from((pixels.w.max(1), pixels.h.max(1)));
        if self.handle.as_ref().is_none_or(|(size, _)| *size != pixels) {
            let buffer = MemoryRenderBuffer::from_slice(
                &pill((pixels.w, pixels.h)),
                Fourcc::Argb8888,
                (pixels.w, pixels.h),
                1,
                Transform::Normal,
                None,
            );
            self.handle = Some((pixels, buffer));
        }
        let Some((_, buffer)) = &self.handle else {
            return;
        };
        let place = window.loc - output.loc
            + Point::from((
                (window.size.w - handle.w) / 2,
                window.size.h - (HANDLE_STRIP + handle.h) / 2,
            ));
        match MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            place.to_f64().to_physical(scale),
            buffer,
            None,
            None,
            Some(handle),
            Kind::Unspecified,
        ) {
            Ok(handle) => elements.insert(front, OutputRenderElements::Memory(handle)),
            Err(err) => tracing::warn!("failed to draw the handle of the agent terminal: {err}"),
        }
    }
}

impl BuntState {
    pub fn agent_terminal_prefs(&self) -> AgentTerminalPrefs {
        self.prefs.agent_terminal.clone().unwrap_or_default()
    }

    /// The new command and folder count from the next start of the agent
    pub fn set_agent_terminal_prefs(&mut self, prefs: AgentTerminalPrefs) {
        self.prefs.agent_terminal = Some(prefs.clone());
        self.prefs.save();
        self.dbus.update(|snapshot| snapshot.agent_terminal = prefs);
    }

    /// The window is there and not on its way out
    pub fn agent_terminal_shown(&self) -> bool {
        self.agent_terminal.window.is_some() && self.agent_terminal.slide.shown()
    }

    pub fn toggle_agent_terminal(&mut self) {
        if self.agent_terminal_shown() {
            self.hide_agent_terminal();
        } else {
            self.show_agent_terminal();
        }
    }

    pub fn show_agent_terminal(&mut self) {
        if !self.swipes_work() {
            return;
        }
        let Some(window) = self.agent_terminal.window.clone() else {
            self.start_agent_terminal();
            return;
        };
        if self.agent_terminal.drawn {
            self.agent_terminal.slide.set(true, Instant::now());
        }
        self.focus_window(&window, SERIAL_COUNTER.next_serial());
        // The screen or the keyboard may have changed while the window was hidden
        self.fit_agent_terminal();
        self.queue_redraw_all();
    }

    pub fn hide_agent_terminal(&mut self) {
        self.agent_terminal_leaves();
        self.focus_next_shown(None);
    }

    /// The window starts to slide out. The caller gives the keyboard to another window
    pub(crate) fn agent_terminal_leaves(&mut self) {
        if self.agent_terminal_shown() {
            self.agent_terminal.slide.set(false, Instant::now());
            self.queue_redraw_all();
        }
    }

    fn start_agent_terminal(&mut self) {
        if let Some((mut child, started)) = self.agent_terminal.process.take() {
            let running = matches!(child.try_wait(), Ok(None));
            if running && started.elapsed() < START_WAIT {
                self.agent_terminal.process = Some((child, started));
                return;
            }
            if running {
                let _ = child.kill();
            }
            reap(child);
        }
        let prefs = self.agent_terminal_prefs();
        let folder = folder(&prefs.folder);
        let line = command_line(&prefs.command, &folder.to_string_lossy());
        match self.client_command(&line[0]).args(&line[1..]).spawn() {
            Ok(child) => self.agent_terminal.process = Some((child, Instant::now())),
            Err(err) => tracing::warn!("failed to start the agent terminal: {err}"),
        }
    }

    /// A new window. True if it is the one of the terminal that this file started; then it has its place
    pub(crate) fn agent_terminal_opened(&mut self, surface: &ToplevelSurface) -> bool {
        let ours = self.agent_terminal.window.is_none()
            && self
                .agent_terminal
                .process
                .as_ref()
                .is_some_and(|(child, _)| child.id() == self.surface_pid(surface.wl_surface()));
        let place = self.agent_terminal_place();
        let (true, Some(place)) = (ours, place) else {
            return false;
        };
        surface.with_pending_state(|state| {
            state.size = Some(place.size);
            // foot then fills the size to the pixel and not to a whole letter. Not the left or the right edge: these mean
            // half of the screen here (windows.rs, Side)
            state.states.set(xdg_toplevel::State::TiledTop);
            state.states.set(xdg_toplevel::State::TiledBottom);
        });
        let window = Window::new_wayland_window(surface.clone());
        self.agent_terminal.window = Some(window.clone());
        self.agent_terminal.drawn = false;
        self.agent_terminal.slide = Reveal::hidden();
        self.space.map_element(window.clone(), place.loc, false);
        self.focus_window(&window, SERIAL_COUNTER.next_serial());
        true
    }

    /// The window drew something. The first picture starts the slide
    pub(crate) fn agent_terminal_drew(&mut self, window: &Window) {
        if self.agent_terminal.is(window)
            && !self.agent_terminal.drawn
            && !window.geometry().size.is_empty()
        {
            self.agent_terminal.drawn = true;
            self.agent_terminal.slide.set(true, Instant::now());
            self.move_agent_terminal();
            // Another window may have taken the keyboard while the terminal started
            if self.active_window().as_ref() != Some(window) {
                self.focus_window(window, SERIAL_COUNTER.next_serial());
            }
        }
    }

    /// The window is gone: the agent ended or the person closed it
    pub(crate) fn agent_terminal_closed(&mut self, window: &Window) {
        if !self.agent_terminal.is(window) {
            return;
        }
        self.agent_terminal.window = None;
        self.agent_terminal.drawn = false;
        self.agent_terminal.slide = Reveal::hidden();
        if let Some((child, _)) = self.agent_terminal.process.take() {
            reap(child);
        }
        self.queue_redraw_all();
    }

    /// The place of the window when it does not slide
    fn agent_terminal_place(&self) -> Option<Rectangle<i32, Logical>> {
        let output = self.space.outputs().next()?;
        let screen = self.space.output_geometry(output)?;
        // As the window in front: over a full screen window there is no menu bar
        let fill = match self.front_window_fills_on(output) {
            (_, true) => Fill::Fullscreen,
            (true, _) => Fill::Maximized,
            _ => Fill::Normal,
        };
        Some(place(screen, self.window_area_on(output, fill)?))
    }

    /// For state.rs (filled_area): the size of the window and its place now, also while it slides
    pub(crate) fn agent_terminal_area(
        &self,
        toplevel: &ToplevelSurface,
    ) -> Option<Rectangle<i32, Logical>> {
        if !self.agent_terminal.owns(toplevel) {
            return None;
        }
        let place = self.agent_terminal_place()?;
        let shown = if self.agent_terminal.drawn {
            self.agent_terminal.slide.value(Instant::now())
        } else {
            1.0
        };
        Some(Rectangle::new(slid(place, shown), place.size))
    }

    /// Where the window is, if it is on this screen and to be drawn
    pub(crate) fn agent_terminal_on(&self, output: &Output) -> Option<Rectangle<i32, Logical>> {
        let window = self.agent_terminal.window.as_ref()?;
        let rect = self.space.element_geometry(window)?;
        let screen = self.space.output_geometry(output)?;
        (self.agent_terminal.drawn && screen.overlaps(rect)).then_some(rect)
    }

    fn fit_agent_terminal(&mut self) {
        let Some(toplevel) = self
            .agent_terminal
            .window
            .as_ref()
            .and_then(|window| window.toplevel().cloned())
        else {
            return;
        };
        if let Some(area) = self.agent_terminal_area(&toplevel) {
            toplevel.with_pending_state(|state| state.size = Some(area.size));
            toplevel.send_pending_configure();
        }
        self.move_agent_terminal();
    }

    /// Moves the window along its slide and keeps it over the others
    fn move_agent_terminal(&mut self) {
        let Some(window) = self.agent_terminal.window.clone() else {
            return;
        };
        let Some(at) = self.space.element_location(&window) else {
            return;
        };
        let Some(area) = window
            .toplevel()
            .and_then(|toplevel| self.agent_terminal_area(toplevel))
        else {
            return;
        };
        if at != area.loc || self.space.elements().last() != Some(&window) {
            self.space.map_element(window, area.loc, false);
        }
    }

    /// Before each frame (udev.rs)
    pub(crate) fn update_agent_terminal(&mut self) {
        let terminal = &self.agent_terminal;
        let out =
            terminal.drawn && !terminal.slide.shown() && !terminal.slide.sliding(Instant::now());
        if out && let Some(window) = terminal.window.clone() {
            self.hide_window(&window, Hidden::AgentTerminal);
        }
        self.move_agent_terminal();
    }

    /// The window is not yet where it goes, so another frame has to come (udev.rs, is_animating)
    pub(crate) fn agent_terminal_slides(&self) -> bool {
        let terminal = &self.agent_terminal;
        let Some(window) = terminal.window.as_ref().filter(|_| terminal.drawn) else {
            return false;
        };
        let Some(at) = self.space.element_location(window) else {
            return false;
        };
        !terminal.slide.shown()
            || terminal.slide.sliding(Instant::now())
            || window
                .toplevel()
                .and_then(|toplevel| self.agent_terminal_area(toplevel))
                .is_some_and(|area| area.loc != at)
    }

    /// What a press at `pos` means for the window. None: the press goes on as usual, to the terminal, a bar or a panel
    pub(crate) fn agent_terminal_press(&self, pos: Point<f64, Logical>) -> Option<Press> {
        if !self.agent_terminal_shown()
            || !self.agent_terminal.drawn
            || self.session_lock.is_locked()
            || self.is_over_top_layer(pos)
        {
            return None;
        }
        let window = self.agent_terminal.window.as_ref()?;
        let rect = self.space.element_geometry(window)?.to_f64();
        if rect.contains(pos) {
            let strip = rect.loc.y + rect.size.h - f64::from(HANDLE_STRIP);
            return (pos.y >= strip).then_some(Press::Handle);
        }
        // A menu of the terminal (candidates of an input method) may reach out of the window
        let own = self.surface_under(pos).is_some_and(|(surface, _)| {
            self.window_for_surface(&self.root_surface(&surface))
                .as_ref()
                == Some(window)
        });
        (!own).then_some(Press::Outside)
    }

    /// The pointer pressed outside or on the handle, or lets go after that. True: no app gets the event
    pub(crate) fn agent_terminal_button(
        &mut self,
        button: u32,
        pressed: bool,
        pos: Point<f64, Logical>,
    ) -> bool {
        if !pressed {
            return self
                .agent_terminal
                .swallowed
                .take_if(|swallowed| *swallowed == button)
                .is_some();
        }
        if self.agent_terminal_press(pos).is_none() {
            return false;
        }
        self.agent_terminal.swallowed = Some(button);
        self.hide_agent_terminal();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn half_of_the_screen_under_the_menu_bar() {
        let screen = rect(0, 0, 1309, 818);
        // The Dock takes a part of the area, not of the half
        assert_eq!(
            place(screen, rect(0, 28, 1309, 700)),
            rect(164, 28, 980, 395)
        );
        // The on-screen keyboard leaves enough
        assert_eq!(
            place(screen, rect(0, 28, 1309, 454)),
            rect(164, 28, 980, 395)
        );
        assert_eq!(
            place(screen, rect(0, 28, 1309, 300)),
            rect(164, 28, 980, 300)
        );
        // Portrait: the whole width
        assert_eq!(
            place(rect(0, 0, 818, 1309), rect(0, 28, 818, 1200)),
            rect(0, 28, 818, 640)
        );
        // Over a full screen window, on a screen that is not at the origin
        assert_eq!(
            place(rect(100, 50, 1309, 818), rect(100, 50, 1309, 818)),
            rect(264, 50, 980, 409)
        );
    }

    #[test]
    fn slides_from_above_and_always_touches_the_screen() {
        let place = rect(164, 0, 980, 395);
        assert_eq!(slid(place, 1.0), place.loc);
        assert_eq!(slid(place, 0.0), Point::from((164, -394)));
        assert_eq!(slid(place, 0.5), Point::from((164, -197)));
    }

    #[test]
    fn the_handle_needs_a_swipe_up() {
        let at = |x: f64, y: f64| Point::<f64, Logical>::from((x, y));
        assert!(pushed_up(at(600.0, 410.0), at(600.0, 386.0)));
        assert!(!pushed_up(at(600.0, 410.0), at(600.0, 387.0)));
        assert!(!pushed_up(at(600.0, 410.0), at(700.0, 450.0)));
    }

    #[test]
    fn the_command_is_one_argument_after_the_options_of_foot() {
        let line = command_line("claude --continue; echo 'x y'", "/home/a b");
        assert_eq!(line[0], "foot");
        let sh = line.iter().position(|part| part == "sh").unwrap();
        assert!(line[..sh].contains(&"/home/a b".to_owned()));
        assert_eq!(
            line[sh..],
            [
                "sh",
                "-c",
                SCRIPT,
                "agent-terminal",
                "claude --continue; echo 'x y'"
            ]
        );
        assert!(crate::shortcuts::is_terminal(APP_ID));
    }

    /// The script itself, with a shell that only says how it was called
    #[test]
    fn a_command_that_fails_at_once_leaves_a_shell() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("bunt-agent-terminal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shell = dir.join("shell");
        std::fs::write(
            &shell,
            "#!/bin/sh\necho \"shell $1\"\n[ $# -lt 2 ] || exec sh -c \"$2\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run = |command: &str| {
            let output = std::process::Command::new("sh")
                .args(["-c", SCRIPT, "agent-terminal", command])
                .env("SHELL", &shell)
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        assert_eq!(run("echo done"), "shell -lc\ndone\n");
        assert_eq!(run("exit 3"), "shell -lc\nshell -l\n");
        assert_eq!(run(""), "shell -l\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_folder_that_does_not_exist_becomes_the_home_folder() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(folder("~"), home);
        assert_eq!(folder("~/no such folder here"), home);
        assert_eq!(folder("relative"), home);
        assert_eq!(folder("/usr"), PathBuf::from("/usr"));
    }

    #[test]
    fn the_pill_has_round_ends() {
        let pixels = pill((90, 9));
        assert_eq!(pixels.len(), 90 * 9 * 4);
        let alpha = |x: usize, y: usize| pixels[(y * 90 + x) * 4 + 3];
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(45, 4), 204);
        assert_eq!(alpha(45, 0), 204);
        assert_eq!(alpha(0, 4), alpha(89, 4));
    }
}
