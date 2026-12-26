//! Browser shell for the DEM renderer, built on the shared `viewer_core` crate.
//!
//! Single-tile / static mode: the user picks one GeoTIFF; its bytes are parsed and the
//! CPU pipeline (normals + an initial shadow sweep) runs on a `wasm-bindgen-rayon` worker
//! (SharedArrayBuffer). The main thread then builds a `GpuScene`, wraps it in a
//! `viewer_core::PreparedScene`, and constructs a `viewer_core::ViewerCore` — the very same
//! camera / render-present / HUD logic the native binary uses. winit events are delegated
//! to it.
//!
//! The two platform seams `viewer_core` abstracts are supplied here for wasm:
//!   * [`RayonSpawner`] runs the shadow/AO worker loops on the rayon pool (their `recv()`
//!     blocking is fine on a Web Worker — `Atomics.wait` is allowed off the main thread);
//!   * [`NoTileSource`] is a stub — `TierSetup::Static` never reads through it (streaming is
//!     a later evolution of the web build).
//!
//! All wgpu handles stay on the main thread (they are `!Send` on wasm-with-atomics); only
//! plain data (`Heightmap` / `NormalMap` / `ShadowMask` / `Vec<u8>`) crosses the worker
//! boundary via an mpsc channel.

use std::cell::RefCell;
use std::io::Cursor;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};

use wasm_bindgen::prelude::*;
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::window::{Window, WindowAttributes, WindowId};

use dem_io::Heightmap;
use render_gpu::{GpuContext, GpuScene, VramClass};
use terrain::{NormalMap, ShadowMask};
use viewer_core::{
    INIT_SIM_DAY, INIT_SIM_HOUR, InitialView, PreparedScene, Spawner, TierSetup, TileSource,
    ViewerCore, ViewerSettings, sun_position,
};

/// Cap on grid side length. The base-tier per-cell GPU buffers (packed normals, f32 shadow)
/// are 4 bytes/cell and must each stay under WebGPU's default 128 MB storage-binding limit:
/// 5120² × 4 ≈ 100 MB (safe), whereas 6144² × 4 ≈ 151 MB would exceed it. Larger tiles are
/// center-cropped to this.
const MAX_TILE_DIM: usize = 5120;

/// Re-export so the page's JS can `await initThreadPool(n)` before any load happens.
pub use wasm_bindgen_rayon::init_thread_pool;

/// Ray-march far clip on the web build. Lower than the native 200 km so sky rays don't
/// iterate across the whole world on integrated GPUs.
const WEB_T_MAX: f32 = 80_000.0;

/// Current browser viewport in CSS pixels. We deliberately render at CSS resolution
/// (NOT × devicePixelRatio): the canvas still fills the page (CSS `100vw/100vh` upscales
/// the buffer), but on a 2× retina display this raymarches a quarter of the pixels, which
/// keeps the frame rate high. Falls back to a sane size if the DOM query fails.
fn page_size() -> (u32, u32) {
    let win = web_sys::window().expect("no window");
    let w = win.inner_width().ok().and_then(|v| v.as_f64()).unwrap_or(960.0);
    let h = win.inner_height().ok().and_then(|v| v.as_f64()).unwrap_or(600.0);
    ((w as u32).max(1), (h as u32).max(1))
}

// ── platform adapters ───────────────────────────────────────────────────────

/// `viewer_core::Spawner` backed by the global rayon pool. Each worker loop blocks on
/// `recv()`, permanently occupying one pool thread; the static web build spawns only the
/// shadow + AO workers, so size the pool (`initThreadPool`) with a few spare threads.
struct RayonSpawner;

impl Spawner for RayonSpawner {
    fn spawn(&self, job: Box<dyn FnOnce() + Send + 'static>) {
        rayon::spawn(job);
    }
}

/// Stub `viewer_core::TileSource`. `TierSetup::Static` never calls it (there is no tier
/// streaming on the web build yet — HTTP Range / in-memory windowing is a later evolution).
struct NoTileSource;

impl TileSource for NoTileSource {
    fn read_window(
        &self,
        _key: &Path,
        _centre_crs: (f64, f64),
        _radius_m: f64,
        _ifd: usize,
    ) -> Result<Heightmap, String> {
        Err("tile streaming is not available on the web build".into())
    }
    fn read_full(&self, _key: &Path) -> Result<Heightmap, String> {
        Err("tile streaming is not available on the web build".into())
    }
    fn tile_centre_crs(&self, _key: &Path) -> Result<(f64, f64), String> {
        Err("tile streaming is not available on the web build".into())
    }
    fn ifd_scales(&self, _key: &Path) -> Result<Vec<f64>, String> {
        Err("tile streaming is not available on the web build".into())
    }
}

// ── app state ────────────────────────────────────────────────────────────────

/// CPU-side scene inputs produced off the main thread by the worker pool.
struct Loaded {
    hm: Heightmap,
    normals: NormalMap,
    shadow: ShadowMask,
    ao: Vec<f32>,
    init: InitialView,
    lat_rad: f32,
}

/// GPU + window state held before a tile is loaded (boot phase). Once a tile arrives the
/// window + surface are moved into the `ViewerCore`.
struct Boot {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    ctx: GpuContext,
    /// Kept so the boot-phase teal screen can reconfigure on browser resize before a tile
    /// is loaded (after that, `ViewerCore` owns the surface and its own resize handling).
    config: wgpu::SurfaceConfiguration,
}

struct AppInner {
    boot: Option<Boot>,
    viewer: Option<ViewerCore>,
    /// Set while a load is in flight; the boot redraw loop polls it for the worker result.
    load_rx: Option<Receiver<Result<Loaded, String>>>,
    initializing: bool,
}

struct App {
    inner: Rc<RefCell<AppInner>>,
}

#[wasm_bindgen(start)]
pub fn start() {
    // wasm-bindgen-rayon spawns Web Workers that re-instantiate this module, which would
    // re-run `start` and try to build a second event loop / GPU context. Worker globals
    // have no `window`, so bail out there and let the rayon worker entry take over.
    if web_sys::window().is_none() {
        return;
    }

    console_error_panic_hook::set_once();
    let _ = console_log::init_with_level(log::Level::Info);
    log::info!("dem-renderer web shell starting (viewer_core)");

    let inner: Rc<RefCell<AppInner>> = Rc::new(RefCell::new(AppInner {
        boot: None,
        viewer: None,
        load_rx: None,
        initializing: false,
    }));

    // The picker is a native <input type="file"> opened by the browser itself (via the
    // styled label in index.html). Synthesizing the click from a spawned future loses the
    // user activation and the browser suppresses the dialog — hence the native input.
    install_file_input(inner.clone());

    let event_loop = EventLoop::new().expect("event loop");
    // On web the loop must not block; spawn_app returns immediately.
    use winit::platform::web::EventLoopExtWebSys;
    event_loop.spawn_app(App { inner });
}

/// Listen for the native `#file` input's `change` event (fired after the user picks a
/// file) and kick off the load.
fn install_file_input(inner: Rc<RefCell<AppInner>>) {
    use wasm_bindgen::JsCast;
    use wasm_bindgen::closure::Closure;

    let document = web_sys::window()
        .and_then(|w| w.document())
        .expect("no document");
    let input: web_sys::HtmlInputElement = document
        .get_element_by_id("file")
        .expect("index.html must contain a #file input")
        .dyn_into()
        .expect("#file is not an <input>");

    let input_for_cb = input.clone();
    let cb = Closure::<dyn FnMut()>::new(move || {
        let Some(file) = input_for_cb.files().and_then(|f| f.get(0)) else {
            return;
        };
        // Clear the value so re-selecting the same file fires `change` again.
        input_for_cb.set_value("");
        wasm_bindgen_futures::spawn_local(load_file(file, inner.clone()));
    });
    input
        .add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())
        .expect("add change listener");
    cb.forget(); // keep the closure alive for the page lifetime
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        {
            let g = self.inner.borrow();
            if g.boot.is_some() || g.viewer.is_some() || g.initializing {
                return;
            }
        }
        self.inner.borrow_mut().initializing = true;

        let (init_w, init_h) = page_size();
        let attrs: WindowAttributes = {
            use winit::platform::web::WindowAttributesExtWebSys;
            WindowAttributes::default()
                .with_title("DEM Renderer (web)")
                // Start at the full viewport; the canvas CSS (100vw/100vh in index.html) plus
                // winit's ResizeObserver keep it tracking the page as it resizes.
                .with_inner_size(winit::dpi::PhysicalSize::new(init_w, init_h))
                .with_append(true) // append the canvas to <body>
        };
        let window = Arc::new(el.create_window(attrs).expect("create window"));

        // Make the canvas focusable + focus it so it receives keyboard events on web
        // (winit delivers KeyboardInput only to the focused canvas).
        {
            use winit::platform::web::WindowExtWebSys;
            if let Some(canvas) = window.canvas() {
                let _ = canvas.set_attribute("tabindex", "0");
                let _ = canvas.focus();
            }
        }

        // GPU init is async on web — do it off the event-loop callback, then store Boot.
        let inner = self.inner.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let ctx = GpuContext::new_async().await;
            let surface = ctx
                .instance
                .create_surface(window.clone())
                .expect("create surface");

            let caps = surface.get_capabilities(&ctx.adapter);
            let format = caps
                .formats
                .iter()
                .copied()
                .find(|f| *f == wgpu::TextureFormat::Bgra8Unorm)
                .unwrap_or(caps.formats[0]);
            let size = window.inner_size();
            let config = wgpu::SurfaceConfiguration {
                // COPY_DST so the compute output buffer can be blitted into the swapchain.
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                width: size.width.max(1),
                height: size.height.max(1),
                present_mode: wgpu::PresentMode::Fifo, // browsers don't expose Immediate
                alpha_mode: caps.alpha_modes[0],
                view_formats: vec![],
                desired_maximum_frame_latency: 2,
            };
            surface.configure(&ctx.device, &config);

            let mut g = inner.borrow_mut();
            g.initializing = false;
            g.boot = Some(Boot {
                window: window.clone(),
                surface,
                ctx,
                config,
            });
            log::info!("GPU ready — click 'Open GeoTIFF…' to choose a tile");
            window.request_redraw();
        });
    }

    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let mut g = self.inner.borrow_mut();

        // Once the viewer exists, it owns all event handling.
        if let Some(viewer) = g.viewer.as_mut() {
            viewer.window_event(el, id, event);
            return;
        }

        // Boot phase: waiting for the GPU and/or a picked tile.
        match event {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Resized(size) => {
                if size.width > 0
                    && size.height > 0
                    && let Some(boot) = g.boot.as_mut()
                {
                    boot.config.width = size.width;
                    boot.config.height = size.height;
                    boot.surface.configure(&boot.ctx.device, &boot.config);
                    boot.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                let finished = match g.load_rx.as_ref().map(|rx| rx.try_recv()) {
                    Some(Ok(result)) => Some(result),
                    Some(Err(TryRecvError::Disconnected)) => {
                        Some(Err("the loader stopped unexpectedly".to_string()))
                    }
                    Some(Err(TryRecvError::Empty)) | None => None,
                };
                // Success or not, the load is over: stop polling and accept a new file.
                if finished.is_some() {
                    g.load_rx = None;
                }
                match finished {
                    // A finished load promotes us into the viewer.
                    Some(Ok(loaded)) => {
                        if let Some(boot) = g.boot.take() {
                            let mut viewer = build_viewer(boot, loaded);
                            viewer.resumed(el);
                            g.viewer = Some(viewer);
                            return;
                        }
                    }
                    Some(Err(e)) => report_load_error(&e),
                    None => {}
                }
                if let Some(boot) = g.boot.as_ref() {
                    clear_canvas(boot);
                    // Keep polling while a load is in flight.
                    if g.load_rx.is_some() {
                        boot.window.request_redraw();
                    }
                }
            }
            _ => {}
        }
    }

    fn device_event(&mut self, el: &ActiveEventLoop, id: DeviceId, event: DeviceEvent) {
        let mut g = self.inner.borrow_mut();
        if let Some(viewer) = g.viewer.as_mut() {
            viewer.device_event(el, id, event);
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        // The viewer retries skipped frames from here.
        if let Some(viewer) = self.inner.borrow_mut().viewer.as_mut() {
            viewer.about_to_wait(el);
        }
    }
}

/// Show a message in the hint line at the bottom of the page.
fn set_hint(text: &str) {
    if let Some(hint) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("hint"))
    {
        hint.set_text_content(Some(text));
    }
}

fn report_load_error(error: &str) {
    log::error!("GeoTIFF load failed: {error}");
    set_hint(&format!(
        "Could not load this file: {error}. Pick another one."
    ));
}

/// Hide the page chrome (Open button + hint) once a tile is loaded — the canvas is full-page
/// so they would otherwise sit on top of the viewer's FPS HUD.
fn hide_chrome() {
    use wasm_bindgen::JsCast;
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    for id in ["open", "hint"] {
        if let Some(el) = doc.get_element_by_id(id)
            && let Ok(el) = el.dyn_into::<web_sys::HtmlElement>()
        {
            let _ = el.style().set_property("display", "none");
        }
    }
}

/// Build a `ViewerCore` from the worker-produced CPU data + the boot GPU state.
fn build_viewer(boot: Boot, loaded: Loaded) -> ViewerCore {
    hide_chrome();

    let Loaded {
        hm,
        normals,
        shadow,
        ao,
        init,
        lat_rad,
    } = loaded;

    // Build the scene at the current canvas size; ViewerCore::resumed() re-syncs and pads
    // the render width to a 64-multiple, so any (non-aligned) full-page size is fine.
    let size = boot.window.inner_size();
    let (w, h) = (size.width.max(1), size.height.max(1));

    log::info!(
        "scene: {}x{} cells, {:.1} m/px, start ({:.4}°, {:.4}°), canvas {w}x{h}",
        hm.cols,
        hm.rows,
        hm.dx_meters,
        init.cam_lat,
        init.cam_lon,
    );

    let scene = GpuScene::new(boot.ctx.clone(), &hm, &normals, &shadow, &ao, w, h);
    let prepared = PreparedScene {
        scene,
        hm: Arc::new(hm),
        lat_rad,
        width: w,
        height: h,
        cache_path: None,
    };

    let settings = ViewerSettings {
        vsync: true, // browsers only expose Fifo anyway
        ao_mode: 0,  // baked AO is uniform on web; press '/' to cycle modes
        shadows_enabled: true,
        fog_enabled: true,
        vat_mode: 2, // Mid: step_m = dx/5
        lod_mode: 0,
        vram_class: VramClass::Low,
        initial_view: init,
        t_max: WEB_T_MAX,
        // On-demand: only render while interacting, so an idle view frees the GPU for the
        // browser compositor. (Continuous rendering at full-page resolution saturated the
        // GPU and stalled the whole UI, cursor included.) Combined with the half-resolution
        // canvas (see index.html), interaction stays smooth because each frame is cheap.
        continuous_render: false,
    };

    ViewerCore::new(
        boot.window,
        boot.surface,
        prepared,
        settings,
        TierSetup::Static,
        Arc::new(NoTileSource),
        Arc::new(RayonSpawner),
    )
}

/// Boot-phase clear so the canvas is visibly alive before a tile is loaded.
fn clear_canvas(boot: &Boot) {
    let frame = match boot.surface.get_current_texture() {
        wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
        _ => return,
    };
    let view = frame
        .texture
        .create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = boot
        .ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("clear") });
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("clear"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: &view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                // Distinct teal so the canvas confirms GPU init + render loop are alive.
                load: wgpu::LoadOp::Clear(wgpu::Color {
                    r: 0.0,
                    g: 0.45,
                    b: 0.5,
                    a: 1.0,
                }),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    boot.ctx.queue.submit([encoder.finish()]);
    frame.present();
}

/// Read the selected file's bytes via the File API, then offload parse + the CPU pipeline
/// onto the rayon worker pool. The result returns via an mpsc channel stored in
/// `AppInner::load_rx`, polled by the boot redraw loop.
async fn load_file(file: web_sys::File, inner: Rc<RefCell<AppInner>>) {
    {
        let g = inner.borrow();
        if g.viewer.is_some() {
            log::warn!("a tile is already loaded — reload is not supported in this build");
            return;
        }
        if g.boot.is_none() {
            log::warn!("GPU not ready yet — pick again in a moment");
            return;
        }
        if g.load_rx.is_some() {
            log::info!("a load is already in progress");
            return;
        }
    }

    let name = file.name();
    let buf = match wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await {
        Ok(b) => b,
        Err(e) => {
            report_load_error(&format!("the browser could not read it ({e:?})"));
            return;
        }
    };
    let bytes = js_sys::Uint8Array::new(&buf).to_vec();
    log::info!("read {} bytes from {name}", bytes.len());
    set_hint(&format!("Loading {name}…"));

    let (tx, rx) = std::sync::mpsc::channel();
    {
        let mut g = inner.borrow_mut();
        g.load_rx = Some(rx);
        if let Some(boot) = g.boot.as_ref() {
            boot.window.request_redraw();
        }
    }

    // Runs on a SharedArrayBuffer-backed Web Worker via the global rayon pool.
    rayon::spawn(move || {
        let _ = tx.send(load_from_bytes(bytes));
    });
}

fn load_from_bytes(bytes: Vec<u8>) -> Result<Loaded, String> {
    let mut hm = dem_io::parse_geotiff_auto_reader(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    if hm.cols > MAX_TILE_DIM || hm.rows > MAX_TILE_DIM {
        let (oc, or) = (hm.cols, hm.rows);
        hm = center_crop(&hm, MAX_TILE_DIM);
        log::info!("tile {oc}x{or} center-cropped to {}x{}", hm.cols, hm.rows);
    }
    dem_io::clamp_nodata_to_sea(&mut hm);

    let normals = terrain::compute_normals_vector_par(&hm);

    let (lat, lon) = tile_centre_wgs84(&hm);
    let lat_rad = (lat as f32).to_radians();

    // Real initial shadow (one DDA sweep, affordable). AO is left uniform — the 16-azimuth
    // sweep is too slow per-load on wasm; the user can still toggle AO modes (flat) later.
    let (az, el) = sun_position(lat_rad, INIT_SIM_DAY, INIT_SIM_HOUR);
    let shadow = terrain::compute_shadow_vector_par_with_azimuth(&hm, az, el, 200.0);
    let ao = vec![1.0f32; hm.rows * hm.cols];

    let cam_elev = centre_elev(&hm) + 600.0;
    let init = InitialView {
        cam_lat: lat,
        cam_lon: lon,
        cam_elev,
        yaw: std::f32::consts::PI, // look +y / north
        pitch: -0.15,
    };

    Ok(Loaded {
        hm,
        normals,
        shadow,
        ao,
        init,
        lat_rad,
    })
}

/// WGS84 centre of the heightmap (geographic: from degree origin; projected: via CRS).
fn tile_centre_wgs84(hm: &Heightmap) -> (f64, f64) {
    if dem_io::crs::is_geographic(&hm.crs_proj4) {
        let lon = hm.crs_origin_x + hm.cols as f64 * 0.5 * hm.dx_deg;
        // Rows run from north to south; dy_deg is stored as a positive step.
        let lat = hm.crs_origin_y - hm.rows as f64 * 0.5 * hm.dy_deg.abs();
        (lat, lon)
    } else {
        let e = hm.crs_origin_x + hm.cols as f64 * 0.5 * hm.dx_meters;
        let n = hm.crs_origin_y - hm.rows as f64 * 0.5 * hm.dy_meters;
        dem_io::crs::to_wgs84(e, n, &hm.crs_proj4).unwrap_or((hm.origin_lat, hm.origin_lon))
    }
}

/// Elevation of the centre cell (fallback 1000 m), used for the start camera height.
fn centre_elev(hm: &Heightmap) -> f32 {
    let ci = (hm.rows / 2) * hm.cols + hm.cols / 2;
    hm.data
        .get(ci)
        .copied()
        .filter(|v| *v != hm.nodata && v.is_finite())
        .unwrap_or(1000.0)
}

/// Center-crop a heightmap to at most `max`×`max` cells.
fn center_crop(hm: &Heightmap, max: usize) -> Heightmap {
    let cols = hm.cols.min(max);
    let rows = hm.rows.min(max);
    dem_io::crop(hm, (hm.rows - rows) / 2, (hm.cols - cols) / 2, rows, cols)
}
