// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Tests of a fix in our copy of smithay (third_party/smithay-one-flip-per-change.patch): the screen shows each picture
//! one time. A second flip that only brings the spare buffer up to date gives the variable refresh rate an uneven pace

use smithay::{
    backend::{
        allocator::{Allocator, Buffer, Format, Fourcc, Modifier, Swapchain},
        renderer::{
            Bind, ExportMem, Offscreen,
            damage::OutputDamageTracker,
            element::{
                Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            },
            gles::{GlesRenderer, GlesTexture},
        },
    },
    utils::{Buffer as BufferCoords, Physical, Rectangle, Size, Transform},
};

use crate::{
    render::OutputRenderElements,
    testing::{self, Frames},
    texture_shader,
};

const SIZE: (i32, i32) = (96, 64);

/// A screen with some buffers, with the age rules of smithay's swapchain
struct Screen {
    tracker: OutputDamageTracker,
    buffers: Vec<(GlesTexture, usize)>,
    shown: Option<usize>,
    flips: usize,
    /// The way of `DrmCompositor` with the fix
    only_if_changed: bool,
}

impl Screen {
    fn new(renderer: &mut GlesRenderer, buffers: usize, only_if_changed: bool) -> Self {
        let size: Size<i32, Physical> = SIZE.into();
        let buffers = (0..buffers)
            .map(|_| {
                let size = size.to_logical(1).to_buffer(1, Transform::Normal);
                (
                    renderer
                        .create_buffer(Fourcc::Abgr8888, size)
                        .expect("buffer"),
                    0,
                )
            })
            .collect();
        Self {
            tracker: OutputDamageTracker::new(size, 1.0, Transform::Normal),
            buffers,
            shown: None,
            flips: 0,
            only_if_changed,
        }
    }

    /// Renders into a buffer that is not on the screen (`pick` chooses it) and shows it if there was damage. With
    /// `flip_works` off, the kernel refuses the flip. Returns whether the screen shows another buffer
    fn frame(
        &mut self,
        renderer: &mut GlesRenderer,
        elements: &[OutputRenderElements],
        pick: usize,
        flip_works: bool,
    ) -> bool {
        let free: Vec<usize> = (0..self.buffers.len())
            .filter(|index| Some(*index) != self.shown)
            .collect();
        let index = free[pick % free.len()];
        let elements = texture_shader::precise(renderer, elements);
        let (buffer, age) = &mut self.buffers[index];
        let mut framebuffer = renderer.bind(buffer).expect("bind");
        let clear = [0.0, 0.0, 0.0, 1.0];
        let result = if self.only_if_changed && self.shown.is_some() {
            self.tracker.render_output_if_changed(
                renderer,
                &mut framebuffer,
                *age,
                &elements,
                clear,
            )
        } else {
            self.tracker
                .render_output(renderer, &mut framebuffer, *age, &elements, clear)
        };
        let changed = result.expect("render").damage.is_some();
        drop(framebuffer);
        if !changed {
            return false;
        }
        if !flip_works {
            self.buffers.iter_mut().for_each(|(_, age)| *age = 0);
            return false;
        }
        for (other, (_, age)) in self.buffers.iter_mut().enumerate() {
            if other == index {
                *age = 1;
            } else if *age > 0 {
                *age += 1;
            }
        }
        self.shown = Some(index);
        self.flips += 1;
        true
    }

    fn pixels(&mut self, renderer: &mut GlesRenderer) -> Vec<u8> {
        let index = self.shown.expect("a shown buffer");
        let framebuffer = renderer.bind(&mut self.buffers[index].0).expect("bind");
        let region = Rectangle::from_size(SIZE.into());
        let mapping = renderer
            .copy_framebuffer(&framebuffer, region, Fourcc::Abgr8888)
            .expect("read back");
        renderer.map_texture(&mapping).expect("map").to_vec()
    }
}

struct Random(u32);

impl Random {
    fn below(&mut self, limit: i32) -> i32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 % limit as u32) as i32
    }
}

/// A wallpaper, and a small window on it that can move and go away
struct Scene {
    wallpaper: MemoryRenderBuffer,
    window: MemoryRenderBuffer,
    place: Option<(i32, i32)>,
}

impl Scene {
    fn new() -> Self {
        let buffer = |(w, h): (i32, i32), value| {
            let pixels = vec![value; (w * h * 4) as usize];
            MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Xrgb8888,
                (w, h),
                1,
                Transform::Normal,
                None,
            )
        };
        Self {
            wallpaper: buffer(SIZE, 40),
            window: buffer((24, 16), 200),
            place: Some((8, 8)),
        }
    }

    fn paint(&mut self, random: &mut Random, on_window: bool) {
        let (buffer, (width, height)) = if on_window {
            (&mut self.window, (24, 16))
        } else {
            (&mut self.wallpaper, SIZE)
        };
        let (x, y) = (random.below(width - 1), random.below(height - 1));
        let (w, h) = (1 + random.below(width - x), 1 + random.below(height - y));
        let color = [0; 4].map(|_: u8| random.below(256) as u8);
        buffer
            .render()
            .draw(|memory| {
                for row in y..y + h {
                    let start = ((row * width + x) * 4) as usize;
                    memory[start..start + (w * 4) as usize]
                        .as_chunks_mut::<4>()
                        .0
                        .fill(color);
                }
                Ok::<_, std::convert::Infallible>(vec![Rectangle::new(
                    (x, y).into(),
                    (w, h).into(),
                )])
            })
            .expect("paint");
    }

    fn elements(&self, renderer: &mut GlesRenderer) -> Vec<OutputRenderElements> {
        let mut element = |buffer, (x, y): (i32, i32)| {
            OutputRenderElements::Memory(
                MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    (f64::from(x), f64::from(y)),
                    buffer,
                    None,
                    None,
                    None,
                    Kind::Unspecified,
                )
                .expect("element"),
            )
        };
        let mut elements: Vec<_> = self
            .place
            .map(|place| element(&self.window, place))
            .into_iter()
            .collect();
        elements.push(element(&self.wallpaper, (0, 0)));
        elements
    }

    /// The scene drawn as a whole into a new buffer
    fn expected(&self, renderer: &mut GlesRenderer) -> Vec<u8> {
        let elements = self.elements(renderer);
        Frames::new(renderer, SIZE.into(), 1.0).render(renderer, &elements)
    }
}

/// Changes, each followed by some renders without a change, as after each flip in udev.rs
fn flips_for_changes(
    renderer: &mut GlesRenderer,
    buffers: usize,
    only_if_changed: bool,
) -> (usize, usize) {
    let mut screen = Screen::new(renderer, buffers, only_if_changed);
    let (mut scene, mut random) = (Scene::new(), Random(7));
    // Each buffer is used one time first: a new one is always drawn
    for pick in 0..12 {
        scene.paint(&mut random, false);
        let elements = scene.elements(renderer);
        screen.frame(renderer, &elements, pick / 2, true);
    }
    assert!(screen.buffers.iter().all(|(_, age)| *age > 0));
    screen.flips = 0;
    let changes = 20;
    for _ in 0..changes {
        scene.paint(&mut random, false);
        for pick in 0..4 {
            let elements = scene.elements(renderer);
            screen.frame(renderer, &elements, pick, true);
        }
    }
    (changes, screen.flips)
}

#[test]
fn a_change_is_shown_one_time() {
    let _gl = testing::gl_lock();
    let Some(mut renderer) = testing::software_renderer() else {
        eprintln!("no software EGL device; skipping");
        return;
    };
    let (changes, flips) = flips_for_changes(&mut renderer, 2, true);
    assert_eq!(flips, changes, "with two buffers");
    let (changes, flips) = flips_for_changes(&mut renderer, 3, true);
    assert_eq!(flips, changes, "with three buffers");
    // The way before the fix. If this fails, smithay changed and the patch can go
    let (changes, flips) = flips_for_changes(&mut renderer, 2, false);
    assert_eq!(flips, 2 * changes, "render_output repairs the spare buffer");
}

#[test]
fn no_old_pixels_stay_after_skipped_frames() {
    let _gl = testing::gl_lock();
    let Some(mut renderer) = testing::software_renderer() else {
        eprintln!("no software EGL device; skipping");
        return;
    };
    for (buffers, seed) in [(2, 1), (2, 99), (3, 5), (3, 1234), (4, 77)] {
        let mut screen = Screen::new(&mut renderer, buffers, true);
        let (mut scene, mut random) = (Scene::new(), Random(seed));
        for step in 0..150 {
            match random.below(6) {
                0 | 1 => scene.paint(&mut random, false),
                2 => scene.paint(&mut random, true),
                3 => scene.place = Some((random.below(110) - 12, random.below(76) - 8)),
                4 => scene.place = None,
                _ => {}
            }
            let elements = scene.elements(&mut renderer);
            let works = random.below(8) != 0 || screen.shown.is_none();
            let pick = random.below(4) as usize;
            screen.frame(&mut renderer, &elements, pick, works);
            if !works {
                // A refused flip: the next render has to bring the picture, without a new change
                screen.frame(&mut renderer, &elements, pick + 1, true);
            }
            assert!(
                screen.pixels(&mut renderer) == scene.expected(&mut renderer),
                "{buffers} buffers, seed {seed}, step {step}: old pixels on the screen"
            );
        }
    }
}

/// The session lock counts only frames that were queued, so it resets the ages to force one (session_lock.rs)
#[test]
fn a_reset_of_the_ages_shows_an_unchanged_picture_again() {
    let _gl = testing::gl_lock();
    let Some(mut renderer) = testing::software_renderer() else {
        eprintln!("no software EGL device; skipping");
        return;
    };
    let mut screen = Screen::new(&mut renderer, 3, true);
    let scene = Scene::new();
    let elements = scene.elements(&mut renderer);
    for pick in 0..12 {
        screen.frame(&mut renderer, &elements, pick, true);
    }
    assert!(screen.buffers.iter().all(|(_, age)| *age > 0));
    assert!(!screen.frame(&mut renderer, &elements, 0, true));
    screen.buffers.iter_mut().for_each(|(_, age)| *age = 0);
    assert!(screen.frame(&mut renderer, &elements, 0, true));
}

struct FakeBuffer;

impl Buffer for FakeBuffer {
    fn size(&self) -> Size<i32, BufferCoords> {
        SIZE.into()
    }

    fn format(&self) -> Format {
        Format {
            code: Fourcc::Xrgb8888,
            modifier: Modifier::Linear,
        }
    }
}

/// Gives this many buffers, then the memory is full
struct FakeAllocator(usize);

impl Allocator for FakeAllocator {
    type Buffer = FakeBuffer;
    type Error = std::io::Error;

    fn create_buffer(
        &mut self,
        _width: u32,
        _height: u32,
        _fourcc: Fourcc,
        _modifiers: &[Modifier],
    ) -> Result<FakeBuffer, Self::Error> {
        self.0 = self
            .0
            .checked_sub(1)
            .ok_or(std::io::ErrorKind::OutOfMemory)?;
        Ok(FakeBuffer)
    }
}

/// `DrmCompositor` skips a frame only if the screen shows the last render
#[test]
fn only_the_last_submitted_buffer_is_the_latest() {
    let mut chain = Swapchain::new(FakeAllocator(4), 96, 64, Fourcc::Xrgb8888, vec![]);
    let acquire = |chain: &mut Swapchain<FakeAllocator>| {
        chain.acquire().expect("allocate").expect("a free slot")
    };
    let first = acquire(&mut chain);
    assert!(!chain.is_latest(&first), "not submitted yet");
    chain.submitted(&first);
    assert!(chain.is_latest(&first));
    let second = acquire(&mut chain);
    chain.submitted(&second);
    assert!(chain.is_latest(&second) && !chain.is_latest(&first));
    // The screen still holds the buffer, but the damage history is no longer valid
    chain.reset_buffer_ages();
    assert!(!chain.is_latest(&second));
    assert_eq!(acquire(&mut chain).age(), 0);
}

/// The lock resets the ages while one buffer is on the screen. With no memory left for a new one, the two that exist
/// must go on in turn (TB375FC, 2027-01-01: black for minutes)
#[test]
fn the_screen_goes_on_with_its_buffers_when_the_memory_is_full() {
    let mut chain = Swapchain::new(FakeAllocator(2), 96, 64, Fourcc::Xrgb8888, vec![]);
    let mut shown = None;
    for frame in 0..600 {
        if frame % 7 == 3 {
            chain.reset_buffer_ages();
        }
        let next = chain
            .acquire()
            .unwrap_or_else(|err| panic!("frame {frame} needs a new buffer: {err}"))
            .expect("a free slot");
        chain.submitted(&next);
        // The old one leaves the screen after the flip
        shown = Some(next);
    }
    assert!(shown.is_some());
}
