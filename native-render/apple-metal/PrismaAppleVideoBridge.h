#ifndef PRISMA_APPLE_VIDEO_BRIDGE_H
#define PRISMA_APPLE_VIDEO_BRIDGE_H

/**
 * @file PrismaAppleVideoBridge.h
 * @brief Objective-C interface for the Apple video bridge: VideoToolbox hardware decode,
 *        Metal-based Dual-NV12 4:4:4 reconstruction and IOSurface handoff to Flutter.
 *
 * Targets macOS, iOS and iPadOS. The C-FFI trampolines at the bottom match
 * `PrismaVideoFrameCallback` and `PrismaCursorCallback` from `prismadesk_client.h` and run on
 * `prismadesk-client-core` runtime threads; `copyPixelBuffer` runs on Flutter's raster thread
 * and is synchronised with the decode output path by an internal unfair lock.
 */

#import <Foundation/Foundation.h>
#import <CoreVideo/CoreVideo.h>
#import <CoreMedia/CoreMedia.h>
#import <VideoToolbox/VideoToolbox.h>
#import <Metal/Metal.h>

NS_ASSUME_NONNULL_BEGIN

/**
 * Matches Flutter's `FlutterTexture` protocol signature so this bridge plugs directly into
 * `FlutterTextureRegistry` on macOS, iOS and iPadOS without extra header coupling.
 */
@protocol PrismaFlutterTextureProtocol <NSObject>
/// Returns a retained reference to the newest output pixel buffer, or `NULL` when none is
/// available; the caller takes ownership of the returned buffer.
- (CVPixelBufferRef _Nullable)copyPixelBuffer;
@end

/// Invoked after a new output frame has been published, with the bridge's track id and the
/// frame id of the decoded frame; called from the VideoToolbox output thread.
typedef void (^PrismaTextureFrameReadyBlock)(uint16_t trackId, uint32_t frameId);

/**
 * Zero-copy VideoToolbox + Metal 4:4:4 / Dual-NV12 hardware video bridge for macOS, iOS and
 * iPadOS.
 *
 * Decoded frames are published as IOSurface-backed `CVPixelBufferRef`s to Flutter's
 * `Texture(textureId:)`; Dual-NV12 frames are first composited on the GPU into a BGRA
 * IOSurface pixel buffer by `prisma_dual_nv12_to_444_cs`.
 */
@interface PrismaAppleVideoBridge : NSObject <PrismaFlutterTextureProtocol>

/// Video track served by this bridge; reported as the first argument of `onFrameReady`.
@property (nonatomic, readonly) uint16_t trackId;
/// Width of the most recently configured or submitted frame, in pixels.
@property (nonatomic, readonly) uint32_t currentWidth;
/// Height of the most recently configured or submitted frame, in pixels.
@property (nonatomic, readonly) uint32_t currentHeight;
/// Invoked after a decoded (or Dual-NV12 composited) frame becomes available; may be nil.
@property (nonatomic, copy, nullable) PrismaTextureFrameReadyBlock onFrameReady;

/**
 * Initialises a bridge for one video track.
 *
 * Creates the command queue and Metal texture cache, loads the Metal library from
 * `metallibPath` when it is non-empty and readable (otherwise the device's default library),
 * and builds whichever of `prisma_dual_nv12_to_444_cs`, `prisma_yuv444_triplanar_cs` and
 * `prisma_yuv444_biplanar_cs` the library provides.
 *
 * @param trackId Video track identifier reported through `onFrameReady`.
 * @param device Metal device to use, or nil to use `MTLCreateSystemDefaultDevice()`.
 * @param metallibPath Path of a compiled `.metallib`, or nil to use the default library.
 * @return The initialised bridge, or nil when no Metal device is available.
 */
- (nullable instancetype)initWithTrackId:(uint16_t)trackId
                             metalDevice:(nullable id<MTLDevice>)device
                         shaderLibraryPath:(nullable NSString *)metallibPath;

/**
 * Configures or reconfigures the VideoToolbox hardware decompression session(s) from
 * parameter sets.
 *
 * Releases previous sessions and format descriptions, retains the supplied format
 * description(s), and records `codec`, `chroma` and the frame size as the active
 * configuration. `chroma` selects the decoder output pixel formats: `0` yields
 * `kCVPixelFormatType_444YpCbCr8`, while `1` and `2` yield full-range NV12
 * (`kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`). When `chroma` is `1` and
 * `auxFormatDesc` is non-NULL an auxiliary NV12 session is created for the chroma substream.
 *
 * @param codec 0 = HEVC, 1 = AV1, 2 = H264.
 * @param chroma 0 = Yuv444Native, 1 = Yuv444DualNv12, 2 = Yuv420.
 * @param width Frame width in pixels.
 * @param height Frame height in pixels.
 * @param formatDesc Format description of the primary bitstream.
 * @param auxFormatDesc Format description of the Dual-NV12 auxiliary chroma bitstream, or
 *        NULL when there is none.
 * @return `NO` when either decompression session cannot be created; `YES` otherwise.
 */
- (BOOL)configureDecoderWithCodec:(uint8_t)codec
                           chroma:(uint8_t)chroma
                            width:(uint32_t)width
                           height:(uint32_t)height
                formatDescription:(CMVideoFormatDescriptionRef)formatDesc
             auxFormatDescription:(nullable CMVideoFormatDescriptionRef)auxFormatDesc;

/**
 * Submits an assembled video frame (and optional Dual-NV12 auxiliary chroma bitstream)
 * directly from `prismadesk-client-core`'s C-FFI `PrismaVideoFrameCallback`.
 *
 * Updates `currentWidth`/`currentHeight`, copies the primary bytes into a CoreMedia block
 * buffer and submits them to the primary decoder; when `chroma` is `1`, `auxBytes`/`auxLen`
 * are non-empty and an auxiliary session exists, the auxiliary bitstream is submitted too.
 * `codec` and `isKeyframe` are currently unused. The input buffers need only stay valid for
 * the duration of the call because the bytes are copied synchronously.
 *
 * @return `NO` when a decode submission fails; `YES` otherwise.
 */
- (BOOL)submitFrameBytes:(const uint8_t *)primaryBytes
              primaryLen:(size_t)primaryLen
          auxChromaBytes:(nullable const uint8_t *)auxBytes
            auxChromaLen:(size_t)auxLen
                   codec:(uint8_t)codec
                  chroma:(uint8_t)chroma
                   width:(uint32_t)width
                  height:(uint32_t)height
              isKeyframe:(BOOL)isKeyframe
                 frameId:(uint32_t)frameId;

/**
 * Zero-copy FlutterTexture entrypoint.
 *
 * Returns a retained reference to the newest published IOSurface-backed `CVPixelBufferRef`
 * (BGRA for Dual-NV12 output, decoder-native for direct 4:4:4/4:2:0), or `NULL` when no
 * frame has been published yet. The caller owns the returned reference.
 */
- (CVPixelBufferRef _Nullable)copyPixelBuffer;

/**
 * Applies the remote hardware cursor as the native macOS `NSCursor` (no-op on iOS).
 *
 * Copies `width * height * 4` RGBA bytes and, on the main queue, hides/unhides `NSCursor`
 * and installs or re-applies a cursor cached by `shapeHash` (the cache is cleared when it
 * exceeds 128 entries). Passing NULL `rgbaPixels` or zero geometry skips the bitmap upload
 * and only hides/unhides or selects a cached cursor; the already-applied shape hash with no
 * new bitmap is a no-op.
 */
- (void)applyHardwareCursorRgba:(nullable const uint8_t *)rgbaPixels
                          width:(uint16_t)width
                         height:(uint16_t)height
                       hotspotX:(uint16_t)hotspotX
                       hotspotY:(uint16_t)hotspotY
                        visible:(BOOL)visible
                      shapeHash:(uint64_t)shapeHash;

/// Invalidates and releases the VideoToolbox sessions and format descriptions, the Metal
/// texture cache, and the latest and pending pixel buffers; safe to call more than once.
- (void)invalidate;

@end

/**
 * C-ABI trampolines that can be registered directly with
 * `prismadesk_client_register_video_callback()` and
 * `prismadesk_client_register_cursor_callback()`.
 *
 * `user_data` must be a borrowed pointer to the `PrismaAppleVideoBridge` instance.
 */

/**
 * `PrismaVideoFrameCallback` trampoline.
 *
 * Drops frames with a null `user_data`/`frame_ptr` or zero `frame_len`; otherwise forwards
 * the frame to `-submitFrameBytes:...`. `track_id` (the bridge is bound to one track),
 * `host_encode_us` and `network_transit_us` are ignored. Callback pointers are only valid
 * during the call and the bridge copies the frame bytes before returning.
 *
 * @param user_data Bridge instance registered as the callback's opaque context.
 * @param frame_ptr Primary bitstream bytes; valid only during the call.
 * @param aux_chroma_ptr Auxiliary Dual-NV12 chroma bitstream, or NULL when absent.
 * @param is_keyframe Non-zero when the frame (or a Dual-NV12 half) is a keyframe.
 */
void prisma_apple_video_ffi_trampoline(
    void * _Nullable user_data,
    uint16_t track_id,
    uint8_t codec,
    uint8_t chroma,
    const uint8_t * _Nullable frame_ptr,
    size_t frame_len,
    const uint8_t * _Nullable aux_chroma_ptr,
    size_t aux_chroma_len,
    uint32_t width,
    uint32_t height,
    uint8_t is_keyframe,
    uint32_t frame_id,
    uint32_t host_encode_us,
    uint32_t network_transit_us
);

/**
 * `PrismaCursorCallback` trampoline.
 *
 * Returns immediately when `user_data` is NULL; otherwise forwards visibility, cursor shape
 * metadata and RGBA pixels (only when `has_shape` is non-zero) to
 * `-applyHardwareCursorRgba:...`. `surface_id`, `x`, `y`, `pixel_format` and `pixels_len`
 * are ignored.
 *
 * @param user_data Bridge instance registered as the callback's opaque context.
 * @param has_shape Non-zero when shape metadata and pixels are included.
 * @param pixels_ptr Cursor shape pixels (4 bytes per pixel, as `-applyHardwareCursorRgba:...`
 *        copies); valid only during the call.
 */
void prisma_apple_cursor_ffi_trampoline(
    void * _Nullable user_data,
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
    const uint8_t * _Nullable pixels_ptr,
    size_t pixels_len
);

NS_ASSUME_NONNULL_END

#endif /* PRISMA_APPLE_VIDEO_BRIDGE_H */
