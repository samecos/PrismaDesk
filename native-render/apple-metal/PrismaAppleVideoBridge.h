#ifndef PRISMA_APPLE_VIDEO_BRIDGE_H
#define PRISMA_APPLE_VIDEO_BRIDGE_H

#import <Foundation/Foundation.h>
#import <CoreVideo/CoreVideo.h>
#import <CoreMedia/CoreMedia.h>
#import <VideoToolbox/VideoToolbox.h>
#import <Metal/Metal.h>

NS_ASSUME_NONNULL_BEGIN

/// Matches Flutter's `FlutterTexture` protocol signature so this bridge plugs directly
/// into `FlutterTextureRegistry` on macOS, iOS, and iPadOS without extra header coupling.
@protocol PrismaFlutterTextureProtocol <NSObject>
- (CVPixelBufferRef _Nullable)copyPixelBuffer;
@end

typedef void (^PrismaTextureFrameReadyBlock)(uint16_t trackId, uint32_t frameId);

/// Zero-copy VideoToolbox + Metal 4:4:4 / Dual-NV12 hardware video bridge for macOS/iOS/iPadOS.
/// Outputs IOSurface-backed `CVPixelBufferRef` directly to Flutter's `Texture(textureId:)`
/// at 120Hz ProMotion with zero CPU pixel copies.
@interface PrismaAppleVideoBridge : NSObject <PrismaFlutterTextureProtocol>

@property (nonatomic, readonly) uint16_t trackId;
@property (nonatomic, readonly) uint32_t currentWidth;
@property (nonatomic, readonly) uint32_t currentHeight;
@property (nonatomic, copy, nullable) PrismaTextureFrameReadyBlock onFrameReady;

- (nullable instancetype)initWithTrackId:(uint16_t)trackId
                             metalDevice:(nullable id<MTLDevice>)device
                         shaderLibraryPath:(nullable NSString *)metallibPath;

/// Configures or reconfigures VideoToolbox hardware decompression session(s) from parameter sets.
/// `codec`: 0 = HEVC, 1 = AV1, 2 = H264. `chroma`: 0 = Yuv444Native, 1 = Yuv444DualNv12, 2 = Yuv420.
- (BOOL)configureDecoderWithCodec:(uint8_t)codec
                           chroma:(uint8_t)chroma
                            width:(uint32_t)width
                           height:(uint32_t)height
                formatDescription:(CMVideoFormatDescriptionRef)formatDesc
             auxFormatDescription:(nullable CMVideoFormatDescriptionRef)auxFormatDesc;

/// Submits an assembled video frame (and optional Dual-NV12 auxiliary chroma bitstream)
/// directly from `prismadesk-client-core`'s C-FFI `PrismaVideoFrameCallback`.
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

/// Zero-copy FlutterTexture entrypoint: returns retained IOSurface-backed BGRA `CVPixelBufferRef`.
- (CVPixelBufferRef _Nullable)copyPixelBuffer;

/// Updates the native macOS `NSCursor` at 0ms lag from `PrismaCursorCallback` (no-op on iOS).
- (void)applyHardwareCursorRgba:(nullable const uint8_t *)rgbaPixels
                          width:(uint16_t)width
                         height:(uint16_t)height
                       hotspotX:(uint16_t)hotspotX
                       hotspotY:(uint16_t)hotspotY
                        visible:(BOOL)visible
                      shapeHash:(uint64_t)shapeHash;

- (void)invalidate;

@end

/// C-ABI trampoline functions that can be registered directly with `prismadesk_client_register_*_callback`.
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
