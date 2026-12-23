# omarchy-ttfx-layer

The [ttfx](https://github.com/omacom/ttfx) text effects drawn by the GPU on a
Wayland layer surface: one copy per output, below the windows as a background
or over everything as a screensaver. It is the `ttfx` source of
[omarchy-ambient](https://github.com/avillagran/omarchy-ambient), the live
background and screensaver engine for Omarchy.

```text
omarchy-ttfx-layer --output <name> --layer bottom|overlay --keyboard none|exclusive
                   [--effects a,b,c] [--rotate <seconds>] [--fps auto|<n>]
                   [--text <wordmark> | --text-file <UTF-8 path>] [--audio] [--namespace <ns>]
                   [--width <px> --height <px> --scale <n>] [--resolution <1-8>]
                   [--colors theme|original]
```

The effects run in-process on the vendored `ttfx` engine (`ttfx-src/`; on
x86-64 its NASM tiers are assembled when NASM is present). Glyphs come from
Pango and are cached, drawing goes through EGL and OpenGL ES, and only the
damaged region is presented. `--fps auto` picks the frame-rate ceiling from the
measured CPU cost of the effect, between 15 fps and the display's refresh
rate, and keeps the GPU within budget where it can measure it (Intel RC6,
AMD `gpu_busy_percent`, Apple Silicon `agx_stats` under Asahi, NVIDIA through
NVML when its library is installed). Interactive scenes drop to 15 fps while
windows cover their output or while the cursor is over an application window
(and to 6 fps when less than 20% of the output is unoccluded), or after 8
seconds with the cursor still and no sound, and come back at once when the
cursor moves or a note plays over bare desktop (`TTFX_BG_REST_FPS` or
`OMARCHY_AMBIENT_SETTING_REST_FPS` sets that rate, 0 turns it off; a fixed
`--fps` rests the same way). With the `omarchy-hyprland-ambient`
plugin loaded, cells under opaque windows are neither shaded, drawn nor
reported to the compositor, and a fully covered output presents nothing;
without it the whole output is treated as visible.
On battery the ceiling drops to 20 fps until the charger is back;
`TTFX_BG_ON_BATTERY=full` keeps the charger's pace.
`--text-file` draws a UTF-8 text such as Omarchy's
`~/.config/omarchy/branding/screensaver.txt`; `--audio` makes the effects react
to what is playing.

`omarchy-ttfx-layer --standalone --probe --capabilities` prints
`omarchy-ttfx-layer capabilities: text-file-v1 standalone-config-v1`, which is
how omarchy-ambient recognises a build it can use.

## Performance

Measured on Apple M2 (`3456×2234@120Hz`, scale 2, `event-horizon --fps 120 --resolution auto+4`, `936×279` grid = 261k cells) and NVIDIA RTX 3070 Ti:

| Stage | GPU Busy (M2 AGX) | GPU Power | Renderer CPU | `fill` / `damage` | Draw Calls / Frame |
|---|---|---|---|---|---|
| `0.4.2` baseline (no plugin) | 48–58 % | 7.37 W | 86–90 % | 1,044 / 1,216 µs | 188 (1.57 M verts) |
| `0.5.0` Wave 1 (3-vert TBDR + occlusion + plugin v1) | 41.1 % | 6.46 W | 55.8 % | 176 / 42 µs | 1–4 (3 verts each) |
| `0.5.0` Wave 2 (**GLES 3.0 Event Horizon** + spatial blur + TBDR) | **30.7 %** (−47 %) | **4.50 W** (−2.9 W) | **12.2 %** (7.4× less) | **86 / 79 µs** | 4 visible strips |
| Covered (`visible < 5 %` with `omarchy-hyprland-ambient`) | idle | idle | **0.0 %** (`SIGSTOP`) | — | 0 |

Cross-vendor highlights (pure GLES 3.0 / GL 3.3 core, zero vendor lock-in):
- **Event Horizon on GPU** (two-pass per-cell GLES 3.0 shader): CPU drops from **8.39 ms → 0.19 ms** (44× faster at `936×279`, 99.94 % identical pixels, **57.7 dB PSNR**; 26 µs GPU on RTX 3070 Ti) with automatic CPU fallback.
- **TBDR + dense-grid efficiency**: 3-vertex fullscreen triangle under `glScissor` for dense/wide draws (preserving instanced quads for small Intel Iris clips ≤ 4,096 cells), `glInvalidateFramebuffer` on GLES full opaque draws, zero-alloc `tiles_to_rects`, skipped empty `bg` planes, and row-clipped texture uploads.
- **GPU metering on all four vendors**: Intel (`rc6_residency_ms`), AMD/ATI (`gpu_busy_percent`), Apple Silicon Asahi (`agx_stats` `busy_ns`), and NVIDIA (`libnvidia-ml.so.1` via `dlopen`).

## Build

The crate is `bin/ttfx-bg-rs`; the binary takes its standalone mode from the
name it is started under, so install it as `omarchy-ttfx-layer`:

```sh
cd bin/ttfx-bg-rs
cargo build --release --no-default-features
install -Dm755 target/release/ttfx-bg-rs ~/.local/bin/omarchy-ttfx-layer
```

It needs Rust, GTK 4, gtk4-layer-shell, Pango and Cairo, and on x86-64 NASM 3
for the assembly tiers (without it the engine builds without them). The `vte`
feature, off above, adds the terminal renderer of the audio background plugin
and links libvte. `packaging/arch/PKGBUILD` builds the package for x86_64 and
aarch64.

## Tests

```sh
cd bin/ttfx-bg-rs
cargo test --release --no-default-features -- --test-threads=1
```

The tests share FreeType state, so they run one at a time.

`Panel.qml`, `bin/write_state.sh` and `bin/ttfx-bg-launch.sh` belong to the audio background plugin and stay because the binary's tests exercise them. `docs/` keeps the integration notes and the measurements behind the
renderer's defaults; `bench/` has the scripts used for them, including the
comparison with Omarchy's native screensaver.

## License

MIT. `ttfx-src/` keeps its own MIT license from omacom and the TerminalTextEffects
project it was ported from.
