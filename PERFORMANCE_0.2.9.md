# 0.2.9: bounded model-picker preview work
The prior preview prepared all view-space quads, measured bounds, globally
sorted and projected them synchronously before the first raster slice.
Capture one same-time pose, traverse geometry in 2048-unit slices (including
empty bones/cubes), merge stable 2048-quad depth-sorted runs while rasterising,
and compute screen projection only when drawing a face. Equal depths retain
the original source order and alpha blending; no removal, downsampling or
texture changes. Both 176x256 cards and 384x480 animated previews use this path.
Existing jobs are discarded when selection, hidden parts, files or textures
change. The actual world rendering path and persistent decoded cache stay
unchanged. The preview may take longer to finish because work is intentionally
spread over ticks; this targets UI responsiveness rather than total rendering
throughput.
Native unoptimized test (Windows, model geometry from 22 local authorized
fixtures, deterministic RGBA test texture with partial transparency, both
production preview resolutions): all RGBA bytes match the 0.2.8 reference.
One run: card worst single slice across fixtures 24.997 -> 4.359 ms;
largest 26132-face model card peak 24.997 -> 2.463 ms; full preview on that
model 19.056 -> 2.507 ms. Total CPU time may increase for some fixtures.
These are native test timings, not NCLR WASM or iOS device performance.
19 normal tests and 3 optional actual-rig fixture tests passed.
