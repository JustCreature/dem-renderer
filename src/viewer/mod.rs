//! Desktop shell around [`viewer_core`]: finds the tiles for each streaming tier and
//! starts the viewer with the filesystem and thread adapters. The viewer itself (camera,
//! streaming, rendering, HUD) lives in the `viewer_core` crate, shared with the web build.

pub mod scene_init;

use std::path::Path;
use std::sync::Arc;

use viewer_core::consts::GPU_SAFE_PX;
use viewer_core::platform_native::{NativeTileSource, ThreadSpawner, build_tile_index};
use viewer_core::{InitialView, TierRadii, TierSetup, ViewerSettings, select_ifd, tier_radii};
pub(crate) use viewer_core::{PreparedScene, ViewerCore};
use winit::window::Window;

use crate::launcher::config::DemoViewConfig;

/// Build the viewer from a scene the launcher has loaded, taking over its window and
/// surface. `demo_view` is `Some` for the demo view, otherwise `tile_path` is shown.
pub(crate) fn from_launcher(
    prepared: PreparedScene,
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    tile_path: &Path,
    demo_view: Option<&DemoViewConfig>,
    settings: ViewerSettings,
) -> ViewerCore {
    let radii = tier_radii(settings.vram_class);
    let setup = match demo_view {
        Some(dv) => demo_setup(dv),
        None if dem_io::crs::is_geographic(&prepared.hm.crs_proj4) => TierSetup::Static,
        None => projected_file_setup(tile_path, &prepared, radii, &settings.initial_view),
    };
    ViewerCore::new(
        window,
        surface,
        prepared,
        settings,
        setup,
        Arc::new(NativeTileSource),
        Arc::new(ThreadSpawner),
    )
}

/// Demo mode: config-driven three-tier streaming over a geographic Copernicus base.
fn demo_setup(dv: &DemoViewConfig) -> TierSetup {
    let fine_index = Arc::new(build_tile_index(&dv.fine_tile_paths));
    let close_index = Arc::new(build_tile_index(&dv.close_tile_paths));
    let base_index = Arc::new(build_tile_index(&dv.base_tile_paths));
    let surface_index = Arc::new(build_tile_index(&dv.surface_tile_paths));
    if !surface_index.is_empty() {
        println!(
            "DSM surface overlay active ({} tile(s))",
            surface_index.len()
        );
    }
    let ortho_index = Arc::new(build_tile_index(&dv.ortho_tile_paths));
    let landcover_index = Arc::new(build_tile_index(&dv.landcover_tile_paths));
    if !ortho_index.is_empty() {
        println!(
            "ortho albedo streaming active ({} mosaic(s), {} land-cover)",
            ortho_index.len(),
            landcover_index.len()
        );
    }
    TierSetup::Streaming {
        fine_index,
        close_index,
        base_index,
        surface_index,
        ortho_index,
        landcover_index,
        cam_lat: dv.camera_lat,
        cam_lon: dv.camera_lon,
    }
}

/// Single file in a projected CRS: all tiers stream from that file or its overview cache.
fn projected_file_setup(
    tile_path: &Path,
    prepared: &PreparedScene,
    radii: TierRadii,
    view: &InitialView,
) -> TierSetup {
    // Projected-CRS COG: multi-tier streaming.
    // The overview cache was built (if needed) during prepare_scene_with_ctx;
    // pick it up from PreparedScene so we don't re-open the source tile here.
    let orig_scales = dem_io::ifd_scales(tile_path)
        .unwrap_or_else(|_| vec![dem_io::geotiff_pixel_scale(tile_path)]);

    let cache_path = prepared.cache_path.clone();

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
    let close_ifd = select_ifd(&close_scales, 5.0, radii.close_radius_m, GPU_SAFE_PX as u32);
    // Base tier: pixel scale ≥ 30 m/px AND window fits in GPU_SAFE_PX
    let base_ifd = select_ifd(&tier_scales, 30.0, radii.base_radius_m, GPU_SAFE_PX as u32);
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

    let mut base_vec = build_tile_index(&[tier_path.to_path_buf()]);
    if let Some(e) = base_vec.get_mut(0) {
        e.ifd = base_ifd;
    }
    let base_index = Arc::new(base_vec);

    let mut close_vec = build_tile_index(&[close_path.to_path_buf()]);
    if let Some(e) = close_vec.get_mut(0) {
        e.ifd = close_ifd;
    }
    let close_index = Arc::new(close_vec);

    // When the VRAM preset disables the fine tier (Low), don't index any 1m
    // source either — BevBaseState::new short-circuits on an empty fine_index.
    let fine_index = if radii.fine_radius_m > 0.0 {
        if let Some(fi) = fine_ifd {
            let mut fine_vec = build_tile_index(&[tile_path.to_path_buf()]);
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

    TierSetup::Streaming {
        fine_index,
        close_index,
        base_index,
        // A single file has no surface model, orthophoto or land cover to go with it.
        surface_index: Arc::new(vec![]),
        ortho_index: Arc::new(vec![]),
        landcover_index: Arc::new(vec![]),
        cam_lat: view.cam_lat,
        cam_lon: view.cam_lon,
    }
}
