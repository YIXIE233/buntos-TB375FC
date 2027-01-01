// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 커서 테마(xcursor)의 커서 이미지. 기본 화살표와 앱이 커서 모양(wp_cursor_shape_v1)으로 고른
//! 커서(글자 입력, 손가락, 크기 조절 등)를 시스템 설정에서 고른 크기로 그린다.

use std::{cell::RefCell, collections::HashMap, io::Read, rc::Rc, sync::Mutex};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                Element, Id, Kind, RenderElement, RenderElementPresentationState,
                RenderElementStates, UnderlyingStorage,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            },
            gles::{GlesError, GlesFrame, GlesRenderer},
            utils::{
                CommitCounter, DamageSet, OpaqueRegions, RendererSurfaceState,
                RendererSurfaceStateUserData, SurfaceView,
            },
        },
    },
    input::pointer::{CursorIcon, CursorImageSurfaceData},
    reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm, wl_surface::WlSurface},
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::{
        compositor::{SurfaceAttributes, SurfaceData, get_children, with_states},
        shm,
    },
};
use xcursor::{
    CursorTheme,
    parser::{Image, parse_xcursor},
};

/// 고를 수 있는 커서 크기 (논리 픽셀)
pub const SIZE_RANGE: (u32, u32) = (16, 64);

/// A cursor surface with a larger buffer (width or height in pixels) stays with the GPU: making it smaller on the CPU
/// for each commit could cost more than drawing the screen again
const SURFACE_BUFFER_MAX: usize = 512;

/// A cursor surface keeps its image for this many scales (screens with different scales)
const SURFACE_SCALES: usize = 4;

/// A cursor image at the size of the screen pixels
#[derive(Clone)]
struct Shape {
    buffer: MemoryRenderBuffer,
    size: Size<i32, Physical>,
    hotspot: Point<f64, Physical>,
}

pub struct Cursor {
    theme: CursorTheme,
    size: u32,
    /// 커서 이름마다 읽은 이미지. 테마에 없는 이름은 기본 화살표를 쓴다
    images: RefCell<HashMap<CursorIcon, Rc<Vec<Image>>>>,
    default: Rc<Vec<Image>>,
    /// Finished images by shape and size in screen pixels. A shape that comes back (arrow, text, arrow) keeps
    /// its buffer and its texture
    shapes: RefCell<HashMap<(CursorIcon, u32), Shape>>,
    /// The factors that the images are multiplied with (set_color)
    color: Option<[f32; 3]>,
}

impl Cursor {
    pub fn load(theme: &str, size: u32) -> Self {
        let theme = CursorTheme::load(theme);
        let default = load_images(&theme, CursorIcon::Default).unwrap_or_else(|err| {
            tracing::warn!("cursor theme: {err}; using fallback cursor");
            vec![fallback()]
        });
        Self {
            theme,
            size: size.clamp(SIZE_RANGE.0, SIZE_RANGE.1),
            images: RefCell::default(),
            default: Rc::new(default),
            shapes: RefCell::default(),
            color: None,
        }
    }

    pub fn set_size(&mut self, size: u32) {
        self.size = size.clamp(SIZE_RANGE.0, SIZE_RANGE.1);
        self.shapes.borrow_mut().clear();
    }

    /// Night Light (night_light.rs): the pointer is on its own plane over the tint of the screen, so its image gets the
    /// colour
    pub fn set_color(&mut self, color: Option<[f32; 3]>) {
        if self.color != color {
            self.color = color;
            self.shapes.borrow_mut().clear();
        }
    }

    fn images(&self, icon: CursorIcon) -> Rc<Vec<Image>> {
        if icon == CursorIcon::Default {
            return self.default.clone();
        }
        self.images
            .borrow_mut()
            .entry(icon)
            .or_insert_with(|| match load_images(&self.theme, icon) {
                Ok(images) => Rc::new(images),
                Err(err) => {
                    tracing::debug!("cursor {}: {err}; using the default arrow", icon.name());
                    self.default.clone()
                }
            })
            .clone()
    }

    /// The image of `icon` at size × scale screen pixels. If the theme does not have that size, the nearest
    /// larger image is made smaller (or the largest one larger). An animated cursor shows its first frame.
    ///
    /// The scale is the real one of the output (2.25), not a whole number: the cursor plane of the display
    /// takes only an image that needs no scaling. With the image at scale 3, the GPU had to draw the screen
    /// again for each move of the pointer
    fn shape(&self, icon: CursorIcon, scale: f64) -> Shape {
        let wanted = pixel_size(self.size, scale);
        self.shapes
            .borrow_mut()
            .entry((icon, wanted))
            .or_insert_with(|| {
                let images = self.images(icon);
                let image = nearest(&images, wanted);
                let factor = f64::from(wanted) / f64::from(image.size.max(1));
                let (mut pixels, width, height) = if image.size == wanted {
                    (image.pixels_rgba.clone(), image.width, image.height)
                } else {
                    resample_image(image, factor)
                };
                multiply(&mut pixels, self.color);
                // xcursor의 pixels_rgba는 파일의 바이트 그대로(리틀 엔디언 ARGB, 곧 B, G, R, A 순서)다.
                // 커서 평면과 같은 Argb8888이어야 DRM이 커서를 화면 합성 없이 커서 평면에 올린다
                let buffer = MemoryRenderBuffer::from_slice(
                    &pixels,
                    Fourcc::Argb8888,
                    (width as i32, height as i32),
                    1,
                    Transform::Normal,
                    None,
                );
                Shape {
                    buffer,
                    size: (width as i32, height as i32).into(),
                    hotspot: (
                        f64::from(image.xhot) * factor,
                        f64::from(image.yhot) * factor,
                    )
                        .into(),
                }
            })
            .clone()
    }

    /// The cursor with its hotspot at `at`, in pixels of the output
    pub fn element(
        &self,
        renderer: &mut GlesRenderer,
        icon: CursorIcon,
        scale: f64,
        at: Point<f64, Physical>,
    ) -> Result<CursorElement, GlesError> {
        let shape = self.shape(icon, scale);
        let geometry = Rectangle::new((at - shape.hotspot).to_i32_round(), shape.size);
        CursorElement::new(renderer, &shape.buffer, geometry)
    }
}

/// The image that an app draws as its cursor (wl_pointer.set_cursor), with its top left corner at `location` in
/// pixels of the output.
///
/// smithay puts a surface on the cursor plane only if its buffer has exactly the size of the surface on the screen,
/// no crop, no rotation and the format Argb8888. A cursor of 24 with a buffer for scale 2 has 48 pixels, but covers 54
/// at scale 2.25. This makes the image of 54 pixels, once for each commit.
///
/// None: this surface cannot use it, so the caller must draw the surface itself. That is a surface with subsurfaces,
/// without a wl_shm buffer in Argb8888 or Xrgb8888, with a very large buffer, or larger than the cursor plane
/// (`plane`)
pub fn surface_element(
    renderer: &mut GlesRenderer,
    surface: &WlSurface,
    scale: f64,
    location: Point<i32, Physical>,
    plane: Size<u32, Buffer>,
    color: Option<[f32; 3]>,
) -> Option<CursorElement> {
    if !get_children(surface).is_empty() {
        return None;
    }
    let (buffer, size) = with_states(surface, |states| surface_image(states, scale, plane, color))?;
    CursorElement::new(renderer, &buffer, Rectangle::new(location, size))
        .inspect_err(|err| tracing::warn!("failed to draw the cursor of an app: {err}"))
        .ok()
}

/// Let smithay find the surface of an app cursor in the result of a frame. The frame has the finished image
/// (`element`) in place of the surface, so without this the app gets no frame callbacks and no presentation times
pub fn note_surface(states: &mut RenderElementStates, surface: &WlSurface, element: &Id) {
    if let Some(mut state) = states.element_render_state(element.clone()) {
        // The plane shows our image, not the buffer of the app
        if state.presentation_state == RenderElementPresentationState::ZeroCopy {
            state.presentation_state = RenderElementPresentationState::Rendering { reason: None };
        }
        states.states.insert(surface.into(), state);
    }
}

/// The app committed `surface`. If it is a cursor, wl_surface.offset (or the x and y of attach) moves its hotspot
pub fn commit(surface: &WlSurface) {
    with_states(surface, |states| {
        let Some(attributes) = states.data_map.get::<CursorImageSurfaceData>() else {
            return;
        };
        let delta = states
            .cached_state
            .get::<SurfaceAttributes>()
            .current()
            .buffer_delta
            .take();
        if let Some(delta) = delta {
            let hotspot = &mut attributes.lock().unwrap().hotspot;
            hotspot.x = hotspot.x.saturating_sub(delta.x);
            hotspot.y = hotspot.y.saturating_sub(delta.y);
        }
    });
}

/// What the image of a cursor surface is made from. The commit counter of smithay counts only commits with damage, but
/// a commit can also change just the viewport
#[derive(Clone, Copy, PartialEq)]
struct Source {
    commit: CommitCounter,
    view: SurfaceView,
    buffer_size: Size<i32, Logical>,
    buffer_scale: i32,
    transform: Transform,
    /// Night Light (Cursor::set_color)
    color: Option<[f32; 3]>,
}

impl Source {
    /// None if the surface has no buffer
    fn of(state: &RendererSurfaceState, color: Option<[f32; 3]>) -> Option<Self> {
        Some(Self {
            commit: state.current_commit(),
            view: state.view()?,
            buffer_size: state.buffer_size()?,
            buffer_scale: state.buffer_scale(),
            transform: state.buffer_transform(),
            color,
        })
    }

    /// The size on the screen
    fn size(&self, scale: f64) -> Size<i32, Physical> {
        let size: Size<i32, Physical> = self.view.dst.to_f64().to_physical(scale).to_i32_round();
        (size.w.max(1), size.h.max(1)).into()
    }
}

struct SurfaceImage {
    scale: f64,
    source: Source,
    size: Size<i32, Physical>,
    buffer: MemoryRenderBuffer,
}

/// The finished images of a cursor surface, one for each scale. They are in the data of the surface and go with it
#[derive(Default)]
struct SurfaceImages(Vec<SurfaceImage>);

impl SurfaceImages {
    /// The image for `scale`. `pixels` makes it (Argb8888 in the given size) only if `source` changed
    fn get(
        &mut self,
        scale: f64,
        source: Source,
        pixels: impl FnOnce(Size<i32, Physical>) -> Option<Vec<u8>>,
    ) -> Option<(MemoryRenderBuffer, Size<i32, Physical>)> {
        let known = self.0.iter().position(|image| image.scale == scale);
        if let Some(image) = known.map(|at| &self.0[at])
            && image.source == source
        {
            return Some((image.buffer.clone(), image.size));
        }
        let size = source.size(scale);
        let pixels = pixels(size)?;
        // An animated cursor keeps its buffer and its texture
        if let Some(image) = known.map(|at| &mut self.0[at])
            && image.size == size
        {
            let _ = image.buffer.render().draw(|buffer| {
                buffer.copy_from_slice(&pixels);
                Ok::<_, ()>(vec![Rectangle::from_size((size.w, size.h).into())])
            });
            image.source = source;
            return Some((image.buffer.clone(), size));
        }
        if let Some(at) = known {
            self.0.remove(at);
        } else if self.0.len() >= SURFACE_SCALES {
            self.0.remove(0);
        }
        let buffer = MemoryRenderBuffer::from_slice(
            &pixels,
            Fourcc::Argb8888,
            (size.w, size.h),
            1,
            Transform::Normal,
            None,
        );
        self.0.push(SurfaceImage {
            scale,
            source,
            size,
            buffer: buffer.clone(),
        });
        Some((buffer, size))
    }
}

/// The finished image of a cursor surface, from the last time if nothing changed
fn surface_image(
    states: &SurfaceData,
    scale: f64,
    plane: Size<u32, Buffer>,
    color: Option<[f32; 3]>,
) -> Option<(MemoryRenderBuffer, Size<i32, Physical>)> {
    let state = states.data_map.get::<RendererSurfaceStateUserData>()?;
    let state = state.lock().unwrap();
    let source = Source::of(&state, color)?;
    let size = source.size(scale);
    if size.w as u32 > plane.w || size.h as u32 > plane.h {
        return None;
    }
    let buffer = state.buffer()?;
    states
        .data_map
        .insert_if_missing_threadsafe(Mutex::<SurfaceImages>::default);
    let images = states.data_map.get::<Mutex<SurfaceImages>>()?;
    images.lock().unwrap().get(scale, source, |size| {
        let (pixels, buffer_size) = upright(read_pixels(buffer)?, source.transform);
        // The part of the buffer that the surface shows (all of it without wp_viewport)
        let part = source.view.src.to_buffer(
            f64::from(source.buffer_scale),
            Transform::Normal,
            &source.view.src.size,
        );
        let mut pixels = resample(
            &pixels,
            buffer_size,
            part,
            (size.w as usize, size.h as usize),
        );
        multiply(&mut pixels, color);
        Some(pixels)
    })
}

/// Pixels in Argb8888 without gaps between the rows, and their width and height
type Pixels = (Vec<u8>, (usize, usize));

/// A copy of a wl_shm buffer. None for other buffers, other formats and buffers over SURFACE_BUFFER_MAX.
///
/// The app can change or cut the memory at any time. So this only copies bytes inside the checked range, and reads
/// nothing from the memory twice. smithay catches the SIGBUS of a file that is too short
fn read_pixels(buffer: &WlBuffer) -> Option<Pixels> {
    let (mut pixels, size, format) = shm::with_buffer_contents(buffer, |start, len, data| {
        if !matches!(
            data.format,
            wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888
        ) {
            return None;
        }
        let width = usize::try_from(data.width).ok()?;
        let height = usize::try_from(data.height).ok()?;
        let stride = usize::try_from(data.stride).ok()?;
        let offset = usize::try_from(data.offset).ok()?;
        let sizes = 1..=SURFACE_BUFFER_MAX;
        if !sizes.contains(&width) || !sizes.contains(&height) || stride < width * 4 {
            return None;
        }
        if stride.checked_mul(height)?.checked_add(offset)? > len {
            return None;
        }
        let mut pixels = vec![0u8; width * height * 4];
        for (y, row) in pixels.chunks_exact_mut(width * 4).enumerate() {
            // SAFETY: the row is inside the pool (checked above), and the pool is mapped in this closure
            unsafe {
                std::ptr::copy_nonoverlapping(
                    start.add(offset + y * stride),
                    row.as_mut_ptr(),
                    row.len(),
                )
            };
        }
        Some((pixels, (width, height), data.format))
    })
    .ok()??;
    if format == wl_shm::Format::Xrgb8888 {
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
    }
    Some((pixels, size))
}

/// Undoes the rotation of wl_surface.set_buffer_transform
fn upright((pixels, (width, height)): Pixels, transform: Transform) -> Pixels {
    if transform == Transform::Normal {
        return (pixels, (width, height));
    }
    let size = transform.transform_size(Size::<i32, Buffer>::from((width as i32, height as i32)));
    let source = pixels.as_chunks::<4>().0;
    let mut result = Vec::with_capacity(pixels.len());
    for y in 0..size.h {
        for x in 0..size.w {
            // From the surface to the buffer. This is what the GPU path does (build_texture_mat in smithay).
            // Rectangle::to_buffer is no help here: it turns the other way at 90 and 270 degrees
            let from = transform
                .invert()
                .transform_rect_in(Rectangle::new((x, y).into(), (1, 1).into()), &size)
                .loc;
            result.extend_from_slice(&source[from.y as usize * width + from.x as usize]);
        }
    }
    (result, (size.w as usize, size.h as usize))
}

/// Multiplies the colours of Argb8888 pixels with factors for red, green and blue
fn multiply(pixels: &mut [u8], color: Option<[f32; 3]>) {
    let Some([r, g, b]) = color else {
        return;
    };
    for pixel in pixels.as_chunks_mut::<4>().0 {
        for (value, factor) in pixel.iter_mut().zip([b, g, r]) {
            *value = (f32::from(*value) * factor).round() as u8;
        }
    }
}

/// The size of a cursor in screen pixels
fn pixel_size(size: u32, scale: f64) -> u32 {
    (f64::from(size) * scale).round().max(1.0) as u32
}

/// A cursor image that covers exactly its own pixels. The image element of smithay has a size in whole logical
/// pixels, which cannot say "54 screen pixels" at each fractional scale
pub struct CursorElement {
    image: MemoryRenderBufferRenderElement<GlesRenderer>,
    geometry: Rectangle<i32, Physical>,
}

impl CursorElement {
    fn new(
        renderer: &mut GlesRenderer,
        buffer: &MemoryRenderBuffer,
        geometry: Rectangle<i32, Physical>,
    ) -> Result<Self, GlesError> {
        let image = MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            geometry.loc.to_f64(),
            buffer,
            None,
            None,
            None,
            Kind::Cursor,
        )?;
        Ok(Self { image, geometry })
    }
}

impl std::fmt::Debug for CursorElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CursorElement")
            .field("geometry", &self.geometry)
            .finish_non_exhaustive()
    }
}

impl Element for CursorElement {
    fn id(&self) -> &Id {
        self.image.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.image.current_commit()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.image.src()
    }

    fn transform(&self) -> Transform {
        self.image.transform()
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn damage_since(
        &self,
        _scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        if commit == Some(self.current_commit()) {
            DamageSet::default()
        } else {
            DamageSet::from_slice(&[Rectangle::from_size(self.geometry.size)])
        }
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.image.alpha()
    }

    fn kind(&self) -> Kind {
        self.image.kind()
    }
}

impl RenderElement<GlesRenderer> for CursorElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        self.image.draw(frame, src, dst, damage, opaque_regions)
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        self.image.underlying_storage(renderer)
    }
}

/// 크기가 `wanted` 이상인 이미지 가운데 가장 작은 것. 없으면 가장 큰 것
fn nearest(images: &[Image], wanted: u32) -> &Image {
    images
        .iter()
        .filter(|image| image.size >= wanted)
        .min_by_key(|image| image.size)
        .or_else(|| images.iter().max_by_key(|image| image.size))
        .expect("cursor has at least one image")
}

/// 테마의 이미지 크기를 `factor`배로 바꾼다
fn resample_image(image: &Image, factor: f64) -> (Vec<u8>, u32, u32) {
    let scaled = |size: u32| (f64::from(size) * factor).round().max(1.0);
    let (width, height) = (scaled(image.width), scaled(image.height));
    let pixels = resample(
        &image.pixels_rgba,
        (image.width as usize, image.height as usize),
        Rectangle::from_size((width / factor, height / factor).into()),
        (width as usize, height as usize),
    );
    (pixels, width as u32, height as u32)
}

/// 넓이 평균(박스 필터)으로 크기를 바꾼다. 픽셀은 알파를 곱한 값이라 그대로 평균해도 된다.
/// `part` of the image becomes `size` pixels. The filter goes over the columns first, then over the rows
fn resample(
    pixels: &[u8],
    (src_w, src_h): (usize, usize),
    part: Rectangle<f64, Buffer>,
    (width, height): (usize, usize),
) -> Vec<u8> {
    if (src_w, src_h) == (width, height)
        && part == Rectangle::from_size((width as f64, height as f64).into())
    {
        return pixels.to_vec();
    }
    let columns = box_weights(part.loc.x, part.size.w, src_w, width);
    let rows = box_weights(part.loc.y, part.size.h, src_h, height);
    let pixels = pixels.as_chunks::<4>().0;
    // Only the rows that `part` needs
    let top = rows[0].0;
    let bottom = rows.iter().map(|(y, w)| y + w.len()).max().unwrap_or(top);
    let mut narrowed = Vec::with_capacity((bottom - top) * width);
    for row in pixels[top * src_w..bottom * src_w].chunks_exact(src_w) {
        narrowed.extend(columns.iter().map(|(x, weights)| {
            let mut sum = [0.0f32; 4];
            for (pixel, weight) in row[*x..].iter().zip(weights) {
                for channel in 0..4 {
                    sum[channel] += f32::from(pixel[channel]) * weight;
                }
            }
            sum
        }));
    }
    let mut result = Vec::with_capacity(width * height * 4);
    let mut line = vec![[0.0f32; 4]; width];
    for (y, weights) in &rows {
        line.fill([0.0; 4]);
        for (row, weight) in narrowed[(y - top) * width..]
            .chunks_exact(width)
            .zip(weights)
        {
            for (sum, pixel) in line.iter_mut().zip(row) {
                for channel in 0..4 {
                    sum[channel] += pixel[channel] * weight;
                }
            }
        }
        result.extend(line.iter().flatten().map(|value| (value + 0.5) as u8));
    }
    result
}

/// For each of `count` pixels that share `length` source pixels from `start`: the first source pixel and the weights
/// of it and the next ones. Whatever the input is, the source pixels are inside 0..`size`
fn box_weights(start: f64, length: f64, size: usize, count: usize) -> Vec<(usize, Vec<f32>)> {
    let step = length / count as f64;
    let edge = |index: usize| (start + index as f64 * step).clamp(0.0, size as f64);
    (0..count)
        .map(|index| {
            let (from, to) = (edge(index), edge(index + 1));
            let first = (from as usize).min(size - 1);
            let last = (to.ceil() as usize).clamp(first + 1, size);
            let total = to - from;
            let weights = (first..last)
                .map(|at| {
                    let part = ((at + 1) as f64).min(to) - (at as f64).max(from);
                    (part / total) as f32
                })
                .collect();
            if total > 0.0 {
                (first, weights)
            } else {
                (first, vec![1.0])
            }
        })
        .collect()
}

/// 커서 이름(과 다른 이름)으로 테마의 xcursor 파일을 찾아 읽는다
fn load_images(theme: &CursorTheme, icon: CursorIcon) -> Result<Vec<Image>, String> {
    let path = std::iter::once(icon.name())
        .chain(icon.alt_names().iter().copied())
        .find_map(|name| theme.load_icon(name))
        .ok_or_else(|| format!("theme has no {} cursor", icon.name()))?;
    let mut data = Vec::new();
    std::fs::File::open(&path)
        .and_then(|mut file| file.read_to_end(&mut data))
        .map_err(|err| format!("{}: {err}", path.display()))?;
    parse_xcursor(&data)
        .filter(|images| !images.is_empty())
        .ok_or_else(|| format!("{}: not an xcursor file", path.display()))
}

/// 테마가 없을 때 쓰는 작은 사각형 커서
fn fallback() -> Image {
    const SIZE: u32 = 12;
    let mut pixels = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let edge = x == 0 || y == 0 || x == SIZE - 1 || y == SIZE - 1;
            let value = if edge { 0 } else { 255 };
            pixels.extend_from_slice(&[value, value, value, 255]);
        }
    }
    Image {
        size: SIZE,
        width: SIZE,
        height: SIZE,
        xhot: 0,
        yhot: 0,
        delay: 0,
        pixels_argb: pixels.clone(),
        pixels_rgba: pixels,
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;

    use smithay::{
        backend::renderer::{
            element::{
                RenderElementState,
                surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
            },
            utils::with_renderer_surface_state,
        },
        desktop::utils::{
            send_frames_surface_tree, surface_primary_scanout_output,
            update_surface_primary_scanout_output,
        },
        input::pointer::CursorImageAttributes,
        reexports::wayland_server::Resource,
    };
    use wayland_client::protocol::{
        wl_compositor, wl_output, wl_shm as client_shm, wl_subcompositor, wl_surface,
    };
    use wayland_protocols::wp::viewporter::client::wp_viewporter;

    use super::*;
    use crate::testing::{Frames, Server, ServerOptions, TestClient, gl_lock, software_renderer};

    fn square(size: u32, value: u8) -> Image {
        let pixels = vec![value; (size * size * 4) as usize];
        Image {
            size,
            width: size,
            height: size,
            xhot: size / 2,
            yhot: size / 2,
            delay: 0,
            pixels_argb: pixels.clone(),
            pixels_rgba: pixels,
        }
    }

    #[test]
    fn picks_the_smallest_image_that_is_big_enough() {
        let images = [square(24, 0), square(32, 0), square(48, 0)];
        assert_eq!(nearest(&images, 20).size, 24);
        assert_eq!(nearest(&images, 30).size, 32);
        assert_eq!(nearest(&images, 96).size, 48);
    }

    /// The cursor plane takes an image only when its pixels are the pixels on the screen: at each scale that the
    /// settings offer, the geometry must be the size of the image, whatever the position is
    #[test]
    fn the_cursor_needs_no_scaling_at_any_scale() {
        let _gl = crate::testing::gl_lock();
        let Some(mut renderer) = crate::testing::software_renderer() else {
            eprintln!("no software EGL device; skipping");
            return;
        };
        let cursor = Cursor::load("no such theme", 24);
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.75, 3.0] {
            for at in [(100.0, 100.0), (33.4, 7.7)] {
                let element = cursor
                    .element(&mut renderer, CursorIcon::Default, scale, at.into())
                    .expect("cursor");
                let size = element.geometry(Scale::from(scale)).size;
                assert_eq!(size.w, pixel_size(24, scale) as i32, "scale {scale}");
                assert_eq!(
                    element.src().size,
                    (f64::from(size.w), f64::from(size.h)).into()
                );
                assert_eq!(element.src().loc, (0.0, 0.0).into());
            }
        }
    }

    /// The same shape keeps its buffer: a new one makes smithay copy the image to the plane again
    #[test]
    fn a_shape_that_comes_back_keeps_its_buffer() {
        let _gl = crate::testing::gl_lock();
        let Some(mut renderer) = crate::testing::software_renderer() else {
            eprintln!("no software EGL device; skipping");
            return;
        };
        let mut cursor = Cursor::load("no such theme", 24);
        let mut id = |cursor: &Cursor, icon, scale| {
            cursor
                .element(&mut renderer, icon, scale, (5.0, 5.0).into())
                .expect("cursor")
                .id()
                .clone()
        };
        let arrow = id(&cursor, CursorIcon::Default, 2.25);
        let text = id(&cursor, CursorIcon::Text, 2.25);
        assert_ne!(arrow, text);
        assert_eq!(arrow, id(&cursor, CursorIcon::Default, 2.25));
        assert_ne!(arrow, id(&cursor, CursorIcon::Default, 1.5));
        cursor.set_size(32);
        assert_ne!(arrow, id(&cursor, CursorIcon::Default, 2.25));
    }

    #[test]
    fn resampling_keeps_flat_colors_and_scales_the_size() {
        let (pixels, width, height) = resample_image(&square(24, 200), 16.0 / 24.0);
        assert_eq!((width, height), (16, 16));
        assert!(pixels.iter().all(|&value| value == 200));
        let (_, width, height) = resample_image(&square(24, 10), 2.0);
        assert_eq!((width, height), (48, 48));
    }

    fn whole(width: usize, height: usize) -> Rectangle<f64, Buffer> {
        Rectangle::from_size((width as f64, height as f64).into())
    }

    /// Different premultiplied pixels, so that a wrong row, column or channel shows
    fn picture(width: usize, height: usize) -> Vec<u8> {
        (0..width * height)
            .flat_map(|at| {
                let (x, y) = (at % width, at / width);
                let alpha = 255 - (x * 90 / width) as u8;
                [
                    (x * 160 / width) as u8,
                    (y * 160 / height) as u8,
                    ((x + y) % 2 * 60) as u8,
                    alpha,
                ]
            })
            .collect()
    }

    #[test]
    fn an_image_of_the_right_size_keeps_each_pixel() {
        let pixels = picture(54, 37);
        assert_eq!(resample(&pixels, (54, 37), whole(54, 37), (54, 37)), pixels);
        // A crop on whole pixels too
        let crop = Rectangle::new((10.0, 5.0).into(), (3.0, 2.0).into());
        let cropped = resample(&pixels, (54, 37), crop, (3, 2));
        assert_eq!(cropped[..12], pixels[(5 * 54 + 10) * 4..][..12]);
        assert_eq!(cropped[12..], pixels[(6 * 54 + 10) * 4..][..12]);
    }

    /// A clear pixel must not darken its neighbor (the color is multiplied with alpha), and no color may be larger
    /// than its alpha
    #[test]
    fn resampling_keeps_colors_multiplied_with_alpha() {
        let row = [200, 100, 50, 200, 0, 0, 0, 0];
        assert_eq!(
            resample(&row, (2, 1), whole(2, 1), (1, 1)),
            [100, 50, 25, 100]
        );
        let pixels = resample(&picture(48, 48), (48, 48), whole(48, 48), (54, 54));
        for pixel in pixels.as_chunks::<4>().0 {
            assert!(pixel[..3].iter().all(|&color| color <= pixel[3]));
        }
    }

    /// The part comes from the app. smithay reports a part outside of the buffer to the app, but keeps it
    #[test]
    fn no_part_of_the_buffer_makes_the_filter_panic() {
        let pixels = picture(3, 5);
        for (x, y, w, h) in [
            (0.0, 0.0, 0.004, 0.004),
            (2.9, 4.9, 0.1, 0.1),
            (-5.0, -5.0, 1.0, 1.0),
            (100.0, 100.0, 7.0, 7.0),
            (1.5, 1.5, 1e9, 1e9),
            (f64::NAN, 0.0, 1.0, 0.0),
            (f64::INFINITY, 0.0, f64::INFINITY, 1.0),
        ] {
            for size in [(1, 1), (7, 3), (54, 54)] {
                let part = Rectangle {
                    loc: (x, y).into(),
                    size: Size::new(w, h),
                };
                assert_eq!(
                    resample(&pixels, (3, 5), part, size).len(),
                    size.0 * size.1 * 4
                );
            }
        }
    }

    fn source(commit: usize, width: i32) -> Source {
        Source {
            commit: commit.into(),
            view: SurfaceView {
                src: Rectangle::from_size((f64::from(width), 24.0).into()),
                dst: (width, 24).into(),
                offset: Point::default(),
            },
            buffer_size: (width, 24).into(),
            buffer_scale: 1,
            transform: Transform::Normal,
            color: None,
        }
    }

    #[test]
    fn a_cursor_surface_has_its_size_in_screen_pixels() {
        for (width, scale, pixels) in [(24, 2.25, 54), (22, 2.25, 50), (32, 1.5, 48), (1, 0.25, 1)]
        {
            assert_eq!(source(1, width).size(scale).w, pixels);
        }
    }

    #[test]
    fn an_image_is_made_only_when_the_surface_or_the_scale_changes() {
        let mut images = SurfaceImages::default();
        let made = std::cell::Cell::new(0);
        let mut get = |scale, source: Source| {
            images
                .get(scale, source, |size| {
                    made.set(made.get() + 1);
                    Some(vec![0; (size.w * size.h * 4) as usize])
                })
                .expect("image")
                .0
        };
        let id = |buffer: &MemoryRenderBuffer| {
            let text = format!("{buffer:?}");
            text.split(", inner").next().unwrap().to_owned()
        };
        let first = get(2.25, source(1, 24));
        let same = get(2.25, source(1, 24));
        assert_eq!((made.get(), id(&first)), (1, id(&same)));
        // The next picture of an animation goes into the same buffer
        let next = get(2.25, source(2, 24));
        assert_eq!((made.get(), id(&first)), (2, id(&next)));
        // Only the viewport changed
        let mut warm = source(2, 24);
        warm.color = Some([1.0, 0.8, 0.6]);
        get(2.25, warm);
        assert_eq!(made.get(), 3);
        let mut cropped = source(2, 24);
        cropped.view.src.loc.x = 1.0;
        get(2.25, cropped);
        assert_eq!(made.get(), 4);
        // The same number of bytes in another shape needs another buffer
        let mut turned = source(3, 48);
        turned.view.dst = (48, 12).into();
        assert_ne!(id(&first), id(&get(2.25, turned)));
        assert_eq!(made.get(), 5);
        // Another screen does not push this one out
        get(1.0, turned);
        get(2.25, turned);
        get(1.0, turned);
        assert_eq!(made.get(), 6);
        for scale in 0..20 {
            get(3.0 + f64::from(scale), turned);
        }
        assert_eq!(images.0.len(), SURFACE_SCALES);
    }

    /// An app with one surface
    struct App {
        server: Server,
        client: TestClient,
        compositor: wl_compositor::WlCompositor,
        shm: client_shm::WlShm,
        surface: wl_surface::WlSurface,
    }

    impl App {
        fn start() -> Option<Self> {
            let Some(renderer) = software_renderer() else {
                eprintln!("no software EGL device; skipping");
                return None;
            };
            let options = ServerOptions {
                dmabuf_formats: None,
                blur: false,
            };
            let mut server = Server::new(Some(renderer), options);
            let client = server.connect();
            let compositor: wl_compositor::WlCompositor =
                client.bind("wl_compositor", 5).expect("wl_compositor");
            let shm = client.bind("wl_shm", 1).expect("wl_shm");
            let surface = compositor.create_surface(&client.qh, ());
            Some(Self {
                server,
                client,
                compositor,
                shm,
                surface,
            })
        }

        fn show(&mut self, width: usize, height: usize, pixels: &[u8]) {
            let buffer = self
                .client
                .shm_buffer(&self.shm, width as i32, height as i32, pixels);
            self.surface.attach(Some(&buffer), 0, 0);
            self.surface.damage(0, 0, i32::MAX, i32::MAX);
            self.commit();
        }

        fn commit(&mut self) {
            self.surface.commit();
            self.server.pump(&mut self.client);
            assert_eq!(self.client.protocol_error(), None);
        }

        fn server_surface(&self) -> WlSurface {
            self.server.state.surfaces[0].clone()
        }

        fn element(&mut self, scale: f64) -> Option<CursorElement> {
            let surface = self.server_surface();
            surface_element(
                self.server.renderer(),
                &surface,
                scale,
                (3, 5).into(),
                (512, 512).into(),
                None,
            )
        }

        fn plain_element(&mut self, scale: f64) -> WaylandSurfaceRenderElement<GlesRenderer> {
            let surface = self.server_surface();
            render_elements_from_surface_tree(
                self.server.renderer(),
                &surface,
                (3, 5),
                scale,
                1.0,
                Kind::Cursor,
            )
            .remove(0)
        }
    }

    /// The conditions of copy_element_to_cursor_bo in smithay
    fn fits_the_plane<E: RenderElement<GlesRenderer>>(
        element: &E,
        renderer: &mut GlesRenderer,
        scale: f64,
    ) -> bool {
        let size = element.geometry(scale.into()).size.to_f64();
        let argb = match element.underlying_storage(renderer) {
            Some(UnderlyingStorage::Memory(memory)) => memory.format() == Fourcc::Argb8888,
            Some(UnderlyingStorage::Wayland(buffer)) => {
                shm::with_buffer_contents(buffer, |_, _, data| data.format)
                    .is_ok_and(|format| format == wl_shm::Format::Argb8888)
            }
            None => false,
        };
        argb && element.src() == Rectangle::from_size((size.w, size.h).into())
            && element.transform() == Transform::Normal
            && element.kind() == Kind::Cursor
    }

    #[test]
    fn an_app_cursor_for_scale_2_fits_the_plane_at_scale_2_25() {
        let _gl = gl_lock();
        let Some(mut app) = App::start() else { return };
        app.surface.set_buffer_scale(2);
        app.show(48, 48, &picture(48, 48));
        let plain = app.plain_element(2.25);
        assert!(!fits_the_plane(&plain, app.server.renderer(), 2.25));
        for (scale, pixels) in [(1.0, 24), (1.5, 36), (2.0, 48), (2.25, 54), (3.0, 72)] {
            let element = app.element(scale).expect("image");
            assert!(fits_the_plane(&element, app.server.renderer(), scale));
            let geometry = Rectangle::new((3, 5).into(), (pixels, pixels).into());
            assert_eq!(element.geometry(scale.into()), geometry);
            assert_eq!(element.geometry(scale.into()), {
                app.plain_element(scale).geometry(scale.into())
            });
            // A move of the pointer makes no new image
            let again = app.element(scale).expect("image");
            assert_eq!(element.id(), again.id());
            assert_eq!(element.current_commit(), again.current_commit());
        }
        // The next picture of an animation: the same buffer with other pixels, also on the screen
        let mut frames = Frames::new(app.server.renderer(), (100, 100).into(), 2.25);
        let mut draw = |app: &mut App| {
            let element = app.element(2.25).expect("image");
            let known = (element.id().clone(), element.current_commit());
            let scene = [crate::render::OutputRenderElements::Cursor(element)];
            let screen = frames.render(app.server.renderer(), &scene);
            (known, crate::testing::pixel(&screen, 100, 30, 30))
        };
        let (before, _) = draw(&mut app);
        app.show(48, 48, &[10, 20, 30, 255].repeat(48 * 48));
        let (after, color) = draw(&mut app);
        assert_eq!(before.0, after.0);
        assert_ne!(before.1, after.1);
        assert_eq!(color, [30, 20, 10, 255]);
    }

    /// Our image and the surface that the GPU draws look the same, for each rotation, with a crop, and in a
    /// recording of the screen. The GPU mixes neighbors in another way, so the picture has large areas
    #[test]
    fn an_app_cursor_looks_as_if_the_gpu_drew_the_surface() {
        let _gl = gl_lock();
        let Some(mut app) = App::start() else { return };
        let viewporter: wp_viewporter::WpViewporter =
            app.client.bind("wp_viewporter", 1).expect("wp_viewporter");
        let viewport = viewporter.get_viewport(&app.surface, &app.client.qh, ());
        let (width, height) = (32, 48);
        let mut pixels = Vec::new();
        for y in 0..height {
            for x in 0..width {
                let block = (y / 16 * 2 + x / 16) as u8;
                pixels.extend_from_slice(&[block * 30, 150 - block * 20, block * 10, 200]);
            }
        }
        app.surface.set_buffer_scale(2);
        let transforms = [
            wl_output::Transform::Normal,
            wl_output::Transform::_90,
            wl_output::Transform::_180,
            wl_output::Transform::_270,
            wl_output::Transform::Flipped,
            wl_output::Transform::Flipped90,
            wl_output::Transform::Flipped180,
            wl_output::Transform::Flipped270,
        ];
        for crop in [false, true] {
            if crop {
                viewport.set_source(2.0, 4.0, 14.0, 12.0);
                viewport.set_destination(28, 24);
            }
            for transform in transforms {
                // smithay takes the wrong part of a buffer that is cropped and turned by 90 or 270 degrees
                // (Rectangle::to_buffer), so there is nothing to compare with
                let quarter_turn = u32::from(transform) % 2 == 1;
                if crop && quarter_turn {
                    continue;
                }
                app.surface.set_buffer_transform(transform);
                app.show(width, height, &pixels);
                let ours = app.element(2.25).expect("image");
                let plain = app.plain_element(2.25);
                assert_eq!(ours.geometry(2.25.into()), plain.geometry(2.25.into()));
                let renderer = app.server.renderer();
                assert!(fits_the_plane(&ours, renderer, 2.25));
                let mut draw = |element| {
                    Frames::new(renderer, (100, 100).into(), 2.25).render(renderer, &[element])
                };
                let ours = draw(crate::render::OutputRenderElements::Cursor(ours));
                let plain = draw(crate::render::OutputRenderElements::Surface(plain));
                let different = ours
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(plain.as_chunks::<4>().0)
                    .filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 12))
                    .count();
                // The edges between the areas are at most 2 pixels wide
                assert!(different < 300, "{transform:?} crop {crop}: {different}");
                assert!(ours.iter().any(|&value| value > 100));
            }
        }
    }

    /// Rows with a gap, an offset in the pool, and no alpha
    #[test]
    fn an_xrgb_buffer_with_a_stride_and_an_offset_is_read() {
        let _gl = gl_lock();
        let Some(mut app) = App::start() else { return };
        let (width, height, stride, offset) = (3, 2, 20, 8);
        let mut memory = vec![99u8; offset + stride * height];
        for y in 0..height {
            for x in 0..width {
                memory[offset + y * stride + x * 4..][..4].copy_from_slice(&[
                    10 * x as u8,
                    20 * y as u8,
                    7,
                    0,
                ]);
            }
        }
        let fd = crate::testing::memfd(&memory);
        let pool = app
            .shm
            .create_pool(fd.as_fd(), memory.len() as i32, &app.client.qh, ());
        let buffer = pool.create_buffer(
            offset as i32,
            width as i32,
            height as i32,
            stride as i32,
            client_shm::Format::Xrgb8888,
            &app.client.qh,
            (),
        );
        app.surface.attach(Some(&buffer), 0, 0);
        app.surface.damage(0, 0, i32::MAX, i32::MAX);
        app.commit();
        let surface = app.server_surface();
        let read = || {
            with_renderer_surface_state(&surface, |state| {
                read_pixels(state.buffer().expect("buffer"))
            })
            .flatten()
        };
        let (pixels, size) = read().expect("pixels");
        assert_eq!(size, (width, height));
        assert_eq!(pixels[..12], [0, 0, 7, 255, 10, 0, 7, 255, 20, 0, 7, 255]);
        assert_eq!(pixels[12..16], [0, 20, 7, 255]);
        let element = app.element(2.25).expect("image");
        assert!(fits_the_plane(&element, app.server.renderer(), 2.25));

        // The app cuts the file: no crash, and the app is disconnected with an error
        std::fs::File::from(fd).set_len(0).expect("cut the file");
        assert!(read().is_none());
    }

    #[test]
    fn surfaces_that_need_the_gpu_are_left_to_it() {
        let _gl = gl_lock();
        let Some(mut app) = App::start() else { return };
        // Larger than the plane on the screen, but not in the buffer
        app.show(300, 20, &picture(300, 20));
        assert!(app.element(1.5).is_some());
        assert!(app.element(2.25).is_none());
        let large = SURFACE_BUFFER_MAX + 1;
        app.show(large, 1, &picture(large, 1));
        assert!(app.element(0.5).is_none());
        app.show(24, 24, &picture(24, 24));
        assert!(app.element(2.25).is_some());
        // A child, also one without a buffer
        let subcompositor: wl_subcompositor::WlSubcompositor = app
            .client
            .bind("wl_subcompositor", 1)
            .expect("subcompositor");
        let child = app.compositor.create_surface(&app.client.qh, ());
        let role = subcompositor.get_subsurface(&child, &app.surface, &app.client.qh, ());
        app.commit();
        assert!(app.element(2.25).is_none());
        role.destroy();
        child.destroy();
        app.commit();
        assert!(app.element(2.25).is_some());
        // No buffer, then no surface
        app.surface.attach(None, 0, 0);
        app.commit();
        assert!(app.element(2.25).is_none());
        app.show(24, 24, &picture(24, 24));
        assert!(app.element(2.25).is_some());
        let surface = app.server_surface();
        app.surface.destroy();
        app.server.pump(&mut app.client);
        assert!(!surface.is_alive());
        assert!(app.element(2.25).is_none());
    }

    #[test]
    fn an_offset_moves_the_hotspot_of_a_cursor() {
        let _gl = gl_lock();
        let Some(mut app) = App::start() else { return };
        app.show(24, 24, &picture(24, 24));
        let surface = app.server_surface();
        // What wl_pointer.set_cursor does in smithay
        with_states(&surface, |states| {
            states.data_map.insert_if_missing_threadsafe(|| {
                Mutex::new(CursorImageAttributes {
                    hotspot: (4, 6).into(),
                })
            });
        });
        let hotspot = || {
            with_states(&surface, |states| {
                let attributes = states.data_map.get::<CursorImageSurfaceData>().unwrap();
                attributes.lock().unwrap().hotspot
            })
        };
        app.surface.offset(-3, 2);
        assert_eq!(hotspot(), (4, 6).into());
        app.commit();
        assert_eq!(hotspot(), (7, 4).into());
        // Only once
        app.commit();
        assert_eq!(hotspot(), (7, 4).into());
        app.surface.offset(i32::MIN, i32::MAX);
        app.commit();
        app.surface.offset(i32::MIN, i32::MAX);
        app.commit();
        assert_eq!(hotspot(), (i32::MAX, i32::MIN).into());
    }

    /// The frame does not have the surface, only our image. The app must get its frame callback all the same
    #[test]
    fn an_app_that_moves_its_cursor_image_gets_frame_callbacks() {
        let _gl = gl_lock();
        let Some(mut app) = App::start() else { return };
        app.surface.frame(&app.client.qh, ());
        app.show(24, 24, &picture(24, 24));
        let element = app.element(2.25).expect("image");
        let surface = app.server_surface();
        let output = crate::testing::output("test");
        let waiting = || {
            with_states(&surface, |states| {
                let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                attributes.current().frame_callbacks.len()
            })
        };
        let finish_frame = |states: &RenderElementStates| {
            with_states(&surface, |data| {
                update_surface_primary_scanout_output(
                    &surface,
                    &output,
                    data,
                    states,
                    smithay::backend::renderer::element::default_primary_scanout_output_compare,
                );
            });
            send_frames_surface_tree(
                &surface,
                &output,
                std::time::Duration::ZERO,
                None,
                surface_primary_scanout_output,
            );
        };
        let mut states = RenderElementStates::default();
        states.states.insert(
            element.id().clone(),
            RenderElementState {
                visible_area: 54 * 54,
                presentation_state: RenderElementPresentationState::ZeroCopy,
            },
        );
        finish_frame(&states);
        assert_eq!(waiting(), 1, "smithay does not know our image");
        note_surface(&mut states, &surface, element.id());
        assert!(matches!(
            states
                .element_render_state(&surface)
                .unwrap()
                .presentation_state,
            RenderElementPresentationState::Rendering { .. }
        ));
        finish_frame(&states);
        assert_eq!(waiting(), 0);
    }
}
