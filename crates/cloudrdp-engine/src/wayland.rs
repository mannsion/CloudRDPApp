//! Native Linux Wayland window, HiDPI fractional scaling, shortcut inhibition,
//! hardware cursor, and evdev->RDP input loop driving Vulkan presentation.

use std::ffi::c_void;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1, zwp_keyboard_shortcuts_inhibitor_v1,
};

use crate::rdp::{RdpEvent, RdpSession, build_virtual_monitors};
use crate::vulkan::compositor::{DirtyRect, VulkanCompositor};
use crate::vulkan::device::VulkanContext;
use crate::vulkan::swapchain::WaylandSwapchain;

// RDP mouse flags ([MS-RDPBCGR] 2.2.8.1.1.3.1.1.3)
const PTR_FLAGS_HWHEEL: u16 = 0x0400;
const PTR_FLAGS_WHEEL: u16 = 0x0200;
const PTR_FLAGS_WHEEL_NEGATIVE: u16 = 0x0100;
const PTR_FLAGS_MOVE: u16 = 0x0800;
const PTR_FLAGS_DOWN: u16 = 0x8000;
const PTR_FLAGS_BUTTON1: u16 = 0x1000;
const PTR_FLAGS_BUTTON2: u16 = 0x2000;
const PTR_FLAGS_BUTTON3: u16 = 0x4000;
const PTR_XFLAGS_DOWN: u16 = 0x8000;
const PTR_XFLAGS_BUTTON1: u16 = 0x0001;
const PTR_XFLAGS_BUTTON2: u16 = 0x0002;

// RDP keyboard flags ([MS-RDPBCGR] 2.2.8.1.1.3.1.1.1)
const KBD_FLAGS_EXTENDED: u16 = 0x0100;
const KBD_FLAGS_DOWN: u16 = 0x4000;
const KBD_FLAGS_RELEASE: u16 = 0x8000;

struct CursorShm {
    surface: wl_surface::WlSurface,
    buffer: Option<wl_buffer::WlBuffer>,
    pool: Option<wl_shm_pool::WlShmPool>,
    fd: Option<OwnedFd>,
}

struct WaylandState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    fractional_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    inhibit_mgr: Option<zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    inhibitor: Option<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1>,

    surface: Option<wl_surface::WlSurface>,
    viewport: Option<wp_viewport::WpViewport>,
    _frac_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    cursor: Option<CursorShm>,

    output_phys_w: u32,
    output_phys_h: u32,
    logical_w: u32,
    logical_h: u32,
    /// Fractional scale in 1/120th units (120 = 100%, 150 = 125%, 180 = 150%).
    scale_120: u32,
    configured: bool,
    fullscreen: bool,
    closed: bool,
    size_changed: bool,
    pointer_enter_serial: u32,
    pointer_x: f64,
    pointer_y: f64,
    desktop_w: u32,
    desktop_h: u32,
    rctrl_down: bool,
    grab_keyboard: bool,
    held_keys: Vec<(u16, u8)>,
    pending_mouse: Vec<(bool, u16, u16, u16)>,
    pending_keys: Vec<(u16, u8)>,
    pending_locks: Option<u32>,
    toggle_fullscreen: bool,
    minimize_requested: bool,
    toggle_grab: bool,
    disconnect_requested: bool,
}

impl WaylandState {
    fn new(fullscreen: bool) -> Self {
        Self {
            compositor: None,
            shm: None,
            wm_base: None,
            viewporter: None,
            fractional_mgr: None,
            inhibit_mgr: None,
            seat: None,
            pointer: None,
            keyboard: None,
            inhibitor: None,
            surface: None,
            viewport: None,
            _frac_scale: None,
            xdg_surface: None,
            toplevel: None,
            cursor: None,
            output_phys_w: 1920,
            output_phys_h: 1080,
            logical_w: 1920,
            logical_h: 1080,
            scale_120: 120,
            configured: false,
            fullscreen,
            closed: false,
            size_changed: false,
            pointer_enter_serial: 0,
            pointer_x: 0.0,
            pointer_y: 0.0,
            desktop_w: 1920,
            desktop_h: 1080,
            rctrl_down: false,
            grab_keyboard: true,
            held_keys: Vec::new(),
            pending_mouse: Vec::new(),
            pending_keys: Vec::new(),
            pending_locks: None,
            toggle_fullscreen: false,
            minimize_requested: false,
            toggle_grab: false,
            disconnect_requested: false,
        }
    }

    fn physical_extent(&self) -> (u32, u32) {
        let w = ((u64::from(self.logical_w) * u64::from(self.scale_120) + 60) / 120).max(1) as u32;
        let h = ((u64::from(self.logical_h) * u64::from(self.scale_120) + 60) / 120).max(1) as u32;
        (w, h)
    }

    fn scale_percent(&self) -> u32 {
        ((u64::from(self.scale_120) * 100 + 60) / 120).clamp(100, 500) as u32
    }

    fn map_pointer_to_rdp(&self) -> (u16, u16) {
        let lw = self.logical_w.max(1) as f64;
        let lh = self.logical_h.max(1) as f64;
        let rx = (self.pointer_x / lw * self.desktop_w as f64)
            .clamp(0.0, self.desktop_w.saturating_sub(1) as f64) as u16;
        let ry = (self.pointer_y / lh * self.desktop_h as f64)
            .clamp(0.0, self.desktop_h.saturating_sub(1) as f64) as u16;
        (rx, ry)
    }

    fn apply_cursor(&mut self, qh: &QueueHandle<Self>, bgra: &[u8], w: u32, h: u32, hx: u32, hy: u32) {
        let (Some(shm), Some(pointer), Some(cursor)) = (&self.shm, &self.pointer, &mut self.cursor) else {
            return;
        };
        let byte_len = w as usize * h as usize * 4;
        if byte_len == 0 || bgra.len() < byte_len {
            return;
        }
        let name = c"cloudrdp-cursor";
        let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        unsafe {
            if libc::ftruncate(fd.as_raw_fd(), byte_len as libc::off_t) != 0 {
                return;
            }
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                byte_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            );
            if ptr == libc::MAP_FAILED {
                return;
            }
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), ptr.cast::<u8>(), byte_len);
            libc::munmap(ptr, byte_len);
        }

        if let Some(old_buf) = cursor.buffer.take() {
            old_buf.destroy();
        }
        if let Some(old_pool) = cursor.pool.take() {
            old_pool.destroy();
        }

        let pool = shm.create_pool(fd.as_fd(), byte_len as i32, qh, ());
        let buffer = pool.create_buffer(0, w as i32, h as i32, (w * 4) as i32, wl_shm::Format::Argb8888, qh, ());
        cursor.surface.attach(Some(&buffer), 0, 0);
        cursor.surface.damage_buffer(0, 0, w as i32, h as i32);
        cursor.surface.commit();
        pointer.set_cursor(
            self.pointer_enter_serial,
            Some(&cursor.surface),
            hx as i32,
            hy as i32,
        );
        cursor.buffer = Some(buffer);
        cursor.pool = Some(pool);
        cursor.fd = Some(fd);
    }

    fn hide_cursor(&self) {
        if let Some(pointer) = &self.pointer {
            pointer.set_cursor(self.pointer_enter_serial, None, 0, 0);
        }
    }
}

/// Run a live native Wayland + Vulkan RDP session using FreeRDP CLI arguments.
pub fn run_live_session(args: &[String]) -> i32 {
    let want_fullscreen = args.iter().any(|a| a == "/f" || a == "-f")
        || std::env::var("CLOUDRDP_FULLSCREEN").ok().as_deref() == Some("1");
    let low_latency = std::env::var("FREERDP_SDL_VSYNC").ok().as_deref() == Some("0")
        || args.iter().any(|a| a.contains("frame-ack:off"));
    let split_env = std::env::var("FREERDP_SDL_SPLIT_MONITORS").ok();

    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cloudrdp-engine: failed to connect to Wayland display: {e}");
            return 136;
        }
    };

    let mut event_queue: EventQueue<WaylandState> = conn.new_event_queue();
    let qh = event_queue.handle();
    let mut state = WaylandState::new(want_fullscreen);

    let display = conn.display();
    display.get_registry(&qh, ());
    if let Err(e) = event_queue.roundtrip(&mut state) {
        eprintln!("cloudrdp-engine: Wayland registry roundtrip failed: {e}");
        return 136;
    }
    // Second roundtrip to receive wl_output geometry/modes and seat capabilities.
    let _ = event_queue.roundtrip(&mut state);

    let (Some(compositor), Some(wm_base)) = (state.compositor.clone(), state.wm_base.clone()) else {
        eprintln!("cloudrdp-engine: Wayland compositor missing wl_compositor or xdg_wm_base");
        return 136;
    };

    let surface = compositor.create_surface(&qh, ());
    let viewport = state.viewporter.as_ref().map(|vp| vp.get_viewport(&surface, &qh, ()));
    let frac_scale = state
        .fractional_mgr
        .as_ref()
        .map(|fm| fm.get_fractional_scale(&surface, &qh, ()));
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_app_id("io.github.mannsion.CloudRDPApp".into());
    toplevel.set_title("CloudRDP (Native Vulkan)".into());
    if want_fullscreen {
        toplevel.set_fullscreen(None);
    }
    surface.commit();

    let cursor_surface = compositor.create_surface(&qh, ());
    state.cursor = Some(CursorShm { surface: cursor_surface, buffer: None, pool: None, fd: None });
    state.surface = Some(surface.clone());
    state.viewport = viewport;
    state._frac_scale = frac_scale;
    state.xdg_surface = Some(xdg_surface);
    state.toplevel = Some(toplevel.clone());

    // Wait briefly for initial xdg_surface.configure + fractional scale.
    for _ in 0..20 {
        let _ = event_queue.roundtrip(&mut state);
        if state.configured {
            break;
        }
    }

    let (init_w, init_h) = if state.configured && state.logical_w > 0 && state.logical_h > 0 {
        state.physical_extent()
    } else {
        (state.output_phys_w.max(1280), state.output_phys_h.max(720))
    };
    let init_scale = state.scale_percent();
    state.desktop_w = init_w;
    state.desktop_h = init_h;

    // Initialize Vulkan + Wayland swapchain + compositor.
    let vk_ctx = match VulkanContext::new(true, None) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("cloudrdp-engine: Vulkan init failed: {e}");
            return 136;
        }
    };
    tracing::info!(
        "Created renderer: native-vulkan ({}, API {}, H.264 HW decode={}, incremental_present={})",
        vk_ctx.info.name,
        vk_ctx.info.api_version_string(),
        vk_ctx.info.has_video_decode_h264,
        vk_ctx.info.has_incremental_present,
    );

    let wl_display_ptr = conn.backend().display_ptr() as *mut c_void;
    let wl_surface_ptr = surface.id().as_ptr() as *mut c_void;
    let mut swapchain = match WaylandSwapchain::new(
        &vk_ctx,
        wl_display_ptr,
        wl_surface_ptr,
        init_w,
        init_h,
        low_latency,
    ) {
        Ok(sc) => sc,
        Err(e) => {
            eprintln!("cloudrdp-engine: Vulkan swapchain failed: {e}");
            return 136;
        }
    };
    let mut gpu_comp = match VulkanCompositor::new(&vk_ctx, 16 * 1024 * 1024) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cloudrdp-engine: Vulkan compositor failed: {e}");
            swapchain.destroy(&vk_ctx.device);
            return 136;
        }
    };

    if let Some(vp) = &state.viewport
        && state.logical_w > 0
        && state.logical_h > 0
    {
        vp.set_destination(state.logical_w as i32, state.logical_h as i32);
    }

    // Start FreeRDP bridge with exact physical dimensions + optional virtual split monitors.
    // `rdp_bridge.c` only applies `initial_width`/`initial_height`/`initial_monitors` when
    // `/f` (fullscreen) is active after parsing `/args-from:fd:3`.
    let fs_w = if want_fullscreen { init_w } else { state.output_phys_w.max(init_w) };
    let fs_h = if want_fullscreen { init_h } else { state.output_phys_h.max(init_h) };
    let init_monitors = build_virtual_monitors(fs_w, fs_h, init_scale, split_env.as_deref());
    let rdp = match RdpSession::start(args, fs_w, fs_h, init_scale, &init_monitors) {
        Ok(s) => s,
        Err(code) => {
            gpu_comp.destroy(&vk_ctx.device);
            swapchain.destroy(&vk_ctx.device);
            return code;
        }
    };

    let (parsed_w, parsed_h) = rdp.desktop_size();
    state.desktop_w = parsed_w;
    state.desktop_h = parsed_h;
    toplevel.set_title(rdp.window_title());
    state.grab_keyboard = rdp.grab_keyboard();
    if state.grab_keyboard
        && let (Some(mgr), Some(seat)) = (&state.inhibit_mgr, &state.seat)
    {
        state.inhibitor = Some(mgr.inhibit_shortcuts(&surface, seat, &qh, ()));
    }
    if rdp.is_fullscreen() && !state.fullscreen {
        state.fullscreen = true;
        toplevel.set_fullscreen(None);
    } else if !rdp.is_fullscreen() && !state.configured {
        state.logical_w = parsed_w;
        state.logical_h = parsed_h;
    }
    let _ = conn.flush();

    let mut exit_code = 0i32;
    let mut current_frame: Option<(u32, u32, std::time::Instant)> = None;
    let mut pending_damage: Vec<DirtyRect> = Vec::new();
    let mut need_present = false;
    let mut disp_ready = false;

    let wl_fd = conn.as_fd().as_raw_fd();
    let rdp_fd = rdp.wake_fd();

    while !state.closed && !state.disconnect_requested {
        // Dispatch queued Wayland events.
        let _ = event_queue.dispatch_pending(&mut state);
        let _ = conn.flush();

        // Forward queued input events to FreeRDP.
        for (ext, flags, x, y) in state.pending_mouse.drain(..) {
            if ext {
                rdp.send_extended_mouse(flags, x, y);
            } else {
                rdp.send_mouse(flags, x, y);
            }
        }
        for (flags, sc) in state.pending_keys.drain(..) {
            rdp.send_key(flags, sc);
        }
        if let Some(locks) = state.pending_locks.take() {
            rdp.send_sync_locks(locks);
        }
        if state.toggle_fullscreen {
            state.toggle_fullscreen = false;
            state.fullscreen = !state.fullscreen;
            if state.fullscreen {
                toplevel.set_fullscreen(None);
            } else {
                toplevel.unset_fullscreen();
            }
            let _ = conn.flush();
        }
        if state.minimize_requested {
            state.minimize_requested = false;
            toplevel.set_minimized();
            let _ = conn.flush();
        }
        if state.toggle_grab {
            state.toggle_grab = false;
            state.grab_keyboard = !state.grab_keyboard;
            if state.grab_keyboard {
                if state.inhibitor.is_none()
                    && let (Some(mgr), Some(seat)) = (&state.inhibit_mgr, &state.seat)
                {
                    state.inhibitor = Some(mgr.inhibit_shortcuts(&surface, seat, &qh, ()));
                }
            } else if let Some(inh) = state.inhibitor.take() {
                inh.destroy();
            }
            let _ = conn.flush();
        }
        if state.size_changed {
            state.size_changed = false;
            let (pw, ph) = state.physical_extent();
            if let Some(vp) = &state.viewport
                && state.logical_w > 0
                && state.logical_h > 0
            {
                vp.set_destination(state.logical_w as i32, state.logical_h as i32);
            }
            let _ = swapchain.recreate(&vk_ctx, pw, ph);
            if disp_ready {
                let mons = build_virtual_monitors(pw, ph, state.scale_percent(), split_env.as_deref());
                rdp.send_display_layout(&mons);
            }
            need_present = gpu_comp.desktop.is_some();
        }

        // Coalesce all pending RDP events before presenting once!
        rdp.drain_wake();
        let mut batch_tiles: Vec<crate::rdp::DirtyTile> = Vec::new();
        let mut batch_size: Option<(u32, u32)> = None;
        let mut disconnected = false;
        while let Ok(ev) = rdp.rx.try_recv() {
            match ev {
                RdpEvent::Resize { width, height } => {
                    state.desktop_w = width.max(1);
                    state.desktop_h = height.max(1);
                }
                RdpEvent::GdiTiles { width, height, tiles } => {
                    state.desktop_w = width.max(1);
                    state.desktop_h = height.max(1);
                    if batch_size.is_some_and(|sz| sz != (width, height)) {
                        batch_tiles.clear();
                        pending_damage.clear();
                    }
                    batch_size = Some((width, height));
                    for t in tiles {
                        pending_damage.push(t.rect);
                        batch_tiles.push(t);
                    }
                }
                RdpEvent::FrameStart { frame_id, timestamp, received_at } => {
                    current_frame = Some((frame_id, timestamp, received_at));
                }
                RdpEvent::FrameEnd { frame_id } => {
                    if let Some((fid, ts, started)) = current_frame.take()
                        && fid == frame_id
                    {
                        let elapsed_ms = started.elapsed().as_millis().min(u16::MAX as u128) as u16;
                        rdp.send_qoe_ack(fid, ts, elapsed_ms, 1);
                    }
                }
                RdpEvent::CursorSet { bgra, width, height, hot_x, hot_y } => {
                    state.apply_cursor(&qh, &bgra, width, height, hot_x, hot_y);
                    let _ = conn.flush();
                }
                RdpEvent::CursorNull => {
                    state.hide_cursor();
                    let _ = conn.flush();
                }
                RdpEvent::CursorDefault => {}
                RdpEvent::DispReady { .. } => {
                    disp_ready = true;
                    let (pw, ph) = state.physical_extent();
                    let mons = build_virtual_monitors(pw, ph, state.scale_percent(), split_env.as_deref());
                    rdp.send_display_layout(&mons);
                }
                RdpEvent::Disconnected { exit_code: code } => {
                    exit_code = code;
                    disconnected = true;
                }
            }
        }
        if disconnected {
            break;
        }

        if let Some((w, h)) = batch_size
            && !batch_tiles.is_empty()
        {
            if let Err(e) = gpu_comp.upload_bgra_tiles(&vk_ctx, w, h, &batch_tiles) {
                tracing::warn!("Vulkan dirty-tile upload error: {e}");
            } else {
                need_present = true;
            }
        }

        if need_present
            && let Some(desktop) = &gpu_comp.desktop
        {
            match swapchain.present(&vk_ctx, desktop, &pending_damage) {
                Ok(true) => {
                    let (pw, ph) = state.physical_extent();
                    let _ = swapchain.recreate(&vk_ctx, pw, ph);
                }
                Ok(false) => {}
                Err(e) => tracing::warn!("Vulkan present error: {e}"),
            }
            pending_damage.clear();
            need_present = false;
        }

        // Sleep cleanly on both Wayland fd and FreeRDP wakeup eventfd (0% idle CPU!).
        if let Some(guard) = event_queue.prepare_read() {
            let mut fds = [
                libc::pollfd { fd: wl_fd, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: rdp_fd, events: libc::POLLIN, revents: 0 },
            ];
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 100) };
            if rc > 0 && (fds[0].revents & libc::POLLIN) != 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }
    }

    let stop_code = rdp.stop();
    if exit_code == 0 {
        exit_code = stop_code;
    }
    if let Some(inh) = state.inhibitor.take() {
        inh.destroy();
    }
    gpu_comp.destroy(&vk_ctx.device);
    swapchain.destroy(&vk_ctx.device);
    exit_code
}

/* --- Wayland protocol Dispatch implementations --------------------------- */

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind(name, version.min(5), qh, ()));
                }
                "wp_viewporter" => {
                    state.viewporter = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_fractional_scale_manager_v1" => {
                    state.fractional_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                    state.inhibit_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wl_seat" => {
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                "wl_output" => {
                    let _: wl_output::WlOutput = registry.bind(name, version.min(4), qh, ());
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode { flags, width, height, .. } = event
            && let WEnum::Value(f) = flags
            && f.contains(wl_output::Mode::Current)
            && width > 0
            && height > 0
        {
            state.output_phys_w = width as u32;
            state.output_phys_h = height as u32;
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WaylandState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for WaylandState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.configured = true;
            if let Some(s) = &state.surface {
                s.commit();
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if width > 0 && height > 0 {
                    let nw = width as u32;
                    let nh = height as u32;
                    if nw != state.logical_w || nh != state.logical_h {
                        state.logical_w = nw;
                        state.logical_h = nh;
                        state.size_changed = true;
                    }
                }
            }
            xdg_toplevel::Event::Close => {
                state.closed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale > 0
            && scale != state.scale_120
        {
            state.scale_120 = scale;
            state.size_changed = true;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event {
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter { serial, surface_x, surface_y, .. } => {
                state.pointer_enter_serial = serial;
                state.pointer_x = surface_x;
                state.pointer_y = surface_y;
                let (x, y) = state.map_pointer_to_rdp();
                state.pending_mouse.push((false, PTR_FLAGS_MOVE, x, y));
            }
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                state.pointer_x = surface_x;
                state.pointer_y = surface_y;
                let (x, y) = state.map_pointer_to_rdp();
                state.pending_mouse.push((false, PTR_FLAGS_MOVE, x, y));
            }
            wl_pointer::Event::Button { button, state: btn_state, .. } => {
                let down = matches!(btn_state, WEnum::Value(wl_pointer::ButtonState::Pressed));
                let (x, y) = state.map_pointer_to_rdp();
                match button {
                    0x110 => state.pending_mouse.push((false, PTR_FLAGS_BUTTON1 | if down { PTR_FLAGS_DOWN } else { 0 }, x, y)),
                    0x111 => state.pending_mouse.push((false, PTR_FLAGS_BUTTON2 | if down { PTR_FLAGS_DOWN } else { 0 }, x, y)),
                    0x112 => state.pending_mouse.push((false, PTR_FLAGS_BUTTON3 | if down { PTR_FLAGS_DOWN } else { 0 }, x, y)),
                    0x113 => state.pending_mouse.push((true, PTR_XFLAGS_BUTTON1 | if down { PTR_XFLAGS_DOWN } else { 0 }, x, y)),
                    0x114 => state.pending_mouse.push((true, PTR_XFLAGS_BUTTON2 | if down { PTR_XFLAGS_DOWN } else { 0 }, x, y)),
                    _ => {}
                }
            }
            wl_pointer::Event::Axis { axis: WEnum::Value(axis), value, .. } => {
                let (x, y) = state.map_pointer_to_rdp();
                let steps = ((value.abs() / 15.0) * 120.0).round().clamp(1.0, 255.0) as u16;
                let base = match axis {
                    wl_pointer::Axis::VerticalScroll => PTR_FLAGS_WHEEL,
                    wl_pointer::Axis::HorizontalScroll => PTR_FLAGS_HWHEEL,
                    _ => return,
                };
                // Wayland vertical positive = down = negative RDP wheel rotation.
                let neg = match axis {
                    wl_pointer::Axis::VerticalScroll => value > 0.0,
                    wl_pointer::Axis::HorizontalScroll => value < 0.0,
                    _ => false,
                };
                let flags = base | if neg { PTR_FLAGS_WHEEL_NEGATIVE | ((256 - steps) & 0xFF) } else { steps & 0xFF };
                state.pending_mouse.push((false, flags, x, y));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Leave { .. } => {
                // Release any currently held keys so modifiers never stick in Windows on Alt+Tab.
                state.rctrl_down = false;
                for (ext_flag, sc) in state.held_keys.drain(..) {
                    state.pending_keys.push((KBD_FLAGS_RELEASE | ext_flag, sc));
                }
            }
            wl_keyboard::Event::Modifiers { mods_locked, .. } => {
                // Standard XKB lock bits: bit 1 = CapsLock, bit 4 = NumLock.
                let mut sync = 0u32;
                if (mods_locked & 0x02) != 0 {
                    sync |= 0x04; // KBD_SYNC_CAPS_LOCK
                }
                if (mods_locked & 0x10) != 0 {
                    sync |= 0x02; // KBD_SYNC_NUM_LOCK
                }
                state.pending_locks = Some(sync);
            }
            wl_keyboard::Event::Key { key, state: key_state, .. } => {
                let pressed = matches!(key_state, WEnum::Value(wl_keyboard::KeyState::Pressed));
                if key == 97 {
                    // Right Ctrl (KEY_RIGHTCTRL)
                    state.rctrl_down = pressed;
                }
                // Right Ctrl shortcuts matching CloudRDPApp's SDL defaults:
                // + Enter = fullscreen, + M = minimize, + G = toggle grab, + D = disconnect
                if state.rctrl_down && pressed {
                    match key {
                        28 => {
                            state.toggle_fullscreen = true;
                            return;
                        }
                        50 => {
                            state.minimize_requested = true;
                            return;
                        }
                        34 => {
                            state.toggle_grab = true;
                            return;
                        }
                        32 => {
                            state.disconnect_requested = true;
                            return;
                        }
                        _ => {}
                    }
                }
                if let Some((scancode, extended)) = evdev_to_rdp_scancode(key) {
                    let ext_flag = if extended { KBD_FLAGS_EXTENDED } else { 0 };
                    let flags = if pressed { KBD_FLAGS_DOWN } else { KBD_FLAGS_RELEASE } | ext_flag;
                    if pressed {
                        if !state.held_keys.contains(&(ext_flag, scancode)) {
                            state.held_keys.push((ext_flag, scancode));
                        }
                    } else {
                        state.held_keys.retain(|k| *k != (ext_flag, scancode));
                    }
                    state.pending_keys.push((flags, scancode));
                }
            }
            _ => {}
        }
    }
}

macro_rules! ignore_dispatch {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Dispatch<$ty, ()> for WaylandState {
                fn event(
                    _: &mut Self,
                    _: &$ty,
                    _: <$ty as Proxy>::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {}
            }
        )*
    };
}

ignore_dispatch!(
    wl_compositor::WlCompositor,
    wl_surface::WlSurface,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    wp_viewporter::WpViewporter,
    wp_viewport::WpViewport,
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
);

/// Translate Linux evdev keycodes (`input-event-codes.h`) directly into PC/AT Set-1
/// RDP scancodes (`(scancode, is_extended)`).
pub fn evdev_to_rdp_scancode(evdev: u32) -> Option<(u8, bool)> {
    // Keys 1..=88 map 1:1 to standard PC/AT Set-1 non-extended scancodes!
    if (1..=88).contains(&evdev) {
        return Some((evdev as u8, false));
    }
    let mapped = match evdev {
        96 => (0x1C, true),  // KPENTER
        97 => (0x1D, true),  // RIGHTCTRL
        98 => (0x35, true),  // KPSLASH
        99 => (0x37, true),  // SYSRQ / PrintScreen
        100 => (0x38, true), // RIGHTALT
        102 => (0x47, true), // HOME
        103 => (0x48, true), // UP
        104 => (0x49, true), // PAGEUP
        105 => (0x4B, true), // LEFT
        106 => (0x4D, true), // RIGHT
        107 => (0x4F, true), // END
        108 => (0x50, true), // DOWN
        109 => (0x51, true), // PAGEDOWN
        110 => (0x52, true), // INSERT
        111 => (0x53, true), // DELETE
        125 => (0x5B, true), // LEFTMETA (Win)
        126 => (0x5C, true), // RIGHTMETA (Win)
        127 => (0x5D, true), // COMPOSE / Menu
        _ => return None,
    };
    Some(mapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_evdev_keys_to_rdp_scancodes() {
        assert_eq!(evdev_to_rdp_scancode(1), Some((0x01, false))); // Esc
        assert_eq!(evdev_to_rdp_scancode(28), Some((0x1C, false))); // Enter
        assert_eq!(evdev_to_rdp_scancode(97), Some((0x1D, true))); // Right Ctrl
        assert_eq!(evdev_to_rdp_scancode(103), Some((0x48, true))); // Up Arrow
        assert_eq!(evdev_to_rdp_scancode(125), Some((0x5B, true))); // Left Super/Win
    }
}
