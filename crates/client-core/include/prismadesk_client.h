#ifndef PRISMADESK_CLIENT_H
#define PRISMADESK_CLIENT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Status codes */
#define PRISMA_OK 0
#define PRISMA_ERR_NULL_HANDLE -1
#define PRISMA_ERR_INVALID_UTF8 -2
#define PRISMA_ERR_JSON_PARSE -3
#define PRISMA_ERR_NOT_CONNECTED -4
#define PRISMA_ERR_INTERNAL -5

/* Video codec IDs */
#define PRISMA_CODEC_HEVC 0
#define PRISMA_CODEC_AV1 1
#define PRISMA_CODEC_H264 2

/* Chroma format IDs */
#define PRISMA_CHROMA_YUV444_NATIVE 0
#define PRISMA_CHROMA_YUV444_DUAL_NV12 1
#define PRISMA_CHROMA_YUV420 2
#define PRISMA_CHROMA_LOSSLESS_DIRTY_TILE 3

/* Pointer input kinds */
#define PRISMA_POINTER_MOVE_ABS 0
#define PRISMA_POINTER_MOVE_REL 1
#define PRISMA_POINTER_BUTTON 2
#define PRISMA_POINTER_WHEEL 3

/* Power action kinds */
#define PRISMA_POWER_SHUTDOWN 0
#define PRISMA_POWER_REBOOT 1
#define PRISMA_POWER_SLEEP 2
#define PRISMA_POWER_HIBERNATE 3
#define PRISMA_POWER_LOCK 4
#define PRISMA_POWER_CTRL_ALT_DEL 5

typedef struct PrismaClientHandle PrismaClientHandle;

typedef void (*PrismaVideoFrameCallback)(
    void* user_data,
    uint16_t track_id,
    uint8_t codec,
    uint8_t chroma,
    const uint8_t* frame_ptr,
    size_t frame_len,
    const uint8_t* aux_chroma_ptr,
    size_t aux_chroma_len,
    uint32_t width,
    uint32_t height,
    uint8_t is_keyframe,
    uint32_t frame_id,
    uint32_t host_encode_us,
    uint32_t network_transit_us
);

typedef void (*PrismaCursorCallback)(
    void* user_data,
    uint64_t surface_id,
    int32_t x,
    int32_t y,
    uint8_t visible,
    uint64_t shape_hash,
    uint8_t has_shape,
    uint8_t pixel_format,
    uint16_t width,
    uint16_t height,
    uint16_t hotspot_x,
    uint16_t hotspot_y,
    const uint8_t* pixels_ptr,
    size_t pixels_len
);

typedef void (*PrismaAudioCallback)(
    void* user_data,
    uint32_t sequence,
    uint8_t codec,
    uint32_t sample_rate_hz,
    uint8_t channels,
    uint32_t frame_duration_us,
    const uint8_t* data_ptr,
    size_t data_len
);

/* Lifecycle */
PrismaClientHandle* prismadesk_client_create(const char* device_id);
void prismadesk_client_destroy(PrismaClientHandle* handle);
void prismadesk_client_free_string(char* ptr);

/* Cluster, NAT Probe & Session Connection */
int32_t prismadesk_client_configure_cluster(PrismaClientHandle* handle, const char* cluster_json);
char* prismadesk_client_probe_nat_json(PrismaClientHandle* handle);
int32_t prismadesk_client_connect_json(PrismaClientHandle* handle, const char* connect_json);
int32_t prismadesk_client_disconnect(PrismaClientHandle* handle);

/* Native Zero-Copy Media / Cursor / Audio Callbacks */
int32_t prismadesk_client_register_video_callback(
    PrismaClientHandle* handle,
    PrismaVideoFrameCallback cb,
    void* user_data
);
int32_t prismadesk_client_register_cursor_callback(
    PrismaClientHandle* handle,
    PrismaCursorCallback cb,
    void* user_data
);
int32_t prismadesk_client_register_audio_callback(
    PrismaClientHandle* handle,
    PrismaAudioCallback cb,
    void* user_data
);

/* 3-in-1 Remote Power-On & Host Power Control */
int32_t prismadesk_client_trigger_wake_json(PrismaClientHandle* handle, const char* wake_plan_json);
int32_t prismadesk_client_send_power_action(
    PrismaClientHandle* handle,
    uint8_t action_kind,
    uint8_t force,
    uint16_t delay_secs
);

/* Zero-JSON Binary Input Fast Path */
int32_t prismadesk_client_send_pointer(
    PrismaClientHandle* handle,
    uint64_t surface_id,
    uint8_t kind,
    float norm_x,
    float norm_y,
    int32_t dx,
    int32_t dy,
    uint8_t button,
    uint8_t pressed,
    float wheel_dx,
    float wheel_dy,
    uint8_t pixel_precise
);
int32_t prismadesk_client_send_key(
    PrismaClientHandle* handle,
    uint16_t scancode,
    uint16_t vk_code,
    uint8_t pressed,
    uint8_t is_extended
);
int32_t prismadesk_client_send_touch_pen(
    PrismaClientHandle* handle,
    uint64_t surface_id,
    uint8_t is_stylus,
    uint32_t pointer_id,
    uint8_t phase,
    float norm_x,
    float norm_y,
    float pressure,
    float tilt_x,
    float tilt_y,
    uint8_t barrel_button,
    uint8_t eraser
);
int32_t prismadesk_client_send_unicode(PrismaClientHandle* handle, const char* utf8_text);
int32_t prismadesk_client_send_input_batch_json(PrismaClientHandle* handle, const char* batch_json);

/* Virtual Display & Seamless RemoteApp Control */
int32_t prismadesk_client_virtual_display_json(PrismaClientHandle* handle, const char* cmd_json);
int32_t prismadesk_client_seamless_command_json(PrismaClientHandle* handle, const char* cmd_json);
char* prismadesk_client_get_seamless_windows_json(PrismaClientHandle* handle);

/* Telemetry & UI Event Queue */
char* prismadesk_client_get_stats_json(PrismaClientHandle* handle);
char* prismadesk_client_poll_ui_event_json(PrismaClientHandle* handle);

#ifdef __cplusplus
}
#endif

#endif /* PRISMADESK_CLIENT_H */
