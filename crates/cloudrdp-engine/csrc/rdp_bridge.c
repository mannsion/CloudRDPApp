#include "rdp_bridge.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <winpr/crt.h>
#include <winpr/synch.h>
#include <winpr/thread.h>
#include <winpr/wlog.h>

#include <freerdp/client.h>
#include <freerdp/client/channels.h>
#include <freerdp/client/cmdline.h>
#include <freerdp/client/disp.h>
#include <freerdp/client/rdpgfx.h>
#include <freerdp/codec/color.h>
#include <freerdp/constants.h>
#include <freerdp/freerdp.h>
#include <freerdp/gdi/gdi.h>
#include <freerdp/gdi/gfx.h>
#include <freerdp/graphics.h>
#include <freerdp/input.h>
#include <freerdp/log.h>
#include <freerdp/settings.h>
#include <freerdp/version.h>

#define TAG CLIENT_TAG("cloudrdp")

typedef struct {
    rdpPointer pointer;
    uint8_t* bgra;
    uint32_t width;
    uint32_t height;
    uint32_t hot_x;
    uint32_t hot_y;
} CloudRdpPointer;

typedef struct {
    rdpClientContext common;
    CloudRdpBridge* bridge;
} CloudRdpClientContext;

struct CloudRdpBridge {
    rdpContext* rdp_ctx;
    CloudRdpCallbacks cb;
    void* userdata;

    uint32_t initial_width;
    uint32_t initial_height;
    uint32_t initial_scale;
    CloudRdpMonitor* initial_monitors;
    uint32_t initial_monitor_count;

    RdpgfxClientContext* gfx;
    pcRdpgfxResetGraphics orig_reset_graphics;
    pcRdpgfxCreateSurface orig_create_surface;
    pcRdpgfxDeleteSurface orig_delete_surface;
    pcRdpgfxMapSurfaceToOutput orig_map_surface;
    pcRdpgfxStartFrame orig_start_frame;
    pcRdpgfxEndFrame orig_end_frame;
    pcRdpgfxSurfaceCommand orig_surface_command;

    DispClientContext* disp;
    bool disp_ready;

    CRITICAL_SECTION lock;
    HANDLE thread;
    int32_t exit_code;
    bool stop_requested;
    char title_buf[256];
};

static CloudRdpBridge* bridge_from_context(rdpContext* ctx) {
    if (!ctx)
        return NULL;
    CloudRdpClientContext* cctx = (CloudRdpClientContext*)ctx;
    return cctx->bridge;
}

/* --- Pointer callbacks --------------------------------------------------- */

static BOOL bridge_pointer_new(rdpContext* context, rdpPointer* pointer) {
    if (!context || !pointer || !context->gdi)
        return FALSE;

    CloudRdpPointer* p = (CloudRdpPointer*)pointer;
    p->width = pointer->width;
    p->height = pointer->height;
    p->hot_x = pointer->xPos;
    p->hot_y = pointer->yPos;
    p->bgra = NULL;

    if (p->width == 0 || p->height == 0 || p->width > 512 || p->height > 512)
        return TRUE;

    const size_t size = (size_t)p->width * (size_t)p->height * 4u;
    p->bgra = (uint8_t*)calloc(1, size);
    if (!p->bgra)
        return FALSE;

    if (!freerdp_image_copy_from_pointer_data(
            p->bgra, PIXEL_FORMAT_BGRA32, p->width * 4u, 0, 0, p->width, p->height,
            pointer->xorMaskData, pointer->lengthXorMask,
            pointer->andMaskData, pointer->lengthAndMask,
            pointer->xorBpp, &context->gdi->palette)) {
        free(p->bgra);
        p->bgra = NULL;
        return FALSE;
    }
    return TRUE;
}

static void bridge_pointer_free(rdpContext* context, rdpPointer* pointer) {
    (void)context;
    if (!pointer)
        return;
    CloudRdpPointer* p = (CloudRdpPointer*)pointer;
    free(p->bgra);
    p->bgra = NULL;
}

static BOOL bridge_pointer_set(rdpContext* context, rdpPointer* pointer) {
    CloudRdpBridge* b = bridge_from_context(context);
    if (!b || !pointer)
        return TRUE;
    CloudRdpPointer* p = (CloudRdpPointer*)pointer;
    if (b->cb.on_cursor_set && p->bgra && p->width > 0 && p->height > 0) {
        b->cb.on_cursor_set(b->userdata, p->bgra, p->width, p->height, p->hot_x, p->hot_y);
    }
    return TRUE;
}

static BOOL bridge_pointer_set_null(rdpContext* context) {
    CloudRdpBridge* b = bridge_from_context(context);
    if (b && b->cb.on_cursor_null)
        b->cb.on_cursor_null(b->userdata);
    return TRUE;
}

static BOOL bridge_pointer_set_default(rdpContext* context) {
    CloudRdpBridge* b = bridge_from_context(context);
    if (b && b->cb.on_cursor_default)
        b->cb.on_cursor_default(b->userdata);
    return TRUE;
}

static BOOL bridge_pointer_set_position(rdpContext* context, UINT32 x, UINT32 y) {
    (void)context;
    (void)x;
    (void)y;
    return TRUE;
}

/* --- GDI paint callbacks ------------------------------------------------- */

static BOOL bridge_begin_paint(rdpContext* context) {
    if (!context || !context->gdi || !context->gdi->primary || !context->gdi->primary->hdc)
        return FALSE;
    HGDI_WND hwnd = context->gdi->primary->hdc->hwnd;
    if (hwnd && hwnd->invalid) {
        hwnd->invalid->null = TRUE;
        hwnd->ninvalid = 0;
    }
    return TRUE;
}

static BOOL bridge_end_paint(rdpContext* context) {
    CloudRdpBridge* b = bridge_from_context(context);
    if (!b || !context || !context->gdi || !context->gdi->primary || !context->gdi->primary->hdc)
        return TRUE;

    rdpGdi* gdi = context->gdi;
    HGDI_WND hwnd = gdi->primary->hdc->hwnd;
    if (!hwnd || !hwnd->invalid || hwnd->invalid->null || !gdi->primary_buffer)
        return TRUE;

    if (!b->cb.on_gdi_update)
        return TRUE;

    const INT32 n = hwnd->ninvalid;
    if (n <= 0) {
        CloudRdpRect full = { 0, 0, (uint16_t)gdi->width, (uint16_t)gdi->height };
        b->cb.on_gdi_update(b->userdata, gdi->primary_buffer,
                            (uint32_t)gdi->width, (uint32_t)gdi->height, gdi->stride,
                            &full, 1);
        hwnd->invalid->null = TRUE;
        hwnd->ninvalid = 0;
        return TRUE;
    }

    CloudRdpRect stack_rects[64];
    CloudRdpRect* rects = stack_rects;
    if (n > 64) {
        rects = (CloudRdpRect*)calloc((size_t)n, sizeof(CloudRdpRect));
        if (!rects)
            return FALSE;
    }

    uint32_t count = 0;
    for (INT32 i = 0; i < n; i++) {
        const GDI_RGN* r = &hwnd->cinvalid[i];
        if (r->null || r->w <= 0 || r->h <= 0)
            continue;
        int32_t left = r->x < 0 ? 0 : r->x;
        int32_t top = r->y < 0 ? 0 : r->y;
        int32_t right = r->x + r->w;
        int32_t bottom = r->y + r->h;
        if (right > gdi->width)
            right = gdi->width;
        if (bottom > gdi->height)
            bottom = gdi->height;
        if (right <= left || bottom <= top)
            continue;
        rects[count].left = (uint16_t)left;
        rects[count].top = (uint16_t)top;
        rects[count].right = (uint16_t)right;
        rects[count].bottom = (uint16_t)bottom;
        count++;
    }

    if (count > 0) {
        b->cb.on_gdi_update(b->userdata, gdi->primary_buffer,
                            (uint32_t)gdi->width, (uint32_t)gdi->height, gdi->stride,
                            rects, count);
    }

    if (rects != stack_rects)
        free(rects);

    hwnd->invalid->null = TRUE;
    hwnd->ninvalid = 0;
    return TRUE;
}

static BOOL bridge_desktop_resize(rdpContext* context) {
    CloudRdpBridge* b = bridge_from_context(context);
    if (!context || !context->gdi || !context->settings)
        return FALSE;

    const UINT32 w = freerdp_settings_get_uint32(context->settings, FreeRDP_DesktopWidth);
    const UINT32 h = freerdp_settings_get_uint32(context->settings, FreeRDP_DesktopHeight);
    if (!gdi_resize(context->gdi, w, h))
        return FALSE;

    if (b && b->cb.on_resize)
        b->cb.on_resize(b->userdata, w, h);
    return TRUE;
}

/* --- RDPGFX hybrid hooks ------------------------------------------------- */

static CloudRdpBridge* bridge_from_gfx(RdpgfxClientContext* gfx) {
    if (!gfx || !gfx->custom)
        return NULL;
    rdpGdi* gdi = (rdpGdi*)gfx->custom;
    return bridge_from_context(gdi->context);
}

static UINT bridge_gfx_reset_graphics(RdpgfxClientContext* gfx,
                                      const RDPGFX_RESET_GRAPHICS_PDU* pdu) {
    CloudRdpBridge* b = bridge_from_gfx(gfx);
    UINT rc = CHANNEL_RC_OK;
    if (b && b->orig_reset_graphics)
        rc = b->orig_reset_graphics(gfx, pdu);
    if (rc == CHANNEL_RC_OK && b && b->cb.on_resize && pdu)
        b->cb.on_resize(b->userdata, pdu->width, pdu->height);
    return rc;
}

static UINT bridge_gfx_create_surface(RdpgfxClientContext* gfx,
                                      const RDPGFX_CREATE_SURFACE_PDU* pdu) {
    CloudRdpBridge* b = bridge_from_gfx(gfx);
    UINT rc = CHANNEL_RC_OK;
    if (b && b->orig_create_surface)
        rc = b->orig_create_surface(gfx, pdu);
    if (rc == CHANNEL_RC_OK && b && b->cb.on_surface_create && pdu)
        b->cb.on_surface_create(b->userdata, pdu->surfaceId, pdu->width, pdu->height);
    return rc;
}

static UINT bridge_gfx_delete_surface(RdpgfxClientContext* gfx,
                                      const RDPGFX_DELETE_SURFACE_PDU* pdu) {
    CloudRdpBridge* b = bridge_from_gfx(gfx);
    if (b && b->cb.on_surface_delete && pdu)
        b->cb.on_surface_delete(b->userdata, pdu->surfaceId);
    if (b && b->orig_delete_surface)
        return b->orig_delete_surface(gfx, pdu);
    return CHANNEL_RC_OK;
}

static UINT bridge_gfx_map_surface(RdpgfxClientContext* gfx,
                                   const RDPGFX_MAP_SURFACE_TO_OUTPUT_PDU* pdu) {
    CloudRdpBridge* b = bridge_from_gfx(gfx);
    UINT rc = CHANNEL_RC_OK;
    if (b && b->orig_map_surface)
        rc = b->orig_map_surface(gfx, pdu);
    if (rc == CHANNEL_RC_OK && b && b->cb.on_surface_map && pdu)
        b->cb.on_surface_map(b->userdata, pdu->surfaceId, pdu->outputOriginX, pdu->outputOriginY);
    return rc;
}

static UINT bridge_gfx_start_frame(RdpgfxClientContext* gfx, const RDPGFX_START_FRAME_PDU* pdu) {
    CloudRdpBridge* b = bridge_from_gfx(gfx);
    if (b && b->cb.on_frame_start && pdu)
        b->cb.on_frame_start(b->userdata, pdu->frameId, pdu->timestamp);
    if (b && b->orig_start_frame)
        return b->orig_start_frame(gfx, pdu);
    return CHANNEL_RC_OK;
}

static UINT bridge_gfx_end_frame(RdpgfxClientContext* gfx, const RDPGFX_END_FRAME_PDU* pdu) {
    CloudRdpBridge* b = bridge_from_gfx(gfx);
    UINT rc = CHANNEL_RC_OK;
    if (b && b->orig_end_frame)
        rc = b->orig_end_frame(gfx, pdu);
    if (rc == CHANNEL_RC_OK && b && b->cb.on_frame_end && pdu)
        b->cb.on_frame_end(b->userdata, pdu->frameId);
    return rc;
}

static UINT bridge_gfx_surface_command(RdpgfxClientContext* gfx,
                                       const RDPGFX_SURFACE_COMMAND* cmd) {
    CloudRdpBridge* b = bridge_from_gfx(gfx);
    if (b && b->cb.on_avc_command && cmd && cmd->extra) {
        if (cmd->codecId == RDPGFX_CODECID_AVC420) {
            const RDPGFX_AVC420_BITMAP_STREAM* bs = (const RDPGFX_AVC420_BITMAP_STREAM*)cmd->extra;
            CloudRdpAvcCommand avc;
            memset(&avc, 0, sizeof(avc));
            avc.surface_id = (uint16_t)cmd->surfaceId;
            avc.codec_id = (uint16_t)cmd->codecId;
            avc.stream0_data = bs->data;
            avc.stream0_len = bs->length;
            avc.stream0_rects = (const CloudRdpRect*)bs->meta.regionRects;
            avc.stream0_rect_count = bs->meta.numRegionRects;
            if (b->cb.on_avc_command(b->userdata, &avc))
                return CHANNEL_RC_OK;
        } else if (cmd->codecId == RDPGFX_CODECID_AVC444 ||
                   cmd->codecId == RDPGFX_CODECID_AVC444v2) {
            const RDPGFX_AVC444_BITMAP_STREAM* bs = (const RDPGFX_AVC444_BITMAP_STREAM*)cmd->extra;
            CloudRdpAvcCommand avc;
            memset(&avc, 0, sizeof(avc));
            avc.surface_id = (uint16_t)cmd->surfaceId;
            avc.codec_id = (uint16_t)cmd->codecId;
            avc.lc = bs->LC;
            avc.stream0_data = bs->bitstream[0].data;
            avc.stream0_len = bs->bitstream[0].length;
            avc.stream0_rects = (const CloudRdpRect*)bs->bitstream[0].meta.regionRects;
            avc.stream0_rect_count = bs->bitstream[0].meta.numRegionRects;
            avc.stream1_data = bs->bitstream[1].data;
            avc.stream1_len = bs->bitstream[1].length;
            avc.stream1_rects = (const CloudRdpRect*)bs->bitstream[1].meta.regionRects;
            avc.stream1_rect_count = bs->bitstream[1].meta.numRegionRects;
            if (b->cb.on_avc_command(b->userdata, &avc))
                return CHANNEL_RC_OK;
        }
    }

    if (b && b->orig_surface_command)
        return b->orig_surface_command(gfx, cmd);
    return CHANNEL_RC_OK;
}

/* --- DisplayControl (MS-RDPEDISP) ---------------------------------------- */

static UINT bridge_disp_caps(DispClientContext* disp,
                             UINT32 maxNumMonitors,
                             UINT32 maxMonitorAreaFactorA,
                             UINT32 maxMonitorAreaFactorB) {
    (void)maxMonitorAreaFactorA;
    (void)maxMonitorAreaFactorB;
    CloudRdpBridge* b = (CloudRdpBridge*)disp->custom;
    if (!b)
        return CHANNEL_RC_OK;
    EnterCriticalSection(&b->lock);
    b->disp_ready = true;
    LeaveCriticalSection(&b->lock);
    if (b->cb.on_disp_ready)
        b->cb.on_disp_ready(b->userdata, maxNumMonitors);
    return CHANNEL_RC_OK;
}

/* --- Channel connect / disconnect --------------------------------------- */

static void bridge_on_channel_connected(void* context, const ChannelConnectedEventArgs* e) {
    rdpContext* ctx = (rdpContext*)context;
    CloudRdpBridge* b = bridge_from_context(ctx);
    if (!b || !e || !e->name)
        return;

    if (strcmp(e->name, RDPGFX_DVC_CHANNEL_NAME) == 0) {
        RdpgfxClientContext* gfx = (RdpgfxClientContext*)e->pInterface;
        if (ctx->gdi && gfx && gdi_graphics_pipeline_init(ctx->gdi, gfx)) {
            EnterCriticalSection(&b->lock);
            b->gfx = gfx;
            b->orig_reset_graphics = gfx->ResetGraphics;
            b->orig_create_surface = gfx->CreateSurface;
            b->orig_delete_surface = gfx->DeleteSurface;
            b->orig_map_surface = gfx->MapSurfaceToOutput;
            b->orig_start_frame = gfx->StartFrame;
            b->orig_end_frame = gfx->EndFrame;
            b->orig_surface_command = gfx->SurfaceCommand;

            gfx->ResetGraphics = bridge_gfx_reset_graphics;
            gfx->CreateSurface = bridge_gfx_create_surface;
            gfx->DeleteSurface = bridge_gfx_delete_surface;
            gfx->MapSurfaceToOutput = bridge_gfx_map_surface;
            gfx->StartFrame = bridge_gfx_start_frame;
            gfx->EndFrame = bridge_gfx_end_frame;
            gfx->SurfaceCommand = bridge_gfx_surface_command;
            LeaveCriticalSection(&b->lock);
        }
    } else if (strcmp(e->name, DISP_DVC_CHANNEL_NAME) == 0) {
        DispClientContext* disp = (DispClientContext*)e->pInterface;
        if (disp) {
            EnterCriticalSection(&b->lock);
            b->disp = disp;
            disp->custom = b;
            disp->DisplayControlCaps = bridge_disp_caps;
            LeaveCriticalSection(&b->lock);
        }
    }
}

static void bridge_on_channel_disconnected(void* context, const ChannelDisconnectedEventArgs* e) {
    rdpContext* ctx = (rdpContext*)context;
    CloudRdpBridge* b = bridge_from_context(ctx);
    if (!b || !e || !e->name)
        return;

    if (strcmp(e->name, RDPGFX_DVC_CHANNEL_NAME) == 0) {
        RdpgfxClientContext* gfx = (RdpgfxClientContext*)e->pInterface;
        EnterCriticalSection(&b->lock);
        b->gfx = NULL;
        LeaveCriticalSection(&b->lock);
        if (ctx->gdi && gfx)
            gdi_graphics_pipeline_uninit(ctx->gdi, gfx);
    } else if (strcmp(e->name, DISP_DVC_CHANNEL_NAME) == 0) {
        EnterCriticalSection(&b->lock);
        b->disp = NULL;
        b->disp_ready = false;
        LeaveCriticalSection(&b->lock);
    }
}

/* --- FreeRDP lifecycle callbacks ----------------------------------------- */

static BOOL bridge_pre_connect(freerdp* instance) {
    rdpContext* ctx = instance->context;
    rdpSettings* settings = ctx->settings;
    CloudRdpBridge* b = bridge_from_context(ctx);
    if (!b || !settings)
        return FALSE;

    if (!freerdp_settings_set_bool(settings, FreeRDP_SoftwareGdi, TRUE))
        return FALSE;
    if (!freerdp_settings_set_uint32(settings, FreeRDP_ColorDepth, 32))
        return FALSE;

    if (b->initial_width > 0 && b->initial_height > 0 &&
        freerdp_settings_get_bool(settings, FreeRDP_Fullscreen)) {
        WLog_INFO(TAG, "Update size to %" PRIu32 "x%" PRIu32, b->initial_width, b->initial_height);
        (void)freerdp_settings_set_uint32(settings, FreeRDP_DesktopWidth, b->initial_width);
        (void)freerdp_settings_set_uint32(settings, FreeRDP_DesktopHeight, b->initial_height);
    }
    if (b->initial_scale >= 100 && b->initial_scale <= 500 &&
        freerdp_settings_get_uint32(settings, FreeRDP_DesktopScaleFactor) == 0) {
        (void)freerdp_settings_set_uint32(settings, FreeRDP_DesktopScaleFactor, b->initial_scale);
    }

    if (b->initial_monitors && b->initial_monitor_count > 0 &&
        freerdp_settings_get_bool(settings, FreeRDP_Fullscreen) &&
        !freerdp_settings_get_bool(settings, FreeRDP_UseMultimon) &&
        !freerdp_settings_get_bool(settings, FreeRDP_RemoteApplicationMode)) {
        rdpMonitor* mons = (rdpMonitor*)calloc(b->initial_monitor_count, sizeof(rdpMonitor));
        if (!mons)
            return FALSE;
        for (uint32_t i = 0; i < b->initial_monitor_count; i++) {
            const CloudRdpMonitor* src = &b->initial_monitors[i];
            mons[i].x = src->x;
            mons[i].y = src->y;
            mons[i].width = src->width;
            mons[i].height = src->height;
            mons[i].is_primary = src->is_primary ? TRUE : FALSE;
            mons[i].attributes.physicalWidth = src->physical_width;
            mons[i].attributes.physicalHeight = src->physical_height;
            mons[i].attributes.desktopScaleFactor = src->desktop_scale_factor;
            mons[i].attributes.deviceScaleFactor = src->device_scale_factor;
            mons[i].attributes.orientation = src->orientation;
        }
        (void)freerdp_settings_set_monitor_def_array_sorted(settings, mons, b->initial_monitor_count);
        free(mons);
    }

    if (PubSub_SubscribeChannelConnected(ctx->pubSub, bridge_on_channel_connected) < 0)
        return FALSE;
    if (PubSub_SubscribeChannelDisconnected(ctx->pubSub, bridge_on_channel_disconnected) < 0)
        return FALSE;

    if (!freerdp_client_load_channels(instance)) {
        WLog_ERR(TAG, "Failed to load FreeRDP channels");
        return FALSE;
    }
    return TRUE;
}

static BOOL bridge_post_connect(freerdp* instance) {
    rdpContext* ctx = instance->context;
    CloudRdpBridge* b = bridge_from_context(ctx);
    if (!b || !ctx)
        return FALSE;

    if (!gdi_init(instance, PIXEL_FORMAT_BGRA32))
        return FALSE;

    rdpPointer pointer;
    memset(&pointer, 0, sizeof(pointer));
    pointer.size = sizeof(CloudRdpPointer);
    pointer.New = bridge_pointer_new;
    pointer.Free = bridge_pointer_free;
    pointer.Set = bridge_pointer_set;
    pointer.SetNull = bridge_pointer_set_null;
    pointer.SetDefault = bridge_pointer_set_default;
    pointer.SetPosition = bridge_pointer_set_position;
    graphics_register_pointer(ctx->graphics, &pointer);

    ctx->update->BeginPaint = bridge_begin_paint;
    ctx->update->EndPaint = bridge_end_paint;
    ctx->update->DesktopResize = bridge_desktop_resize;

    if (b->cb.on_resize && ctx->gdi)
        b->cb.on_resize(b->userdata, (uint32_t)ctx->gdi->width, (uint32_t)ctx->gdi->height);

    return TRUE;
}

static void bridge_post_disconnect(freerdp* instance) {
    if (!instance || !instance->context)
        return;
    rdpContext* ctx = instance->context;
    PubSub_UnsubscribeChannelConnected(ctx->pubSub, bridge_on_channel_connected);
    PubSub_UnsubscribeChannelDisconnected(ctx->pubSub, bridge_on_channel_disconnected);
    gdi_free(instance);
}

static BOOL bridge_client_new(freerdp* instance, rdpContext* context) {
    if (!instance || !context)
        return FALSE;
    instance->PreConnect = bridge_pre_connect;
    instance->PostConnect = bridge_post_connect;
    instance->PostDisconnect = bridge_post_disconnect;
    instance->GetAccessToken = client_failsafe_get_access_token;
    instance->AuthenticateEx = client_cli_authenticate_ex;
    instance->LogonErrorInfo = client_cli_logon_error_info;
    return TRUE;
}

static void bridge_client_free(freerdp* instance, rdpContext* context) {
    (void)instance;
    (void)context;
}

static DWORD WINAPI bridge_worker_thread(LPVOID arg) {
    CloudRdpBridge* b = (CloudRdpBridge*)arg;
    freerdp* instance = freerdp_client_get_instance(b->rdp_ctx);
    int32_t exit_code = 0;

    if (!freerdp_connect(instance)) {
        exit_code = freerdp_error_info(instance);
        if (exit_code == 0)
            exit_code = (int32_t)freerdp_get_last_error(b->rdp_ctx);
        if (exit_code == 0)
            exit_code = 131;
        goto done;
    }

    while (!freerdp_shall_disconnect_context(b->rdp_ctx)) {
        HANDLE handles[MAXIMUM_WAIT_OBJECTS];
        const DWORD nCount = freerdp_get_event_handles(b->rdp_ctx, handles, ARRAYSIZE(handles));
        if (nCount == 0) {
            WLog_ERR(TAG, "freerdp_get_event_handles failed");
            exit_code = 131;
            break;
        }
        const DWORD status = WaitForMultipleObjects(nCount, handles, FALSE, 100);
        if (status == WAIT_FAILED) {
            exit_code = 131;
            break;
        }
        if (!freerdp_check_event_handles(b->rdp_ctx)) {
            if (freerdp_get_last_error(b->rdp_ctx) == FREERDP_ERROR_SUCCESS) {
                exit_code = 0;
            } else {
                exit_code = (int32_t)freerdp_error_info(instance);
                if (exit_code == 0)
                    exit_code = 131;
            }
            break;
        }
    }

    (void)freerdp_disconnect(instance);

done:
    b->exit_code = exit_code;
    if (b->cb.on_disconnected)
        b->cb.on_disconnected(b->userdata, exit_code);
    ExitThread((DWORD)exit_code);
    return (DWORD)exit_code;
}

static int bridge_client_start(rdpContext* context) {
    CloudRdpBridge* b = bridge_from_context(context);
    if (!b)
        return -1;
    b->thread = CreateThread(NULL, 0, bridge_worker_thread, b, 0, NULL);
    if (!b->thread)
        return -1;
    return 0;
}

static int bridge_client_stop(rdpContext* context) {
    CloudRdpBridge* b = bridge_from_context(context);
    if (!b)
        return 0;
    freerdp_abort_connect_context(context);
    if (b->thread) {
        (void)WaitForSingleObject(b->thread, INFINITE);
        (void)CloseHandle(b->thread);
        b->thread = NULL;
    }
    return 0;
}

/* --- Public C API -------------------------------------------------------- */

const char* cloudrdp_bridge_freerdp_version(void) {
    return freerdp_get_version_string();
}

CloudRdpBridge* cloudrdp_bridge_start(int argc,
                                      char** argv,
                                      uint32_t initial_width,
                                      uint32_t initial_height,
                                      uint32_t initial_scale,
                                      const CloudRdpMonitor* initial_monitors,
                                      uint32_t initial_monitor_count,
                                      const CloudRdpCallbacks* callbacks,
                                      void* userdata,
                                      int32_t* out_exit_code) {
    if (out_exit_code)
        *out_exit_code = 0;

    CloudRdpBridge* b = (CloudRdpBridge*)calloc(1, sizeof(CloudRdpBridge));
    if (!b) {
        if (out_exit_code)
            *out_exit_code = 131;
        return NULL;
    }
    if (!InitializeCriticalSectionAndSpinCount(&b->lock, 4000)) {
        free(b);
        if (out_exit_code)
            *out_exit_code = 131;
        return NULL;
    }

    if (callbacks)
        b->cb = *callbacks;
    b->userdata = userdata;
    b->initial_width = initial_width;
    b->initial_height = initial_height;
    b->initial_scale = initial_scale;
    if (initial_monitors && initial_monitor_count > 0) {
        b->initial_monitors = (CloudRdpMonitor*)calloc(initial_monitor_count, sizeof(CloudRdpMonitor));
        if (b->initial_monitors) {
            memcpy(b->initial_monitors, initial_monitors,
                   initial_monitor_count * sizeof(CloudRdpMonitor));
            b->initial_monitor_count = initial_monitor_count;
        }
    }

    RDP_CLIENT_ENTRY_POINTS ep;
    memset(&ep, 0, sizeof(ep));
    ep.Size = sizeof(RDP_CLIENT_ENTRY_POINTS);
    ep.Version = RDP_CLIENT_INTERFACE_VERSION;
    ep.ContextSize = sizeof(CloudRdpClientContext);
    ep.ClientNew = bridge_client_new;
    ep.ClientFree = bridge_client_free;
    ep.ClientStart = bridge_client_start;
    ep.ClientStop = bridge_client_stop;

    b->rdp_ctx = freerdp_client_context_new(&ep);
    if (!b->rdp_ctx) {
        DeleteCriticalSection(&b->lock);
        free(b->initial_monitors);
        free(b);
        if (out_exit_code)
            *out_exit_code = 131;
        return NULL;
    }

    ((CloudRdpClientContext*)b->rdp_ctx)->bridge = b;

    const int status = freerdp_client_settings_parse_command_line(
        b->rdp_ctx->settings, argc, argv, FALSE);
    if (status != 0) {
        if (out_exit_code)
            *out_exit_code = (status == COMMAND_LINE_STATUS_PRINT_VERSION ||
                              status == COMMAND_LINE_STATUS_PRINT_HELP ||
                              status == COMMAND_LINE_STATUS_PRINT)
                                 ? 0
                                 : 128;
        freerdp_client_context_free(b->rdp_ctx);
        DeleteCriticalSection(&b->lock);
        free(b->initial_monitors);
        free(b);
        return NULL;
    }

    const char* title = freerdp_settings_get_string(b->rdp_ctx->settings, FreeRDP_WindowTitle);
    const char* server = freerdp_settings_get_server_name(b->rdp_ctx->settings);
    if (title && title[0] != '\0') {
        snprintf(b->title_buf, sizeof(b->title_buf), "%s", title);
    } else if (server && server[0] != '\0') {
        snprintf(b->title_buf, sizeof(b->title_buf), "CloudRDP: %s", server);
    } else {
        snprintf(b->title_buf, sizeof(b->title_buf), "CloudRDP");
    }

    if (freerdp_client_start(b->rdp_ctx) != 0) {
        if (out_exit_code)
            *out_exit_code = 131;
        freerdp_client_context_free(b->rdp_ctx);
        DeleteCriticalSection(&b->lock);
        free(b->initial_monitors);
        free(b);
        return NULL;
    }

    return b;
}

bool cloudrdp_bridge_send_mouse(CloudRdpBridge* b, uint16_t flags, uint16_t x, uint16_t y) {
    if (!b || !b->rdp_ctx || !b->rdp_ctx->input)
        return false;
    return freerdp_input_send_mouse_event(b->rdp_ctx->input, flags, x, y) ? true : false;
}

bool cloudrdp_bridge_send_extended_mouse(CloudRdpBridge* b, uint16_t flags, uint16_t x, uint16_t y) {
    if (!b || !b->rdp_ctx || !b->rdp_ctx->input)
        return false;
    return freerdp_input_send_extended_mouse_event(b->rdp_ctx->input, flags, x, y) ? true : false;
}

bool cloudrdp_bridge_send_key(CloudRdpBridge* b, uint16_t flags, uint8_t scancode) {
    if (!b || !b->rdp_ctx || !b->rdp_ctx->input)
        return false;
    return freerdp_input_send_keyboard_event(b->rdp_ctx->input, flags, scancode) ? true : false;
}

bool cloudrdp_bridge_send_unicode(CloudRdpBridge* b, uint16_t flags, uint16_t codepoint) {
    if (!b || !b->rdp_ctx || !b->rdp_ctx->input)
        return false;
    return freerdp_input_send_unicode_keyboard_event(b->rdp_ctx->input, flags, codepoint) ? true : false;
}

bool cloudrdp_bridge_send_sync_locks(CloudRdpBridge* b, uint32_t flags) {
    if (!b || !b->rdp_ctx || !b->rdp_ctx->input)
        return false;
    return freerdp_input_send_synchronize_event(b->rdp_ctx->input, flags) ? true : false;
}

bool cloudrdp_bridge_send_display_layout(CloudRdpBridge* b,
                                         const CloudRdpMonitor* monitors,
                                         uint32_t count) {
    if (!b || !monitors || count == 0 || count > 16)
        return false;

    EnterCriticalSection(&b->lock);
    DispClientContext* disp = b->disp;
    const bool ready = b->disp_ready;
    LeaveCriticalSection(&b->lock);

    if (!disp || !ready || !disp->SendMonitorLayout)
        return false;

    DISPLAY_CONTROL_MONITOR_LAYOUT layouts[16];
    memset(layouts, 0, sizeof(layouts));
    for (uint32_t i = 0; i < count; i++) {
        const CloudRdpMonitor* m = &monitors[i];
        layouts[i].Flags = m->is_primary ? DISPLAY_CONTROL_MONITOR_PRIMARY : 0;
        layouts[i].Left = m->x;
        layouts[i].Top = m->y;
        layouts[i].Width = (UINT32)(m->width & ~1);
        layouts[i].Height = (UINT32)m->height;
        layouts[i].PhysicalWidth = m->physical_width;
        layouts[i].PhysicalHeight = m->physical_height;
        layouts[i].Orientation = m->orientation;
        layouts[i].DesktopScaleFactor = m->desktop_scale_factor ? m->desktop_scale_factor : 100;
        layouts[i].DeviceScaleFactor = m->device_scale_factor ? m->device_scale_factor : 100;
    }

    return disp->SendMonitorLayout(disp, count, layouts) == CHANNEL_RC_OK;
}

bool cloudrdp_bridge_send_qoe_ack(CloudRdpBridge* b,
                                  uint32_t frame_id,
                                  uint32_t timestamp,
                                  uint16_t time_diff_se,
                                  uint16_t time_diff_edr) {
    if (!b)
        return false;
    EnterCriticalSection(&b->lock);
    RdpgfxClientContext* gfx = b->gfx;
    LeaveCriticalSection(&b->lock);

    if (!gfx || !gfx->QoeFrameAcknowledge)
        return false;

    RDPGFX_QOE_FRAME_ACKNOWLEDGE_PDU pdu;
    pdu.frameId = frame_id;
    pdu.timestamp = timestamp;
    pdu.timeDiffSE = time_diff_se;
    pdu.timeDiffEDR = time_diff_edr;
    return gfx->QoeFrameAcknowledge(gfx, &pdu) == CHANNEL_RC_OK;
}

bool cloudrdp_bridge_is_fullscreen(const CloudRdpBridge* b) {
    if (!b || !b->rdp_ctx || !b->rdp_ctx->settings)
        return false;
    return freerdp_settings_get_bool(b->rdp_ctx->settings, FreeRDP_Fullscreen) ? true : false;
}

void cloudrdp_bridge_desktop_size(const CloudRdpBridge* b, uint32_t* out_w, uint32_t* out_h) {
    uint32_t w = 1920;
    uint32_t h = 1080;
    if (b && b->rdp_ctx && b->rdp_ctx->settings) {
        w = freerdp_settings_get_uint32(b->rdp_ctx->settings, FreeRDP_DesktopWidth);
        h = freerdp_settings_get_uint32(b->rdp_ctx->settings, FreeRDP_DesktopHeight);
    }
    if (out_w)
        *out_w = w;
    if (out_h)
        *out_h = h;
}

const char* cloudrdp_bridge_window_title(const CloudRdpBridge* b) {
    if (!b)
        return "CloudRDP";
    return b->title_buf;
}

bool cloudrdp_bridge_grab_keyboard(const CloudRdpBridge* b) {
    if (!b || !b->rdp_ctx || !b->rdp_ctx->settings)
        return false;
    return freerdp_settings_get_bool(b->rdp_ctx->settings, FreeRDP_GrabKeyboard) ? true : false;
}

int32_t cloudrdp_bridge_stop_and_free(CloudRdpBridge* b) {
    if (!b)
        return 0;
    (void)freerdp_client_stop(b->rdp_ctx);
    const int32_t code = b->exit_code;
    freerdp_client_context_free(b->rdp_ctx);
    DeleteCriticalSection(&b->lock);
    free(b->initial_monitors);
    free(b);
    return code;
}
