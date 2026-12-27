// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The picture of the overview (overview.rs) on one screen: the windows side by side, and the row of workspaces.
//!
//! - The windows are the real ones, only drawn smaller, so a film goes on.
//! - A workspace in the row is a still picture: the wallpaper with its windows. It is drawn again when a window comes, goes
//!   or moves. Drawn at four times the size and then halved two times, because one big step makes text and lines flicker.
//! - The names under both are a window of the shell (shell/src/overview.rs) between the windows and the dark layer.

use std::collections::{HashMap, HashSet};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Blit, Offscreen, Texture, TextureFilter,
            damage::OutputDamageTracker,
            element::{
                AsRenderElements, Element, Id, Kind, RenderElement,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                solid::{SolidColorBuffer, SolidColorRenderElement},
                surface::WaylandSurfaceRenderElement,
                utils::RescaleRenderElement,
            },
            gles::{
                GlesError, GlesFrame, GlesPixelProgram, GlesRenderer, GlesTexProgram, GlesTexture,
                Uniform, UniformName, UniformType, element::PixelShaderElement,
            },
            utils::CommitCounter,
        },
    },
    desktop::{Window, layer_map_for_output, space::SpaceRenderElements},
    output::Output,
    reexports::wayland_server::{Resource, backend::ObjectId},
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::shell::wlr_layer::Layer,
};

use crate::{
    minimize::clamp_to_edge,
    render::{self, OutputRenderElements, SpaceElement},
    texture_shader,
};

/// The window of the shell with the names (shell/src/overview.rs)
const LABELS_NAMESPACE: &str = "bunt-overview";
/// How dark the wallpaper gets
const SHADE: f32 = 0.34;
/// Line around the workspace that is shown, and around the window under the pointer, in logical pixels
const RING: f64 = 3.0;
const OUTLINE: i32 = 4;
const OUTLINE_GAP: i32 = 3;
const PICTURE_CORNER: f64 = 9.0;
const WINDOW_CORNER: f64 = 14.0;
const WHITE: [f32; 3] = [1.0, 1.0, 1.0];
/// --accent of the shell (theme/tokens.css)
const DROP: [f32; 3] = [0.0, 0.533, 1.0];

/// A window, and where its frame is on this screen
pub struct Placed {
    pub window: Window,
    pub at: Rectangle<f64, Logical>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    None,
    /// This workspace is shown
    Current,
    /// The window that is dragged would go here
    Drop,
}

/// One workspace in the row at the top
pub struct Thumb {
    pub workspace: u32,
    pub at: Rectangle<f64, Logical>,
    pub mark: Mark,
    /// Its windows from front to back, with the place of their frame on this screen
    pub windows: Vec<(Window, Point<i32, Logical>)>,
}

/// What to draw on one screen in place of the windows of the space. All lists go from front to back
pub struct Scene {
    /// How far the overview is open, 0 to 1
    pub open: f64,
    pub dragged: Option<Placed>,
    pub hovered: Option<Rectangle<f64, Logical>>,
    pub strip: Vec<Thumb>,
    pub windows: Vec<Placed>,
    /// Windows that stay as the space draws them: the agent terminal on its way out
    pub keep: Vec<Id>,
}

/// The picture is drawn if this changes: the windows, their places and sizes
type Contents = Vec<(ObjectId, Point<i32, Logical>, Size<i32, Logical>)>;

struct Picture {
    contents: Contents,
    pixels: Size<i32, Physical>,
    texture: GlesTexture,
    id: Id,
    commit: CommitCounter,
    drawn: Option<(Rectangle<f64, Logical>, Mark)>,
}

struct Outline {
    at: Rectangle<i32, Logical>,
    element: PixelShaderElement,
}

/// Shaders and textures. Nothing is kept while the overview is closed
#[derive(Default)]
pub struct Painter {
    /// None before the first use, Some(None) if the driver refused it
    picture_program: Option<Option<GlesTexProgram>>,
    outline_program: Option<Option<GlesPixelProgram>>,
    /// By the name of the screen and the workspace
    pictures: HashMap<(String, u32), Picture>,
    shades: HashMap<String, SolidColorBuffer>,
    outlines: HashMap<String, Outline>,
}

const PICTURE_SHADER: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform vec2 size;
uniform float margin;
uniform float corner;
uniform float ring;
uniform vec3 color;

void main() {
    vec2 inner = size - vec2(2.0 * margin);
    vec2 p = v_coords * size - vec2(margin);
    vec2 q = abs(p - inner * 0.5) - inner * 0.5 + vec2(corner);
    float d = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - corner;
    float cover = clamp(0.5 - d, 0.0, 1.0);
    float line = clamp(0.5 + ring - d, 0.0, 1.0) * step(0.5, ring) * (1.0 - cover);
    vec4 picture = texture2D(tex, clamp(p / inner, 0.0, 1.0));
    vec4 result = vec4(picture.rgb, 1.0) * cover + vec4(color, 1.0) * line;
    result = result * alpha;

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        result = vec4(0.0, 0.2, 0.0, 0.2) + result * 0.8;
#endif

    gl_FragColor = result;
}
"#;

const OUTLINE_SHADER: &str = r#"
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

uniform float corner;
uniform float stroke;
uniform float scale;

void main() {
    vec2 half_size = size * 0.5;
    vec2 q = abs(v_coords * size - half_size) - half_size + vec2(corner);
    float d = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - corner;
    float outer = clamp(0.5 - d * scale, 0.0, 1.0);
    float inner = clamp(0.5 - (d + stroke) * scale, 0.0, 1.0);
    gl_FragColor = vec4((outer - inner) * alpha);
#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        gl_FragColor = vec4(0.0, 0.2, 0.0, 0.2) + gl_FragColor * 0.8;
#endif
}
"#;

impl Painter {
    /// The overview closed: the pictures would be old the next time
    pub fn forget(&mut self) {
        self.pictures.clear();
        self.shades.clear();
        self.outlines.clear();
    }

    /// Takes the windows out of what the space drew, and puts the overview between the bars of the shell and the wallpaper
    pub fn draw(
        &mut self,
        renderer: &mut GlesRenderer,
        space: Vec<SpaceElement>,
        scene: &Scene,
        output: &Output,
        size: Size<i32, Logical>,
        wallpaper: &MemoryRenderBuffer,
        scale: Scale<f64>,
    ) -> Vec<OutputRenderElements> {
        let (mut lower, mut labels) = (HashSet::new(), HashSet::new());
        for layer in layer_map_for_output(output).layers() {
            if layer.namespace() == LABELS_NAMESPACE {
                labels.extend(render::surface_ids(layer));
            } else if matches!(layer.layer(), Layer::Background | Layer::Bottom) {
                lower.extend(render::surface_ids(layer));
            }
        }
        let (mut front, mut names, mut back) = (Vec::new(), Vec::new(), Vec::new());
        for element in space {
            let id = element.id();
            let place = match &element {
                SpaceRenderElements::Element(_) if !scene.keep.contains(id) => continue,
                _ if labels.contains(id) => &mut names,
                _ if lower.contains(id) => &mut back,
                _ => &mut front,
            };
            place.push(OutputRenderElements::Space(element));
        }

        let mut elements = front;
        if let Some(dragged) = &scene.dragged {
            elements.extend(window(renderer, dragged, scale));
        }
        let name = output.name();
        elements.extend(self.outline(renderer, &name, scene.hovered, scale.x));
        for thumb in &scene.strip {
            elements.extend(self.picture(renderer, output, thumb, size, wallpaper, scale));
        }
        for placed in &scene.windows {
            elements.extend(window(renderer, placed, scale));
        }
        elements.append(&mut names);
        let shade = self.shades.entry(name).or_default();
        shade.update(size, [0.0, 0.0, 0.0, SHADE * scene.open as f32]);
        elements.push(OutputRenderElements::Solid(
            SolidColorRenderElement::from_buffer(shade, (0, 0), scale, 1.0, Kind::Unspecified),
        ));
        elements.append(&mut back);
        elements
    }

    fn picture(
        &mut self,
        renderer: &mut GlesRenderer,
        output: &Output,
        thumb: &Thumb,
        screen: Size<i32, Logical>,
        wallpaper: &MemoryRenderBuffer,
        scale: Scale<f64>,
    ) -> Option<OutputRenderElements> {
        let program = self
            .picture_program
            .get_or_insert_with(|| compile_picture(renderer))
            .clone()?;
        let pixels: Size<i32, Physical> = thumb.at.size.to_physical(scale).to_i32_round();
        let contents: Contents = thumb
            .windows
            .iter()
            .filter_map(|(window, at)| {
                let surface = window.toplevel()?.wl_surface().id();
                Some((surface, *at, window.geometry().size))
            })
            .collect();
        let key = (output.name(), thumb.workspace);
        let old = self.pictures.get(&key);
        if !old.is_some_and(|old| old.contents == contents && old.pixels == pixels) {
            let texture = workspace_texture(renderer, output, thumb, screen, wallpaper, pixels)
                .inspect_err(|err| tracing::warn!("failed to draw a workspace: {err}"))
                .ok()?;
            let id = old.map_or_else(Id::new, |old| old.id.clone());
            let mut commit = old.map_or_else(CommitCounter::default, |old| old.commit);
            commit.increment();
            self.pictures.insert(
                key.clone(),
                Picture {
                    contents,
                    pixels,
                    texture,
                    id,
                    commit,
                    drawn: None,
                },
            );
        }
        let picture = self.pictures.get_mut(&key)?;
        if picture.drawn != Some((thumb.at, thumb.mark)) {
            picture.drawn = Some((thumb.at, thumb.mark));
            picture.commit.increment();
        }
        let (ring, color) = match thumb.mark {
            Mark::None => (0.0, WHITE),
            Mark::Current => (RING, WHITE),
            Mark::Drop => (RING + 1.0, DROP),
        };
        let margin = ((RING + 2.0) * scale.x).ceil();
        let inner = thumb.at.to_physical(scale).to_i32_round::<i32>();
        let geometry = Rectangle::new(
            inner.loc - Point::from((margin as i32, margin as i32)),
            inner.size + Size::from((2 * margin as i32, 2 * margin as i32)),
        );
        Some(OutputRenderElements::Workspace(PictureElement {
            id: picture.id.clone(),
            commit: picture.commit,
            texture: picture.texture.clone(),
            program,
            geometry,
            uniforms: vec![
                Uniform::new("size", [geometry.size.w as f32, geometry.size.h as f32]),
                Uniform::new("margin", margin as f32),
                Uniform::new("corner", (PICTURE_CORNER * scale.x) as f32),
                Uniform::new("ring", (ring * scale.x) as f32),
                Uniform::new("color", color),
            ],
        }))
    }

    fn outline(
        &mut self,
        renderer: &mut GlesRenderer,
        output: &str,
        around: Option<Rectangle<f64, Logical>>,
        scale: f64,
    ) -> Option<OutputRenderElements> {
        let Some(around) = around else {
            self.outlines.remove(output);
            return None;
        };
        let out = OUTLINE + OUTLINE_GAP;
        let around: Rectangle<i32, Logical> = around.to_i32_round();
        let at = Rectangle::new(
            around.loc - Point::from((out, out)),
            around.size + Size::from((2 * out, 2 * out)),
        );
        if let Some(old) = self.outlines.get(output).filter(|old| old.at == at) {
            return Some(OutputRenderElements::Highlight(old.element.clone()));
        }
        let program = self
            .outline_program
            .get_or_insert_with(|| compile_outline(renderer))
            .clone()?;
        let element = PixelShaderElement::new(
            program,
            at,
            None,
            1.0,
            vec![
                Uniform::new("corner", (WINDOW_CORNER * 0.5) as f32 + out as f32),
                Uniform::new("stroke", OUTLINE as f32),
                Uniform::new("scale", scale as f32),
            ],
            Kind::Unspecified,
        );
        self.outlines.insert(
            output.to_owned(),
            Outline {
                at,
                element: element.clone(),
            },
        );
        Some(OutputRenderElements::Highlight(element))
    }
}

/// The surfaces of a window, made smaller around the corner of its frame
fn window(
    renderer: &mut GlesRenderer,
    placed: &Placed,
    scale: Scale<f64>,
) -> Vec<OutputRenderElements> {
    let frame = placed.window.geometry();
    if frame.size.w <= 0 || frame.size.h <= 0 {
        return Vec::new();
    }
    let by = placed.at.size.w / f64::from(frame.size.w);
    let corner: Point<i32, Physical> = placed.at.loc.to_physical(scale).to_i32_round();
    let shadow: Point<i32, Physical> = frame.loc.to_physical_precise_round(scale);
    placed
        .window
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

/// The wallpaper and the windows of a workspace as one picture of `pixels`
fn workspace_texture(
    renderer: &mut GlesRenderer,
    output: &Output,
    thumb: &Thumb,
    screen: Size<i32, Logical>,
    wallpaper: &MemoryRenderBuffer,
    pixels: Size<i32, Physical>,
) -> Result<GlesTexture, String> {
    if pixels.is_empty() || screen.is_empty() {
        return Err("the picture has no size".into());
    }
    let large = Size::<i32, Physical>::from((pixels.w * 4, pixels.h * 4));
    let scale = Scale::from((
        f64::from(large.w) / f64::from(screen.w),
        f64::from(large.h) / f64::from(screen.h),
    ));
    let mut elements: Vec<OutputRenderElements> = Vec::new();
    for (window, at) in &thumb.windows {
        let surface = *at - window.geometry().loc;
        elements.extend(
            window
                .render_elements::<WaylandSurfaceRenderElement<GlesRenderer>>(
                    renderer,
                    surface.to_physical_precise_round(scale),
                    scale,
                    1.0,
                )
                .into_iter()
                .map(OutputRenderElements::Surface),
        );
    }
    {
        let map = layer_map_for_output(output);
        for kind in [Layer::Bottom, Layer::Background] {
            for layer in map.layers_on(kind).rev() {
                let Some(place) = map
                    .layer_geometry(layer)
                    .filter(|_| layer.namespace() != LABELS_NAMESPACE)
                else {
                    continue;
                };
                elements.extend(
                    layer
                        .render_elements::<WaylandSurfaceRenderElement<GlesRenderer>>(
                            renderer,
                            place.loc.to_physical_precise_round(scale),
                            scale,
                            1.0,
                        )
                        .into_iter()
                        .map(OutputRenderElements::Surface),
                );
            }
        }
    }
    let wallpaper = MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        (0.0, 0.0),
        wallpaper,
        None,
        None,
        Some(screen),
        Kind::Unspecified,
    )
    .map_err(|err| err.to_string())?;
    elements.push(OutputRenderElements::Memory(wallpaper));

    let mut texture = empty_texture(renderer, large)?;
    {
        let mut target = renderer.bind(&mut texture).map_err(|err| err.to_string())?;
        let elements = texture_shader::precise(renderer, &elements);
        OutputDamageTracker::new(large, scale, Transform::Normal)
            .render_output(renderer, &mut target, 0, &elements, [0.0, 0.0, 0.0, 1.0])
            .map_err(|err| format!("{err:?}"))?;
    }
    let mut size = large;
    for _ in 0..2 {
        // GLES 2 has no blit. The large picture is right too, only less smooth
        match halve(renderer, &mut texture, size) {
            Ok(half) => texture = half,
            Err(err) => {
                tracing::debug!("cannot make the picture of a workspace smaller: {err}");
                break;
            }
        }
        size = Size::from((size.w / 2, size.h / 2));
    }
    clamp_to_edge(renderer, &texture).map_err(|err| err.to_string())?;
    Ok(texture)
}

fn empty_texture(
    renderer: &mut GlesRenderer,
    size: Size<i32, Physical>,
) -> Result<GlesTexture, String> {
    let size: Size<i32, Buffer> = size.to_logical(1).to_buffer(1, Transform::Normal);
    renderer
        .create_buffer(Fourcc::Abgr8888, size)
        .map_err(|err: GlesError| err.to_string())
}

fn halve(
    renderer: &mut GlesRenderer,
    texture: &mut GlesTexture,
    size: Size<i32, Physical>,
) -> Result<GlesTexture, String> {
    let half = Size::<i32, Physical>::from((size.w / 2, size.h / 2));
    let mut small = empty_texture(renderer, half)?;
    {
        let from = renderer.bind(texture).map_err(|err| err.to_string())?;
        let mut to = renderer.bind(&mut small).map_err(|err| err.to_string())?;
        renderer
            .blit(
                &from,
                &mut to,
                Rectangle::from_size(size),
                Rectangle::from_size(half),
                TextureFilter::Linear,
            )
            .map_err(|err| err.to_string())?;
    }
    Ok(small)
}

fn compile_picture(renderer: &mut GlesRenderer) -> Option<GlesTexProgram> {
    renderer
        .compile_custom_texture_shader(
            PICTURE_SHADER,
            &[
                UniformName::new("size", UniformType::_2f),
                UniformName::new("margin", UniformType::_1f),
                UniformName::new("corner", UniformType::_1f),
                UniformName::new("ring", UniformType::_1f),
                UniformName::new("color", UniformType::_3f),
            ],
        )
        .inspect_err(|err| tracing::warn!("the overview shows no workspaces: {err}"))
        .ok()
}

fn compile_outline(renderer: &mut GlesRenderer) -> Option<GlesPixelProgram> {
    renderer
        .compile_custom_pixel_shader(
            OUTLINE_SHADER,
            &[
                UniformName::new("corner", UniformType::_1f),
                UniformName::new("stroke", UniformType::_1f),
                UniformName::new("scale", UniformType::_1f),
            ],
        )
        .inspect_err(|err| tracing::warn!("the overview marks no window: {err}"))
        .ok()
}

/// A workspace in the row: its picture with round corners, and a line around it
pub struct PictureElement {
    id: Id,
    commit: CommitCounter,
    texture: GlesTexture,
    program: GlesTexProgram,
    /// With room for the line
    geometry: Rectangle<i32, Physical>,
    uniforms: Vec<Uniform<'static>>,
}

impl std::fmt::Debug for PictureElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PictureElement")
            .field("id", &self.id)
            .field("commit", &self.commit)
            .field("geometry", &self.geometry)
            .finish_non_exhaustive()
    }
}

impl Element for PictureElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(self.texture.size().to_f64())
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<GlesRenderer> for PictureElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        frame.render_texture_from_to(
            &self.texture,
            src,
            dst,
            damage,
            &[],
            Transform::Normal,
            1.0,
            Some(&self.program),
            &self.uniforms,
        )
    }
}

#[cfg(test)]
mod tests {
    use wayland_client::protocol::{wl_compositor, wl_shm};
    use wayland_protocols::xdg::shell::client::xdg_wm_base;

    use super::*;
    use crate::testing::{self, Frames, Server, ServerOptions};

    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255; 4];

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rectangle<f64, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// A green window of 80 x 60 with a blue shadow of 10 around it, on a red wallpaper
    #[test]
    fn the_overview_shows_small_windows_and_the_row_of_workspaces() {
        let _gl = testing::gl_lock();
        let Some(renderer) = testing::software_renderer() else {
            eprintln!("no software EGL device; skipping");
            return;
        };
        let mut server = Server::new(
            Some(renderer),
            ServerOptions {
                dmabuf_formats: None,
                blur: false,
            },
        );
        let mut client = server.connect();
        let compositor: wl_compositor::WlCompositor = client.bind("wl_compositor", 4).unwrap();
        let shm: wl_shm::WlShm = client.bind("wl_shm", 1).unwrap();
        let shell: xdg_wm_base::XdgWmBase = client.bind("xdg_wm_base", 3).unwrap();
        let surface = compositor.create_surface(&client.qh, ());
        let xdg = shell.get_xdg_surface(&surface, &client.qh, ());
        let _toplevel = xdg.get_toplevel(&client.qh, ());
        xdg.set_window_geometry(10, 10, 80, 60);
        surface.commit();
        server.pump(&mut client);
        let mut pixels = testing::argb(100, 80, [0, 0, 255, 255]);
        for y in 10..70 {
            for x in 10..90 {
                let at = (y * 100 + x) * 4;
                pixels[at..at + 4].copy_from_slice(&testing::argb(1, 1, GREEN));
            }
        }
        let buffer = client.shm_buffer(&shm, 100, 80, &pixels);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 100, 80);
        surface.commit();
        server.pump(&mut client);
        assert_eq!(client.protocol_error(), None);
        let toplevel = server.state.xdg_shell.toplevel_surfaces()[0].clone();
        let window = Window::new_wayland_window(toplevel);
        window.on_commit();
        assert_eq!(
            window.geometry(),
            Rectangle::new((10, 10).into(), (80, 60).into())
        );

        let wallpaper = render::wallpaper([255, 0, 0], [255, 0, 0], (200, 160).into());
        let renderer = server.renderer();
        let mut frames = Frames::new(renderer, (200, 160).into(), 1.0);
        let mut painter = Painter::default();
        let mut scene = Scene {
            open: 1.0,
            dragged: None,
            hovered: None,
            strip: vec![
                Thumb {
                    workspace: 0,
                    at: rect(20.0, 10.0, 50.0, 40.0),
                    mark: Mark::Current,
                    windows: vec![(window.clone(), (40, 40).into())],
                },
                Thumb {
                    workspace: 1,
                    at: rect(100.0, 10.0, 50.0, 40.0),
                    mark: Mark::None,
                    windows: Vec::new(),
                },
            ],
            windows: vec![Placed {
                window: window.clone(),
                at: rect(60.0, 80.0, 40.0, 30.0),
            }],
            keep: Vec::new(),
        };
        let mut shot = |renderer: &mut GlesRenderer, scene: &Scene| {
            let mut elements = painter.draw(
                renderer,
                Vec::new(),
                scene,
                &frames.output.clone(),
                (200, 160).into(),
                &wallpaper,
                Scale::from(1.0),
            );
            elements.push(OutputRenderElements::Memory(
                MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    (0.0, 0.0),
                    &wallpaper,
                    None,
                    None,
                    Some((200, 160).into()),
                    Kind::Unspecified,
                )
                .unwrap(),
            ));
            let pixels = frames.render(renderer, &elements);
            move |x, y| testing::pixel(&pixels, 200, x, y)
        };
        let pixel = shot(renderer, &scene);
        // The window at half of its size, and its shadow around it
        assert_eq!(pixel(80, 95), GREEN);
        assert_eq!(pixel(61, 81), GREEN);
        assert_eq!(pixel(98, 108), GREEN);
        assert_eq!(pixel(57, 95), BLUE);
        assert_eq!(pixel(80, 113), BLUE);
        // The dark wallpaper
        let [red, green, blue, _] = pixel(180, 140);
        assert!(
            (160..180).contains(&red) && green == 0 && blue == 0,
            "{red}"
        );
        assert_eq!(pixel(80, 117)[0], red);
        // The first workspace: its window (10 to 30 of 50, 10 to 25 of 40), the bright wallpaper, and the line around it
        assert_eq!(pixel(40, 27), GREEN);
        assert_eq!(pixel(65, 45), [255, 0, 0, 255]);
        assert_eq!(pixel(45, 8), WHITE);
        assert_eq!(pixel(18, 30), WHITE);
        // Its corners are round, and the other one has no line and no window
        assert_eq!(pixel(16, 6)[0], red);
        assert_eq!(pixel(120, 27), [255, 0, 0, 255]);
        assert_eq!(pixel(125, 8)[0], red);

        // The window is dragged onto the second workspace, which gets a mark
        scene.windows.clear();
        scene.strip[1].mark = Mark::Drop;
        scene.dragged = Some(Placed {
            window: window.clone(),
            at: rect(110.0, 20.0, 16.0, 12.0),
        });
        let pixel = shot(renderer, &scene);
        assert_eq!(pixel(118, 26), GREEN);
        assert_eq!(pixel(80, 95)[0], red);
        let mark = pixel(125, 8);
        assert!(mark[2] == 255 && mark[0] < 10, "{mark:?}");

        // The line around the window under the pointer
        scene.dragged = None;
        scene.hovered = Some(rect(60.0, 80.0, 40.0, 30.0));
        let pixel = shot(renderer, &scene);
        assert_eq!(pixel(80, 75), WHITE);
        assert_eq!(pixel(80, 95)[0], red);
    }
}
