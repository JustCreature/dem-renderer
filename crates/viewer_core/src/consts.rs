//! Constants shared across the viewer core and its shells.

/// Metres per degree of latitude (mean meridional arc length).
/// Longitude degrees scale by an additional cos(lat) factor.
pub const M_PER_DEG: f64 = 111_320.0;

/// Maximum texture dimension accepted by wgpu without error.
/// Applied before every GPU upload so tiles with no overviews (e.g. 1m NZ LiDAR, 24000px wide)
/// never exceed the hardware texture dimension limit.
pub const GPU_SAFE_PX: usize = 8192;
