mod geo;
mod hud_renderer;
pub mod scene_init;
mod tiers;
pub(crate) mod tile_index;

use std::path::Path;
use std::sync::{Arc, mpsc};

use dem_io::Heightmap;
use render_gpu::{GpuContext, GpuScene};
use terrain::ShadowMask;

/// Pre-computed terrain data produced by the loading thread.
/// Passed from the launcher to the viewer so no loading work happens after
/// the launcher window exits.
pub struct PreparedScene {
    pub scene: GpuScene,
    pub hm: Arc<Heightmap>,
    pub lat_rad: f32,
    pub width: u32,
    pub height: u32,
    /// Overview cache built during loading (for projected high-res tiles).
    pub cache_path: Option<std::path::PathBuf>,
}

use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::WindowEvent,
    event_loop::ControlFlow,
    keyboard::KeyCode,
    window::{Window, WindowAttributes},
};

use crate::viewer::hud_renderer::HudRenderer;

use self::geo::{latlon_to_tile_metres, sun_position};
use self::scene_init::{INIT_SIM_DAY, INIT_SIM_HOUR, compute_ao_cropped};
use self::tiers::{
    AO_DRIFT_THRESHOLD_M, BevBaseState, TierRadii, base_drift_threshold_deg,
    cross_crs_world_origin_and_extent, ortho_radii, tier_radii,
};
use crate::consts::GPU_SAFE_PX;

/// Pause before the next attempt when a frame could not be shown. Without a `present()`
/// nothing paces the loop, so redrawing at once would spin a hidden window at 100 % CPU.
const SKIPPED_FRAME_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

pub(crate) struct Viewer {
    scene: Option<GpuScene>,
    window: Option<Arc<Window>>,
    /// Surface handed over from the launcher — reconfigured in resumed() instead of
    /// being recreated, which eliminates the visible flash during the transition.
    pre_surface: Option<wgpu::Surface<'static>>,
    surface: Option<wgpu::Surface<'static>>,
    surface_config: Option<wgpu::SurfaceConfiguration>,
    width: u32,
    height: u32,
    render_width: u32,
    vsync: bool,
    ao_mode: u32,
    shadows_enabled: bool,
    fog_enabled: bool,
    vat_mode: u32,        // 0=Ultra, 1=High, 2=Mid, 3=Low
    lod_mode: u32,        // 0=Ultra, 1=High, 2=Mid, 3=Low
    smooth_radius_m: f32, // close-range bicubic smoothing radius (f32::MAX = off)
    // fps counter
    fps_timer: std::time::Instant,
    frame_count: u32,
    fps: f64,
    // camera controls
    last_frame: std::time::Instant,
    cam_pos: [f32; 3],
    yaw: f32,
    pitch: f32,
    keys_held: std::collections::HashSet<winit::keyboard::KeyCode>,
    mouse_look: bool,
    immersive_mode: bool,
    speed_boost: bool,
    // hud
    hud_renderer: Option<HudRenderer>,
    hud_visible: bool,
    // sun animation — date/time driven
    sim_day: i32,   // 1–365
    sim_hour: f32,  // 0.0–24.0 solar time
    lat_rad: f32,   // tile centre latitude (radians)
    day_accum: f32, // fractional day accumulator for [ / ] keys
    shadow_tx: mpsc::SyncSender<(f32, f32)>,
    shadow_rx: mpsc::Receiver<ShadowMask>,
    shadow_computing: bool,
    last_shadow_az: f32,
    last_shadow_el: f32,
    // drift-based AO recompute
    ao_tx: mpsc::SyncSender<(f64, f64)>,
    ao_rx: mpsc::Receiver<Vec<u8>>,
    ao_computing: bool,
    ao_last_x: f64, // tile-local metres of last AO centre
    ao_last_y: f64,
    // detail-tier speed gate: close/fine tiers are suppressed while flying fast
    detail_allowed_since: Option<std::time::Instant>,
    // base heightmap (shared with shadow worker; replaced on tile slide)
    hm: Arc<Heightmap>,
    bev_base: Option<BevBaseState>,
    /// Resolved tier radii for the active VRAM class. Used for drift threshold
    /// recalibration after a base reload and for select_ifd() in single-file
    /// streaming mode. The OOM handler mutates this in place to disable tiers
    /// at runtime (`fine_radius_m = 0.0`, then `close_radius_m = 0.0`).
    tier_radii: TierRadii,
    /// Runtime kill switch for the close tier — separate from `tier_radii`
    /// because the worker thread already captured the old radius at spawn.
    /// True when an OOM degradation has disabled close-tier reloads; the worker
    /// stays parked on `recv()` because we stop sending it requests.
    close_tier_disabled: bool,
    /// True when the fine tier was disabled by the runtime OOM handler (NOT
    /// when the preset shipped without a fine tier — that case leaves the HUD
    /// banner silent). Drives the red "OOM prevented" warning in the HUD.
    fine_disabled_by_oom: bool,
    align_mode_viz: bool, // V key: show all 3 tiers as separate colored surfaces
    /// T key: drape the streamed orthophoto albedo over the terrain. Harmless
    /// when no ortho window is loaded — the shader skips draping while both
    /// ortho extents are 0.
    ortho_enabled: bool,
    /// When to try again after a frame that could not be shown (`None` = last one was).
    redraw_retry_at: Option<std::time::Instant>,
}

impl ApplicationHandler for Viewer {
    fn resumed(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        // Reuse a pre-built window (from launcher) if one was provided.
        let window: Arc<Window> = if let Some(w) = &self.window {
            // The launcher's event loop exit may have hidden the window on macOS.
            w.set_visible(true);
            w.focus_window();
            w.clone()
        } else {
            let w = Arc::new(
                event_loop
                    .create_window(
                        WindowAttributes::default()
                            .with_title("dem_renderer")
                            .with_inner_size(LogicalSize::new(self.width, self.height)),
                    )
                    .expect("error creating a window from event loop in resumed method call"),
            );
            self.window = Some(w.clone());
            w
        };

        // Sync dimensions with the actual window — the user may have resized the window
        // between pressing Start and the viewer initialising.  Do this before any GPU
        // allocations so the surface config, HUD, and scene buffer all use the right size.
        {
            let sz = window.inner_size();
            let actual_w = sz.width.max(1);
            let actual_h = sz.height.max(1);
            if actual_w != self.width || actual_h != self.height {
                self.width = actual_w;
                self.render_width = (actual_w + 63) & !63;
                self.height = actual_h;
                self.scene
                    .as_mut()
                    .unwrap()
                    .resize(self.render_width, actual_h);
            }
        }

        let scene: &GpuScene = self
            .scene
            .as_ref()
            .expect("no scene to get ctx for resumed method run");

        // Reuse the launcher's surface if one was handed over — reconfiguring in-place
        // avoids the drop+recreate that would cause a visible flash during the transition.
        let surface = if let Some(s) = self.pre_surface.take() {
            s
        } else {
            scene
                .get_gpu_ctx()
                .instance
                .create_surface(window.clone())
                .expect("error creating a surface from default Instance in resumed method")
        };
        self.surface = Some(surface);

        // surface configuration
        let ctx: &GpuContext = scene.get_gpu_ctx();
        let adapter: &wgpu::Adapter = &ctx.adapter;
        let caps = self
            .surface
            .as_ref()
            .expect("no surface to get capabilities")
            .get_capabilities(adapter);
        let format = caps
            .formats
            .iter()
            .find(|&&f| f == wgpu::TextureFormat::Bgra8Unorm)
            .copied()
            .unwrap_or(caps.formats[0]);

        // HUD — created with the correct (possibly resized) dimensions.
        let hud_renderer: HudRenderer = HudRenderer::new(
            &scene.get_gpu_ctx().device,
            &scene.get_gpu_ctx().queue,
            self.width,
            self.height,
            format,
        );
        self.hud_renderer = Some(hud_renderer);

        let mut present_mode: wgpu::PresentMode = wgpu::PresentMode::Immediate;
        if self.vsync {
            present_mode = wgpu::PresentMode::Fifo;
        } else if !caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
            present_mode = wgpu::PresentMode::Fifo;
            println!(
                "present mode in capabilities not fount: wgpu::PresentMode::Immediate; FALLBACK to wgpu::PresentMode::Fifo"
            )
        }

        let config: wgpu::SurfaceConfiguration = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: self.width,
            height: self.height,
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        let device: &wgpu::Device = &ctx.device;
        self.surface
            .as_ref()
            .expect("no surface to configure")
            .configure(device, &config);
        self.surface_config = Some(config);

        self.window
            .as_ref()
            .expect("no window for resumed method call")
            .request_redraw();
    }

    fn window_event(
        &mut self,
        event_loop: &winit::event_loop::ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: winit::event::WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                // OOM safety net: react before any new allocation can be requested
                // this frame, so the degradation lands before the next reload tries.
                self.poll_and_handle_oom();

                // // delta time for frame-rate-independent camera movement
                let dt = self.last_frame.elapsed().as_secs_f32();
                self.last_frame = std::time::Instant::now();

                // cam movements
                let cam_pos_before = self.cam_pos;
                let speed_boost_value = if self.speed_boost { 10.0 } else { 1.0 };
                let speed = 500.0_f32 * speed_boost_value; // meters per second

                // horizontal movement vectors from yaw only
                let forward_h = [self.yaw.sin(), -self.yaw.cos(), 0.0_f32];
                let right_h = [self.yaw.cos(), self.yaw.sin(), 0.0_f32];

                if self.keys_held.contains(&KeyCode::KeyW) {
                    self.cam_pos[0] += forward_h[0] * speed * dt;
                    self.cam_pos[1] += forward_h[1] * speed * dt;
                }
                if self.keys_held.contains(&KeyCode::KeyS) {
                    self.cam_pos[0] -= forward_h[0] * speed * dt;
                    self.cam_pos[1] -= forward_h[1] * speed * dt;
                }
                if self.keys_held.contains(&KeyCode::KeyA) {
                    self.cam_pos[0] -= right_h[0] * speed * dt;
                    self.cam_pos[1] -= right_h[1] * speed * dt;
                }
                if self.keys_held.contains(&KeyCode::KeyD) {
                    self.cam_pos[0] += right_h[0] * speed * dt;
                    self.cam_pos[1] += right_h[1] * speed * dt;
                }
                if self.keys_held.contains(&KeyCode::Space) {
                    self.cam_pos[2] += speed * dt;
                }
                if self.keys_held.contains(&KeyCode::AltLeft)
                    || self.keys_held.contains(&KeyCode::SuperLeft)
                {
                    self.cam_pos[2] -= speed * dt;
                }

                // Keep the camera inside the loaded heightmap so the shader's bounds-check
                // never fires on the first ray step (which would render a solid blue frame).
                let hm_max_x = self.hm.cols as f32 * self.hm.dx_meters as f32 - 1.0;
                let hm_max_y = self.hm.rows as f32 * self.hm.dy_meters as f32 - 1.0;
                self.cam_pos[0] = self.cam_pos[0].clamp(1.0, hm_max_x);
                self.cam_pos[1] = self.cam_pos[1].clamp(1.0, hm_max_y);

                // Speed gate for close/fine tier triggers.
                // At boost speed (5000 m/s) loading a 20 km close-tier window is pointless —
                // the camera leaves before compute finishes. Gate on speed so triggers only
                // fire when the camera has been slow (< 2500 m/s) for 400 ms continuously.
                // Normal speed is 500 m/s, so the threshold sits cleanly between the two.
                const DETAIL_SPEED_GATE: f32 = 2500.0; // m/s
                const DETAIL_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(400);
                let cam_moved = {
                    let dx = self.cam_pos[0] - cam_pos_before[0];
                    let dy = self.cam_pos[1] - cam_pos_before[1];
                    (dx * dx + dy * dy).sqrt()
                };
                let cam_speed_est = cam_moved / dt.max(0.001);
                let was_fast = self.detail_allowed_since.is_none();
                if cam_speed_est > DETAIL_SPEED_GATE {
                    self.detail_allowed_since = None;
                } else if self.detail_allowed_since.is_none() {
                    self.detail_allowed_since = Some(std::time::Instant::now());
                }
                let is_fast = self.detail_allowed_since.is_none();
                if is_fast && !was_fast {
                    println!("camera moving fast ({cam_speed_est:.0} m/s) — detail suppressed");
                } else if !is_fast && was_fast {
                    println!("camera slowed ({cam_speed_est:.0} m/s) — debouncing");
                }
                let detail_allowed = self
                    .detail_allowed_since
                    .map(|t| t.elapsed() >= DETAIL_DEBOUNCE)
                    .unwrap_or(false);

                // full forward vector with pitch for look_at
                let fwd = [
                    self.pitch.cos() * self.yaw.sin(),
                    -self.pitch.cos() * self.yaw.cos(),
                    self.pitch.sin(),
                ];
                let look_at = [
                    self.cam_pos[0] + fwd[0],
                    self.cam_pos[1] + fwd[1],
                    self.cam_pos[2] + fwd[2],
                ];

                // advance time (+/-) and day ([ / ])
                let time_speed = if self.speed_boost { 4.0_f32 } else { 0.4_f32 }; // hours/s
                let day_speed = if self.speed_boost { 60.0_f32 } else { 10.0_f32 }; // days/s
                if self.keys_held.contains(&KeyCode::Equal) {
                    self.sim_hour = (self.sim_hour + time_speed * dt).rem_euclid(24.0);
                }
                if self.keys_held.contains(&KeyCode::Minus) {
                    self.sim_hour = (self.sim_hour - time_speed * dt).rem_euclid(24.0);
                }
                if self.keys_held.contains(&KeyCode::BracketRight) {
                    self.day_accum += day_speed * dt;
                }
                if self.keys_held.contains(&KeyCode::BracketLeft) {
                    self.day_accum -= day_speed * dt;
                }
                if self.day_accum.abs() >= 1.0 {
                    let steps = self.day_accum.trunc() as i32;
                    self.sim_day = (self.sim_day + steps - 1).rem_euclid(365) + 1;
                    self.day_accum = self.day_accum.fract();
                }

                // derive sun direction before acquiring scene borrow
                let (azimuth, elevation) = sun_position(self.lat_rad, self.sim_day, self.sim_hour);
                let r = elevation.cos();
                let sun_dir = [r * azimuth.sin(), -r * azimuth.cos(), elevation.sin()];

                // pick up finished shadow mask if ready
                if let Ok(new_mask) = self.shadow_rx.try_recv() {
                    self.scene
                        .as_ref()
                        .expect("no scene for shadow update")
                        .update_shadow(&new_mask);
                    self.shadow_computing = false;
                }

                // recompute shadow only when sun moves more than 0.1° (≈ 2 min real time at 0.4h/s)
                let sun_moved = (azimuth - self.last_shadow_az).abs() > 0.00175
                    || (elevation - self.last_shadow_el).abs() > 0.00175;
                if !self.shadow_computing
                    && elevation > 0.0
                    && sun_moved
                    && self.shadow_tx.try_send((azimuth, elevation)).is_ok()
                {
                    self.shadow_computing = true;
                    self.last_shadow_az = azimuth;
                    self.last_shadow_el = elevation;
                }

                // drift-based AO recompute (5 km threshold in tile-local metres)
                if let Ok(new_ao) = self.ao_rx.try_recv() {
                    self.scene.as_ref().unwrap().update_ao(&new_ao);
                    self.ao_computing = false;
                }
                if !self.ao_computing {
                    let cam_x = self.cam_pos[0] as f64;
                    let cam_y = self.cam_pos[1] as f64;
                    // recompute AO when camera drifts far enough that the 20km radius
                    // no longer fully covers the new position with good data
                    if ((cam_x - self.ao_last_x).abs() > AO_DRIFT_THRESHOLD_M
                        || (cam_y - self.ao_last_y).abs() > AO_DRIFT_THRESHOLD_M)
                        && self.ao_tx.try_send((cam_x, cam_y)).is_ok()
                    {
                        self.ao_computing = true;
                        self.ao_last_x = cam_x;
                        self.ao_last_y = cam_y;
                        println!("AO recompute triggered at ({cam_x:.0}, {cam_y:.0})");
                    }
                }

                // BEV two-tier drift reload
                if let Some(ref mut bev_base) = self.bev_base {
                    // ── base tier ──
                    if let Some(data) = bev_base.base.try_recv() {
                        // re-project camera to new heightmap tile-local metres
                        let (lat, lon) = cam_wgs84(self.cam_pos, &self.hm);
                        if let Some((nx, ny)) = latlon_to_tile_metres(lat, lon, &data.hm) {
                            self.cam_pos[0] = nx;
                            self.cam_pos[1] = ny;
                        } else {
                            // Camera drifted past the new tile's extent while loading.
                            // Place at tile centre so the shader never fires an all-blue frame.
                            let (tile_w, tile_h) = if dem_io::crs::is_geographic(&data.hm.crs_proj4)
                            {
                                let dx_m = (data.hm.dx_deg
                                    * crate::consts::M_PER_DEG
                                    * data.hm.crs_origin_y.to_radians().cos())
                                    as f32;
                                let dy_m = (data.hm.dy_deg.abs() * crate::consts::M_PER_DEG) as f32;
                                (data.hm.cols as f32 * dx_m, data.hm.rows as f32 * dy_m)
                            } else {
                                (
                                    data.hm.cols as f32 * data.hm.dx_meters as f32,
                                    data.hm.rows as f32 * data.hm.dy_meters as f32,
                                )
                            };
                            println!(
                                "WARN: camera ({lat:.4}°, {lon:.4}°) outside new base tile — snapping to centre"
                            );
                            self.cam_pos[0] = (tile_w * 0.5).clamp(1.0, tile_w - 1.0);
                            self.cam_pos[1] = (tile_h * 0.5).clamp(1.0, tile_h - 1.0);
                        }
                        {
                            let scene = self.scene.as_mut().unwrap();
                            scene.update_heightmap(
                                &data.hm,
                                &data.gpu_hm_f16,
                                &data.gpu_hm_mips,
                                &data.gpu_normals_u32,
                                &data.gpu_ao_u8,
                            );
                            scene.update_shadow(&data.shadow);
                            // The fine-tier origins are offsets relative to the base heightmap origin.
                            // After a base reload the origin shifts, so the old offsets are wrong —
                            // hide both fine tiers (and both ortho windows, whose origins are
                            // base-relative too) until their workers deliver fresh windows.
                            scene.set_hm5m_inactive();
                            scene.set_hm1m_inactive();
                            scene.set_ortho_fine_inactive();
                            scene.set_ortho_close_inactive();
                        }
                        self.hm = data.hm;
                        // Recalibrate drift threshold to match the actual loaded window.
                        bev_base.base.update_threshold(base_drift_threshold_deg(
                            &self.hm,
                            self.tier_radii.base_drift_m,
                        ));
                        // close and fine tier offsets were relative to the old base origin — must reload
                        bev_base.close.invalidate();
                        if let Some(ref mut fine) = bev_base.fine {
                            fine.invalidate();
                        }
                        if let Some(ref mut cf) = bev_base.color_fine {
                            cf.invalidate();
                        }
                        if let Some(ref mut cc) = bev_base.color_close {
                            cc.invalidate();
                        }
                        // Respawn shadow worker with updated heightmap.
                        let (new_tx, new_worker_rx) = mpsc::sync_channel::<(f32, f32)>(1);
                        let (new_worker_tx, new_rx) = mpsc::channel::<ShadowMask>();
                        let old_tx = std::mem::replace(&mut self.shadow_tx, new_tx);
                        let _ = std::mem::replace(&mut self.shadow_rx, new_rx);
                        drop(old_tx);
                        self.shadow_computing = false;
                        let hm_w = Arc::clone(&self.hm);
                        std::thread::spawn(move || {
                            while let Ok((az, el)) = new_worker_rx.recv() {
                                let mask = terrain::compute_shadow_vector_par_with_azimuth(
                                    &hm_w, az, el, 200.0,
                                );
                                if new_worker_tx.send(mask).is_err() {
                                    break;
                                }
                            }
                        });
                        // Respawn AO worker with updated heightmap so AO data matches the new
                        // tile's dimensions and terrain layout.
                        let (new_ao_tx, new_ao_worker_rx) = mpsc::sync_channel::<(f64, f64)>(1);
                        let (new_ao_worker_tx, new_ao_rx) = mpsc::channel::<Vec<u8>>();
                        let old_ao_tx = std::mem::replace(&mut self.ao_tx, new_ao_tx);
                        let _ = std::mem::replace(&mut self.ao_rx, new_ao_rx);
                        drop(old_ao_tx);
                        self.ao_computing = false;
                        // Force an immediate AO recompute for the new tile centre.
                        self.ao_last_x = f64::MAX;
                        self.ao_last_y = f64::MAX;
                        let hm_ao = Arc::clone(&self.hm);
                        std::thread::spawn(move || {
                            while let Ok((cam_x, cam_y)) = new_ao_worker_rx.recv() {
                                let ao = compute_ao_cropped(&hm_ao, cam_x, cam_y);
                                if new_ao_worker_tx.send(render_gpu::pack_ao_u8(&ao)).is_err() {
                                    break;
                                }
                            }
                        });
                        println!(
                            "BEV base reloaded: {}×{} at {:.1}m/px",
                            self.hm.cols, self.hm.rows, self.hm.dx_meters
                        );
                    }
                    // Always check base drift even while a reload is in-flight.
                    {
                        let (lat, lon) = cam_wgs84(self.cam_pos, &self.hm);
                        if !bev_base.base.computing
                            && bev_base.base.needs_reload(lat, lon)
                            && bev_base.base.try_trigger(lat, lon)
                        {
                            println!("BEV base reload triggered at lat={lat:.4} lon={lon:.4}");
                        }
                    }

                    // ── 5 m close tier ──
                    if let Some(data) = bev_base.close.try_recv() {
                        // After an OOM-driven shutdown the worker may still
                        // deliver one in-flight reload — drop it on the floor
                        // instead of re-allocating the texture we just freed.
                        if self.close_tier_disabled {
                            eprintln!("[OOM] discarding in-flight close reload (tier disabled)");
                        } else {
                            let (origin_x, origin_y, extent_x, extent_y, rot_rad) =
                                cross_crs_world_origin_and_extent(&data.hm, &self.hm);
                            self.scene.as_mut().unwrap().upload_hm5m(
                                origin_x,
                                origin_y,
                                rot_rad,
                                extent_x,
                                extent_y,
                                &data.hm,
                                &data.gpu_normals_rg16,
                                &data.shadow,
                            );
                            println!(
                                "5m tier updated: {}×{} at {:.1}m/px",
                                data.hm.cols, data.hm.rows, data.hm.dx_meters
                            );
                        }
                    }
                    if detail_allowed && !bev_base.close.computing && !self.close_tier_disabled {
                        let (lat, lon) = cam_wgs84(self.cam_pos, &self.hm);
                        if bev_base.close.needs_reload(lat, lon)
                            && bev_base.close.try_trigger(lat, lon)
                        {
                            println!("5m reload triggered at lat={lat:.4} lon={lon:.4}");
                        }
                    }

                    // ── 1 m fine tier ──
                    if let Some(ref mut fine) = bev_base.fine {
                        if let Some(data) = fine.try_recv() {
                            let (origin_x, origin_y, extent_x, extent_y, rot_rad) =
                                cross_crs_world_origin_and_extent(&data.hm, &self.hm);
                            self.scene.as_mut().unwrap().upload_hm1m(
                                origin_x,
                                origin_y,
                                rot_rad,
                                extent_x,
                                extent_y,
                                &data.hm,
                                &data.gpu_normals_rg16,
                                &data.shadow,
                            );
                            println!(
                                "1m tier updated: {}×{} at {:.1}m/px",
                                data.hm.cols, data.hm.rows, data.hm.dx_meters
                            );
                        }
                        if detail_allowed && !fine.computing {
                            let (lat, lon) = cam_wgs84(self.cam_pos, &self.hm);
                            if fine.needs_reload(lat, lon) && fine.try_trigger(lat, lon) {
                                println!("1m reload triggered at lat={lat:.4} lon={lon:.4}");
                            }
                        }
                    }

                    // ── ortho albedo windows (fine + close) ──
                    // Same drift/trigger discipline as the height tiers; the
                    // upload is a texture write (+ reallocation only on size
                    // change), so the main-thread cost matches the other tiers.
                    if let Some(ref mut cf) = bev_base.color_fine {
                        if let Some(data) = cf.try_recv() {
                            let (ox, oy, ex, ey, rot) =
                                cross_crs_world_origin_and_extent(&data.window.georef, &self.hm);
                            self.scene.as_mut().unwrap().upload_ortho_fine(
                                ox,
                                oy,
                                rot,
                                ex,
                                ey,
                                data.window.georef.cols as u32,
                                data.window.georef.rows as u32,
                                &data.window.rgba,
                                &data.mips,
                            );
                            println!(
                                "ortho fine updated: {}×{} at {:.1}m/px",
                                data.window.georef.cols,
                                data.window.georef.rows,
                                data.window.georef.dx_meters
                            );
                        }
                        if detail_allowed && !cf.computing {
                            let (lat, lon) = cam_wgs84(self.cam_pos, &self.hm);
                            if cf.needs_reload(lat, lon) && cf.try_trigger(lat, lon) {
                                println!(
                                    "ortho fine reload triggered at lat={lat:.4} lon={lon:.4}"
                                );
                            }
                        }
                    }
                    if let Some(ref mut cc) = bev_base.color_close {
                        if let Some(data) = cc.try_recv() {
                            let (ox, oy, ex, ey, rot) =
                                cross_crs_world_origin_and_extent(&data.window.georef, &self.hm);
                            self.scene.as_mut().unwrap().upload_ortho_close(
                                ox,
                                oy,
                                rot,
                                ex,
                                ey,
                                data.window.georef.cols as u32,
                                data.window.georef.rows as u32,
                                &data.window.rgba,
                                &data.mips,
                            );
                            println!(
                                "ortho close updated: {}×{} at {:.1}m/px",
                                data.window.georef.cols,
                                data.window.georef.rows,
                                data.window.georef.dx_meters
                            );
                        }
                        if detail_allowed && !cc.computing {
                            let (lat, lon) = cam_wgs84(self.cam_pos, &self.hm);
                            if cc.needs_reload(lat, lon) && cc.try_trigger(lat, lon) {
                                println!(
                                    "ortho close reload triggered at lat={lat:.4} lon={lon:.4}"
                                );
                            }
                        }
                    }
                }

                let surface: &wgpu::Surface =
                    self.surface.as_ref().expect("no surface for window event");
                let surface_texture = match surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(t) => t,
                    wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
                    skipped => {
                        self.recover_from_skipped_frame(&skipped);
                        return;
                    }
                };
                let scene: &GpuScene = self.scene.as_ref().expect("no scene for window event");
                let ctx: &GpuContext = scene.get_gpu_ctx();

                let mut encoder =
                    ctx.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("blit_enc"),
                        });

                let vat_step_divisors = [20.0_f32, 10.0, 5.0, 3.0];
                let step_m = scene.get_dx_meters() / vat_step_divisors[self.vat_mode as usize];
                scene.dispatch_frame(
                    &mut encoder,
                    self.cam_pos,
                    look_at,
                    70.0,
                    self.width as f32 / self.height as f32,
                    sun_dir,
                    step_m,
                    200_000.0,
                    self.ao_mode,
                    self.shadows_enabled as u32,
                    self.fog_enabled as u32,
                    self.vat_mode,
                    self.lod_mode,
                    self.smooth_radius_m,
                    self.align_mode_viz as u32,
                    self.ortho_enabled as u32,
                );
                let output_buf: &wgpu::Buffer = scene.get_output_buffer();

                encoder.copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer: output_buf,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(self.render_width * 4), // 4 bytes per RGBA pixel
                            rows_per_image: None,
                        },
                    },
                    surface_texture.texture.as_image_copy(),
                    wgpu::Extent3d {
                        width: self.width,
                        height: self.height,
                        depth_or_array_layers: 1,
                    },
                );

                // HUD
                if self.hud_visible {
                    let surface_view = surface_texture
                        .texture
                        .create_view(&wgpu::TextureViewDescriptor::default());
                    let hud = self.hud_renderer.as_mut().expect("no hud renderer");
                    hud.set_oom_state(self.fine_disabled_by_oom, self.close_tier_disabled);
                    hud.draw(
                        &scene.get_gpu_ctx().queue,
                        &scene.get_gpu_ctx().device,
                        &mut encoder,
                        &surface_view,
                        self.fps as f32,
                        1000.0,
                        self.sim_day,
                        self.sim_hour,
                        self.ao_mode,
                        self.shadows_enabled,
                        self.fog_enabled,
                        self.vat_mode,
                        self.lod_mode,
                        self.smooth_radius_m,
                    );
                }

                ctx.queue.submit([encoder.finish()]);
                surface_texture.present();

                // fps counter
                self.frame_count += 1;
                let elapsed = self.fps_timer.elapsed().as_secs_f64();
                if elapsed >= 1.0 {
                    self.fps = self.frame_count as f64 / elapsed;
                    self.fps_timer = std::time::Instant::now();
                    self.frame_count = 0;
                    self.window.as_ref().unwrap().set_title(&format!(
                        "dem_renderer  {:.0} fps  {:.1} ms",
                        self.fps,
                        1000.0 / self.fps
                    ));
                }

                self.window
                    .as_ref()
                    .expect("no window for window event")
                    .request_redraw();
            }
            WindowEvent::KeyboardInput {
                device_id: _,
                event,
                is_synthetic: _,
            } => {
                if let winit::keyboard::PhysicalKey::Code(kc) = event.physical_key {
                    if kc == KeyCode::KeyQ && event.state == winit::event::ElementState::Pressed {
                        if !self.immersive_mode {
                            self.immersive_mode = true;
                            let _ = self
                                .window
                                .as_ref()
                                .unwrap()
                                .set_cursor_grab(winit::window::CursorGrabMode::Locked);
                            self.window.as_ref().unwrap().set_cursor_visible(false);
                        } else {
                            self.immersive_mode = false;
                            let _ = self
                                .window
                                .as_ref()
                                .unwrap()
                                .set_cursor_grab(winit::window::CursorGrabMode::None);
                            self.window.as_ref().unwrap().set_cursor_visible(true);
                        }

                        return;
                    }
                    if kc == KeyCode::KeyE && event.state == winit::event::ElementState::Pressed {
                        self.hud_visible = !self.hud_visible;
                        return;
                    }
                    if kc == KeyCode::Slash && event.state == winit::event::ElementState::Pressed {
                        self.ao_mode = (self.ao_mode + 1).rem_euclid(6);
                        return;
                    }
                    if kc == KeyCode::Period && event.state == winit::event::ElementState::Pressed {
                        self.shadows_enabled = !self.shadows_enabled;
                        return;
                    }
                    if kc == KeyCode::Comma && event.state == winit::event::ElementState::Pressed {
                        self.fog_enabled = !self.fog_enabled;
                        return;
                    }
                    if kc == KeyCode::Semicolon
                        && event.state == winit::event::ElementState::Pressed
                    {
                        self.vat_mode = (self.vat_mode + 1).rem_euclid(4);
                        return;
                    }
                    if kc == KeyCode::Quote && event.state == winit::event::ElementState::Pressed {
                        self.lod_mode = (self.lod_mode + 1).rem_euclid(4);
                        return;
                    }
                    if kc == KeyCode::KeyV && event.state == winit::event::ElementState::Pressed {
                        self.align_mode_viz = !self.align_mode_viz;
                        return;
                    }
                    if kc == KeyCode::KeyB && event.state == winit::event::ElementState::Pressed {
                        // 0.0 = off (dist < 0 never true), other values = active radius
                        let presets = [0.0_f32, 500.0, 1000.0, 2000.0, 5000.0];
                        let cur = presets
                            .iter()
                            .position(|&r| r >= self.smooth_radius_m)
                            .unwrap_or(0);
                        self.smooth_radius_m = presets[(cur + 1) % presets.len()];
                        return;
                    }
                    // Toggle the streamed orthophoto albedo drape. The shader
                    // falls back to the procedural elevation ramp when off.
                    if kc == KeyCode::KeyT && event.state == winit::event::ElementState::Pressed {
                        self.ortho_enabled = !self.ortho_enabled;
                        eprintln!(
                            "ortho albedo: {}",
                            if self.ortho_enabled { "on" } else { "off" }
                        );
                        return;
                    }
                    // Debug: force close + fine tier reloads on the next frame.
                    // Used to repro tier-swap memory peaks without flying.
                    if kc == KeyCode::KeyR && event.state == winit::event::ElementState::Pressed {
                        if let Some(ref mut bev_base) = self.bev_base {
                            bev_base.close.invalidate();
                            if let Some(ref mut fine) = bev_base.fine {
                                fine.invalidate();
                            }
                            if let Some(ref mut cf) = bev_base.color_fine {
                                cf.invalidate();
                            }
                            if let Some(ref mut cc) = bev_base.color_close {
                                cc.invalidate();
                            }
                            eprintln!("[vram] debug: close + fine + ortho tiers invalidated (R)");
                        }
                        return;
                    }
                    // Debug: simulate a wgpu OOM event. Used to test the
                    // degradation path on machines that don't actually OOM
                    // (M4 Max, high-VRAM cards). Each press steps down one
                    // tier (fine → close → no-op).
                    if kc == KeyCode::KeyO && event.state == winit::event::ElementState::Pressed {
                        render_gpu::signal_oom_for_testing();
                        eprintln!("[vram] debug: simulated OOM (O)");
                        return;
                    }
                    if kc == KeyCode::ShiftLeft {
                        match event.state {
                            winit::event::ElementState::Pressed => {
                                self.speed_boost = true;
                            }
                            winit::event::ElementState::Released => {
                                self.speed_boost = false;
                            }
                        }
                        return;
                    }

                    match event.state {
                        winit::event::ElementState::Pressed => self.keys_held.insert(kc),
                        winit::event::ElementState::Released => self.keys_held.remove(&kc),
                    };
                }
            }
            WindowEvent::MouseInput { state, button, .. }
                if button == winit::event::MouseButton::Left && !self.immersive_mode =>
            {
                match state {
                    winit::event::ElementState::Pressed => {
                        self.mouse_look = true;
                        let _ = self
                            .window
                            .as_ref()
                            .unwrap()
                            .set_cursor_grab(winit::window::CursorGrabMode::Locked);
                        self.window.as_ref().unwrap().set_cursor_visible(false);
                    }
                    winit::event::ElementState::Released => {
                        self.mouse_look = false;
                        let _ = self
                            .window
                            .as_ref()
                            .unwrap()
                            .set_cursor_grab(winit::window::CursorGrabMode::None);
                        self.window.as_ref().unwrap().set_cursor_visible(true);
                    }
                }
            }
            WindowEvent::Resized(new_size) => {
                // 1. guard against zero-size (happens on minimize on some platforms)
                if new_size.width == 0 || new_size.height == 0 {
                    return;
                }

                // 2. update stored dimensions
                self.width = new_size.width;
                self.render_width = (new_size.width + 63) & !63;
                self.height = new_size.height;

                // 3. reconfigure the surface
                if let (Some(surface), Some(cfg), Some(scene)) =
                    (&self.surface, &mut self.surface_config, &mut self.scene)
                {
                    cfg.width = new_size.width;
                    cfg.height = new_size.height;
                    surface.configure(&scene.get_gpu_ctx().device, cfg);

                    // 4. reallocate output buffer in GpuScene
                    // surface.configure keeps using self.width (actual)
                    scene.resize(self.render_width, self.height);
                }

                // update hint hud
                self.hud_renderer
                    .as_mut()
                    .expect("no hud renderer")
                    .update_size(
                        &self
                            .scene
                            .as_ref()
                            .expect("no scene for hud resize")
                            .get_gpu_ctx()
                            .queue,
                        new_size.width,
                        new_size.height,
                    );
            }
            _ => {}
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &winit::event_loop::ActiveEventLoop,
        _device_id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if let winit::event::DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            if !self.mouse_look && !self.immersive_mode {
                return;
            }
            let sensitivity = 0.001_f32;
            let mut direction_inversion: f32 = 1.0;
            if !self.immersive_mode {
                direction_inversion = -1.0;
            }
            self.yaw += dx as f32 * sensitivity * direction_inversion;
            self.pitch -= dy as f32 * sensitivity * direction_inversion;
            self.pitch = self.pitch.clamp(-1.57, 1.57);
        }
    }

    fn about_to_wait(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        let Some(retry_at) = self.redraw_retry_at else {
            return;
        };
        if std::time::Instant::now() < retry_at {
            event_loop.set_control_flow(ControlFlow::WaitUntil(retry_at));
            return;
        }
        self.redraw_retry_at = None;
        event_loop.set_control_flow(ControlFlow::Wait);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }
}

/// Convert tile-local camera position (metres from top-left) to WGS84 (lat, lon).
fn cam_wgs84(cam_pos: [f32; 3], hm: &Heightmap) -> (f64, f64) {
    if dem_io::crs::is_geographic(&hm.crs_proj4) {
        // dx_meters is unreliable for geographic tiles: extract_window stores deg/px there,
        // while parse_geotiff and stitch_windows_geographic store actual m/px.
        // Always derive m/px from dx_deg (reliably deg/px in all code paths).
        let dx_m = hm.dx_deg * crate::consts::M_PER_DEG * hm.crs_origin_y.to_radians().cos();
        let dy_m = hm.dy_deg.abs() * crate::consts::M_PER_DEG;
        let px = cam_pos[0] as f64 / dx_m;
        let py = cam_pos[1] as f64 / dy_m;
        let lon = hm.crs_origin_x + px * hm.dx_deg;
        let lat = hm.crs_origin_y - py * hm.dy_deg.abs();
        (lat, lon)
    } else {
        let e = hm.crs_origin_x + cam_pos[0] as f64;
        let n = hm.crs_origin_y - cam_pos[1] as f64;
        dem_io::crs::to_wgs84(e, n, &hm.crs_proj4).unwrap_or((0.0, 0.0))
    }
}

impl Viewer {
    /// Repair the surface if needed and schedule another attempt. Each frame requests the
    /// next one at its end, so a frame that bails out early has to do it here — otherwise
    /// the viewer stays frozen after its window was covered or minimised.
    fn recover_from_skipped_frame(&mut self, status: &wgpu::CurrentSurfaceTexture) {
        self.redraw_retry_at = Some(std::time::Instant::now() + SKIPPED_FRAME_RETRY);

        let (Some(window), Some(scene), Some(config)) =
            (&self.window, &self.scene, &self.surface_config)
        else {
            return;
        };
        // A minimised window has no area on some platforms; there is nothing to configure.
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }

        let ctx = scene.get_gpu_ctx();
        match status {
            wgpu::CurrentSurfaceTexture::Outdated => {}
            wgpu::CurrentSurfaceTexture::Lost => {
                match ctx.instance.create_surface(window.clone()) {
                    Ok(surface) => self.surface = Some(surface),
                    Err(e) => {
                        eprintln!("[surface] could not recreate the lost surface: {e}");
                        return;
                    }
                }
            }
            // Timeout or occluded: the surface is fine, only this frame was not.
            _ => return,
        }
        if let Some(surface) = &self.surface {
            surface.configure(&ctx.device, config);
        }
    }

    /// Poll the global OOM flag set by `device.on_uncaptured_error` and degrade
    /// the active tier set instead of letting the next allocation panic.
    ///
    /// Step-down order:
    ///  0. Ortho albedo windows — cosmetic only, cheapest quality loss; both
    ///     textures reclaimed via `set_ortho_*_inactive`.
    ///  1. Fine tier — disabled, GPU memory reclaimed via `set_hm1m_inactive`.
    ///  2. Close tier — disabled, GPU memory reclaimed via `set_hm5m_inactive`.
    ///  3. If all already disabled and we still OOM, give up — the base tier
    ///     itself isn't safe to drop, so we let wgpu's default behaviour panic.
    fn poll_and_handle_oom(&mut self) {
        if !render_gpu::OOM_OBSERVED.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        render_gpu::clear_oom_flag();
        let count = render_gpu::OOM_COUNT.load(std::sync::atomic::Ordering::Relaxed);

        let Some(scene) = self.scene.as_mut() else {
            return;
        };

        // Step 0: drop both ortho albedo windows — terrain geometry is intact,
        // the shader falls back to the procedural ramp.
        if let Some(ref mut bev_base) = self.bev_base
            && (bev_base.color_fine.is_some() || bev_base.color_close.is_some())
        {
            eprintln!("[OOM #{count}] disabling ortho albedo windows — freeing both RGBA textures");
            scene.set_ortho_fine_inactive();
            scene.set_ortho_close_inactive();
            bev_base.color_fine = None;
            bev_base.color_close = None;
            return;
        }

        // Step 1: kill fine tier if it's still alive.
        if let Some(ref mut bev_base) = self.bev_base
            && bev_base.fine.is_some()
        {
            eprintln!(
                "[OOM #{count}] disabling fine tier — freeing ~hm1m_tex + normal + shadow memory"
            );
            scene.set_hm1m_inactive();
            bev_base.fine = None;
            self.tier_radii.fine_radius_m = 0.0;
            self.tier_radii.fine_drift_m = 0.0;
            self.fine_disabled_by_oom = true;
            return;
        }

        // Step 2: kill close tier.
        if !self.close_tier_disabled {
            eprintln!(
                "[OOM #{count}] disabling close tier — freeing ~hm5m_tex + normal + shadow memory"
            );
            scene.set_hm5m_inactive();
            self.close_tier_disabled = true;
            self.tier_radii.close_radius_m = 0.0;
            self.tier_radii.close_drift_m = 0.0;
            return;
        }

        // Step 3: both detail tiers gone and the base tier won't fit. There's
        // no graceful path from here — keep running on whatever's currently
        // bound and let the user see the warning.
        eprintln!("[OOM #{count}] all detail tiers already disabled — base tier is the floor");
    }

    /// Build a fully wired `Viewer` from a pre-loaded scene (used by the combined
    /// `App` handler in main.rs).  Surface configuration and HUD setup happen later
    /// inside `resumed()`, which the combined handler calls immediately after this.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_launcher(
        prepared: PreparedScene,
        window: Arc<Window>,
        surface: wgpu::Surface<'static>,
        tile_path: &Path,
        demo_view: Option<&crate::launcher::config::DemoViewConfig>,
        vsync: bool,
        shadows_enabled: bool,
        fog_enabled: bool,
        vat_mode: u32,
        lod_mode: u32,
        ao_mode: u32,
        vram_budget: crate::launcher::config::VramBudget,
    ) -> Self {
        // Named camera position: Hintertux glacier tongue, WGS84.
        // Converted to tile-local metres at runtime — works for any tile that contains this point.
        const CAM_LAT: f64 = 47.076211; // 47°04'34.36"N
        const CAM_LON: f64 = 11.687592; // 11°41'15.33"E
        const CAM_ELEV: f32 = 3258.0;

        let PreparedScene {
            mut scene,
            hm,
            lat_rad,
            width,
            height,
            cache_path: prepared_cache_path,
        } = prepared;
        let dx: f32 = scene.get_dx_meters();
        let dy: f32 = scene.get_dy_meters();

        // Resolve tier radii from the user-chosen budget. The adapter-derived
        // `vram_class` is logged for context but never overrides the choice —
        // the user always picks (default `Mid`).
        let chosen_class = vram_budget.to_class();
        let tier_radii = tier_radii(chosen_class);
        eprintln!(
            "[tier] vram_budget={vram_budget:?} (adapter detected={:?}); \
             radii: base {:.0} km / drift {:.0} km, close {:.0} km / drift {:.0} km, fine {:.1} km / drift {:.1} km",
            scene.get_gpu_ctx().vram_class,
            tier_radii.base_radius_m / 1000.0,
            tier_radii.base_drift_m / 1000.0,
            tier_radii.close_radius_m / 1000.0,
            tier_radii.close_drift_m / 1000.0,
            tier_radii.fine_radius_m / 1000.0,
            tier_radii.fine_drift_m / 1000.0,
        );

        let init_cam_pos = latlon_to_tile_metres(CAM_LAT, CAM_LON, &hm)
            .map(|(x, y)| [x, y, CAM_ELEV])
            .unwrap_or_else(|| {
                let cx = hm.cols as f32 * dx * 0.5;
                let cy = hm.rows as f32 * dy * 0.5;
                let center_i = (hm.rows / 2) * hm.cols + hm.cols / 2;
                let elev = hm
                    .data
                    .get(center_i)
                    .copied()
                    .filter(|&v| v > -1000.0)
                    .unwrap_or(1000.0);
                [cx, cy, elev + 2000.0]
            });
        let init_yaw = (19627.0_f32).atan2(1718.0_f32);
        let init_pitch = (-3472.0_f32).atan2(19702.0_f32);

        // shadow worker
        let (shadow_tx, worker_rx) = mpsc::sync_channel::<(f32, f32)>(1);
        let (worker_tx, shadow_rx) = mpsc::channel::<ShadowMask>();
        {
            let hm_w = Arc::clone(&hm);
            std::thread::spawn(move || {
                while let Ok((az, el)) = worker_rx.recv() {
                    let mask =
                        terrain::compute_shadow_vector_par_with_azimuth(&hm_w, az, el, 200.0);
                    if worker_tx.send(mask).is_err() {
                        break;
                    }
                }
            });
        }

        // AO worker
        let (ao_tx, ao_worker_rx) = mpsc::sync_channel::<(f64, f64)>(1);
        let (ao_worker_tx, ao_rx) = mpsc::channel::<Vec<u8>>();
        {
            let hm_ao = Arc::clone(&hm);
            std::thread::spawn(move || {
                while let Ok((cam_x, cam_y)) = ao_worker_rx.recv() {
                    let ao = compute_ao_cropped(&hm_ao, cam_x, cam_y);
                    if ao_worker_tx.send(render_gpu::pack_ao_u8(&ao)).is_err() {
                        break;
                    }
                }
            });
        }

        // Mode-specific state setup
        let bev_base: Option<BevBaseState>;

        let is_projected = !dem_io::crs::is_geographic(&hm.crs_proj4);

        if let Some(dv) = demo_view {
            // Demo mode: config-driven three-tier streaming over a geographic Copernicus base.
            let fine_index = Arc::new(tile_index::build_tile_index(&dv.fine_tile_paths));
            let close_index = Arc::new(tile_index::build_tile_index(&dv.close_tile_paths));
            let base_index = Arc::new(tile_index::build_tile_index(&dv.base_tile_paths));
            let surface_index = Arc::new(tile_index::build_tile_index(&dv.surface_tile_paths));
            if !surface_index.is_empty() {
                println!(
                    "DSM surface overlay active ({} tile(s))",
                    surface_index.len()
                );
            }
            let ortho_index = Arc::new(tile_index::build_tile_index(&dv.ortho_tile_paths));
            let lc_index = Arc::new(tile_index::build_tile_index(&dv.landcover_tile_paths));
            if !ortho_index.is_empty() {
                println!(
                    "ortho albedo streaming active ({} mosaic(s), {} land-cover)",
                    ortho_index.len(),
                    lc_index.len()
                );
            }
            let (cam_lat_d, cam_lon_d) = (dv.camera_lat, dv.camera_lon);
            bev_base = Some(BevBaseState::new(
                fine_index,
                close_index,
                base_index,
                surface_index,
                ortho_index,
                lc_index,
                cam_lat_d,
                cam_lon_d,
                lat_rad,
                tier_radii,
                ortho_radii(chosen_class),
                &hm,
                &mut scene,
            ));
        } else if is_projected {
            // Projected-CRS COG: multi-tier streaming.
            // The overview cache was built (if needed) during prepare_scene_with_ctx;
            // pick it up from PreparedScene so we don't re-open the source tile here.
            let orig_scales = dem_io::ifd_scales(tile_path)
                .unwrap_or_else(|_| vec![dem_io::geotiff_pixel_scale(tile_path)]);

            let cache_path = prepared_cache_path;

            let tier_path: &Path = cache_path.as_deref().unwrap_or(tile_path);
            let tier_scales = if cache_path.is_some() {
                dem_io::ifd_scales(tier_path).unwrap_or_else(|_| orig_scales.clone())
            } else {
                orig_scales.clone()
            };

            // Close tier uses the cache only when the cache contains a sub-5m-equivalent
            // IFD (i.e. the source was sub-5m and we built both close+base levels).
            // For 5–20m sources the cache has only a single coarse base IFD; close
            // continues to use the original file at its native resolution.
            let use_cache_for_close = cache_path.is_some() && orig_scales[0] < 5.0;
            let close_path: &Path = if use_cache_for_close {
                tier_path
            } else {
                tile_path
            };
            let close_scales: Vec<f64> = if use_cache_for_close {
                tier_scales.clone()
            } else {
                orig_scales.clone()
            };

            // Close tier: pixel scale ≥ 5 m/px AND window fits in GPU_SAFE_PX
            let close_ifd = tiers::select_ifd(
                &close_scales,
                5.0,
                tier_radii.close_radius_m,
                GPU_SAFE_PX as u32,
            );
            // Base tier: pixel scale ≥ 30 m/px AND window fits in GPU_SAFE_PX
            let base_ifd = tiers::select_ifd(
                &tier_scales,
                30.0,
                tier_radii.base_radius_m,
                GPU_SAFE_PX as u32,
            );
            // Fine tier: always uses the original file at IFD-0 when source is sub-5m.
            let fine_ifd = if orig_scales[0] < 5.0 {
                Some(0usize)
            } else {
                None
            };

            let base_src = if cache_path.is_some() {
                "cache"
            } else {
                "orig"
            };
            let close_src = if use_cache_for_close { "cache" } else { "orig" };
            let fine_str = match fine_ifd {
                Some(ifd) => format!(
                    "orig[{ifd}] ({:.1}m)",
                    orig_scales.get(ifd).copied().unwrap_or(0.0)
                ),
                None => "none".to_string(),
            };
            println!(
                "streaming IFDs: base={base_src}[{base_ifd}] ({:.1}m), close={close_src}[{close_ifd}] ({:.1}m), fine={fine_str}",
                tier_scales.get(base_ifd).copied().unwrap_or(0.0),
                close_scales.get(close_ifd).copied().unwrap_or(0.0),
            );

            let mut base_vec = tile_index::build_tile_index(&[tier_path.to_path_buf()]);
            if let Some(e) = base_vec.get_mut(0) {
                e.ifd = base_ifd;
            }
            let base_index = Arc::new(base_vec);

            let mut close_vec = tile_index::build_tile_index(&[close_path.to_path_buf()]);
            if let Some(e) = close_vec.get_mut(0) {
                e.ifd = close_ifd;
            }
            let close_index = Arc::new(close_vec);

            // When the VRAM preset disables the fine tier (Low), don't index any 1m
            // source either — BevBaseState::new short-circuits on an empty fine_index.
            let fine_index = if tier_radii.fine_radius_m > 0.0 {
                if let Some(fi) = fine_ifd {
                    let mut fine_vec = tile_index::build_tile_index(&[tile_path.to_path_buf()]);
                    if let Some(e) = fine_vec.get_mut(0) {
                        e.ifd = fi;
                    }
                    Arc::new(fine_vec)
                } else {
                    Arc::new(vec![])
                }
            } else {
                Arc::new(vec![])
            };

            bev_base = Some(BevBaseState::new(
                fine_index,
                close_index,
                base_index,
                Arc::new(vec![]), // single-file mode has no DSM surface overlay
                Arc::new(vec![]), // …and no ortho albedo mosaics
                Arc::new(vec![]),
                CAM_LAT,
                CAM_LON,
                lat_rad,
                tier_radii,
                ortho_radii(chosen_class),
                &hm,
                &mut scene,
            ));
        } else {
            // Geographic single tile — static, no sliding
            bev_base = None;
        }

        Viewer {
            scene: Some(scene),
            window: Some(window),
            pre_surface: Some(surface),
            surface: None,
            surface_config: None,
            width,
            height,
            render_width: width,
            vsync,
            ao_mode,
            shadows_enabled,
            fog_enabled,
            vat_mode,
            lod_mode,
            smooth_radius_m: 2000.0,
            fps_timer: std::time::Instant::now(),
            frame_count: 0,
            fps: 0.0,
            last_frame: std::time::Instant::now(),
            cam_pos: init_cam_pos,
            yaw: init_yaw,
            pitch: init_pitch,
            keys_held: std::collections::HashSet::new(),
            mouse_look: false,
            immersive_mode: false,
            speed_boost: false,
            hud_renderer: None,
            hud_visible: true,
            sim_day: INIT_SIM_DAY,
            sim_hour: INIT_SIM_HOUR,
            lat_rad,
            day_accum: 0.0,
            shadow_tx,
            shadow_rx,
            shadow_computing: false,
            last_shadow_az: 0.0,
            last_shadow_el: -1.0,
            ao_tx,
            ao_rx,
            ao_computing: false,
            ao_last_x: init_cam_pos[0] as f64,
            ao_last_y: init_cam_pos[1] as f64,
            detail_allowed_since: Some(std::time::Instant::now()),
            hm,
            bev_base,
            tier_radii,
            close_tier_disabled: false,
            fine_disabled_by_oom: false,
            align_mode_viz: false,
            ortho_enabled: true,
            redraw_retry_at: None,
        }
    }
}
