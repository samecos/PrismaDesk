/**
 * @file PrismaAppleVideoBridge.m
 * @brief Apple implementation of the VideoToolbox + Metal video bridge and its C-FFI
 *        trampolines.
 *
 * Frames arrive on the `prismadesk-client-core` callback thread and are submitted to
 * VideoToolbox; decoded frames arrive on VideoToolbox output threads, where Dual-NV12 pairs
 * are matched by frame id and composited with Metal before publication. `copyPixelBuffer` runs
 * on Flutter's raster thread, so the published output buffer and the pending Dual-NV12 buffers
 * are guarded by `_pixelBufferLock`. Cursor updates are dispatched to the main queue on
 * macOS. Configuration and invalidation mutate VideoToolbox state without holding
 * `_pixelBufferLock`.
 */
#import "PrismaAppleVideoBridge.h"
#import <os/lock.h>
#import <TargetConditionals.h>

#if TARGET_OS_OSX
#import <AppKit/AppKit.h>
#endif

/// Host-side constant buffer matching `PrismaColorUniforms` in `PrismaChroma444.metal`;
/// uploaded to Metal at `buffer(0)` via `setBytes:length:atIndex:`.
typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t color_space;
    float exposure_scale;
} PrismaMetalColorUniforms;

@interface PrismaAppleVideoBridge () {
    /// Guards `_latestOutputBuffer` and the pending Dual-NV12 buffers with their frame ids.
    os_unfair_lock _pixelBufferLock;
    /// Newest published output buffer retained for `copyPixelBuffer`; NULL when none.
    CVPixelBufferRef _latestOutputBuffer;
    /// Newest retained primary NV12 buffer waiting to be paired with its auxiliary frame.
    CVPixelBufferRef _pendingPrimaryNv12;
    /// Newest retained auxiliary NV12 buffer waiting to be paired with its primary frame.
    CVPixelBufferRef _pendingAuxNv12;
    /// Frame id of `_pendingPrimaryNv12`.
    uint32_t _pendingPrimaryFrameId;
    /// Frame id of `_pendingAuxNv12`.
    uint32_t _pendingAuxFrameId;

    /// VideoToolbox session for the primary bitstream; NULL until configured.
    VTDecompressionSessionRef _primarySession;
    /// VideoToolbox session for the Dual-NV12 auxiliary chroma bitstream; NULL unless active.
    VTDecompressionSessionRef _auxSession;
    /// Retained format description for `_primarySession`.
    CMVideoFormatDescriptionRef _primaryFormatDesc;
    /// Retained format description for `_auxSession`.
    CMVideoFormatDescriptionRef _auxFormatDesc;
    /// Cache used to wrap decoded CVPixelBuffers as Metal textures during composition.
    CVMetalTextureCacheRef _metalTextureCache;

    /// Codec id passed to the latest `configureDecoderWithCodec:...` call.
    uint8_t _activeCodec;
    /// Chroma id passed to the latest `configureDecoderWithCodec:...` call; selects the path.
    uint8_t _activeChroma;
    /// `shapeHash` of the currently applied `NSCursor` (macOS only).
    uint64_t _lastCursorShapeHash;
}

/// Metal device used for texture wrapping and Dual-NV12 composition.
@property (nonatomic, strong) id<MTLDevice> metalDevice;
/// Command queue used to submit the Dual-NV12 composition kernel.
@property (nonatomic, strong) id<MTLCommandQueue> commandQueue;
/// Compute pipeline for `prisma_dual_nv12_to_444_cs`; nil when unavailable.
@property (nonatomic, strong, nullable) id<MTLComputePipelineState> dualNv12Pipeline;
/// Compute pipeline for `prisma_yuv444_triplanar_cs`; nil when unavailable.
@property (nonatomic, strong, nullable) id<MTLComputePipelineState> triplanar444Pipeline;
/// Compute pipeline for `prisma_yuv444_biplanar_cs`; nil when unavailable.
@property (nonatomic, strong, nullable) id<MTLComputePipelineState> biplanar444Pipeline;
#if TARGET_OS_OSX
/// Maps cursor `shapeHash` values to cached `NSCursor` objects (macOS only).
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, NSCursor *> *cursorCache;
#endif

/// Handles one decoded VideoToolbox output buffer on the decoder output thread.
///
/// When `_activeChroma` is 1 the buffer is stored as pending primary or auxiliary (retained)
/// and, once both halves with the same frame id are present, composited and published. For
/// all other chroma modes the buffer becomes `_latestOutputBuffer` and `onFrameReady` fires
/// immediately.
- (void)handleDecodedPixelBuffer:(CVPixelBufferRef)pixelBuffer
                         isAux:(BOOL)isAux
                       frameId:(uint32_t)frameId;

@end

/// VideoToolbox output callback for the primary decoder session.
///
/// Drops the frame on decode status error or a missing image buffer/output refCon, recovers the
/// bridge from `decompressionOutputRefCon` and the frame id stashed in `sourceFrameRefCon`,
/// and forwards the image buffer to `-handleDecodedPixelBuffer:isAux:NO frameId:`. Info flags
/// and timestamps are unused.
static void PrismaVTPrimaryOutputCallback(
    void *decompressionOutputRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTDecodeInfoFlags infoFlags,
    CVImageBufferRef imageBuffer,
    CMTime presentationTimeStamp,
    CMTime presentationDuration
) {
    (void)infoFlags;
    (void)presentationTimeStamp;
    (void)presentationDuration;
    if (status != noErr || imageBuffer == NULL || decompressionOutputRefCon == NULL) {
        return;
    }
    PrismaAppleVideoBridge *bridge = (__bridge PrismaAppleVideoBridge *)decompressionOutputRefCon;
    uint32_t frameId = (uint32_t)(uintptr_t)sourceFrameRefCon;
    [bridge handleDecodedPixelBuffer:(CVPixelBufferRef)imageBuffer isAux:NO frameId:frameId];
}

/// VideoToolbox output callback for the Dual-NV12 auxiliary decoder session.
///
/// Behaves like `PrismaVTPrimaryOutputCallback`, forwarding decoded frames to
/// `-handleDecodedPixelBuffer:isAux:YES frameId:`.
static void PrismaVTAuxOutputCallback(
    void *decompressionOutputRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTDecodeInfoFlags infoFlags,
    CVImageBufferRef imageBuffer,
    CMTime presentationTimeStamp,
    CMTime presentationDuration
) {
    (void)infoFlags;
    (void)presentationTimeStamp;
    (void)presentationDuration;
    if (status != noErr || imageBuffer == NULL || decompressionOutputRefCon == NULL) {
        return;
    }
    PrismaAppleVideoBridge *bridge = (__bridge PrismaAppleVideoBridge *)decompressionOutputRefCon;
    uint32_t frameId = (uint32_t)(uintptr_t)sourceFrameRefCon;
    [bridge handleDecodedPixelBuffer:(CVPixelBufferRef)imageBuffer isAux:YES frameId:frameId];
}

@implementation PrismaAppleVideoBridge

/// Creates the Metal device, command queue, texture cache and optional compute pipelines.
/// Falls back to the default library when `metallibPath` is empty or fails to load; pipeline
/// creation is skipped for functions the library does not define. Returns nil when no Metal
/// device is available.
- (nullable instancetype)initWithTrackId:(uint16_t)trackId
                             metalDevice:(nullable id<MTLDevice>)device
                       shaderLibraryPath:(nullable NSString *)metallibPath {
    self = [super init];
    if (!self) {
        return nil;
    }
    _trackId = trackId;
    _pixelBufferLock = OS_UNFAIR_LOCK_INIT;
    _metalDevice = device ?: MTLCreateSystemDefaultDevice();
    if (!_metalDevice) {
        return nil;
    }
    _commandQueue = [_metalDevice newCommandQueue];
#if TARGET_OS_OSX
    _cursorCache = [NSMutableDictionary dictionaryWithCapacity:64];
#endif

    CVMetalTextureCacheCreate(kCFAllocatorDefault, NULL, _metalDevice, NULL, &_metalTextureCache);

    NSError *libError = nil;
    id<MTLLibrary> library = nil;
    if (metallibPath.length > 0) {
        NSURL *url = [NSURL fileURLWithPath:metallibPath];
        library = [_metalDevice newLibraryWithURL:url error:&libError];
    }
    // Prefer an explicit .metallib path; fall back to the default library when it is missing
    // or fails to load.
    if (!library) {
        library = [_metalDevice newDefaultLibrary];
    }

    if (library) {
        id<MTLFunction> dualFn = [library newFunctionWithName:@"prisma_dual_nv12_to_444_cs"];
        if (dualFn) {
            _dualNv12Pipeline = [_metalDevice newComputePipelineStateWithFunction:dualFn error:nil];
        }
        id<MTLFunction> triFn = [library newFunctionWithName:@"prisma_yuv444_triplanar_cs"];
        if (triFn) {
            _triplanar444Pipeline = [_metalDevice newComputePipelineStateWithFunction:triFn error:nil];
        }
        id<MTLFunction> biFn = [library newFunctionWithName:@"prisma_yuv444_biplanar_cs"];
        if (biFn) {
            _biplanar444Pipeline = [_metalDevice newComputePipelineStateWithFunction:biFn error:nil];
        }
    }

    return self;
}

/// Releases every retained CoreFoundation/Metal resource by calling `invalidate`.
- (void)dealloc {
    [self invalidate];
}

/// Invalidates and releases both decompression sessions, their format descriptions, the Metal
/// texture cache and, under `_pixelBufferLock`, the latest output and pending NV12 buffers.
- (void)invalidate {
    if (_primarySession) {
        VTDecompressionSessionInvalidate(_primarySession);
        CFRelease(_primarySession);
        _primarySession = NULL;
    }
    if (_auxSession) {
        VTDecompressionSessionInvalidate(_auxSession);
        CFRelease(_auxSession);
        _auxSession = NULL;
    }
    if (_primaryFormatDesc) {
        CFRelease(_primaryFormatDesc);
        _primaryFormatDesc = NULL;
    }
    if (_auxFormatDesc) {
        CFRelease(_auxFormatDesc);
        _auxFormatDesc = NULL;
    }
    if (_metalTextureCache) {
        CFRelease(_metalTextureCache);
        _metalTextureCache = NULL;
    }
    os_unfair_lock_lock(&_pixelBufferLock);
    if (_latestOutputBuffer) {
        CFRelease(_latestOutputBuffer);
        _latestOutputBuffer = NULL;
    }
    if (_pendingPrimaryNv12) {
        CFRelease(_pendingPrimaryNv12);
        _pendingPrimaryNv12 = NULL;
    }
    if (_pendingAuxNv12) {
        CFRelease(_pendingAuxNv12);
        _pendingAuxNv12 = NULL;
    }
    os_unfair_lock_unlock(&_pixelBufferLock);
}

/// Creates a real-time VideoToolbox decompression session for `formatDesc`.
///
/// Requests decoder-owned pixel buffers of `cvPixelFormat` backed by an IOSurface and
/// Metal-compatible; on macOS the decoder specification also asks for hardware-accelerated
/// decode. The output callback record stores `self` as an unretained refCon. On success sets
/// `kVTDecompressionPropertyKey_RealTime` and returns a +1 session reference; returns NULL
/// when `VTDecompressionSessionCreate` fails.
- (VTDecompressionSessionRef)createVTSessionWithFormat:(CMVideoFormatDescriptionRef)formatDesc
                                           pixelFormat:(OSType)cvPixelFormat
                                              callback:(VTDecompressionOutputCallback)callback {
    NSDictionary *destAttrs = @{
        (id)kCVPixelBufferPixelFormatTypeKey: @(cvPixelFormat),
        (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        (id)kCVPixelBufferMetalCompatibilityKey: @YES,
    };

    NSDictionary *decoderSpec = @{
#if TARGET_OS_OSX
        (id)kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: @YES,
#endif
    };

    VTDecompressionOutputCallbackRecord cbRecord;
    cbRecord.decompressionOutputCallback = callback;
    cbRecord.decompressionOutputRefCon = (__bridge void *)self;

    VTDecompressionSessionRef session = NULL;
    OSStatus status = VTDecompressionSessionCreate(
        kCFAllocatorDefault,
        formatDesc,
        (__bridge CFDictionaryRef)decoderSpec,
        (__bridge CFDictionaryRef)destAttrs,
        &cbRecord,
        &session
    );
    if (status != noErr || session == NULL) {
        return NULL;
    }
    VTSessionSetProperty(session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
    return session;
}

/// Releases previous sessions and format descriptions, records the active codec/chroma and
/// frame size, chooses the decoder output pixel format and creates the primary session plus,
/// for Dual-NV12 with a non-NULL auxiliary description, the auxiliary session. Returns `NO`
/// when a session cannot be created.
- (BOOL)configureDecoderWithCodec:(uint8_t)codec
                           chroma:(uint8_t)chroma
                            width:(uint32_t)width
                           height:(uint32_t)height
                formatDescription:(CMVideoFormatDescriptionRef)formatDesc
             auxFormatDescription:(nullable CMVideoFormatDescriptionRef)auxFormatDesc {
    if (_primarySession) {
        VTDecompressionSessionInvalidate(_primarySession);
        CFRelease(_primarySession);
        _primarySession = NULL;
    }
    if (_auxSession) {
        VTDecompressionSessionInvalidate(_auxSession);
        CFRelease(_auxSession);
        _auxSession = NULL;
    }
    if (_primaryFormatDesc) {
        CFRelease(_primaryFormatDesc);
        _primaryFormatDesc = NULL;
    }
    if (_auxFormatDesc) {
        CFRelease(_auxFormatDesc);
        _auxFormatDesc = NULL;
    }

    _activeCodec = codec;
    _activeChroma = chroma;
    _currentWidth = width;
    _currentHeight = height;

    // Native 4:4:4 uses kCVPixelFormatType_444YpCbCr8 / 4444; Dual-NV12 & 4:2:0 use full-range NV12
    OSType primaryFmt = (chroma == 0)
        ? kCVPixelFormatType_444YpCbCr8
        : kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;

    _primaryFormatDesc = (CMVideoFormatDescriptionRef)CFRetain(formatDesc);
    _primarySession = [self createVTSessionWithFormat:_primaryFormatDesc
                                          pixelFormat:primaryFmt
                                             callback:PrismaVTPrimaryOutputCallback];
    if (!_primarySession) {
        return NO;
    }

    if (chroma == 1 && auxFormatDesc != NULL) {
        _auxFormatDesc = (CMVideoFormatDescriptionRef)CFRetain(auxFormatDesc);
        _auxSession = [self createVTSessionWithFormat:_auxFormatDesc
                                          pixelFormat:kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
                                             callback:PrismaVTAuxOutputCallback];
        if (!_auxSession) {
            return NO;
        }
    }

    return YES;
}

/// Copies `bytes` into a CoreMedia block buffer, wraps it in a single-sample
/// `CMSampleBuffer`, and submits it to `session` for asynchronous decode.
///
/// The copy means the caller's buffer may be released as soon as this method returns. `frameId`
/// is passed through as the decode callback refCon so output callbacks can correlate Dual-NV12
/// halves. Returns `NO` when any CoreMedia call or `VTDecompressionSessionDecodeFrame` fails.
- (BOOL)decodeRawBuffer:(const uint8_t *)bytes
                 length:(size_t)length
                session:(VTDecompressionSessionRef)session
             formatDesc:(CMVideoFormatDescriptionRef)formatDesc
                frameId:(uint32_t)frameId {
    if (!session || !formatDesc || !bytes || length == 0) {
        return NO;
    }

    CMBlockBufferRef blockBuf = NULL;
    OSStatus status = CMBlockBufferCreateWithMemoryBlock(
        kCFAllocatorDefault,
        NULL,
        length,
        kCFAllocatorDefault,
        NULL,
        0,
        length,
        0,
        &blockBuf
    );
    if (status != noErr || !blockBuf) {
        return NO;
    }
    // Copy the caller's bytes now: the block buffer owns its memory, so the FFI pointer only
    // has to be valid for this call.
    status = CMBlockBufferReplaceDataBytes(bytes, blockBuf, 0, length);
    if (status != noErr) {
        CFRelease(blockBuf);
        return NO;
    }

    CMSampleBufferRef sampleBuf = NULL;
    const size_t sampleSizeArray[1] = { length };
    status = CMSampleBufferCreateReady(
        kCFAllocatorDefault,
        blockBuf,
        formatDesc,
        1,
        0,
        NULL,
        1,
        sampleSizeArray,
        &sampleBuf
    );
    CFRelease(blockBuf);
    if (status != noErr || !sampleBuf) {
        return NO;
    }

    // Decode asynchronously with temporal processing enabled; the frame id travels through
    // the sourceFrameRefCon to the output callback.
    VTDecodeFrameFlags flags = kVTDecodeFrame_EnableAsynchronousDecompression
                             | kVTDecodeFrame_EnableTemporalProcessing;
    VTDecodeInfoFlags outFlags = 0;
    status = VTDecompressionSessionDecodeFrame(
        session,
        sampleBuf,
        flags,
        (void *)(uintptr_t)frameId,
        &outFlags
    );
    CFRelease(sampleBuf);
    return (status == noErr);
}

/// Updates `_currentWidth`/`_currentHeight` and submits the primary bitstream, then the
/// auxiliary bitstream when `chroma` is 1, aux bytes are present and an auxiliary session
/// exists. `codec` and `isKeyframe` are unused. Returns `NO` when a decode submission fails.
- (BOOL)submitFrameBytes:(const uint8_t *)primaryBytes
              primaryLen:(size_t)primaryLen
          auxChromaBytes:(nullable const uint8_t *)auxBytes
            auxChromaLen:(size_t)auxLen
                   codec:(uint8_t)codec
                  chroma:(uint8_t)chroma
                   width:(uint32_t)width
                  height:(uint32_t)height
              isKeyframe:(BOOL)isKeyframe
                 frameId:(uint32_t)frameId {
    (void)codec;
    (void)isKeyframe;
    _currentWidth = width;
    _currentHeight = height;

    BOOL ok = [self decodeRawBuffer:primaryBytes
                             length:primaryLen
                            session:_primarySession
                         formatDesc:_primaryFormatDesc
                            frameId:frameId];
    if (ok && chroma == 1 && auxBytes != NULL && auxLen > 0 && _auxSession != NULL) {
        ok = [self decodeRawBuffer:auxBytes
                            length:auxLen
                           session:_auxSession
                        formatDesc:_auxFormatDesc
                           frameId:frameId];
    }
    return ok;
}

/// Creates a +1 `kCVPixelFormatType_32BGRA` `CVPixelBuffer` with IOSurface backing and Metal
/// compatibility for Metal composition output; returns NULL on failure.
- (nullable CVPixelBufferRef)createZeroCopyIOSurfaceBGRAWithWidth:(uint32_t)width height:(uint32_t)height {
    NSDictionary *attrs = @{
        (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        (id)kCVPixelBufferMetalCompatibilityKey: @YES,
    };
    CVPixelBufferRef outBuf = NULL;
    CVReturn ret = CVPixelBufferCreate(
        kCFAllocatorDefault,
        width,
        height,
        kCVPixelFormatType_32BGRA,
        (__bridge CFDictionaryRef)attrs,
        &outBuf
    );
    return (ret == kCVReturnSuccess) ? outBuf : NULL;
}

/// Reconstructs 4:4:4 from a matched primary/auxiliary NV12 pair with the
/// `prisma_dual_nv12_to_444_cs` Metal kernel and publishes the resulting BGRA buffer.
///
/// Binds primary and auxiliary Y planes (R8Unorm, full resolution) and UV planes (RG8Unorm,
/// half resolution) as textures 0-3, the BGRA8Unorm output as texture 4, and uniforms
/// `{w, h, 0, 1.0}` (BT.709 full-range, exposure 1.0). Waits for the GPU to finish before
/// replacing `_latestOutputBuffer` under `_pixelBufferLock` and firing `onFrameReady`.
/// Publishes nothing when the pipeline or texture cache is unavailable or when creating the
/// output buffer or any Metal texture wrapper fails.
- (void)compositeDualNv12Primary:(CVPixelBufferRef)primary
                             aux:(CVPixelBufferRef)aux
                         frameId:(uint32_t)frameId {
    if (!_dualNv12Pipeline || !_metalTextureCache) {
        return;
    }
    uint32_t w = (uint32_t)CVPixelBufferGetWidth(primary);
    uint32_t h = (uint32_t)CVPixelBufferGetHeight(primary);
    CVPixelBufferRef outBg = [self createZeroCopyIOSurfaceBGRAWithWidth:w height:h];
    if (!outBg) {
        return;
    }

    // Each decoded 4:2:0 buffer exposes plane 0 as full-resolution Y (R8Unorm) and plane 1 as
    // half-resolution interleaved UV (RG8Unorm); both substreams are mapped this way.
    CVMetalTextureRef t0Y = NULL, t0UV = NULL, t1Y = NULL, t1UV = NULL, tOut = NULL;
    CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, _metalTextureCache, primary, NULL, MTLPixelFormatR8Unorm, w, h, 0, &t0Y);
    CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, _metalTextureCache, primary, NULL, MTLPixelFormatRG8Unorm, w / 2, h / 2, 1, &t0UV);
    CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, _metalTextureCache, aux, NULL, MTLPixelFormatR8Unorm, w, h, 0, &t1Y);
    CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, _metalTextureCache, aux, NULL, MTLPixelFormatRG8Unorm, w / 2, h / 2, 1, &t1UV);
    CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, _metalTextureCache, outBg, NULL, MTLPixelFormatBGRA8Unorm, w, h, 0, &tOut);

    if (t0Y && t0UV && t1Y && t1UV && tOut) {
        id<MTLCommandBuffer> cmd = [_commandQueue commandBuffer];
        id<MTLComputeCommandEncoder> enc = [cmd computeCommandEncoder];
        [enc setComputePipelineState:_dualNv12Pipeline];
        [enc setTexture:CVMetalTextureGetTexture(t0Y) atIndex:0];
        [enc setTexture:CVMetalTextureGetTexture(t0UV) atIndex:1];
        [enc setTexture:CVMetalTextureGetTexture(t1Y) atIndex:2];
        [enc setTexture:CVMetalTextureGetTexture(t1UV) atIndex:3];
        [enc setTexture:CVMetalTextureGetTexture(tOut) atIndex:4];

        PrismaMetalColorUniforms uniforms = { w, h, 0u, 1.0f };
        [enc setBytes:&uniforms length:sizeof(uniforms) atIndex:0];

        MTLSize tg = MTLSizeMake(16, 16, 1);
        MTLSize grid = MTLSizeMake((w + 15) / 16, (h + 15) / 16, 1);
        [enc dispatchThreadgroups:grid threadsPerThreadgroup:tg];
        [enc endEncoding];
        [cmd commit];
        // Wait for the GPU so Flutter never samples a partially written output buffer.
        [cmd waitUntilCompleted];

        os_unfair_lock_lock(&_pixelBufferLock);
        if (_latestOutputBuffer) {
            CFRelease(_latestOutputBuffer);
        }
        _latestOutputBuffer = outBg;
        os_unfair_lock_unlock(&_pixelBufferLock);

        if (self.onFrameReady) {
            self.onFrameReady(_trackId, frameId);
        }
    } else {
        CFRelease(outBg);
    }

    if (t0Y) CFRelease(t0Y);
    if (t0UV) CFRelease(t0UV);
    if (t1Y) CFRelease(t1Y);
    if (t1UV) CFRelease(t1UV);
    if (tOut) CFRelease(tOut);
}

/// Handles one decoded buffer: for Dual-NV12 stores it as a pending half and composites once
/// both halves share a frame id; otherwise replaces `_latestOutputBuffer` and fires
/// `onFrameReady`.
- (void)handleDecodedPixelBuffer:(CVPixelBufferRef)pixelBuffer
                           isAux:(BOOL)isAux
                         frameId:(uint32_t)frameId {
    if (_activeChroma == 1) {
        // Dual-NV12: keep the newest primary and auxiliary halves and composite them as soon
        // as both carry the same frame id; unmatched halves stay pending until replaced.
        CVPixelBufferRef matchedPrimary = NULL;
        CVPixelBufferRef matchedAux = NULL;

        os_unfair_lock_lock(&_pixelBufferLock);
        if (isAux) {
            if (_pendingAuxNv12) CFRelease(_pendingAuxNv12);
            _pendingAuxNv12 = (CVPixelBufferRef)CFRetain(pixelBuffer);
            _pendingAuxFrameId = frameId;
        } else {
            if (_pendingPrimaryNv12) CFRelease(_pendingPrimaryNv12);
            _pendingPrimaryNv12 = (CVPixelBufferRef)CFRetain(pixelBuffer);
            _pendingPrimaryFrameId = frameId;
        }
        if (_pendingPrimaryNv12 && _pendingAuxNv12 && _pendingPrimaryFrameId == _pendingAuxFrameId) {
            matchedPrimary = _pendingPrimaryNv12;
            matchedAux = _pendingAuxNv12;
            _pendingPrimaryNv12 = NULL;
            _pendingAuxNv12 = NULL;
        }
        os_unfair_lock_unlock(&_pixelBufferLock);

        if (matchedPrimary && matchedAux) {
            [self compositeDualNv12Primary:matchedPrimary aux:matchedAux frameId:frameId];
            CFRelease(matchedPrimary);
            CFRelease(matchedAux);
        }
        return;
    }

    // Direct zero-copy IOSurface handoff for native single-stream 4:4:4 / 4:2:0
    os_unfair_lock_lock(&_pixelBufferLock);
    if (_latestOutputBuffer) {
        CFRelease(_latestOutputBuffer);
    }
    _latestOutputBuffer = (CVPixelBufferRef)CFRetain(pixelBuffer);
    os_unfair_lock_unlock(&_pixelBufferLock);

    if (self.onFrameReady) {
        self.onFrameReady(_trackId, frameId);
    }
}

/// Returns a retained copy of `_latestOutputBuffer` under `_pixelBufferLock`, or NULL when no
/// frame has been published.
- (CVPixelBufferRef _Nullable)copyPixelBuffer {
    os_unfair_lock_lock(&_pixelBufferLock);
    CVPixelBufferRef out = _latestOutputBuffer ? (CVPixelBufferRef)CFRetain(_latestOutputBuffer) : NULL;
    os_unfair_lock_unlock(&_pixelBufferLock);
    return out;
}

/// Copies the RGBA cursor bitmap (`width * height * 4` bytes) and dispatches cursor
/// installation to the main queue, where `NSCursor` and `cursorCache` are only touched. On
/// non-macOS targets all arguments are ignored.
- (void)applyHardwareCursorRgba:(nullable const uint8_t *)rgbaPixels
                          width:(uint16_t)width
                         height:(uint16_t)height
                       hotspotX:(uint16_t)hotspotX
                       hotspotY:(uint16_t)hotspotY
                        visible:(BOOL)visible
                      shapeHash:(uint64_t)shapeHash {
#if TARGET_OS_OSX
    NSData *pixelCopy = (rgbaPixels && width > 0 && height > 0)
        ? [NSData dataWithBytes:rgbaPixels length:(NSUInteger)width * (NSUInteger)height * 4u]
        : nil;
    // NSCursor must be manipulated on the main thread; pixelCopy keeps the bitmap alive
    // independently of the caller's buffer.
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!visible) {
            [NSCursor hide];
            return;
        }
        [NSCursor unhide];
        // Same shape already applied and no new bitmap supplied: keep the current cursor.
        if (shapeHash == self->_lastCursorShapeHash && !pixelCopy) {
            return;
        }
        NSNumber *key = @(shapeHash);
        NSCursor *cached = self.cursorCache[key];
        if (!cached && pixelCopy) {
            NSBitmapImageRep *rep = [[NSBitmapImageRep alloc]
                initWithBitmapDataPlanes:NULL
                              pixelsWide:width
                              pixelsHigh:height
                           bitsPerSample:8
                         samplesPerPixel:4
                                hasAlpha:YES
                                isPlanar:NO
                          colorSpaceName:NSCalibratedRGBColorSpace
                             bytesPerRow:width * 4
                            bitsPerPixel:32];
            if (rep && [rep bitmapData]) {
                memcpy([rep bitmapData], pixelCopy.bytes, pixelCopy.length);
                NSImage *img = [[NSImage alloc] initWithSize:NSMakeSize(width, height)];
                [img addRepresentation:rep];
                cached = [[NSCursor alloc] initWithImage:img hotSpot:NSMakePoint(hotspotX, hotspotY)];
                // Bound cache growth by clearing all cached cursors once it exceeds 128 entries.
                if (self.cursorCache.count > 128) {
                    [self.cursorCache removeAllObjects];
                }
                self.cursorCache[key] = cached;
            }
        }
        if (cached) {
            self->_lastCursorShapeHash = shapeHash;
            [cached set];
        }
    });
#else
    (void)rgbaPixels;
    (void)width;
    (void)height;
    (void)hotspotX;
    (void)hotspotY;
    (void)visible;
    (void)shapeHash;
#endif
}

@end

/// `PrismaVideoFrameCallback` implementation: ignores `track_id` (the bridge is bound to one
/// track), `host_encode_us` and `network_transit_us`, drops frames without `user_data`,
/// `frame_ptr` or length, and forwards the remaining fields to `-submitFrameBytes:...`.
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
) {
    (void)track_id;
    (void)host_encode_us;
    (void)network_transit_us;
    if (!user_data || !frame_ptr || frame_len == 0) {
        return;
    }
    PrismaAppleVideoBridge *bridge = (__bridge PrismaAppleVideoBridge *)user_data;
    [bridge submitFrameBytes:frame_ptr
                  primaryLen:frame_len
              auxChromaBytes:aux_chroma_ptr
                auxChromaLen:aux_chroma_len
                       codec:codec
                      chroma:chroma
                       width:width
                      height:height
                  isKeyframe:(is_keyframe != 0)
                     frameId:frame_id];
}

/// `PrismaCursorCallback` implementation: ignores `surface_id`, cursor position,
/// `pixel_format` and `pixels_len`, forwards the pixel pointer only when `has_shape` is
/// non-zero, and returns early when `user_data` is NULL.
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
) {
    (void)surface_id;
    (void)x;
    (void)y;
    (void)pixel_format;
    (void)pixels_len;
    if (!user_data) {
        return;
    }
    PrismaAppleVideoBridge *bridge = (__bridge PrismaAppleVideoBridge *)user_data;
    [bridge applyHardwareCursorRgba:(has_shape ? pixels_ptr : NULL)
                              width:width
                             height:height
                           hotspotX:hotspot_x
                           hotspotY:hotspot_y
                            visible:(visible != 0)
                          shapeHash:shape_hash];
}
