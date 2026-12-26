# dem-renderer-web — browser PoC

Viewer-only WebAssembly build of the DEM renderer. Pick a single GeoTIFF and it renders via
the same `viewer_core` crate as the desktop app: camera, render loop, HUD and key bindings.
No launcher, no streaming tiers, no native I/O. Tiles above 5120 px per side are
center-cropped.

This crate is **outside** the Cargo workspace (`exclude = ["web"]` in the root manifest) so
it builds standalone under its own nightly toolchain + `build-std` config without touching
native builds. CI compiles it in a separate job.

## One-time setup

```sh
rustup toolchain install nightly -c rust-src -t wasm32-unknown-unknown   # see rust-toolchain.toml
cargo install trunk                                                       # or a prebuilt binary
```

`trunk` auto-downloads a matching `wasm-bindgen-cli` on first build.

## Run locally

```sh
cd web
trunk serve --release      # http://localhost:8080
```

`Trunk.toml` sets the COOP/COEP headers the dev server needs; `coi-serviceworker.js` is the
fallback that provides cross-origin isolation on hosts that can't (see below). Open the
console and confirm `crossOriginIsolated === true` and `rayon thread pool ready (...)`.
"Open GeoTIFF…" → pick a tile → terrain renders, and the tab stays responsive during the
load because parsing, normals and the first shadow sweep run on a worker. A file that cannot
be loaded shows the reason at the bottom of the page, and another one can be picked.

## Deploy to GitHub Pages

GitHub Pages cannot send COOP/COEP headers, so `coi-serviceworker.js` re-injects them and
reloads once. Build with the project subpath, then publish `dist/`:

```sh
cd web
trunk build --release --public-url /<repo-name>/
# publish ./dist to the gh-pages branch (e.g. `gh-pages` action or manual push)
```

## Architecture notes

- **Threads:** SharedArrayBuffer + `wasm-bindgen-rayon` (with the **`no-bundler`** feature
  — required, since Trunk has no JS bundler; the default worker does `import('../../..')`
  which resolves to the site root and 404s as `text/html`). `initializer.js` calls
  `initThreadPool()` once the module is ready (Trunk `data-initializer` hook). The
  `#[wasm_bindgen(start)]` fn bails out in worker contexts (`window().is_none()`) so the
  re-instantiated module doesn't spawn a second event loop / GPU device.
- **Threading link flags (`.cargo/config.toml`):** this toolchain does *not* auto-derive
  the threading layout from `+atomics`, so the flags are explicit and all required:
  `--shared-memory --import-memory --max-memory=…` give one SharedArrayBuffer every worker
  imports, and `--export=__heap_base/__wasm_init_tls/__tls_size/__tls_align/__tls_base`
  expose the symbols wasm-bindgen's threading transform needs (each missing one aborts the
  `wasm-bindgen` step with `failed to find <symbol>`). Symptoms of an incomplete set:
  `Atomics.waitAsync … not a shared typed array` and `postMessage … Memory could not be
  cloned` (memory wasn't shared), or `failed to prepare module for threading` at build time
  (a TLS/heap export was missing). Verify with: the generated JS should contain
  `new WebAssembly.Memory({…, shared:true})`.
- **GPU:** `GpuContext::new_async()` (added to `render_gpu`) — the wasm main thread can't
  block on `pollster`. WebGPU-default limits instead of `adapter.limits()`.
- **File → scene:** `dem_io::parse_geotiff_auto_reader(Cursor<Vec<u8>>)` (added to
  `dem_io`) parses the in-memory bytes on the worker, followed by normals and one shadow
  sweep. Baked AO stays uniform; the 16-azimuth sweep is too slow per load.
- **Viewer:** the shell builds a `viewer_core::ViewerCore` in `TierSetup::Static` and
  supplies the two platform adapters: `RayonSpawner` (worker loops on the rayon pool) and
  `NoTileSource` (a stub, since nothing streams yet). Rendering is on demand, at half the
  page resolution (see the canvas CSS in `index.html`).
- **Limits:** the base tier's 4-byte-per-cell buffers must stay under WebGPU's default
  128 MB storage-binding limit, hence the 5120 px crop.

## Verified / not verified

- ✅ Native workspace build unaffected (`cargo build --workspace`).
- ✅ `cargo +nightly build --target wasm32-unknown-unknown` (with `build-std` + atomics).
- ✅ `trunk build --release`, served with COOP/COEP headers, in Chrome: thread pool starts,
  an unreadable file is reported, the next file loads and renders.

## Out of scope (deferred)

HTTP Range / COG streaming, multi-tier streaming, baked AO, loading a second tile without a
page reload, wasm SIMD (`v128`).
