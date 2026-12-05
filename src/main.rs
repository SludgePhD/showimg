mod math;
mod ratio;

use std::{
    cmp, env,
    fs::File,
    io::{stdin, BufRead, BufReader, Seek, SeekFrom},
    iter::{repeat, zip},
    mem,
    os::fd::AsFd,
    path::Path,
    process,
    sync::Arc,
    time::{Duration, Instant},
};

use alerta::Icon;
use anyhow::bail;
use image::{
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
    AnimationDecoder, Delay, DynamicImage, Frame, ImageFormat,
};
use math::{vec2, vec4, Vec2f, Vec4f};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use wgpu::{
    util::{BufferInitDescriptor, DeviceExt, TextureBlitter},
    CompositeAlphaMode,
};
use winit::{
    application::ApplicationHandler,
    cursor::CursorIcon,
    dpi::{PhysicalPosition, PhysicalSize},
    event::{ButtonSource, ElementState, KeyEvent, MouseButton, StartCause, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    icon::RgbaIcon,
    keyboard::{KeyCode, PhysicalKey},
    platform::startup_notify::EventLoopExtStartupNotify,
    window::{ResizeDirection, Window, WindowAttributes, WindowId, WindowLevel},
};

const WIN_WIDTH: u32 = 1280;
const WIN_HEIGHT: u32 = 720;

/// Width of the border around the window contents within which the window gets
/// resized instead of moved.
const RESIZE_BORDER_WIDTH: f64 = 15.0;

/// Size of the checkerboard pattern cells (in screen pixels).
const CHECKERBOARD_CELL_SIZE: u32 = 10;

/// Hovering over the window while it is displaying a transparent image will display the
/// checkerboard pattern with this alpha value.
///
/// Only does anything if the compositor supports compositing client surfaces that use premultiplied
/// alpha.
const CHECKERBOARD_HOVER_ALPHA: f32 = 0.2;

// Gray levels for the 2 checkerboard squares. Linear luminance.
const CHECKERBOARD_LIGHT_A: f32 = 0.75;
const CHECKERBOARD_LIGHT_B: f32 = 0.95;
const CHECKERBOARD_DARK_A: f32 = 0.01;
const CHECKERBOARD_DARK_B: f32 = 0.06;

const SELECTION_COLOR: Vec4f = vec4(0.2, 0.5, 0.5, 0.1);

const SUPPORTED_ALPHA_MODES: &[CompositeAlphaMode] = if cfg!(windows) {
    // On Windows, wgpu only seems to support pre-multiplied alpha with the `Inherit` mode.
    // FIXME: remove this when wgpu fixes this https://github.com/gfx-rs/wgpu/issues/3486
    &[
        CompositeAlphaMode::PreMultiplied,
        CompositeAlphaMode::Inherit,
    ]
} else {
    &[CompositeAlphaMode::PreMultiplied]
};

/// Texture format used during rendering. Must match the format in `preprocess.wgsl`.
///
/// Since this needs to be a storage-compatible format, it can't be any of the `-srgb` formats.
const TEXTURE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

fn main() {
    match run() {
        Ok(()) => {}
        Err(e) => exit_with_error(format!("{e:#}")),
    }
}

fn exit_with_error(error: String) -> ! {
    eprintln!("Error: {error:#}");
    alerta::alerta()
        .icon(Icon::Error)
        .title(concat!(env!("CARGO_PKG_NAME"), " – error"))
        .message(format!("{error:#}"))
        .show()
        .unwrap();
    process::exit(1);
}

fn run() -> anyhow::Result<()> {
    env_logger::builder()
        .filter_module(env!("CARGO_CRATE_NAME"), log::LevelFilter::Debug)
        .parse_default_env()
        .init();

    let args = env::args_os().skip(1).collect::<Vec<_>>();
    let path = match &*args {
        [path] if path != "--help" => Path::new(path),
        _ => bail!(
            "Missing argument. Either drag an image file onto the application, register it as an \
            image file handler in your file manager, or invoke `{}` with a path on the command \
            line.",
            env!("CARGO_PKG_NAME"),
        ),
    };

    let file = if path == "-" {
        let owned_fd = stdin().as_fd().try_clone_to_owned()?;
        File::from(owned_fd)
    } else {
        log::info!("opening '{}'", path.display());
        File::open(path)?
    };

    let start = Instant::now();
    let mut reader = BufReader::new(file);
    reader.fill_buf()?;
    let format = ImageFormat::from_path(path).or_else(|_| {
        image::guess_format(reader.buffer()).inspect(|f| log::info!("guessed format: {f:?}"))
    })?;
    let frames = match format {
        ImageFormat::Gif => GifDecoder::new(&mut reader)?
            .into_frames()
            .collect_frames()?,
        ImageFormat::Png => {
            let dec = PngDecoder::new(&mut reader)?;
            if dec.is_apng()? {
                dec.apng()?.into_frames().collect_frames()?
            } else {
                vec![Frame::new(DynamicImage::from_decoder(dec)?.into())]
            }
        }
        ImageFormat::WebP => {
            let dec = WebPDecoder::new(&mut reader)?;
            if dec.has_animation() {
                dec.into_frames().collect_frames()?
            } else {
                vec![Frame::new(DynamicImage::from_decoder(dec)?.into())]
            }
        }
        _ => vec![Frame::new(image::load(&mut reader, format)?.into_rgba8())],
    };
    assert!(!frames.is_empty());

    for frame in &frames {
        if frame.top() != 0 || frame.left() != 0 {
            bail!("`showimg` does not support animations with per-frame pixel offsets");
        }
    }
    for win in frames.windows(2) {
        let (a, b) = (&win[0], &win[1]);
        if a.buffer().width() != b.buffer().width() || a.buffer().height() != b.buffer().height() {
            bail!("`showimg` does not support animations with dynamic frame sizes");
        }
    }

    let input = match reader.into_inner().seek(SeekFrom::Current(0)) {
        Ok(pos) => format!("{} KiB input", pos / 1024),
        Err(_) => "input stream".into(),
    };
    let what = if frames.len() == 1 {
        "image"
    } else {
        "animation"
    };
    let image = frames[0].buffer();
    let image_width = image.width();
    let image_height = image.height();
    let image_aspect_ratio = image_width as f32 / image_height as f32;
    log::debug!(
        "loaded {}x{} {what} from {input} in {:.02?} (aspect ratio {}; memsize {} KiB per frame; {} frames)",
        image.width(),
        image.height(),
        start.elapsed(),
        image_aspect_ratio,
        (image.width() * image.height() * 4) / 1024,
        frames.len(),
    );

    let extent = wgpu::Extent3d {
        width: image_width,
        height: image_height,
        depth_or_array_layers: 1,
    };
    let mips = (0..extent.max_mips(wgpu::TextureDimension::D2))
        .map(|lvl| {
            let mipext = extent.mip_level_size(lvl, wgpu::TextureDimension::D2);
            format!(
                "{}{}x{}",
                if lvl == 0 { "" } else { ", " },
                mipext.width,
                mipext.height,
            )
        })
        .collect::<String>();
    log::debug!("mipmap sizes: {mips}");

    let mut images = Vec::new();
    let mut delays = Vec::new();
    for frame in frames {
        delays.push(frame.delay());
        images.push(frame.into_buffer());
    }

    let title = match path.file_name() {
        Some(name) => name.to_string_lossy(),
        None => path.to_string_lossy(),
    };

    let event_loop = EventLoop::builder().build()?;

    event_loop.run_app(&mut App {
        image_width,
        image_height,
        image_aspect_ratio,
        aspect_ratio: image_aspect_ratio,
        frame_index: 0,
        frame_count: images.len(),
        images,
        delays,
        last_frame: Instant::now(),
        title: title.into(),
        instance: wgpu::Instance::new(wgpu::InstanceDescriptor {
            // Disable the OpenGL backend. It causes crashes even when not used.
            backends: wgpu::Backends::PRIMARY,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        }),
        window: None,
        min_uv: Default::default(),
        max_uv: Default::default(),
        cursor_pos: None,
        cursor_mode: Default::default(),
        transparency: Default::default(),
        filter: Default::default(),
        no_mipmaps: false,
        hflip: false,
        vflip: false,
    })?;

    Ok(())
}

struct Win {
    supports_alpha: bool,
    image_info: ImageInfo,
    window: Arc<Box<dyn Window>>,
    surface: wgpu::Surface<'static>,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,

    /// The main render pipeline that displays the viewed image.
    display_pipeline: wgpu::RenderPipeline,
    /// Uniform buffer containing the [`DisplaySettings`].
    display_settings: wgpu::Buffer,
    /// One `BindGroup` per animation frame.
    display_bind_groups: Vec<wgpu::BindGroup>,
}

struct App {
    image_width: u32,
    image_height: u32,
    image_aspect_ratio: f32, // full image aspect ratio; never changes
    aspect_ratio: f32,       // selection aspect ratio
    /// Frame data; cleared during startup.
    images: Vec<image::RgbaImage>,
    delays: Vec<Delay>,
    frame_index: usize,
    frame_count: usize,
    last_frame: Instant,
    title: String,
    instance: wgpu::Instance,
    window: Option<Win>,
    min_uv: Vec2f,
    max_uv: Vec2f,
    cursor_pos: Option<PhysicalPosition<f64>>, // None = cursor left
    cursor_mode: CursorMode,
    transparency: TransparencyMode,
    filter: FilterMode,
    no_mipmaps: bool,
    hflip: bool,
    vflip: bool,
}

#[derive(Default, Clone, Copy)]
enum CursorMode {
    #[default]
    Move,
    Resize(ResizeDirection),
    Select(PhysicalPosition<f64>),
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum TransparencyMode {
    #[default]
    TrueTransparency,
    LightCheckerboard,
    DarkCheckerboard,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum FilterMode {
    #[default]
    Smart,
    Linear,
}

impl ApplicationHandler for App {
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        if self.window.is_none() {
            let images = mem::take(&mut self.images);
            let win = self.create_window(event_loop, images);
            if !win.supports_alpha {
                self.transparency = TransparencyMode::LightCheckerboard;
            }
            self.window = Some(win);

            self.reset_region();
        }
    }

    fn new_events(&mut self, _event_loop: &dyn ActiveEventLoop, cause: StartCause) {
        let Some(win) = &self.window else {
            return;
        };
        match cause {
            StartCause::ResumeTimeReached { start, .. }
            | StartCause::WaitCancelled { start, .. }
                if self.delays.len() > 1 =>
            {
                let delay = Duration::from(self.delays[self.frame_index]);
                if start > self.last_frame + delay {
                    self.frame_index = (self.frame_index + 1) % self.frame_count;
                    self.last_frame = self.last_frame + delay;
                    win.window.request_redraw();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
        if self.delays.len() > 1 {
            let delay = Duration::from(self.delays[self.frame_index]);
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.last_frame + delay));
        }
    }

    fn window_event(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(win) = &self.window else { return };
        if window_id != win.window.id() {
            return;
        }

        match event {
            WindowEvent::SurfaceResized(size) => {
                // When the window is resized, we force it to have the same aspect ratio as the
                // image it is displaying.
                log::trace!("resized to {}x{}", size.width, size.height);
                self.enforce_aspect_ratio(win, size);
            }
            WindowEvent::RedrawRequested => {
                self.redraw(win);
            }
            WindowEvent::PointerButton {
                state: ElementState::Pressed,
                button: ButtonSource::Mouse(MouseButton::Left),
                ..
            } => match self.cursor_mode {
                CursorMode::Move => {
                    if let Err(e) = win.window.drag_window() {
                        log::error!("failed to initiate window move: {e}");
                    }
                }
                CursorMode::Resize(dir) => {
                    if let Err(e) = win.window.drag_resize_window(dir) {
                        log::error!("failed to initiate window resize: {e}");
                    }
                }
                CursorMode::Select(_) => {}
            },
            WindowEvent::PointerButton {
                button: ButtonSource::Mouse(MouseButton::Middle),
                state,
                ..
            } => match state {
                ElementState::Pressed => {
                    if let Some(pos) = self.cursor_pos {
                        self.cursor_mode = CursorMode::Select(pos);
                        self.update_cursor();
                        win.window.request_redraw();
                    }
                }
                ElementState::Released => {
                    // Commit area selection, compute new aspect ratio, and enforce it.
                    let (min, max) = self.selection_region(win);
                    let range = [max[0] - min[0], max[1] - min[1]];
                    if range[0] > 0.0 && range[1] > 0.0 {
                        // Valid (ish?) range
                        self.min_uv = min;
                        self.max_uv = max;
                        self.aspect_ratio = self.image_aspect_ratio * (range[0] / range[1]);

                        // Also downsize the window, since this is largely intended to be a cropping tool.
                        if let (CursorMode::Select(start), Some(end)) =
                            (self.cursor_mode, self.cursor_pos)
                        {
                            // sort corners
                            let min = [f64::min(start.x, end.x), f64::min(start.y, end.y)];
                            let max = [f64::max(start.x, end.x), f64::max(start.y, end.y)];
                            let size = [max[0] - min[0], max[1] - min[1]];
                            let _ = win.window.request_surface_size(
                                PhysicalSize::new(size[0] as u32, size[1] as u32).into(),
                            );
                        }
                    }

                    self.cursor_mode = CursorMode::Move;
                    self.update_cursor();
                    self.enforce_aspect_ratio(win, win.window.surface_size());
                    win.window.request_redraw();
                }
            },
            WindowEvent::PointerButton {
                state: ElementState::Released,
                button: ButtonSource::Mouse(MouseButton::Right),
                ..
            } => {
                if let Some(pos) = self.cursor_pos {
                    win.window.show_window_menu(pos.into());
                }
            }
            WindowEvent::PointerLeft { .. } => {
                self.cursor_pos = None;
                win.window.request_redraw();
            }
            WindowEvent::PointerMoved { position, .. } => {
                self.cursor_pos = Some(position);
                win.window.request_redraw();

                if let CursorMode::Select(_) = self.cursor_mode {
                    // We're already doing something, don't change to move/resize mode.
                    return;
                }

                let inner_size = win.window.surface_size().cast::<f64>();
                let (n, e, s, w) = (
                    position.y <= RESIZE_BORDER_WIDTH,
                    position.x >= inner_size.width - RESIZE_BORDER_WIDTH,
                    position.y >= inner_size.height - RESIZE_BORDER_WIDTH,
                    position.x <= RESIZE_BORDER_WIDTH,
                );

                self.cursor_mode = match (n, e, s, w) {
                    (false, false, false, false) => CursorMode::Move,
                    (true, false, false, false) => CursorMode::Resize(ResizeDirection::North),
                    (true, true, false, false) => CursorMode::Resize(ResizeDirection::NorthEast),
                    (true, false, false, true) => CursorMode::Resize(ResizeDirection::NorthWest),
                    (false, false, true, false) => CursorMode::Resize(ResizeDirection::South),
                    (false, true, true, false) => CursorMode::Resize(ResizeDirection::SouthEast),
                    (false, false, true, true) => CursorMode::Resize(ResizeDirection::SouthWest),
                    (false, true, false, false) => CursorMode::Resize(ResizeDirection::East),
                    (false, false, false, true) => CursorMode::Resize(ResizeDirection::West),
                    // Ambiguous cases. These can happen when the window is so small that the resize
                    // borders overlap. Result is mostly arbitrary.
                    (false, true, true, true) => CursorMode::Resize(ResizeDirection::South),
                    (false, true, false, true) => CursorMode::Resize(ResizeDirection::West),
                    (true, false, true, _) => CursorMode::Resize(ResizeDirection::South),
                    (true, true, true, _) => CursorMode::Resize(ResizeDirection::SouthEast),
                    (true, true, false, true) => CursorMode::Resize(ResizeDirection::NorthEast),
                };

                self.update_cursor();
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        state: ElementState::Pressed,
                        physical_key: PhysicalKey::Code(code),
                        ..
                    },
                ..
            } => match code {
                KeyCode::Escape | KeyCode::KeyQ => {
                    log::info!("{code:?} pressed -> exiting");
                    event_loop.exit();
                }
                KeyCode::Backspace => {
                    log::info!("backspace pressed -> resetting zoom region");
                    self.reset_region();
                }
                KeyCode::KeyT => {
                    self.transparency = match self.transparency {
                        TransparencyMode::TrueTransparency => TransparencyMode::LightCheckerboard,
                        TransparencyMode::LightCheckerboard => TransparencyMode::DarkCheckerboard,
                        TransparencyMode::DarkCheckerboard => {
                            if win.supports_alpha {
                                TransparencyMode::TrueTransparency
                            } else {
                                TransparencyMode::LightCheckerboard
                            }
                        }
                    };
                    log::info!("T -> cycling transparency mode to {:?}", self.transparency);
                    win.window.request_redraw();
                }
                KeyCode::KeyL => {
                    self.filter = match self.filter {
                        FilterMode::Smart => FilterMode::Linear,
                        FilterMode::Linear => FilterMode::Smart,
                    };
                    log::info!("L -> cycling filter mode to {:?}", self.filter);
                    win.window.request_redraw();
                }
                KeyCode::KeyM => {
                    self.no_mipmaps = !self.no_mipmaps;
                    log::info!(
                        "M -> {}using mipmaps",
                        if self.no_mipmaps { "not " } else { "" },
                    );
                    win.window.request_redraw();
                }
                KeyCode::KeyH => {
                    self.hflip = !self.hflip;
                    win.window.request_redraw();
                }
                KeyCode::KeyV => {
                    self.vflip = !self.vflip;
                    win.window.request_redraw();
                }
                KeyCode::Digit1 => {
                    // Set the window size to the exact size of the view.
                    let width = (self.max_uv[0] - self.min_uv[0]) * self.image_width as f32;
                    let height = width / self.aspect_ratio;
                    let _ = win.window.request_surface_size(
                        PhysicalSize::new(width.round() as u32, height.round() as u32).into(),
                    );
                    self.recreate_swapchain(win);
                    win.window.request_redraw();
                }
                _ => {}
            },
            WindowEvent::CloseRequested => {
                log::info!("external close request");
                event_loop.exit();
            }
            _ => {}
        }
    }
}

impl App {
    fn update_cursor(&self) {
        let Some(win) = &self.window else { return };
        let cursor = match self.cursor_mode {
            CursorMode::Move => CursorIcon::Grab,
            CursorMode::Resize(dir) => CursorIcon::from(dir),
            CursorMode::Select(_) => CursorIcon::Crosshair,
        };
        win.window.set_cursor(cursor.into());
    }

    fn enforce_aspect_ratio(&self, win: &Win, size: PhysicalSize<u32>) {
        // We use the `CursorMode` as a hint – if we're resizing vertically, respect the requested
        // height, if we're resizing horizontally, respect the requested width.
        let is_vertical = matches!(
            self.cursor_mode,
            CursorMode::Resize(ResizeDirection::North | ResizeDirection::South)
        );
        let fitted_size = if is_vertical {
            PhysicalSize::new(
                (size.height as f32 * self.aspect_ratio).round() as u32,
                size.height,
            )
        } else {
            PhysicalSize::new(
                size.width,
                (size.width as f32 / self.aspect_ratio).round() as u32,
            )
        };
        log::trace!(
            "enforce_aspect_ratio: requested {}x{}, fitted size {}x{} (vertical={is_vertical})",
            size.width,
            size.height,
            fitted_size.width,
            fitted_size.height,
        );

        ratio::enforce(&**win.window, self.aspect_ratio, size);

        if fitted_size != size {
            let _ = win.window.request_surface_size(fitted_size.into());
        }
        self.recreate_swapchain(win);
        win.window.request_redraw();
    }

    fn reset_region(&mut self) {
        let Some(win) = &self.window else { return };
        if win.image_info.top == u32::MAX {
            // Somehow not a single non-transparent pixel in the image? good luck finding the window, fucker
            self.min_uv = vec2(0.0, 0.0);
            self.max_uv = vec2(1.0, 1.0);
            self.aspect_ratio = self.image_aspect_ratio;
        } else {
            self.min_uv = vec2(
                win.image_info.left as f32 / self.image_width as f32,
                win.image_info.top as f32 / self.image_height as f32,
            );
            self.max_uv = vec2(
                (win.image_info.right + 1) as f32 / self.image_width as f32,
                (win.image_info.bottom + 1) as f32 / self.image_height as f32,
            );
            let range = self.max_uv - self.min_uv;

            // UVs always go from 0-1, so their "native" aspect ratio is 1.0.
            self.aspect_ratio = self.image_aspect_ratio * (range[0] / range[1]);
        }

        self.enforce_aspect_ratio(win, win.window.surface_size());
    }

    fn window_to_uv(&self, win: &Win, coords: PhysicalPosition<f64>) -> Vec2f {
        let (min, max) = self.fb_coord_range(win);
        let mut u = (coords.x as f32 - min[0]) / (max[0] - min[0]);
        let mut v = (coords.y as f32 - min[1]) / (max[1] - min[1]);

        // Adjust the raw UVs to take `min_uv` and `max_uv` into account.
        let u_range = self.max_uv[0] - self.min_uv[0];
        let v_range = self.max_uv[1] - self.min_uv[1];
        u = (u * u_range) + self.min_uv[0];
        v = (v * v_range) + self.min_uv[1];

        vec2(u, v)
    }

    fn selection_region(&self, win: &Win) -> (Vec2f, Vec2f) {
        if let (CursorMode::Select(start), Some(end)) = (self.cursor_mode, self.cursor_pos) {
            let start = self.window_to_uv(win, start);
            let end = self.window_to_uv(win, end);

            // sort corners
            let min = [f32::min(start[0], end[0]), f32::min(start[1], end[1])];
            let max = [f32::max(start[0], end[0]), f32::max(start[1], end[1])];

            // clamp to visible area
            let min = vec2(
                f32::max(min[0], self.min_uv[0]),
                f32::max(min[1], self.min_uv[1]),
            );
            let max = vec2(
                f32::min(max[0], self.max_uv[0]),
                f32::min(max[1], self.max_uv[1]),
            );

            (min, max)
        } else {
            Default::default()
        }
    }

    fn fb_coord_range(&self, win: &Win) -> (Vec2f, Vec2f) {
        let size = win.window.surface_size();
        let to_aspect = size.width as f32 / size.height as f32;
        let (y_min, x_min, w, h);
        if self.aspect_ratio > to_aspect {
            w = size.width as f32;
            h = size.width as f32 / self.aspect_ratio;

            x_min = 0.0;
            y_min = (size.height as f32 - h) / 2.0;
        } else {
            w = size.height as f32 * self.aspect_ratio;
            h = size.height as f32;

            x_min = (size.width as f32 - w) / 2.0;
            y_min = 0.0;
        }

        let min = vec2(x_min, y_min);
        let max = min + vec2(w, h);
        (min, max)
    }

    fn display_settings(&self, win: &Win) -> DisplaySettings {
        let mut display_settings = DisplaySettings {
            min_fb: vec2(0.0, 0.0),
            max_fb: vec2(0.0, 0.0),
            min_uv: self.min_uv,
            max_uv: self.max_uv,
            min_selection: vec2(0.0, 0.0),
            max_selection: vec2(0.0, 0.0),
            selection_color: SELECTION_COLOR,
            checkerboard_a: vec4(0.0, 0.0, 0.0, 0.0),
            checkerboard_b: vec4(0.0, 0.0, 0.0, 0.0),
            checkerboard_res: CHECKERBOARD_CELL_SIZE,
            force_linear: 0,
            use_mipmaps: 1,
            padding: Default::default(),
        };

        if self.hflip {
            mem::swap(
                &mut display_settings.min_uv[0],
                &mut display_settings.max_uv[0],
            );
        }
        if self.vflip {
            mem::swap(
                &mut display_settings.min_uv[1],
                &mut display_settings.max_uv[1],
            );
        }

        let (min, max) = self.fb_coord_range(win);

        display_settings.min_fb = min;
        display_settings.max_fb = max;

        let (min, max) = self.selection_region(win);
        display_settings.min_selection = min;
        display_settings.max_selection = max;

        match self.transparency {
            TransparencyMode::TrueTransparency => {
                if self.cursor_pos.is_some() {
                    // Partially transparent checkerboard while hovered.
                    let a = CHECKERBOARD_LIGHT_A * CHECKERBOARD_HOVER_ALPHA;
                    let b = CHECKERBOARD_LIGHT_B * CHECKERBOARD_HOVER_ALPHA;
                    display_settings.checkerboard_a = vec4(a, a, a, CHECKERBOARD_HOVER_ALPHA);
                    display_settings.checkerboard_b = vec4(b, b, b, CHECKERBOARD_HOVER_ALPHA);
                } else {
                    // Fully transparent.
                    display_settings.checkerboard_a = vec4(0.0, 0.0, 0.0, 0.0);
                    display_settings.checkerboard_b = vec4(0.0, 0.0, 0.0, 0.0);
                }
            }
            TransparencyMode::LightCheckerboard => {
                let a = CHECKERBOARD_LIGHT_A;
                let b = CHECKERBOARD_LIGHT_B;
                display_settings.checkerboard_a = vec4(a, a, a, 1.0);
                display_settings.checkerboard_b = vec4(b, b, b, 1.0);
            }
            TransparencyMode::DarkCheckerboard => {
                let a = CHECKERBOARD_DARK_A;
                let b = CHECKERBOARD_DARK_B;
                display_settings.checkerboard_a = vec4(a, a, a, 1.0);
                display_settings.checkerboard_b = vec4(b, b, b, 1.0);
            }
        }

        match self.filter {
            FilterMode::Smart => display_settings.force_linear = 0,
            FilterMode::Linear => display_settings.force_linear = 1,
        }
        display_settings.use_mipmaps = (!self.no_mipmaps) as u32;

        display_settings
    }

    fn create_window(
        &self,
        event_loop: &dyn ActiveEventLoop,
        images: Vec<image::RgbaImage>,
    ) -> Win {
        // Compute initial window size; fit aspect ratio.
        let s1 = PhysicalSize::new(
            (WIN_HEIGHT as f32 * self.image_aspect_ratio).round() as u32,
            WIN_HEIGHT,
        );
        let s2 = PhysicalSize::new(
            WIN_WIDTH,
            (WIN_WIDTH as f32 / self.image_aspect_ratio).round() as u32,
        );
        let fit_size = if s1.width > WIN_WIDTH || s1.height > WIN_HEIGHT {
            s2
        } else {
            s1
        };

        let mut size = fit_size;
        size.width = cmp::min(size.width, self.image_width);
        size.height = cmp::min(size.height, self.image_height);
        log::debug!(
            "window size: fit={}x{}, clamped={}x{}",
            fit_size.width,
            fit_size.height,
            size.width,
            size.height,
        );

        // Create Window.
        let app_name = env!("CARGO_PKG_NAME");
        let mut attrs = WindowAttributes::default()
            .with_surface_size(size)
            .with_title(format!("{} – {app_name}", self.title))
            .with_transparent(true)
            .with_decorations(false)
            .with_window_level(WindowLevel::AlwaysOnTop); // NB: doesn't work on Wayland

        #[cfg(unix)]
        if let Some(token) = event_loop.read_token_from_env() {
            use winit::platform::wayland::ActiveEventLoopExtWayland;

            if event_loop.is_wayland() {
                use winit::platform::wayland::WindowAttributesWayland;

                attrs = attrs.with_platform_attributes(Box::new(
                    WindowAttributesWayland::default().with_activation_token(token),
                ));
            } else {
                use winit::platform::x11::WindowAttributesX11;

                attrs = attrs.with_platform_attributes(Box::new(
                    WindowAttributesX11::default().with_activation_token(token),
                ));
            }
        }

        let res = event_loop.create_window(attrs);
        let window = match res {
            Ok(win) => Arc::new(win),
            Err(e) => {
                eprintln!("failed to create window: {e}");
                process::exit(1);
            }
        };

        // Log backend info.
        match window.window_handle() {
            Ok(h) => {
                let api = match h.as_raw() {
                    RawWindowHandle::UiKit(_) => "UIKit",
                    RawWindowHandle::AppKit(_) => "AppKit",
                    RawWindowHandle::Orbital(_) => "Orbital",
                    RawWindowHandle::Xlib(_) => "Xlib",
                    RawWindowHandle::Xcb(_) => "Xcb",
                    RawWindowHandle::Wayland(_) => "Wayland",
                    RawWindowHandle::Drm(_) => "DRM",
                    RawWindowHandle::Gbm(_) => "GBM",
                    RawWindowHandle::Win32(_) => "Win32",
                    RawWindowHandle::WinRt(_) => "WinRT",
                    RawWindowHandle::Web(_) => "Web",
                    RawWindowHandle::WebCanvas(_) => "WebCanvas",
                    RawWindowHandle::WebOffscreenCanvas(_) => "OffscreenCanvas",
                    RawWindowHandle::AndroidNdk(_) => "NDK",
                    RawWindowHandle::Haiku(_) => "Haiku",
                    _ => "<unknown>",
                };
                log::info!("using windowing API: {api}");
            }
            Err(e) => log::warn!("couldn't obtain window handle: {e}"),
        }

        let surface = match self.instance.create_surface(window.clone()) {
            Ok(surface) => surface,
            Err(e) => {
                eprintln!("failed to create surface: {e}");
                process::exit(1);
            }
        };

        // Open GPU.
        let res = pollster::block_on(self.instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            power_preference: wgpu::PowerPreference::LowPower, // no need to spin up a dGPU for this workload
            ..Default::default()
        }));

        let adapter = match res {
            Ok(adapter) => adapter,
            Err(e) => {
                eprintln!("could not open any compatible graphics device: {e}");
                process::exit(1);
            }
        };

        let info = adapter.get_info();
        log::info!(
            "using {} via {} ({}) [api={}]",
            info.name,
            info.driver,
            info.driver_info,
            info.backend,
        );
        let surface_caps = surface.get_capabilities(&adapter);
        log::debug!("supported surface formats: {:?}", surface_caps.formats);
        log::debug!("supported present modes: {:?}", surface_caps.present_modes);
        log::debug!("supported alpha modes: {:?}", surface_caps.alpha_modes);
        let supports_alpha = surface_caps
            .alpha_modes
            .iter()
            .any(|m| SUPPORTED_ALPHA_MODES.contains(m));
        let surface_format = *surface_caps
            .formats
            .first()
            .expect("adapter cannot render to surface");

        let limits = adapter.limits();
        log::debug!(
            "limits: maxTextureDimension2D={}, maxBindGroups={}, maxBindingsPerBindGroup={}",
            limits.max_texture_dimension_2d,
            limits.max_bind_groups,
            limits.max_bindings_per_bind_group,
        );
        log::debug!(
            "compute limits: maxComputeWorkgroupStorageSize={}, \
            maxComputeInvocationsPerWorkgroup={}, maxComputeWorkgroupsPerDimension={}, \
            maxComputeWorkgroupSize=[{}, {}, {}]",
            limits.max_compute_workgroup_storage_size,
            limits.max_compute_invocations_per_workgroup,
            limits.max_compute_workgroups_per_dimension,
            limits.max_compute_workgroup_size_x,
            limits.max_compute_workgroup_size_y,
            limits.max_compute_workgroup_size_z,
        );

        if limits.max_texture_dimension_2d < self.image_height
            || limits.max_texture_dimension_2d < self.image_width
        {
            exit_with_error(format!(
                "Image size {}x{} exceeds maximum supported texture size {}x{}",
                self.image_width,
                self.image_height,
                limits.max_texture_dimension_2d,
                limits.max_texture_dimension_2d
            ));
        }

        let res = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_limits: wgpu::Limits::default().using_resolution(limits),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }));
        let (device, queue) = match res {
            Ok((dev, q)) => (dev, q),
            Err(e) => {
                eprintln!("failed to request graphics device: {e}");
                process::exit(1);
            }
        };

        // Create GPU resources.
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });

        // A single `ImageInfo` is bound to the shader for every frame; this computes a conservative
        // result that takes all frames into account.
        let image_info = device.create_buffer_init(&BufferInitDescriptor {
            label: None,
            contents: bytemuck::bytes_of(&ImageInfo::default()),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        });
        const PREPROCESS_WORKGROUP_SIZE: u32 = 16;
        let preprocess_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: TEXTURE_FORMAT,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let preprocess_pipeline =
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("preprocess-pipeline"),
                layout: Some(
                    &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        bind_group_layouts: &[Some(&preprocess_bgl)],
                        ..Default::default()
                    }),
                ),
                module: &device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("preprocess.wgsl"),
                    source: wgpu::ShaderSource::Wgsl(include_str!("preprocess.wgsl").into()),
                }),
                entry_point: Some("preprocess"),
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: &[("WORKGROUP_SIZE", PREPROCESS_WORKGROUP_SIZE as f64)],
                    zero_initialize_workgroup_memory: false,
                },
                cache: None,
            });

        const MIPMAP_WORKGROUP_SIZE: u32 = 16;
        let downsample_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: TEXTURE_FORMAT,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
            ],
        });
        let downsample_pipeline =
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("mipmap-pipeline"),
                layout: Some(
                    &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        bind_group_layouts: &[Some(&downsample_bgl)],
                        ..Default::default()
                    }),
                ),
                module: &device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("downsample.wgsl"),
                    source: wgpu::ShaderSource::Wgsl(include_str!("downsample.wgsl").into()),
                }),
                entry_point: None,
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: &[("WORKGROUP_SIZE", MIPMAP_WORKGROUP_SIZE as f64)],
                    zero_initialize_workgroup_memory: false,
                },
                cache: None,
            });

        let display_settings = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: mem::size_of::<DisplaySettings>() as _,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let display_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        // Upload and preprocess frames.
        let mut icon = None;
        let mut display_bind_groups = Vec::new();
        let mut preprocess = Vec::new();
        let mut downsample = Vec::new();
        for image in &images {
            let size = wgpu::Extent3d {
                width: image.width(),
                height: image.height(),
                depth_or_array_layers: 1,
            };
            let input_format = wgpu::TextureFormat::Rgba8UnormSrgb;
            let input_texture = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: input_format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            queue.write_texture(
                input_texture.as_image_copy(),
                image,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * self.image_width),
                    rows_per_image: None,
                },
                size,
            );

            let output_texture = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size,
                mip_level_count: size.max_mips(wgpu::TextureDimension::D2),
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: TEXTURE_FORMAT,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let preprocess_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &preprocess_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &input_texture.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&output_texture.create_view(
                            &wgpu::TextureViewDescriptor {
                                mip_level_count: Some(1),
                                ..Default::default()
                            },
                        )),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Buffer(
                            image_info.as_entire_buffer_binding(),
                        ),
                    },
                ],
            });
            preprocess.push(preprocess_bind_group);

            let display_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &display_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(
                            &output_texture.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Buffer(
                            display_settings.as_entire_buffer_binding(),
                        ),
                    },
                ],
            });
            display_bind_groups.push(display_bind_group);

            let mut downsample_bgs = Vec::new();
            for src_mip in 0..size.max_mips(wgpu::TextureDimension::D2) - 1 {
                downsample_bgs.push(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &downsample_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(
                                &output_texture.create_view(&wgpu::TextureViewDescriptor {
                                    base_mip_level: src_mip,
                                    mip_level_count: Some(1),
                                    ..Default::default()
                                }),
                            ),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(
                                &output_texture.create_view(&wgpu::TextureViewDescriptor {
                                    base_mip_level: src_mip + 1,
                                    mip_level_count: Some(1),
                                    ..Default::default()
                                }),
                            ),
                        },
                    ],
                }));
            }
            downsample.push(downsample_bgs);

            if icon.is_none() {
                // Pick a mipmap of this image to use as the window / task bar icon.
                const ICON_SIZE: u32 = 64 * 64;
                let mut pick = 0;
                let mut mipsize = size;
                for lvl in 0..size.max_mips(wgpu::TextureDimension::D2) {
                    let mipext = size.mip_level_size(lvl, wgpu::TextureDimension::D2);
                    if mipext.width * mipext.height >= ICON_SIZE {
                        pick = lvl;
                        mipsize = mipext;
                    }
                }

                let view = output_texture.create_view(&wgpu::TextureViewDescriptor {
                    base_mip_level: pick,
                    mip_level_count: Some(1),
                    ..Default::default()
                });
                icon = Some((view, mipsize));
            }
        }

        let mut enc = device.create_command_encoder(&Default::default());
        let mut pass = enc.begin_compute_pass(&Default::default());
        for (image, (preprocess_bg, downsample_bg)) in zip(&images, zip(&preprocess, &downsample)) {
            let workgroups_x =
                (image.width() + PREPROCESS_WORKGROUP_SIZE - 1) / PREPROCESS_WORKGROUP_SIZE;
            let workgroups_y =
                (image.height() + PREPROCESS_WORKGROUP_SIZE - 1) / PREPROCESS_WORKGROUP_SIZE;
            pass.set_pipeline(&preprocess_pipeline);
            pass.set_bind_group(0, preprocess_bg, &[]);
            pass.dispatch_workgroups(workgroups_x, workgroups_y, 1);

            if !downsample_bg.is_empty() {
                let workgroups_x =
                    (image.width() + MIPMAP_WORKGROUP_SIZE - 1) / MIPMAP_WORKGROUP_SIZE;
                let workgroups_y =
                    (image.height() + MIPMAP_WORKGROUP_SIZE - 1) / MIPMAP_WORKGROUP_SIZE;

                pass.set_pipeline(&downsample_pipeline);
                for bg in downsample_bg {
                    pass.set_bind_group(0, bg, &[]);
                    pass.dispatch_workgroups(workgroups_x, workgroups_y, 1);
                }
            }
        }
        drop(pass);

        let (icon, iconsize) = icon.expect("failed to pick a mipmap as window icon");
        // Blit the window icon mipmap to an RGBA8 texture and copy to RAM.
        let icon_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            mip_level_count: 1,
            sample_count: 1,
            size: wgpu::Extent3d {
                width: iconsize.width,
                height: iconsize.height,
                depth_or_array_layers: 1,
            },
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        TextureBlitter::new(&device, icon_texture.format()).copy(
            &device,
            &mut enc,
            &icon,
            &icon_texture.create_view(&Default::default()),
        );

        let bytes_per_row =
            (icon.texture().width() * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let icon_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(iconsize.height) * u64::from(bytes_per_row),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        enc.copy_texture_to_buffer(
            icon_texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &icon_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: None,
                },
            },
            icon_texture.size(),
        );

        // Copy the computed image information to a staging buffer.
        let image_info_dl = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: image_info.size(),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        enc.copy_buffer_to_buffer(&image_info, 0, &image_info_dl, 0, image_info.size());

        let now = Instant::now();
        let idx = queue.submit([enc.finish()]);

        image_info_dl
            .slice(..)
            .map_async(wgpu::MapMode::Read, Result::unwrap);
        icon_buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, Result::unwrap);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: idx,
                timeout: None,
            })
            .unwrap();

        let image_info: ImageInfo = *bytemuck::from_bytes(
            &image_info_dl
                .slice(..)
                .get_mapped_range()
                .expect("failed to map image info buffer"),
        );

        let mut icon_data = icon_buffer
            .slice(..)
            .get_mapped_range()
            .expect("failed to map icon buffer")
            .to_vec();
        // Remove the bytes-per-row padding.
        for y in (0..iconsize.height).rev() {
            let row_start = (y * bytes_per_row) as usize;
            let next_row_start = ((y + 1) * bytes_per_row) as usize;
            icon_data.splice(row_start + iconsize.width as usize * 4..next_row_start, []);
        }
        let bytes_per_row = iconsize.width * 4;
        if icon_texture.height() > icon_texture.width() {
            // Pad lines.
            let padl = (icon_texture.height() - icon_texture.width()).div_ceil(2);
            let padr = (icon_texture.height() - icon_texture.width()) / 2;
            for y in (0..iconsize.height).rev() {
                let row_start = (y * bytes_per_row) as usize;
                let row_end = ((y + 1) * bytes_per_row) as usize;
                icon_data.splice(row_end..row_end, repeat(0).take(padr as usize * 4));
                icon_data.splice(row_start..row_start, repeat(0).take(padl as usize * 4));
            }
        }
        if icon_texture.width() > icon_texture.height() {
            let pad0 = (icon_texture.width() - icon_texture.height()).div_ceil(2);
            let pad1 = (icon_texture.width() - icon_texture.height()) / 2;
            icon_data.extend(repeat(0).take((pad0 * icon_texture.width() * 4) as usize));
            icon_data.splice(
                0..0,
                repeat(0).take((pad1 * icon_texture.width() * 4) as usize),
            );
        }

        let size = cmp::max(icon_texture.height(), icon_texture.width());
        match RgbaIcon::new(icon_data, size, size) {
            Ok(icon) => window.set_window_icon(Some(icon.into())),
            Err(e) => {
                log::error!("failed to create window icon from mipmap: {e}");
            }
        }

        log::info!("preprocessing completed in {:?}", now.elapsed());

        log::debug!(
            "left={} top={} right={} bottom={}",
            image_info.left,
            image_info.top,
            image_info.right,
            image_info.bottom,
        );
        log::debug!(
            "uses_alpha={} known_straight={}",
            image_info.uses_alpha(),
            image_info.known_straight(),
        );
        if image_info.uses_alpha() && !supports_alpha {
            log::warn!(
                "compositor does not support premultiplied alpha; using checkerboard background"
            );
        }
        if image_info.uses_partial_alpha() && !image_info.known_straight() {
            log::warn!("image uses alpha channel, but may already be premultiplied; artifacts are possible");
        }

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("display.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("display.wgsl").into()),
        });
        let display_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: Some(
                &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    bind_group_layouts: &[Some(&display_bgl)],
                    ..Default::default()
                }),
            ),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState::from(surface_format))],
            }),
            multiview_mask: None,
            cache: None,
        });

        let win = Win {
            supports_alpha,
            image_info,
            window,
            surface,
            adapter,
            device,
            queue,
            display_pipeline,
            display_settings,
            display_bind_groups,
        };
        self.recreate_swapchain(&win);
        win
    }

    fn recreate_swapchain(&self, win: &Win) {
        let res = win.window.surface_size();

        let caps = win.surface.get_capabilities(&win.adapter);
        let mut config = win
            .surface
            .get_default_config(&win.adapter, res.width, res.height)
            .expect("adapter does not support surface");

        for mode in SUPPORTED_ALPHA_MODES {
            if caps.alpha_modes.contains(mode) {
                config.alpha_mode = *mode;
                break;
            }
        }

        log::trace!(
            "creating target surface at {}x{} (format: {:?}, present mode: {:?}, alpha mode: {:?})",
            res.width,
            res.height,
            config.format,
            config.present_mode,
            config.alpha_mode,
        );

        win.surface.configure(&win.device, &config);
    }

    fn redraw(&self, win: &Win) {
        let st = match win.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(st)
            | wgpu::CurrentSurfaceTexture::Suboptimal(st) => st,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                log::debug!("surface is outdated or lost; recreating swapchain");
                self.recreate_swapchain(win);
                match win.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(st)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(st) => st,
                    e => panic!("failed to acquire next frame after recreating swapchain: {e:?}"),
                }
            }
            e => {
                panic!("failed to acquire frame: {e:?}");
            }
        };
        let view = st.texture.create_view(&Default::default());

        let display_settings = self.display_settings(win);
        win.queue.write_buffer(
            &win.display_settings,
            0,
            bytemuck::bytes_of(&display_settings),
        );

        let mut enc = win.device.create_command_encoder(&Default::default());
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            ..Default::default()
        });
        pass.set_pipeline(&win.display_pipeline);
        pass.set_bind_group(0, &win.display_bind_groups[self.frame_index], &[]);
        pass.draw(0..4, 0..1);
        drop(pass);

        win.queue.submit([enc.finish()]);
        win.window.pre_present_notify();
        win.queue.present(st);
    }
}

#[derive(Debug, Clone, Copy, bytemuck::NoUninit)]
#[repr(C)]
struct DisplaySettings {
    min_fb: Vec2f,
    max_fb: Vec2f,
    min_uv: Vec2f,
    max_uv: Vec2f,
    min_selection: Vec2f,
    max_selection: Vec2f,
    selection_color: Vec4f,
    checkerboard_a: Vec4f,
    checkerboard_b: Vec4f,
    checkerboard_res: u32,
    force_linear: u32,
    use_mipmaps: u32,
    padding: [u32; 1],
}

#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct ImageInfo {
    uses_alpha: u32,
    uses_partial_alpha: u32,
    known_straight: u32,
    // X/Y pixel coordinates where the image's content begins
    top: u32,
    right: u32,
    bottom: u32,
    left: u32,
}

impl Default for ImageInfo {
    fn default() -> Self {
        Self {
            uses_alpha: 0,
            uses_partial_alpha: 0,
            known_straight: 0,
            top: u32::MAX,
            right: 0,
            bottom: 0,
            left: u32::MAX,
        }
    }
}

impl ImageInfo {
    fn uses_alpha(&self) -> bool {
        self.uses_alpha != 0
    }

    fn uses_partial_alpha(&self) -> bool {
        self.uses_partial_alpha != 0
    }

    fn known_straight(&self) -> bool {
        self.known_straight != 0
    }
}
