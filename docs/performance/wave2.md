# Wave 2: universal pipeline savings and Event Horizon on the GPU

Base e1692d6. Pure GLES 3.0 / GL 3.3 core: no vendor extensions, so the same
code serves Apple AGX (Asahi), NVIDIA, Intel and AMD.

## Every scene (`gpu_grid.rs`, `wl_layer.rs`)

- **Tile-memory loads skipped on full redraws.** Before a whole-surface opaque
  draw (no clip, viewport equal to the surface), `glInvalidateFramebuffer`
  discards the old color (`GL_COLOR` on the default framebuffer,
  `GL_COLOR_ATTACHMENT0` on an FBO). GLES contexts only; partial (clipped) or
  translucent draws never invalidate. On tilers (AGX, Mali, Adreno) the old
  frame is no longer loaded into tile memory (about 31 MB a frame at 3456x2234).
- **The unused bg plane is left alone.** `bg_used` tracks whether a plane holds
  a nonzero byte (a background, a slot >= 256 or an Event Horizon depth). A zero
  plane is not cleared, not compared in `damage_tiles` and not uploaded again
  (`bg_tex_zero`). It stays byte-identical to the old fill, including after a
  bg frame turns bg-free.
- **Sparse clears.** A plane that holds a listed sparse fill (under 1/16 of the
  grid) is cleared cell by cell instead of streaming all of it.
- **Zero-allocation tile merge.** `tiles_to_rects` reuses its run buffers; it
  produces the same rectangles as before.
- **Hidden rows wait.** With the occlusion plugin's opaque-visible region,
  changed cell rows outside the rows it shows are not uploaded. They are
  remembered per row and sent as soon as they enter the shown rows; a new
  region with stale rows also forces a whole upload.

## Event Horizon on the GPU (`horizon_gpu.rs`)

The producer keeps `Horizon::step` and draws only stars, jets, the torn star
stream and debris. Each of those cells carries its view depth in `attrs`; the
grid stores it in the bg plane's unused red and green bytes. The skipped disk
becomes a `HorizonGpuFrame` (camera, time, glow, gulp, treble, up to 14 hot
spots, the traced cell rectangle), published together with the cells under the
snapshot lock.

The layer compiles the shader the first time the producer asks for it (the
`HorizonLink`); only after that do frames skip the CPU trace. Each frame then:

1. **Pass 1** ray traces the disk once per visible cell of its rectangle, into
   a `cols x rows` RGBA8 texture: the arithmetic of `Horizon::disk` step by
   step (lensing, beaming, `noise2p` streaks, hot spots, photon ring with
   `noise3` flicker), with the CPU's byte truncations. It depth tests against
   the sparse cell there and stores which glyph or shadow wins.
2. **Pass 2** is the cell shader with the resolved disk cells composited over
   it, using the same monospace atlas. The ten ramp glyphs are seeded in the
   atlas so their slots can be passed as uniforms.

The disk rectangle (old and new) is added to the damage tiles every frame, so
buffer age, clips and the opaque-visible region work as for any other change;
occluded cells run no trace.

## Measurements (NODE, RTX 3070 Ti, EGL surfaceless; release build)

Fidelity, GPU versus CPU trace (`event_horizon_shader_matches_the_cpu_trace`):

| Grid / target | identical pixels in disk rect | PSNR | cells differing | outside the rect |
|---|---|---|---|---|
| 240x68 / 1920x1088 | 99.974% | 51.3 dB | 0.27% | identical |
| 936x279 / 2560x1600 | 99.940% | 57.7 dB | 0.40% | identical |

The differing cells are ramp-step boundaries where GPU `pow`/`atan`/`exp` round
differently from libm.

CPU per Event Horizon frame (`horizon_gpu_route_cpu_cost`):

| Grid | route | cells sent | draw | fill | damage | total |
|---|---|---|---|---|---|---|
| 936x279 | CPU trace | 36152 | 7.84 ms | 0.29 ms | 0.25 ms | 8.39 ms |
| 936x279 | GPU route | 1780 | 0.12 ms | 0.03 ms | 0.04 ms | 0.19 ms |
| 240x68 | CPU trace | 2651 | 0.62 ms | 0.02 ms | 0.02 ms | 0.66 ms |
| 240x68 | GPU route | 620 | 0.10 ms | 0.01 ms | 0.01 ms | 0.11 ms |

At 120 fps on 936x279 that is about one CPU core at 100% versus about 2%. GPU
time per whole frame (glFinish-bracketed): 0.082 ms cells only, 0.108 ms with
both Event Horizon passes.

Dense-scene grid cost, 936x279, adaptive route, e1692d6 versus Wave 2
(`adaptive_scene_grid_cpu_cost`; runs vary by about 10%):

| Scene | before (fill + damage) | after |
|---|---|---|
| neon-city | 609 us | 596 us |
| circuit-run | 904 us | 844-885 us |
| sand-clock-dunes | 380 us | 319-325 us |
| sand-clock-galaxy | 396 us | 306-316 us |

Synthetic bg-free frames (`adaptive_damage_cpu_cost`, 936x279): damage at 100%
density 111 -> 49-63 us, fill at 3% density 44.6 -> 29-33 us.

## Tests

- `horizon_gpu::tests::*`, `scenes3d::tests::the_gpu_route_hands_over_*` (the
  sparse cells plus the CPU disk, composed by depth, equal the CPU frame),
  `without_a_layer_the_horizon_traces_on_the_cpu`.
- `gpu_grid::tests::skipping_an_unused_bg_plane_*`, `reused_scratch_*`,
  `row_limited_uploads_*`, `covering_cells_*`, `damaged_cells_*`.
- Ignored real-GPU gate: `event_horizon_shader_matches_the_cpu_trace`; manual
  costs: `horizon_gpu_route_cpu_cost`.

```sh
TTFX_ALLOW_NO_ASM=1 cargo test --release --no-default-features equivalence_test -- --ignored --nocapture --test-threads=1
TTFX_ALLOW_NO_ASM=1 cargo test --release --no-default-features horizon_gpu_route_cpu_cost -- --ignored --nocapture
```
