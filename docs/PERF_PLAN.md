# 7680x2160 performance plan

Target: a single 7680x2160 @120 Hz session, fullscreen, no resolution compromise, smooth.

## What the evidence says (2026-12-17)

Measured from the debug logs in `~/.local/state/cloudrdpapp/logs` and the live system.

| Fact | Evidence |
|---|---|
| The host never sends H.264 for the desktop, at any size | 5 debug sessions: ClearCodec 1.3M commands, Progressive 24k, AVC420 34 (video region only), even at 1920x1080 |
| So the client decodes ClearCodec + RemoteFX Progressive at 8K in software | `gfx.c` paths; ClearCodec decoder is single threaded, progressive decode is tile threaded but capped at 16 threads |
| Transport is TCP WebSocket through the ARM gateway | "declining UDP, the main connection goes through a gateway"; patch 0006 resolves the host's private name and gives up |
| The 8K display is driven by the AMD Radeon 610M iGPU (2 CUs), not the RTX 4090 | `card1-DP-1 -> 0000:7d:00.0`, KWin OpenGL renderer = radeonsi |
| Every present redraws the full 66 MB 8K texture, and the connection bar keeps an overlay surface mapped so KWin cannot direct-scanout the window | patch 0003 `updateSurface`, `ui/layer_shell.rs:42-45` |
| Invalid-rect tracking collapses to one bounding box after 256 rects, turning scattered small updates into a full 66 MB copy + upload | `gfx.c:40,96-110` |
| Debug/Trace logging writes a flushed line per GFX command (one session wrote 450 MB) and the app does a full GTK window sync per line | `session.rs`, `app.rs:431-527` |

The "VDI performing like ass" feel is mostly: CPU-only codecs at 16.6 MP, full-frame copies and uploads on every small change, a weak iGPU compositing 8K@120, and TCP head-of-line stalls on the gateway.

## Tier 1: do now (hours, big wins)

1. **Default `ultrawide_split` to Auto** (`config.rs:101`). Sends two 3840x2160 monitors (patch 0005). Each surface becomes AVC- and VA-API-eligible and halves per-surface work. Verify in a debug log that two surfaces are created.
2. **Raise GFX invalid-rect limit** `GDI_GFX_MAX_INVALID_RECTS` 256 -> 4096 (new patch on `gfx.c:40`). Stops the full-screen fallback copy on busy frames.
3. **Thread pool to 32** `-DWINPR_THREADPOOL_DEFAULT_MAX_COUNT=32` and `-DCMAKE_C_FLAGS=-march=x86-64-v3` in `scripts/build-freerdp.sh`.
4. **Progressive decode errors must not kill the frame**: in `gdi_SurfaceCommand_Progressive` log, apply the invalid region, return OK; saturate on coefficient overflow instead of failing (patch 0011 made these hard failures, which drop EndFrame and stall frame acks).
5. **Unmap the connection bar when collapsed** (`ui/session_bar.rs`) so KWin can direct-scanout the fullscreen SDL window; or default `connection_bar` to Off for fullscreen SDL sessions.
6. **Fix "Low latency" pacing**: split `frame-ack:off` (bad at 8K, lets the server flood the gateway) from `FREERDP_SDL_VSYNC=0`. Default: acks on, vsync off.
7. **Default `udp_shortpath` off** for now; patch 0006 cannot work over the internet and its blocking `getaddrinfo` runs on the RDP main thread.
8. **Pin the renderer to the display GPU**: set `__EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json` (GL) or `MESA_VK_DEVICE_SELECT=1002:*` (Vulkan) in `args.rs` env, so 8K frames do not cross PCIe from an NVIDIA context to amdgpu scanout.
9. **Slice threading regardless of hwctx** and `/gdi:hw` when codec is AVC (patch 0001 gap; `gfx.c:755-767` gates hardware decode on SoftwareGdi).
10. **Log cost**: keep INFO default, say in the subtitle that Debug/Trace slow the session; batch log lines to the GTK thread every 200 ms (`app.rs`, `session.rs`); fix the O(n²) drain in `tail_log` (`session.rs:224-238`).

## Tier 2: client decode and present path (days)

11. **Present only dirty rects**: union the queued rects (region16 or tile bitmap) in patch 0002, upload once per region, and submit per-rect Wayland damage. Above ~40% coverage do one full upload.
12. **Cut the three CPU copies** per dirty pixel (tile -> surface -> primary -> driver staging): implement `UpdateSurfaceArea` for the SDL client so a 1:1 surface presents straight from `surface->data`; blit each progressive tile from its worker instead of serially in `update_tiles`.
13. **Chunk progressive work items** (about 8 tiles each) instead of one threadpool item per 64x64 tile; drop the `(last-first) > 1` serial rule.
14. **Multithread ClearCodec** (`clear.c`, zero threading today): decode independent bands/subcodec regions per frame on the pool. ClearCodec is 98% of what this host sends.
15. **Memory cap for patch 0011**: at most 4 codec contexts per surface, LRU evict; free tile buffers after the final pass. Today an 8K surface can hold ~265 MB per context with no bound.
16. **Double-buffer `primary_buffer`** to remove tearing between the GFX writer and the SDL uploader.
17. **SIMD the extrapolate DWT and RLGR** in progressive (scalar today); measure first with `perf record -p $(pidof sdl-freerdp3)` during a full-screen redraw.
18. **Build the 0011 unit tests** (`BUILD_TESTING` off hides them) in a `--test` mode of the build script.

## Tier 3: transport and codec at the source (weeks)

19. **RDP Shortpath for public networks**: ICE candidate exchange over the gateway, STUN/TURN to Azure (UDP 3478), RDP-UDP lossy transport with FEC. This is what removes the TCP head-of-line stalls; Windows App has it, FreeRDP does not.
20. **Host side (needs the AVD admin)**: enable GPO "Prioritize H.264/AVC 444 graphics mode", "Configure H.264/AVC hardware encoding" if the pool has GPUs, and `DWMFRAMEINTERVAL=15` for 60 fps. Without this the host will keep sending ClearCodec/progressive no matter what the client does. With it plus the split, two 4K AVC444 streams decode on the iGPU VCN.
21. **cloudrdp-engine**: today it is only an alternative presenter (AVC hook disabled, same software GDI path). To matter it needs GPU compositing of AVC with GDI surfaces, per-rect damage, and parity for reconnect/RAIL/dialogs. Park it until Tier 1 and 2 land.

## App reliability fixes found on the way

- Double Entra round trip on every connect/reconnect (`backend.rs:573-579`, `manager.rs:273-330`): skip preflight when a refresh succeeded in the last 10 minutes.
- AuthManager mutex held across HTTP and keyring writes (`manager.rs:255-350`).
- `detect()` runs `--version` with no timeout (`freerdp.rs:86-96`); keyring unlock blocks startup.
- Unknown enum value in config silently resets the whole config and the next save overwrites it (`config.rs:549-560`).
- Overrides are full snapshots, so default changes stop applying to desktops with overrides (`config.rs:536-574`).
- Config fsync on the GTK thread per spin-row step; relay/helper files never cleaned; FreeRDP can outlive the app on quit; keyring errors read as "not found"; UDP telemetry matches any `rdpemt` line; failure explanations are sticky.
- Mic PCM has no rate/channel limit (`args.rs:267-272`): add `rate:48000,channel:1`.

## System check (outside the app)

The monitor is plugged into the AMD iGPU. An RTX 4090 driving the 8K@120 output would remove most compositor cost; whether to move the cable (or set `KWIN_DRM_DEVICES`) is your call, NVIDIA Wayland trade-offs apply.
