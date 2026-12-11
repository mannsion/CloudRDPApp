//! Safe Rust FFI bridge to `csrc/rdp_bridge.c` (libfreerdp3).

#![allow(dead_code)]

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::mpsc;

use crate::vulkan::compositor::DirtyRect;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CloudRdpMonitor {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub physical_width: u32,
    pub physical_height: u32,
    pub desktop_scale_factor: u32,
    pub device_scale_factor: u32,
    pub orientation: u32,
    pub is_primary: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CloudRdpRect {
    left: u16,
    top: u16,
    right: u16,
    bottom: u16,
}

#[repr(C)]
struct CloudRdpAvcCommand {
    surface_id: u16,
    codec_id: u16,
    lc: u8,
    stream0_data: *const u8,
    stream0_len: u32,
    stream0_rects: *const CloudRdpRect,
    stream0_rect_count: u32,
    stream1_data: *const u8,
    stream1_len: u32,
    stream1_rects: *const CloudRdpRect,
    stream1_rect_count: u32,
}

#[repr(C)]
struct CloudRdpCallbacks {
    on_resize: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
    on_gdi_update: Option<
        unsafe extern "C" fn(*mut c_void, *const u8, u32, u32, u32, *const CloudRdpRect, u32),
    >,
    on_avc_command: Option<unsafe extern "C" fn(*mut c_void, *const CloudRdpAvcCommand) -> bool>,
    on_surface_create: Option<unsafe extern "C" fn(*mut c_void, u16, u16, u16)>,
    on_surface_delete: Option<unsafe extern "C" fn(*mut c_void, u16)>,
    on_surface_map: Option<unsafe extern "C" fn(*mut c_void, u16, u32, u32)>,
    on_frame_start: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
    on_frame_end: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    on_cursor_set: Option<unsafe extern "C" fn(*mut c_void, *const u8, u32, u32, u32, u32)>,
    on_cursor_null: Option<unsafe extern "C" fn(*mut c_void)>,
    on_cursor_default: Option<unsafe extern "C" fn(*mut c_void)>,
    on_disp_ready: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    on_disconnected: Option<unsafe extern "C" fn(*mut c_void, i32)>,
}

#[repr(C)]
struct CloudRdpBridge {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    fn cloudrdp_bridge_freerdp_version() -> *const c_char;
    fn cloudrdp_bridge_start(
        argc: c_int,
        argv: *mut *mut c_char,
        initial_width: u32,
        initial_height: u32,
        initial_scale: u32,
        initial_monitors: *const CloudRdpMonitor,
        initial_monitor_count: u32,
        callbacks: *const CloudRdpCallbacks,
        userdata: *mut c_void,
        out_exit_code: *mut i32,
    ) -> *mut CloudRdpBridge;
    fn cloudrdp_bridge_send_mouse(bridge: *mut CloudRdpBridge, flags: u16, x: u16, y: u16) -> bool;
    fn cloudrdp_bridge_send_extended_mouse(
        bridge: *mut CloudRdpBridge,
        flags: u16,
        x: u16,
        y: u16,
    ) -> bool;
    fn cloudrdp_bridge_send_key(bridge: *mut CloudRdpBridge, flags: u16, scancode: u8) -> bool;
    fn cloudrdp_bridge_send_unicode(
        bridge: *mut CloudRdpBridge,
        flags: u16,
        codepoint: u16,
    ) -> bool;
    fn cloudrdp_bridge_send_sync_locks(bridge: *mut CloudRdpBridge, flags: u32) -> bool;
    fn cloudrdp_bridge_send_display_layout(
        bridge: *mut CloudRdpBridge,
        monitors: *const CloudRdpMonitor,
        count: u32,
    ) -> bool;
    fn cloudrdp_bridge_send_qoe_ack(
        bridge: *mut CloudRdpBridge,
        frame_id: u32,
        timestamp: u32,
        time_diff_se: u16,
        time_diff_edr: u16,
    ) -> bool;
    fn cloudrdp_bridge_is_fullscreen(bridge: *const CloudRdpBridge) -> bool;
    fn cloudrdp_bridge_desktop_size(
        bridge: *const CloudRdpBridge,
        out_w: *mut u32,
        out_h: *mut u32,
    );
    fn cloudrdp_bridge_window_title(bridge: *const CloudRdpBridge) -> *const c_char;
    fn cloudrdp_bridge_grab_keyboard(bridge: *const CloudRdpBridge) -> bool;
    fn cloudrdp_bridge_stop_and_free(bridge: *mut CloudRdpBridge) -> i32;
}

/// Return the linked FreeRDP library version string (e.g. `"3.33.1"`).
pub fn freerdp_version() -> String {
    unsafe { CStr::from_ptr(cloudrdp_bridge_freerdp_version()) }
        .to_string_lossy()
        .into_owned()
}

/// Tightly packed dirty BGRA rectangle copied out of FreeRDP's primary buffer.
pub struct DirtyTile {
    pub rect: DirtyRect,
    /// `rect.width() * rect.height() * 4` bytes in `PIXEL_FORMAT_BGRA32`.
    pub pixels: Vec<u8>,
}

/// Events posted from FreeRDP worker threads to the main Wayland+Vulkan loop.
pub enum RdpEvent {
    Resize {
        width: u32,
        height: u32,
    },
    /// Tightly packed dirty BGRA tiles (copies only changed rectangles, never the full 66 MB framebuffer).
    GdiTiles {
        width: u32,
        height: u32,
        tiles: Vec<DirtyTile>,
    },
    FrameStart {
        frame_id: u32,
        timestamp: u32,
        received_at: std::time::Instant,
    },
    FrameEnd {
        frame_id: u32,
    },
    CursorSet {
        bgra: Vec<u8>,
        width: u32,
        height: u32,
        hot_x: u32,
        hot_y: u32,
    },
    CursorNull,
    CursorDefault,
    DispReady {
        max_monitors: u32,
    },
    Disconnected {
        exit_code: i32,
    },
}

struct CallbackState {
    tx: mpsc::Sender<RdpEvent>,
    wake_fd: i32,
}

impl CallbackState {
    fn send(&self, ev: RdpEvent) {
        if self.tx.send(ev).is_ok() {
            let one: u64 = 1;
            unsafe {
                libc::write(self.wake_fd, (&one as *const u64).cast(), 8);
            }
        }
    }
}

unsafe extern "C" fn cb_resize(user: *mut c_void, width: u32, height: u32) {
    let state = unsafe { &*(user as *const CallbackState) };
    state.send(RdpEvent::Resize { width, height });
}

unsafe extern "C" fn cb_gdi_update(
    user: *mut c_void,
    bgra: *const u8,
    width: u32,
    height: u32,
    stride: u32,
    rects: *const CloudRdpRect,
    rect_count: u32,
) {
    if bgra.is_null() || width == 0 || height == 0 || stride == 0 {
        return;
    }
    let state = unsafe { &*(user as *const CallbackState) };
    let rect_slice = if !rects.is_null() && rect_count > 0 {
        unsafe { std::slice::from_raw_parts(rects, rect_count as usize) }
    } else {
        &[]
    };
    let dirty: Vec<DirtyRect> = rect_slice
        .iter()
        .map(|r| DirtyRect {
            left: u32::from(r.left),
            top: u32::from(r.top),
            right: u32::from(r.right),
            bottom: u32::from(r.bottom),
        })
        .collect();

    let total = stride as usize * height as usize;
    let src = unsafe { std::slice::from_raw_parts(bgra, total) };
    let mut tiles = Vec::with_capacity(dirty.len().max(1));
    let iter_rects = if dirty.is_empty() {
        vec![DirtyRect { left: 0, top: 0, right: width, bottom: height }]
    } else {
        dirty
    };
    for r in iter_rects {
        let left = r.left.min(width);
        let top = r.top.min(height);
        let right = r.right.min(width);
        let bottom = r.bottom.min(height);
        let rw = right.saturating_sub(left);
        let rh = bottom.saturating_sub(top);
        if rw == 0 || rh == 0 {
            continue;
        }
        let row_bytes = rw as usize * 4;
        let mut pixels = vec![0u8; row_bytes * rh as usize];
        for row in 0..rh {
            let src_off = (top + row) as usize * stride as usize + left as usize * 4;
            let dst_off = row as usize * row_bytes;
            if src_off + row_bytes <= src.len() {
                pixels[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&src[src_off..src_off + row_bytes]);
            }
        }
        tiles.push(DirtyTile {
            rect: DirtyRect { left, top, right, bottom },
            pixels,
        });
    }
    if !tiles.is_empty() {
        state.send(RdpEvent::GdiTiles { width, height, tiles });
    }
}

unsafe extern "C" fn cb_frame_start(user: *mut c_void, frame_id: u32, timestamp: u32) {
    let state = unsafe { &*(user as *const CallbackState) };
    state.send(RdpEvent::FrameStart {
        frame_id,
        timestamp,
        received_at: std::time::Instant::now(),
    });
}

unsafe extern "C" fn cb_frame_end(user: *mut c_void, frame_id: u32) {
    let state = unsafe { &*(user as *const CallbackState) };
    state.send(RdpEvent::FrameEnd { frame_id });
}

unsafe extern "C" fn cb_cursor_set(
    user: *mut c_void,
    bgra: *const u8,
    width: u32,
    height: u32,
    hot_x: u32,
    hot_y: u32,
) {
    if bgra.is_null() || width == 0 || height == 0 {
        return;
    }
    let state = unsafe { &*(user as *const CallbackState) };
    let len = width as usize * height as usize * 4;
    let data = unsafe { std::slice::from_raw_parts(bgra, len) }.to_vec();
    state.send(RdpEvent::CursorSet { bgra: data, width, height, hot_x, hot_y });
}

unsafe extern "C" fn cb_cursor_null(user: *mut c_void) {
    let state = unsafe { &*(user as *const CallbackState) };
    state.send(RdpEvent::CursorNull);
}

unsafe extern "C" fn cb_cursor_default(user: *mut c_void) {
    let state = unsafe { &*(user as *const CallbackState) };
    state.send(RdpEvent::CursorDefault);
}

unsafe extern "C" fn cb_disp_ready(user: *mut c_void, max_monitors: u32) {
    let state = unsafe { &*(user as *const CallbackState) };
    state.send(RdpEvent::DispReady { max_monitors });
}

unsafe extern "C" fn cb_disconnected(user: *mut c_void, exit_code: i32) {
    let state = unsafe { &*(user as *const CallbackState) };
    state.send(RdpEvent::Disconnected { exit_code });
}

/// Active FreeRDP session handle.
pub struct RdpSession {
    raw: *mut CloudRdpBridge,
    _cb_state: Box<CallbackState>,
    pub rx: mpsc::Receiver<RdpEvent>,
    wake_fd: OwnedFd,
}

impl RdpSession {
    pub fn start(
        args: &[String],
        initial_width: u32,
        initial_height: u32,
        initial_scale: u32,
        initial_monitors: &[CloudRdpMonitor],
    ) -> Result<Self, i32> {
        let raw_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(131);
        }
        let wake_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let (tx, rx) = mpsc::channel();
        let cb_state = Box::new(CallbackState { tx, wake_fd: wake_fd.as_raw_fd() });
        let user_ptr = (&*cb_state as *const CallbackState) as *mut c_void;

        let callbacks = CloudRdpCallbacks {
            on_resize: Some(cb_resize),
            on_gdi_update: Some(cb_gdi_update),
            on_avc_command: None, // Hybrid path: GDI/slice-threaded decode -> GPU dirty-rect upload
            on_surface_create: None,
            on_surface_delete: None,
            on_surface_map: None,
            on_frame_start: Some(cb_frame_start),
            on_frame_end: Some(cb_frame_end),
            on_cursor_set: Some(cb_cursor_set),
            on_cursor_null: Some(cb_cursor_null),
            on_cursor_default: Some(cb_cursor_default),
            on_disp_ready: Some(cb_disp_ready),
            on_disconnected: Some(cb_disconnected),
        };

        let c_args: Vec<CString> = args
            .iter()
            .map(|a| CString::new(a.as_str()).unwrap_or_else(|_| CString::new("").unwrap()))
            .collect();
        let mut argv: Vec<*mut c_char> = c_args.iter().map(|s| s.as_ptr() as *mut c_char).collect();
        let mut exit_code = 0i32;

        let raw = unsafe {
            cloudrdp_bridge_start(
                argv.len() as c_int,
                argv.as_mut_ptr(),
                initial_width,
                initial_height,
                initial_scale,
                if initial_monitors.is_empty() { std::ptr::null() } else { initial_monitors.as_ptr() },
                initial_monitors.len() as u32,
                &callbacks,
                user_ptr,
                &mut exit_code,
            )
        };
        if raw.is_null() {
            return Err(exit_code);
        }

        Ok(Self { raw, _cb_state: cb_state, rx, wake_fd })
    }

    pub fn wake_fd(&self) -> i32 {
        self.wake_fd.as_raw_fd()
    }

    pub fn drain_wake(&self) {
        let mut val: u64 = 0;
        unsafe {
            libc::read(self.wake_fd.as_raw_fd(), (&mut val as *mut u64).cast(), 8);
        }
    }

    pub fn is_fullscreen(&self) -> bool {
        unsafe { cloudrdp_bridge_is_fullscreen(self.raw) }
    }

    pub fn desktop_size(&self) -> (u32, u32) {
        let mut w = 0u32;
        let mut h = 0u32;
        unsafe { cloudrdp_bridge_desktop_size(self.raw, &mut w, &mut h) };
        (w.max(1), h.max(1))
    }

    pub fn window_title(&self) -> String {
        unsafe { CStr::from_ptr(cloudrdp_bridge_window_title(self.raw)) }
            .to_string_lossy()
            .into_owned()
    }

    pub fn grab_keyboard(&self) -> bool {
        unsafe { cloudrdp_bridge_grab_keyboard(self.raw) }
    }

    pub fn send_mouse(&self, flags: u16, x: u16, y: u16) {
        unsafe {
            cloudrdp_bridge_send_mouse(self.raw, flags, x, y);
        }
    }

    pub fn send_extended_mouse(&self, flags: u16, x: u16, y: u16) {
        unsafe {
            cloudrdp_bridge_send_extended_mouse(self.raw, flags, x, y);
        }
    }

    pub fn send_key(&self, flags: u16, scancode: u8) {
        unsafe {
            cloudrdp_bridge_send_key(self.raw, flags, scancode);
        }
    }

    pub fn send_sync_locks(&self, flags: u32) {
        unsafe {
            cloudrdp_bridge_send_sync_locks(self.raw, flags);
        }
    }

    pub fn send_display_layout(&self, monitors: &[CloudRdpMonitor]) {
        if monitors.is_empty() {
            return;
        }
        unsafe {
            cloudrdp_bridge_send_display_layout(self.raw, monitors.as_ptr(), monitors.len() as u32);
        }
    }

    pub fn send_qoe_ack(&self, frame_id: u32, timestamp: u32, diff_se: u16, diff_edr: u16) {
        unsafe {
            cloudrdp_bridge_send_qoe_ack(self.raw, frame_id, timestamp, diff_se, diff_edr);
        }
    }

    pub fn stop(mut self) -> i32 {
        let ptr = std::mem::replace(&mut self.raw, std::ptr::null_mut());
        if ptr.is_null() {
            return 0;
        }
        unsafe { cloudrdp_bridge_stop_and_free(ptr) }
    }
}

impl Drop for RdpSession {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                cloudrdp_bridge_stop_and_free(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

/// Split a single wide display into contiguous virtual monitors (matching
/// `FREERDP_SDL_SPLIT_MONITORS=auto|2|3|...`) with even widths for `[MS-RDPEDISP]`.
pub fn build_virtual_monitors(
    width: u32,
    height: u32,
    scale_percent: u32,
    split_env: Option<&str>,
) -> Vec<CloudRdpMonitor> {
    let base = CloudRdpMonitor {
        x: 0,
        y: 0,
        width: (width & !1) as i32,
        height: height as i32,
        physical_width: 0,
        physical_height: 0,
        desktop_scale_factor: scale_percent.clamp(100, 500),
        device_scale_factor: nearest_device_scale(scale_percent),
        orientation: 0,
        is_primary: true,
    };

    let count = match split_env.map(str::trim) {
        None | Some("") => 1,
        Some(v) if v.eq_ignore_ascii_case("auto") => {
            if width <= 4096 { 1 } else { width.div_ceil(4096).clamp(2, 16) }
        }
        Some(v) if v.eq_ignore_ascii_case("off") || v == "0" || v == "1" => 1,
        Some(v) => v.parse::<u32>().ok().filter(|&n| (2..=16).contains(&n)).unwrap_or(1),
    };

    let even_w = width & !1;
    if count <= 1 || height < 200 || even_w < count * 200 {
        return vec![base];
    }

    let pairs = even_w / 2;
    let base_pairs = pairs / count;
    let rem_pairs = pairs % count;
    let mut cur_x = 0i32;
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let w = ((base_pairs + u32::from(i < rem_pairs)) * 2) as i32;
        out.push(CloudRdpMonitor {
            x: cur_x,
            width: w,
            is_primary: i == 0,
            ..base
        });
        cur_x += w;
    }
    out
}

fn nearest_device_scale(percent: u32) -> u32 {
    if percent >= 160 {
        180
    } else if percent >= 120 {
        140
    } else {
        100
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_dual_4k_ultrawide_into_two_even_4k_monitors() {
        let mons = build_virtual_monitors(7680, 2160, 125, Some("auto"));
        assert_eq!(mons.len(), 2);
        assert_eq!((mons[0].x, mons[0].width, mons[0].is_primary), (0, 3840, true));
        assert_eq!((mons[1].x, mons[1].width, mons[1].is_primary), (3840, 3840, false));
        assert_eq!(mons[0].desktop_scale_factor, 125);
        assert_eq!(mons[0].device_scale_factor, 140);
    }

    #[test]
    fn splits_three_monitors_with_even_widths_and_zero_gap() {
        let mons = build_virtual_monitors(5120, 1440, 100, Some("3"));
        assert_eq!(mons.len(), 3);
        let total: i32 = mons.iter().map(|m| m.width).sum();
        assert_eq!(total, 5120);
        for m in &mons {
            assert_eq!(m.width % 2, 0);
        }
        assert_eq!(mons[1].x, mons[0].width);
        assert_eq!(mons[2].x, mons[0].width + mons[1].width);
    }

    #[test]
    fn linked_freerdp_version_is_3_x() {
        let ver = freerdp_version();
        assert!(ver.starts_with("3."), "unexpected FreeRDP version: {ver}");
    }
}
