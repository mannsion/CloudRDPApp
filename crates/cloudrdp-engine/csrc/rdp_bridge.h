#ifndef CLOUDRDP_RDP_BRIDGE_H
#define CLOUDRDP_RDP_BRIDGE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct CloudRdpBridge CloudRdpBridge;

typedef struct {
    int32_t x;
    int32_t y;
    int32_t width;
    int32_t height;
    uint32_t physical_width;
    uint32_t physical_height;
    uint32_t desktop_scale_factor;
    uint32_t device_scale_factor;
    uint32_t orientation;
    bool is_primary;
} CloudRdpMonitor;

typedef struct {
    uint16_t left;
    uint16_t top;
    uint16_t right;
    uint16_t bottom;
} CloudRdpRect;

typedef struct {
    uint16_t surface_id;
    uint16_t codec_id;
    uint8_t lc;
    const uint8_t* stream0_data;
    uint32_t stream0_len;
    const CloudRdpRect* stream0_rects;
    uint32_t stream0_rect_count;
    const uint8_t* stream1_data;
    uint32_t stream1_len;
    const CloudRdpRect* stream1_rects;
    uint32_t stream1_rect_count;
} CloudRdpAvcCommand;

typedef struct {
    /* Called when the desktop framebuffer size changes (initial post-connect or ResetGraphics). */
    void (*on_resize)(void* user, uint32_t width, uint32_t height);

    /* Called when GDI / non-AVC updates have dirtied regions of the primary BGRA framebuffer.
     * `bgra` points to `height * stride` bytes in PIXEL_FORMAT_BGRA32 (valid during callback). */
    void (*on_gdi_update)(void* user,
                          const uint8_t* bgra,
                          uint32_t width,
                          uint32_t height,
                          uint32_t stride,
                          const CloudRdpRect* rects,
                          uint32_t rect_count);

    /* Optional zero-copy AVC hook. Return true if the Vulkan Video decoder handled the command
     * directly on GPU; return false to fall back to FreeRDP's slice-threaded decoder + on_gdi_update. */
    bool (*on_avc_command)(void* user, const CloudRdpAvcCommand* cmd);

    /* Surface lifecycle hooks for GPU surface tracking and QoE frame timing. */
    void (*on_surface_create)(void* user, uint16_t surface_id, uint16_t width, uint16_t height);
    void (*on_surface_delete)(void* user, uint16_t surface_id);
    void (*on_surface_map)(void* user, uint16_t surface_id, uint32_t origin_x, uint32_t origin_y);
    void (*on_frame_start)(void* user, uint32_t frame_id, uint32_t timestamp);
    void (*on_frame_end)(void* user, uint32_t frame_id);

    /* Hardware mouse pointer bitmap (BGRA32, width*height*4 bytes). */
    void (*on_cursor_set)(void* user,
                          const uint8_t* bgra,
                          uint32_t width,
                          uint32_t height,
                          uint32_t hot_x,
                          uint32_t hot_y);
    void (*on_cursor_null)(void* user);
    void (*on_cursor_default)(void* user);

    /* DisplayControl (MS-RDPEDISP) channel became ready. */
    void (*on_disp_ready)(void* user, uint32_t max_monitors);

    /* Session ended (reason = FreeRDP exit code). */
    void (*on_disconnected)(void* user, int32_t exit_code);
} CloudRdpCallbacks;

/* Return FreeRDP's compiled version string (e.g. "3.33.1"). */
const char* cloudrdp_bridge_freerdp_version(void);

/* Parse arguments (including /args-from:fd:3) and start the RDP worker thread.
 * `initial_width`/`initial_height`/`initial_scale` apply when fullscreen or when no /size is given.
 * Returns NULL on parse/init error and writes `out_exit_code`. */
CloudRdpBridge* cloudrdp_bridge_start(int argc,
                                      char** argv,
                                      uint32_t initial_width,
                                      uint32_t initial_height,
                                      uint32_t initial_scale,
                                      const CloudRdpMonitor* initial_monitors,
                                      uint32_t initial_monitor_count,
                                      const CloudRdpCallbacks* callbacks,
                                      void* userdata,
                                      int32_t* out_exit_code);

/* Input injection (thread-safe via FreeRDP's input queue). */
bool cloudrdp_bridge_send_mouse(CloudRdpBridge* bridge, uint16_t flags, uint16_t x, uint16_t y);
bool cloudrdp_bridge_send_extended_mouse(CloudRdpBridge* bridge, uint16_t flags, uint16_t x, uint16_t y);
bool cloudrdp_bridge_send_key(CloudRdpBridge* bridge, uint16_t flags, uint8_t scancode);
bool cloudrdp_bridge_send_unicode(CloudRdpBridge* bridge, uint16_t flags, uint16_t codepoint);
bool cloudrdp_bridge_send_sync_locks(CloudRdpBridge* bridge, uint32_t flags);

/* Send dynamic monitor layout over MS-RDPEDISP. */
bool cloudrdp_bridge_send_display_layout(CloudRdpBridge* bridge,
                                         const CloudRdpMonitor* monitors,
                                         uint32_t count);

/* Send RDPGFX_QOE_FRAME_ACKNOWLEDGE_PDU with actual decode/present timing. */
bool cloudrdp_bridge_send_qoe_ack(CloudRdpBridge* bridge,
                                  uint32_t frame_id,
                                  uint32_t timestamp,
                                  uint16_t time_diff_se,
                                  uint16_t time_diff_edr);

/* Query parsed flags after startup. */
bool cloudrdp_bridge_is_fullscreen(const CloudRdpBridge* bridge);
void cloudrdp_bridge_desktop_size(const CloudRdpBridge* bridge, uint32_t* out_w, uint32_t* out_h);
const char* cloudrdp_bridge_window_title(const CloudRdpBridge* bridge);
bool cloudrdp_bridge_grab_keyboard(const CloudRdpBridge* bridge);

/* Stop session, join worker thread, return FreeRDP exit code, and free bridge. */
int32_t cloudrdp_bridge_stop_and_free(CloudRdpBridge* bridge);

#ifdef __cplusplus
}
#endif

#endif /* CLOUDRDP_RDP_BRIDGE_H */
