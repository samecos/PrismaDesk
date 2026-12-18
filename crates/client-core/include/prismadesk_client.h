#ifndef PRISMADESK_CLIENT_H
#define PRISMADESK_CLIENT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/**
 * @file prismadesk_client.h
 * @brief C ABI of the PrismaDesk client engine, consumed by Flutter `dart:ffi` and native
 *        render bridges.
 *
 * This header declares the ABI exported by `crates/client-core/src/ffi.rs` (the clipboard
 * helpers exported there are not declared in this header). It must stay consistent with
 * `client-flutter/lib/ffi/prismadesk_ffi.dart` and
 * `client-flutter/lib/models/prisma_models.dart`.
 *
 * Conventions:
 * - Functions taking `PrismaClientHandle*` are thread-safe with respect to each other; the
 *   handle must stay alive for every call and must not be destroyed while another call is in
 *   progress.
 * - String parameters are NUL-terminated UTF-8. NULL or invalid UTF-8 yields
 *   `PRISMA_ERR_INVALID_UTF8`, and malformed JSON yields `PRISMA_ERR_JSON_PARSE`.
 * - `char*` strings returned by the library are owned by the caller and must be released with
 *   `prismadesk_client_free_string()`. A string containing an interior NUL becomes NULL.
 * - `prismadesk_client_connect_json()` and `prismadesk_client_probe_nat_json()` block the
 *   calling thread and must not be called from inside a libprismadesk callback.
 * - Callbacks run on library-owned threads; data pointers passed to them are valid only for the
 *   duration of the callback. Copy anything that must outlive the callback.
 */

/** @brief Success status code (0). */
#define PRISMA_OK 0
/** @brief A required `PrismaClientHandle*` argument was NULL (-1). */
#define PRISMA_ERR_NULL_HANDLE -1
/** @brief A string argument was NULL or not valid UTF-8 (-2). */
#define PRISMA_ERR_INVALID_UTF8 -2
/**
 * @brief A JSON argument failed to parse, or a numeric selector was out of range (-3).
 *
 * Returned for malformed JSON in any `*_json` function and for an out-of-range clipboard policy,
 * power action kind or pointer kind.
 */
#define PRISMA_ERR_JSON_PARSE -3
/** @brief No session is connected, or the session reported itself disconnected (-4). */
#define PRISMA_ERR_NOT_CONNECTED -4
/**
 * @brief Internal or serialization failure, or a clipboard payload rejected locally (-5).
 *
 * Also returned when `prismadesk_client_connect_json()` fails to establish a session.
 */
#define PRISMA_ERR_INTERNAL -5

/** @brief Video codec ID: HEVC, passed as `codec` to `PrismaVideoFrameCallback` (0). */
#define PRISMA_CODEC_HEVC 0
/** @brief Video codec ID: AV1, passed as `codec` to `PrismaVideoFrameCallback` (1). */
#define PRISMA_CODEC_AV1 1
/** @brief Video codec ID: H.264, passed as `codec` to `PrismaVideoFrameCallback` (2). */
#define PRISMA_CODEC_H264 2

/** @brief Chroma format ID: native 4:4:4 bitstream (0). */
#define PRISMA_CHROMA_YUV444_NATIVE 0
/**
 * @brief Chroma format ID: Dual-NV12 4:4:4 split across substreams 0 and 1 (1).
 *
 * The primary bitstream is delivered in `frame_ptr` and the auxiliary chroma bitstream in
 * `aux_chroma_ptr` of the same `PrismaVideoFrameCallback` invocation.
 */
#define PRISMA_CHROMA_YUV444_DUAL_NV12 1
/** @brief Chroma format ID: YUV 4:2:0 bitstream (2). */
#define PRISMA_CHROMA_YUV420 2
/** @brief Chroma format ID: lossless dirty-tile patch, empty primary bitstream (3). */
#define PRISMA_CHROMA_LOSSLESS_DIRTY_TILE 3

/** @brief Pointer input kind: absolute move using normalized coordinates `norm_x`/`norm_y` (0). */
#define PRISMA_POINTER_MOVE_ABS 0
/** @brief Pointer input kind: relative move using `dx`/`dy` deltas (1). */
#define PRISMA_POINTER_MOVE_REL 1
/** @brief Pointer input kind: button press/release using `button` and `pressed` (2). */
#define PRISMA_POINTER_BUTTON 2
/** @brief Pointer input kind: wheel scroll using `wheel_dx`/`wheel_dy` and `pixel_precise` (3). */
#define PRISMA_POINTER_WHEEL 3

/** @brief Power action kind: shut down the Host (0). Uses `force` and `delay_secs`. */
#define PRISMA_POWER_SHUTDOWN 0
/** @brief Power action kind: reboot the Host (1). Uses `force`; `delay_secs` is ignored. */
#define PRISMA_POWER_REBOOT 1
/** @brief Power action kind: put the Host to sleep (2). */
#define PRISMA_POWER_SLEEP 2
/** @brief Power action kind: hibernate the Host (3). */
#define PRISMA_POWER_HIBERNATE 3
/** @brief Power action kind: lock the Host workstation (4). */
#define PRISMA_POWER_LOCK 4
/** @brief Power action kind: send Ctrl+Alt+Del to the Host session (5). */
#define PRISMA_POWER_CTRL_ALT_DEL 5

/**
 * @brief Opaque thread-safe client engine handle.
 *
 * Owns a Tokio runtime, device identity, cluster configuration, active session, UI event queue
 * and registered callbacks. Create with prismadesk_client_create() and release with
 * prismadesk_client_destroy(). The handle pointer must not be used after destroy and must not be
 * destroyed concurrently with another call on the same handle.
 */
typedef struct PrismaClientHandle PrismaClientHandle;

/**
 * @brief Callback invoked when a complete video frame is ready for zero-copy native decoding.
 *
 * Runs on a library runtime thread; the callback must not block for long. `frame_ptr` and
 * `aux_chroma_ptr` are valid only during the invocation. For a dirty-tile frame
 * (`PRISMA_CHROMA_LOSSLESS_DIRTY_TILE`), `frame_len` is 0.
 *
 * @param user_data          Opaque pointer supplied at registration.
 * @param track_id           Video track identifier (one per display or Seamless window).
 * @param codec              Video codec ID (`PRISMA_CODEC_*`).
 * @param chroma             Chroma format ID (`PRISMA_CHROMA_*`).
 * @param frame_ptr          Primary bitstream bytes, valid only during the call.
 * @param frame_len          Length of `frame_ptr` in bytes.
 * @param aux_chroma_ptr     Auxiliary chroma bitstream for Dual-NV12, or NULL when absent.
 * @param aux_chroma_len     Length of `aux_chroma_ptr` in bytes (0 when absent).
 * @param width              Frame width in pixels.
 * @param height             Frame height in pixels.
 * @param is_keyframe        Non-zero when the frame (or a Dual-NV12 half) is a keyframe.
 * @param frame_id           Frame counter within the track.
 * @param host_encode_us     Host encode latency in microseconds.
 * @param network_transit_us Estimated network transit time in microseconds.
 */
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

/**
 * @brief Callback invoked for cursor position and optional shape updates.
 *
 * Runs on a library runtime thread; `pixels_ptr` is valid only during the invocation. When
 * `has_shape` is 0 the shape fields are zero and `pixels_ptr` is NULL.
 *
 * @param user_data    Opaque pointer supplied at registration.
 * @param surface_id   Target display or window surface identifier.
 * @param x            Cursor x coordinate.
 * @param y            Cursor y coordinate.
 * @param visible      Non-zero when the cursor is visible.
 * @param shape_hash   Identifier of the current cursor shape.
 * @param has_shape    Non-zero when shape metadata and pixels are included.
 * @param pixel_format Shape pixel format: 0 = RGBA8, 1 = MonochromeAndXor, 2 = MaskedColor.
 * @param width        Shape width in pixels (0 when `has_shape` is 0).
 * @param height       Shape height in pixels (0 when `has_shape` is 0).
 * @param hotspot_x    Shape hotspot x offset (0 when `has_shape` is 0).
 * @param hotspot_y    Shape hotspot y offset (0 when `has_shape` is 0).
 * @param pixels_ptr   Shape pixel bytes, valid only during the call, or NULL when absent.
 * @param pixels_len   Length of `pixels_ptr` in bytes (0 when absent).
 */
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

/**
 * @brief Callback invoked for a decoded/low-latency audio frame.
 *
 * Runs on a library runtime thread; `data_ptr` is valid only during the invocation.
 *
 * @param user_data          Opaque pointer supplied at registration.
 * @param sequence           Audio frame sequence number.
 * @param codec              Audio codec: 0 = Opus, 1 = lossless PCM (i16).
 * @param sample_rate_hz     Sample rate in Hz.
 * @param channels           Number of channels.
 * @param frame_duration_us  Frame duration in microseconds.
 * @param data_ptr           Encoded audio payload, valid only during the call.
 * @param data_len           Length of `data_ptr` in bytes.
 * @param generation         Capture generation; 0 = legacy sender without generation isolation.
 */
typedef void (*PrismaAudioCallback)(
    void* user_data,
    uint32_t sequence,
    uint8_t codec,
    uint32_t sample_rate_hz,
    uint8_t channels,
    uint32_t frame_duration_us,
    const uint8_t* data_ptr,
    size_t data_len,
    uint32_t generation
);

/* Lifecycle */

/**
 * @brief Creates a new client engine handle.
 *
 * @param device_id Optional NUL-terminated UTF-8 device id. If NULL, blank or invalid UTF-8, a
 *                  random id of the form `prisma-client-xxxxxxxx` is generated and the handle
 *                  uses a fresh ephemeral X25519 identity; otherwise the trimmed value is used
 *                  and the handle loads (or creates on first use) the protected persistent
 *                  X25519 identity for that device id (machine-scoped DPAPI on Windows,
 *                  owner-only file permissions on Unix). The handle starts with no cluster
 *                  configuration, no session and clipboard policy `Bidirectional`.
 * @return A new handle owned by the caller (release with prismadesk_client_destroy()), or NULL
 *         if the internal Tokio runtime cannot be created or, for a nonblank valid device id,
 *         the protected identity cannot be loaded or created (including corrupt or mismatched
 *         records, unavailable storage, permission errors or protection failures). Invalid
 *         records are not replaced implicitly. NULL is an initialization failure, not evidence
 *         that the native library is absent.
 * @note Thread-safe. The returned handle is independent of the caller thread. Rotating a lost or
 *       corrupted identity requires an explicit confirmed rotation in the owning tool; server
 *       identity-pin validation remains in force until an operator releases the old pin.
 */
PrismaClientHandle* prismadesk_client_create(const char* device_id);

/**
 * @brief Disconnects the active session and frees the handle.
 *
 * A NULL handle is a no-op. Releases all memory, thread pool and session resources associated
 * with `handle`; the pointer must not be used afterwards.
 *
 * @param handle Handle from prismadesk_client_create(), or NULL.
 * @note Must not be called concurrently with any other function using the same handle. If
 *       invoked from a Tokio runtime thread, the final drop runs on a helper thread and is
 *       joined before returning.
 */
void prismadesk_client_destroy(PrismaClientHandle* handle);

/**
 * @brief Frees a heap-allocated string returned by a string-returning client API.
 *
 * Every non-NULL string returned by this library (for example from
 * prismadesk_client_probe_nat_json(), prismadesk_client_get_stats_json(),
 * prismadesk_client_get_seamless_windows_json() or prismadesk_client_poll_ui_event_json()) must
 * be released exactly once with this function. NULL is a no-op. Passing any other pointer is
 * undefined behavior.
 *
 * @param ptr String previously returned by this library, or NULL.
 */
void prismadesk_client_free_string(char* ptr);

/* Cluster, NAT Probe & Session Connection */

/**
 * @brief Stores a parsed `ServerClusterConfig` for later cluster connects and NAT probes.
 *
 * Replaces any previously stored configuration. Cluster-mode connects require a configuration
 * to have been stored first. Does not change the currently running session.
 *
 * @param handle       Client handle.
 * @param cluster_json NUL-terminated UTF-8 JSON object for `ServerClusterConfig` (signaling
 *                     endpoint, STUN/relay nodes, optional cluster access key).
 * @return `PRISMA_OK`; `PRISMA_ERR_NULL_HANDLE` for NULL `handle`; `PRISMA_ERR_INVALID_UTF8` for
 *         NULL/non-UTF-8 `cluster_json`; `PRISMA_ERR_JSON_PARSE` for invalid JSON.
 */
int32_t prismadesk_client_configure_cluster(PrismaClientHandle* handle, const char* cluster_json);

/**
 * @brief Probes NAT type, IPv6 status and reflexive candidates and returns a JSON report.
 *
 * Blocks the calling thread while the probe runs using the configured cluster (if any) and the
 * handle device id. Must not be called from a callback running on the library runtime.
 *
 * @param handle Client handle.
 * @return Heap-allocated JSON string owned by the caller and released with
 *         prismadesk_client_free_string(), or NULL for a NULL handle, probe failure or
 *         serialization failure.
 */
char* prismadesk_client_probe_nat_json(PrismaClientHandle* handle);

/**
 * @brief Connects to a remote Host, replacing any existing session.
 *
 * `connect_json` is a JSON object discriminated by `"mode"`: `"cluster"` carries
 * `ConnectOptions` and requires a cluster previously stored with
 * prismadesk_client_configure_cluster(); `"direct_lan"` carries `DirectLanConnectOptions`. An
 * existing session is disconnected and the Seamless window store is cleared before connecting.
 * Blocks until the connection is established or fails. On success the stored clipboard policy
 * is applied to the new session.
 *
 * @param handle       Client handle.
 * @param connect_json NUL-terminated UTF-8 JSON connect request.
 * @return `PRISMA_OK`; `PRISMA_ERR_NULL_HANDLE`; `PRISMA_ERR_INVALID_UTF8`;
 *         `PRISMA_ERR_JSON_PARSE`; or `PRISMA_ERR_INTERNAL` if connecting fails (including
 *         cluster mode without a configured cluster). On failure a `UiEvent::Error` with code
 *         `connect_failed` is also queued for prismadesk_client_poll_ui_event_json().
 */
int32_t prismadesk_client_connect_json(PrismaClientHandle* handle, const char* connect_json);

/**
 * @brief Disconnects the active session, if any.
 *
 * @param handle Client handle.
 * @return `PRISMA_OK` (also when no session is connected), or `PRISMA_ERR_NULL_HANDLE` for NULL
 *         `handle`. The Seamless window store is left unchanged until the next connect.
 */
int32_t prismadesk_client_disconnect(PrismaClientHandle* handle);

/* Native Zero-Copy Media / Cursor / Audio Callbacks */

/**
 * @brief Registers or clears the video frame callback.
 *
 * Replaces any previous registration; passing NULL clears it without stopping the session. The
 * callback is invoked on a library runtime thread while frames arrive. The caller owns
 * `user_data` and must keep it valid until the callback is cleared or the handle is destroyed.
 *
 * @param handle    Client handle.
 * @param cb        Video callback function, or NULL to clear the registration.
 * @param user_data Opaque pointer passed back to every callback invocation.
 * @return `PRISMA_OK`, or `PRISMA_ERR_NULL_HANDLE` for NULL `handle`.
 */
int32_t prismadesk_client_register_video_callback(
    PrismaClientHandle* handle,
    PrismaVideoFrameCallback cb,
    void* user_data
);
/**
 * @brief Registers or clears the hardware cursor callback.
 *
 * Replaces any previous registration; passing NULL clears it. The callback is invoked on a
 * library runtime thread. The caller owns `user_data` and must keep it valid until the callback
 * is cleared or the handle is destroyed.
 *
 * @param handle    Client handle.
 * @param cb        Cursor callback function, or NULL to clear the registration.
 * @param user_data Opaque pointer passed back to every callback invocation.
 * @return `PRISMA_OK`, or `PRISMA_ERR_NULL_HANDLE` for NULL `handle`.
 */
int32_t prismadesk_client_register_cursor_callback(
    PrismaClientHandle* handle,
    PrismaCursorCallback cb,
    void* user_data
);
/**
 * @brief Registers or clears the audio frame callback.
 *
 * Replaces any previous registration; passing NULL clears it. The callback is invoked on a
 * library runtime thread. The caller owns `user_data` and must keep it valid until the callback
 * is cleared or the handle is destroyed.
 *
 * @param handle    Client handle.
 * @param cb        Audio callback function, or NULL to clear the registration.
 * @param user_data Opaque pointer passed back to every callback invocation.
 * @return `PRISMA_OK`, or `PRISMA_ERR_NULL_HANDLE` for NULL `handle`.
 */
int32_t prismadesk_client_register_audio_callback(
    PrismaClientHandle* handle,
    PrismaAudioCallback cb,
    void* user_data
);

/* 3-in-1 Remote Power-On & Host Power Control */

/**
 * @brief Starts a 3-in-1 remote power-on plan asynchronously.
 *
 * Parses `wake_plan_json` as a `WakeHostPlan` and spawns a task that runs the wake plan (direct
 * WAN/LAN WoL, local smart-plug webhooks, and signaling dispatch of server methods) using the
 * configured cluster, if any. The signaling wake-controller registration (`{device_id}-wake`)
 * reuses the handle's persisted X25519 identity, so repeated wake requests and rebuilt handles
 * keep the same identity key. Plans with signaling are serialized per device id in this
 * process, even across handles. A read failure or timeout before a terminal server report
 * queues a Failed event. Progress is delivered as JSON `UiEvent::WakeProgress` entries
 * through prismadesk_client_poll_ui_event_json(); the event queue holds at most 1024 entries
 * and drops the oldest. Returns immediately after spawning; plan failures are reported as
 * queued progress events.
 *
 * @param handle         Client handle.
 * @param wake_plan_json NUL-terminated UTF-8 JSON `WakeHostPlan`.
 * @return `PRISMA_OK` once spawned; `PRISMA_ERR_NULL_HANDLE`; `PRISMA_ERR_INVALID_UTF8`; or
 *         `PRISMA_ERR_JSON_PARSE`.
 */
int32_t prismadesk_client_trigger_wake_json(PrismaClientHandle* handle, const char* wake_plan_json);

/**
 * @brief Sends a one-click OS power or session command to the connected Host.
 *
 * @param handle      Client handle.
 * @param action_kind One of `PRISMA_POWER_*`.
 * @param force       Non-zero requests forced shutdown/reboot; ignored by other actions.
 * @param delay_secs  Delay in seconds for `PRISMA_POWER_SHUTDOWN`; ignored by other actions.
 * @return `PRISMA_OK`; `PRISMA_ERR_NULL_HANDLE`; `PRISMA_ERR_JSON_PARSE` for an unknown
 *         `action_kind`; or `PRISMA_ERR_NOT_CONNECTED` when no session is connected or sending
 *         fails.
 */
int32_t prismadesk_client_send_power_action(
    PrismaClientHandle* handle,
    uint8_t action_kind,
    uint8_t force,
    uint16_t delay_secs
);

/* Zero-JSON Binary Input Fast Path */

/**
 * @brief Dispatches a binary pointer input event without JSON encoding.
 *
 * `kind` selects which parameters are used:
 * - `PRISMA_POINTER_MOVE_ABS`: `surface_id`, `norm_x`, `norm_y` (normalized surface coordinates).
 * - `PRISMA_POINTER_MOVE_REL`: `dx`, `dy` (relative deltas); `surface_id` is ignored.
 * - `PRISMA_POINTER_BUTTON`: `surface_id`, `button` (0 = left, 1 = right, 2 = middle, 3 = back,
 *   any other value = forward), `pressed` (non-zero = press).
 * - `PRISMA_POINTER_WHEEL`: `surface_id`, `wheel_dx`, `wheel_dy`, `pixel_precise` (non-zero
 *   selects pixel-precise scrolling).
 *
 * @param handle        Client handle.
 * @param surface_id    Target display or window surface identifier.
 * @param kind          Pointer event kind (`PRISMA_POINTER_*`).
 * @param norm_x        Normalized x coordinate for absolute moves.
 * @param norm_y        Normalized y coordinate for absolute moves.
 * @param dx            Relative x delta.
 * @param dy            Relative y delta.
 * @param button        Mouse button index for button events.
 * @param pressed       Non-zero for button press, zero for release.
 * @param wheel_dx      Horizontal wheel delta.
 * @param wheel_dy      Vertical wheel delta.
 * @param pixel_precise Non-zero for pixel-precise wheel scrolling.
 * @return `PRISMA_OK`; `PRISMA_ERR_NULL_HANDLE`; `PRISMA_ERR_JSON_PARSE` for an invalid `kind`;
 *         or `PRISMA_ERR_NOT_CONNECTED` when no session is connected or sending fails.
 */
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
/**
 * @brief Dispatches a binary hardware keyboard event without JSON encoding.
 *
 * @param handle      Client handle.
 * @param scancode    Hardware scan code of the key.
 * @param vk_code     Virtual-key code of the key.
 * @param pressed     Non-zero for key-down, zero for key-up.
 * @param is_extended Non-zero for an extended key.
 * @return `PRISMA_OK`; `PRISMA_ERR_NULL_HANDLE`; or `PRISMA_ERR_NOT_CONNECTED` when no session
 *         is connected or sending fails.
 */
int32_t prismadesk_client_send_key(
    PrismaClientHandle* handle,
    uint16_t scancode,
    uint16_t vk_code,
    uint8_t pressed,
    uint8_t is_extended
);
/**
 * @brief Dispatches a binary multi-touch or stylus/pen event without JSON encoding.
 *
 * When `is_stylus` is non-zero, a stylus event is sent using `surface_id`, `phase`, `norm_x`,
 * `norm_y`, `pressure`, `tilt_x`, `tilt_y`, `barrel_button` and `eraser` (non-zero means true),
 * and `pointer_id` is ignored. Otherwise a touch-point event is sent using `surface_id`,
 * `pointer_id`, `phase`, `norm_x` and `norm_y`, and the pen fields are ignored. `phase` is
 * 0 = down, 1 = move, 2 = up, any other value = cancel.
 *
 * @param handle        Client handle.
 * @param surface_id    Target display or window surface identifier.
 * @param is_stylus     Non-zero to send a stylus event, zero for touch.
 * @param pointer_id    Touch pointer identifier (touch events only).
 * @param phase         Touch/pen phase (0 = down, 1 = move, 2 = up, other = cancel).
 * @param norm_x        Normalized x coordinate.
 * @param norm_y        Normalized y coordinate.
 * @param pressure      Stylus pressure (stylus only).
 * @param tilt_x        Stylus x tilt (stylus only).
 * @param tilt_y        Stylus y tilt (stylus only).
 * @param barrel_button Non-zero when the stylus barrel button is held (stylus only).
 * @param eraser        Non-zero when the stylus eraser is active (stylus only).
 * @return `PRISMA_OK`; `PRISMA_ERR_NULL_HANDLE`; or `PRISMA_ERR_NOT_CONNECTED` when no session
 *         is connected or sending fails.
 */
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
/**
 * @brief Injects Unicode text through the input path.
 *
 * The UTF-8 string is copied and dispatched as a `UnicodeText` input event (the Host uses
 * Unicode key injection, such as `KEYEVENTF_UNICODE` on Windows).
 *
 * @param handle    Client handle.
 * @param utf8_text NUL-terminated UTF-8 text to inject.
 * @return `PRISMA_OK`; `PRISMA_ERR_NULL_HANDLE`; `PRISMA_ERR_INVALID_UTF8`; or
 *         `PRISMA_ERR_NOT_CONNECTED` when no session is connected or sending fails.
 */
int32_t prismadesk_client_send_unicode(PrismaClientHandle* handle, const char* utf8_text);
/**
 * @brief Sends a batch of input events encoded as a JSON array of `InputEvent`.
 *
 * The entire array is parsed before sending. Each element counts toward the handle input event
 * counter even when no session is connected. The batch is forwarded to the active session as one
 * batch.
 *
 * @param handle     Client handle.
 * @param batch_json NUL-terminated UTF-8 JSON array of `InputEvent`.
 * @return `PRISMA_OK`; `PRISMA_ERR_NULL_HANDLE`; `PRISMA_ERR_INVALID_UTF8`;
 *         `PRISMA_ERR_JSON_PARSE`; or `PRISMA_ERR_NOT_CONNECTED` when no session is connected or
 *         sending fails.
 */
int32_t prismadesk_client_send_input_batch_json(PrismaClientHandle* handle, const char* batch_json);

/* Virtual Display & Seamless RemoteApp Control */

/**
 * @brief Sends a `VirtualDisplayCommand` to the connected Host.
 *
 * The command can create, resize or remove an IDD virtual display, or toggle the Host privacy
 * black screen. The JSON is parsed as `VirtualDisplayCommand` before sending.
 *
 * @param handle   Client handle.
 * @param cmd_json NUL-terminated UTF-8 JSON `VirtualDisplayCommand`.
 * @return `PRISMA_OK`; `PRISMA_ERR_NULL_HANDLE`; `PRISMA_ERR_INVALID_UTF8`;
 *         `PRISMA_ERR_JSON_PARSE`; or `PRISMA_ERR_NOT_CONNECTED` when no session is connected or
 *         sending fails.
 */
int32_t prismadesk_client_virtual_display_json(PrismaClientHandle* handle, const char* cmd_json);
/**
 * @brief Sends a `SeamlessClientCommand` to the connected Host.
 *
 * Covers app catalog requests, app launch, window move/resize and focus/close. The JSON is parsed
 * as `SeamlessClientCommand` before sending.
 *
 * @param handle   Client handle.
 * @param cmd_json NUL-terminated UTF-8 JSON `SeamlessClientCommand`.
 * @return `PRISMA_OK`; `PRISMA_ERR_NULL_HANDLE`; `PRISMA_ERR_INVALID_UTF8`;
 *         `PRISMA_ERR_JSON_PARSE`; or `PRISMA_ERR_NOT_CONNECTED` when no session is connected or
 *         sending fails.
 */
int32_t prismadesk_client_seamless_command_json(PrismaClientHandle* handle, const char* cmd_json);
/**
 * @brief Returns the current Seamless RemoteApp window tree snapshot as JSON.
 *
 * @param handle Client handle.
 * @return Heap-allocated JSON string owned by the caller and released with
 *         prismadesk_client_free_string(), or NULL for a NULL handle or serialization failure.
 */
char* prismadesk_client_get_seamless_windows_json(PrismaClientHandle* handle);

/* Telemetry & UI Event Queue */

/**
 * @brief Returns a live `SessionStats` snapshot as JSON.
 *
 * With no connected session, returns a default `SessionStats` whose state is `Disconnected`.
 *
 * @param handle Client handle.
 * @return Heap-allocated JSON string owned by the caller and released with
 *         prismadesk_client_free_string(), or NULL for a NULL handle or serialization failure.
 */
char* prismadesk_client_get_stats_json(PrismaClientHandle* handle);
/**
 * @brief Pops the oldest queued UI event JSON from the handle FIFO queue.
 *
 * Events include connection errors (`UiEvent::Error`) and asynchronous wake progress
 * (`UiEvent::WakeProgress`). The queue holds at most 1024 entries and drops the oldest when full.
 *
 * @param handle Client handle.
 * @return Heap-allocated JSON string owned by the caller and released with
 *         prismadesk_client_free_string(), or NULL when `handle` is NULL or the queue is empty.
 */
char* prismadesk_client_poll_ui_event_json(PrismaClientHandle* handle);

#ifdef __cplusplus
}
#endif

#endif /* PRISMADESK_CLIENT_H */
