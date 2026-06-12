mod background;
pub mod config;
mod downloader;
mod renderer;
mod screens;
mod style;
mod widgets;

pub use config::{LauncherOutcome, LauncherSettings, SelectedView};

use crate::consts::{DEFAULT_CAM_LAT, DEFAULT_CAM_LON, DEFAULT_TILE_5M_PATH, WINDOW_H, WINDOW_W};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use downloader::DownloadProgress;
use screens::download_card::{self, DownloadCardEvent};

use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::WindowEvent,
    event_loop::ActiveEventLoop,
    keyboard::{KeyCode, PhysicalKey},
    window::{Window, WindowAttributes},
};

use background::{
    draw_background, draw_corner_marks, draw_gradient_shade, draw_metadata_labels, draw_vignette,
};
use renderer::EguiRenderer;
use screens::{
    loading,
    main_menu::{self, MainMenuAnim},
    select_dem::{self, SelectDemAnim},
};
use widgets::{brand_block, breadcrumb, hairline_rule, menu_row, status_footer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Main,
    SelectDem,
    Settings,
    Loading,
}

struct LoadProgress {
    frac: f32,
    label: String,
    /// Set in the last message: the scene, or why it could not be loaded.
    outcome: Option<Result<crate::viewer::PreparedScene, String>>,
}

/// The text of a caught panic, for the loading screen.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    let text = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown error".to_string());
    format!("Loading stopped unexpectedly.\n{text}")
}

pub struct LauncherApp {
    // Window / egui (initialised in resumed())
    window: Option<Arc<Window>>,
    egui: Option<EguiRenderer>,
    // Kept alive so device can be cloned for the background loading thread.
    gpu_ctx: Option<render_gpu::GpuContext>,

    // Navigation
    screen: Screen,
    modal_open: bool,

    // Per-screen animation state
    main_anim: MainMenuAnim,
    select_anim: SelectDemAnim,

    // Settings
    settings: LauncherSettings,

    // Loading phase
    load_rx: Option<mpsc::Receiver<LoadProgress>>,
    load_progress: f32,
    load_status: String,
    /// Why the last load failed; shown on the loading screen until the user goes back.
    load_error: Option<String>,

    // Download phase
    dl_rx: Option<mpsc::Receiver<DownloadProgress>>,
    dl_cancel: Option<Arc<AtomicBool>>,
    dl_progress: Option<DownloadProgress>,

    // Final outcome — set when user confirms start or exit
    pub outcome: Option<LauncherOutcome>,
}

impl LauncherApp {
    pub fn new() -> Self {
        LauncherApp {
            window: None,
            egui: None,
            gpu_ctx: None,
            screen: Screen::Main,
            modal_open: false,
            main_anim: MainMenuAnim::default(),
            select_anim: SelectDemAnim::default(),
            settings: LauncherSettings::load(),
            load_rx: None,
            load_progress: 0.0,
            load_status: String::from("Preparing…"),
            load_error: None,
            dl_rx: None,
            dl_cancel: None,
            dl_progress: None,
            outcome: None,
        }
    }

    fn handle_main_event(&mut self, event: main_menu::MainMenuEvent, el: &ActiveEventLoop) {
        use main_menu::MainMenuEvent::*;
        match event {
            SelectDem => self.screen = Screen::SelectDem,
            Settings => self.screen = Screen::Settings,
            Start => {
                self.settings.save();
                self.begin_loading(el);
            }
            Exit => {
                self.settings.save();
                self.outcome = Some(LauncherOutcome::Exit);
                el.exit();
            }
        }
    }

    fn handle_select_event(&mut self, event: select_dem::SelectDemEvent, _el: &ActiveEventLoop) {
        use select_dem::SelectDemEvent::*;
        match event {
            ChooseFiles => {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("DEM tiles", &["tif"])
                    .pick_file()
                {
                    self.settings.tile_5m_path = path;
                    self.settings.selected_view = SelectedView::CustomFile;
                    self.settings.save();
                }
            }
            Reset => {
                self.settings.tile_5m_path = std::path::PathBuf::from(DEFAULT_TILE_5M_PATH);
                self.settings.selected_view = SelectedView::None;
                self.settings.save();
            }
            DemoView => {
                self.settings.tile_5m_path = std::path::PathBuf::from(DEFAULT_TILE_5M_PATH);
                self.settings.selected_view = SelectedView::DemoView;
                self.settings.save();
                self.begin_download();
            }
        }
    }

    fn begin_download(&mut self) {
        // Stop a download that is still running: two workers must not write to the
        // same files.
        if let Some(cancel) = &self.dl_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        let (rx, cancel) = downloader::begin_download(self.settings.tiles_dir.clone());
        self.dl_rx = Some(rx);
        self.dl_cancel = Some(cancel);
        self.dl_progress = None;
    }

    fn poll_download(&mut self) {
        let Some(rx) = &self.dl_rx else { return };
        let mut latest = None;
        while let Ok(msg) = rx.try_recv() {
            latest = Some(msg);
        }
        if let Some(msg) = latest {
            let done = msg.is_complete || msg.error.is_some();
            self.dl_progress = Some(msg);
            if done {
                self.dl_rx = None;
            }
        }
    }

    fn begin_loading(&mut self, _el: &ActiveEventLoop) {
        self.screen = Screen::Loading;
        self.load_progress = 0.0;
        self.load_status = "Reading terrain data…".to_string();
        self.load_error = None;

        let (tx, rx) = mpsc::channel::<LoadProgress>();
        self.load_rx = Some(rx);

        let ctx = self
            .gpu_ctx
            .as_ref()
            .expect("gpu_ctx must be initialised before begin_loading")
            .clone();

        let is_demo = self.settings.selected_view == SelectedView::DemoView;
        let demo_cfg = {
            let mut cfg = self.settings.demo_view.clone();
            let td = &self.settings.tiles_dir;
            let resolve = |paths: Vec<std::path::PathBuf>| -> Vec<std::path::PathBuf> {
                paths
                    .into_iter()
                    .map(|p| if p.is_absolute() { p } else { td.join(&p) })
                    .collect()
            };
            cfg.fine_tile_paths = resolve(cfg.fine_tile_paths);
            cfg.close_tile_paths = resolve(cfg.close_tile_paths);
            cfg.base_tile_paths = resolve(cfg.base_tile_paths);
            cfg.surface_tile_paths = resolve(cfg.surface_tile_paths);
            cfg.ortho_tile_paths = resolve(cfg.ortho_tile_paths);
            cfg.landcover_tile_paths = resolve(cfg.landcover_tile_paths);
            cfg
        };
        // Write resolved absolute paths back into settings so LauncherOutcome::Start
        // carries them into the viewer's streaming workers (main.rs passes
        // settings.demo_view directly to Viewer::from_launcher).
        if is_demo {
            self.settings.demo_view = demo_cfg.clone();
        }
        let tile_path = self.settings.tile_5m_path.clone();
        let vram_budget = self.settings.vram_budget;

        std::thread::spawn(move || {
            let report = |frac: f32, label: &str| {
                let _ = tx.send(LoadProgress {
                    frac,
                    label: label.to_string(),
                    outcome: None,
                });
            };
            // A panic would end this thread without a word and leave the loading screen
            // waiting forever, so turn it into an error message as well.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if is_demo {
                    crate::viewer::scene_init::prepare_demo_scene_with_ctx(
                        ctx, &demo_cfg, WINDOW_W, WINDOW_H, report,
                    )
                } else {
                    crate::viewer::scene_init::prepare_scene_with_ctx(
                        ctx,
                        &tile_path,
                        WINDOW_W,
                        WINDOW_H,
                        DEFAULT_CAM_LAT,
                        DEFAULT_CAM_LON,
                        vram_budget,
                        report,
                    )
                }
            }))
            .unwrap_or_else(|payload| Err(panic_message(payload)));
            let _ = tx.send(LoadProgress {
                frac: 1.0,
                label: "Ready".to_string(),
                outcome: Some(outcome),
            });
        });
    }

    fn poll_loading(&mut self) {
        let Some(rx) = &self.load_rx else { return };
        let mut outcome = None;
        while let Ok(msg) = rx.try_recv() {
            self.load_progress = msg.frac;
            self.load_status = msg.label;
            outcome = msg.outcome;
        }
        match outcome {
            Some(Ok(prepared)) => {
                self.load_rx = None;
                self.finish_start(prepared);
            }
            Some(Err(e)) => {
                eprintln!("{e}");
                self.load_rx = None;
                self.load_error = Some(e);
            }
            None => {}
        }
    }

    /// Leave the loading screen after a failed load.
    fn dismiss_load_error(&mut self) {
        self.load_error = None;
        self.screen = Screen::Main;
    }

    fn finish_start(&mut self, prepared: crate::viewer::PreparedScene) {
        // Extract the surface BEFORE dropping EguiRenderer so the platform surface
        // (CAMetalLayer / VkSurfaceKHR) stays alive for the viewer to reconfigure.
        let surface = self
            .egui
            .take()
            .expect("egui must exist at finish_start")
            .take_surface();
        let window = self.window.clone().expect("window must exist");
        self.outcome = Some(LauncherOutcome::Start {
            window,
            settings: self.settings.clone(),
            prepared,
            surface,
        });
        // Do NOT call el.exit() — the combined App handler in main.rs observes outcome
        // and switches Phase without exiting the event loop, so winit never hides the window.
    }

    fn handle_key(&mut self, el: &ActiveEventLoop, key: PhysicalKey) {
        let PhysicalKey::Code(code) = key else { return };

        if self.modal_open {
            if code == KeyCode::Escape {
                self.modal_open = false;
            }
            return;
        }

        match self.screen {
            Screen::Main => match code {
                // Same condition as the Start row, which is greyed out without a source.
                KeyCode::Enter | KeyCode::NumpadEnter
                    if self.settings.selected_view != SelectedView::None =>
                {
                    self.begin_loading(el)
                }
                KeyCode::Escape => {
                    self.outcome = Some(LauncherOutcome::Exit);
                    el.exit();
                }
                KeyCode::Digit1 | KeyCode::Numpad1 => self.screen = Screen::SelectDem,
                KeyCode::Digit2 | KeyCode::Numpad2 => self.screen = Screen::Settings,
                _ => {}
            },
            Screen::SelectDem | Screen::Settings => {
                if code == KeyCode::Escape {
                    self.screen = Screen::Main;
                }
            }
            Screen::Loading => {
                if code == KeyCode::Escape && self.load_error.is_some() {
                    self.dismiss_load_error();
                }
            }
        }

        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }
}

impl ApplicationHandler for LauncherApp {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        } // already created

        let window: Arc<Window> = Arc::new(
            el.create_window(
                WindowAttributes::default()
                    .with_title("DEM Renderer")
                    .with_inner_size(LogicalSize::new(WINDOW_W, WINDOW_H)),
            )
            .expect("failed to create launcher window"),
        );

        // One GPU context for the entire process lifetime — launcher and viewer share the same
        // underlying wgpu device via Arc-backed clones so the surface can be handed over
        // without being dropped and recreated.
        let gpu_ctx = render_gpu::GpuContext::new();

        let surface: wgpu::Surface<'static> = gpu_ctx
            .instance
            .create_surface(window.clone())
            .expect("failed to create surface");

        let caps = surface.get_capabilities(&gpu_ctx.adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| *f == wgpu::TextureFormat::Bgra8Unorm)
            .unwrap_or(caps.formats[0]);

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: window.inner_size().width.max(1),
            height: window.inner_size().height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&gpu_ctx.device, &surface_config);

        self.egui = Some(EguiRenderer::new(
            gpu_ctx.device.clone(), // clone — Arc-backed, shares same underlying device
            gpu_ctx.queue.clone(),
            surface,
            format,
            surface_config,
            &window,
        ));
        self.gpu_ctx = Some(gpu_ctx);
        self.window = Some(window);

        if self.settings.skip_launcher {
            self.begin_loading(el);
        }
    }

    fn window_event(
        &mut self,
        el: &ActiveEventLoop,
        _id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        if let Some(egui) = &mut self.egui {
            let resp = egui
                .state
                .on_window_event(self.window.as_ref().unwrap(), &event);
            if resp.consumed {
                return;
            }
        }

        match event {
            WindowEvent::CloseRequested => {
                self.settings.save();
                self.outcome = Some(LauncherOutcome::Exit);
                el.exit();
            }

            WindowEvent::Resized(size) => {
                if let Some(egui) = &mut self.egui {
                    egui.resize(size.width, size.height);
                }
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }

            WindowEvent::KeyboardInput {
                event: key_event, ..
            } if key_event.state == winit::event::ElementState::Pressed => {
                self.handle_key(el, key_event.physical_key);
            }

            WindowEvent::RedrawRequested => {
                if self.screen == Screen::Loading {
                    self.poll_loading();
                }
                self.poll_download();

                let Some(egui_renderer) = &mut self.egui else {
                    return;
                };
                let Some(window) = &self.window else { return };

                let bg_tid = egui_renderer.bg_texture.id();
                let bg_w = egui_renderer.bg_w;
                let bg_h = egui_renderer.bg_h;

                // Capture fields before the closure because the closure borrows
                // `egui_renderer` mutably, preventing any further borrows of `self`.
                let screen = self.screen;
                let modal_open = &mut self.modal_open;
                let main_anim = &mut self.main_anim;
                let sel_anim = &mut self.select_anim;
                let settings = &mut self.settings;
                let load_progress = self.load_progress;
                let load_status = self.load_status.clone();
                let load_error = self.load_error.clone();
                // For the SelectDem screen: show the chosen filename and a reset button
                // only when the user has picked something other than the bundled default.
                let tile_5m_is_custom =
                    settings.tile_5m_path.as_path() != std::path::Path::new(DEFAULT_TILE_5M_PATH);
                let tile_5m_display = settings
                    .tile_5m_path
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_else(|| settings.tile_5m_path.to_string_lossy().into_owned());

                let dl_progress_snap = self.dl_progress.clone();
                let selected_view_snap = settings.selected_view.clone();
                let mut main_evt: Option<main_menu::MainMenuEvent> = None;
                let mut sel_evt: Option<select_dem::SelectDemEvent> = None;
                let mut back_clicked = false;
                let mut load_error_dismissed = false;
                let mut dl_card_evt: Option<DownloadCardEvent> = None;

                egui_renderer.render(window, |ctx| {
                    // Background layers
                    let bg_layer = ctx.layer_painter(egui::LayerId::background());
                    draw_background(&bg_layer, bg_tid, bg_w, bg_h);
                    draw_gradient_shade(&bg_layer);
                    draw_vignette(&bg_layer);
                    draw_corner_marks(&bg_layer);
                    draw_metadata_labels(&bg_layer, screen_title(screen), 47.17, 11.44, None);

                    // Panel
                    let screen_rect = ctx.content_rect();
                    let panel_w = 540.0_f32;
                    let panel_right_margin = 56.0_f32;
                    let panel_x = screen_rect.max.x - panel_right_margin - panel_w;
                    let panel_top = (screen_rect.center().y - 260.0).max(screen_rect.min.y + 20.0);

                    egui::Area::new(egui::Id::new("launcher_panel"))
                        .fixed_pos(egui::pos2(panel_x, panel_top))
                        .order(egui::Order::Middle)
                        .show(ctx, |ui| {
                            egui::Frame::NONE
                                .fill(style::PANEL_BG)
                                .stroke(egui::Stroke::new(1.0_f32, style::PANEL_BORDER))
                                .inner_margin(egui::Margin {
                                    left: 40,
                                    right: 40,
                                    top: 38,
                                    bottom: 32,
                                })
                                .show(ui, |ui| {
                                    ui.set_width(panel_w - 80.0);
                                    ui.set_min_height(520.0);

                                    // ── Header — identical layout for all screens ──────────
                                    // Sub-screens show a back breadcrumb; main/loading get an
                                    // equivalent spacer so the brand block always starts at the
                                    // same y-position.
                                    match screen {
                                        Screen::Main | Screen::Loading => {
                                            ui.add_space(26.0);
                                        }
                                        Screen::Settings => {
                                            if breadcrumb(ui, "← Back", "Settings") {
                                                back_clicked = true;
                                            }
                                            ui.add_space(12.0);
                                        }
                                        Screen::SelectDem => {
                                            if breadcrumb(ui, "← Back", "Select DEM Files") {
                                                back_clicked = true;
                                            }
                                            ui.add_space(12.0);
                                        }
                                    }
                                    match screen {
                                        Screen::Main => brand_block(
                                            ui,
                                            "Digital Elevation Model · Renderer",
                                            "DEM Renderer",
                                            ".",
                                            env!("APP_VERSION_LINE"),
                                        ),
                                        Screen::Settings => brand_block(
                                            ui,
                                            "Render · View · Performance",
                                            "Settings",
                                            ".",
                                            "tune output for your hardware",
                                        ),
                                        Screen::SelectDem => brand_block(
                                            ui,
                                            "Source · Step 01 of 02",
                                            "Choose Source",
                                            ".",
                                            "how do you want to load terrain data",
                                        ),
                                        Screen::Loading => brand_block(
                                            ui,
                                            "DEM · RENDERER",
                                            "Loading",
                                            ".",
                                            "preparing terrain data",
                                        ),
                                    }
                                    ui.add_space(14.0);
                                    hairline_rule(ui);
                                    ui.add_space(8.0);

                                    // Content — screen-specific rows only
                                    match screen {
                                        Screen::Main => {
                                            main_evt = screens::main_menu::show(ui, main_anim);
                                        }
                                        Screen::SelectDem => {
                                            sel_evt = screens::select_dem::show(
                                                ui,
                                                sel_anim,
                                                modal_open,
                                                &tile_5m_display,
                                                tile_5m_is_custom,
                                                &selected_view_snap,
                                                &settings.tiles_dir,
                                            );
                                        }
                                        Screen::Settings => {
                                            screens::settings::show(ui, settings);
                                        }
                                        Screen::Loading => {
                                            if let Some(error) = &load_error {
                                                load_error_dismissed =
                                                    loading::show_error(ui, error);
                                            } else {
                                                loading::show(ui, load_progress, &load_status);
                                            }
                                        }
                                    }

                                    // Footer — always bottom-pinned via bottom_up
                                    // Compute strings after show() so SelectDem's free-space
                                    // cache is already populated.
                                    let (fstatus, fright) = screen_footer(screen, ui.ctx());

                                    ui.with_layout(
                                        egui::Layout::bottom_up(egui::Align::LEFT),
                                        |ui| {
                                            status_footer(ui, fstatus, &fright);

                                            let (_, p) = ui.allocate_painter(
                                                egui::vec2(ui.available_width(), 1.0),
                                                // egui::Sense::hover() — egui requires you to declare what interaction the region participates in.
                                                // hover() is the lightest option: detect hover, nothing else.
                                                // Sense::empty() would also work here since we never look at the response.
                                                // hover() is just idiomatic for "I need a region to paint into, not a real widget."
                                                egui::Sense::hover(),
                                            );
                                            p.line_segment(
                                                [
                                                    p.clip_rect().left_top(),
                                                    p.clip_rect().right_top(),
                                                ],
                                                egui::Stroke::new(1.0_f32, style::HAIRLINE),
                                            );

                                            // Main menu: Start and Exit live in the footer zone so
                                            // they pin to the bottom while rows 01/02 stay at top.
                                            if screen == Screen::Main {
                                                if menu_row(
                                                    ui,
                                                    "Esc",
                                                    "Exit",
                                                    "",
                                                    false,
                                                    true,
                                                    true,
                                                    &mut main_anim.row[3],
                                                ) {
                                                    main_evt = Some(main_menu::MainMenuEvent::Exit);
                                                }
                                                let start_enabled =
                                                    selected_view_snap != SelectedView::None;
                                                if menu_row(
                                                    ui,
                                                    "Enter",
                                                    "Start",
                                                    "load & render",
                                                    true,
                                                    false,
                                                    start_enabled,
                                                    &mut main_anim.row[2],
                                                ) {
                                                    main_evt =
                                                        Some(main_menu::MainMenuEvent::Start);
                                                }
                                                // Source line shown above Start (bottom_up → add after Start)
                                                let source_text = match &selected_view_snap {
                                                    SelectedView::DemoView => {
                                                        Some("▸  Tirol Demo View".to_string())
                                                    }
                                                    SelectedView::CustomFile => {
                                                        let name = settings
                                                            .tile_5m_path
                                                            .file_name()
                                                            .map(|f| {
                                                                f.to_string_lossy().into_owned()
                                                            })
                                                            .unwrap_or_else(|| "—".to_string());
                                                        Some(format!("▸  File: {name}"))
                                                    }
                                                    SelectedView::None => None,
                                                };
                                                ui.add_space(2.0);
                                                if let Some(text) = source_text {
                                                    ui.label(
                                                        egui::RichText::new(text)
                                                            .font(style::mono(10.0))
                                                            .color(style::TEXT_SECONDARY),
                                                    );
                                                } else {
                                                    ui.label(
                                                        egui::RichText::new(
                                                            "▸  no source selected",
                                                        )
                                                        .font(style::mono(10.0))
                                                        .color(style::TEXT_MUTED_55),
                                                    );
                                                }
                                            }
                                        },
                                    );
                                });
                        });

                    if let Some(prog) = &dl_progress_snap {
                        dl_card_evt = download_card::show(ctx, prog);
                    }
                });

                if back_clicked {
                    if self.screen == Screen::Settings {
                        self.settings.save();
                    }
                    self.screen = Screen::Main;
                }
                if load_error_dismissed {
                    self.dismiss_load_error();
                }
                if let Some(e) = main_evt {
                    self.handle_main_event(e, el);
                }
                if let Some(e) = sel_evt {
                    self.handle_select_event(e, el);
                }
                if let Some(evt) = dl_card_evt {
                    match evt {
                        DownloadCardEvent::Cancel => {
                            if let Some(c) = &self.dl_cancel {
                                c.store(true, Ordering::Relaxed);
                            }
                            self.dl_rx = None;
                            self.dl_progress = None;
                            self.dl_cancel = None;
                        }
                        DownloadCardEvent::Dismiss => {
                            self.dl_progress = None;
                            self.dl_cancel = None;
                        }
                    }
                }
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }

            _ => {}
        }
    }

    fn about_to_wait(&mut self, _el: &ActiveEventLoop) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }
}

fn screen_title(s: Screen) -> &'static str {
    match s {
        Screen::Main => "DEM · MAIN MENU",
        Screen::SelectDem => "DEM · SOURCE · SD-01",
        Screen::Settings => "DEM · SETTINGS · ST-01",
        Screen::Loading => "DEM · LOADING",
    }
}

fn screen_footer(s: Screen, ctx: &egui::Context) -> (&'static str, String) {
    match s {
        Screen::Main => ("SYSTEM READY", "47.17°N · 11.44°E".to_string()),
        Screen::Settings => ("PRESET · CUSTOM", "EST. 2.4 GB VRAM".to_string()),
        Screen::SelectDem => {
            let free = ctx.data(|d| {
                d.get_temp::<String>(egui::Id::new("free_space_cache"))
                    .unwrap_or_else(|| "—".to_string())
            });
            ("SYSTEM READY", format!("FREE  {free}"))
        }
        Screen::Loading => ("LOADING", String::new()),
    }
}
