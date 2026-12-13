#import "PrismaAppleVideoBridge.h"
#import <os/lock.h>
#import <TargetConditionals.h>

#if TARGET_OS_OSX
#import <AppKit/AppKit.h>
#endif

typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t color_space;
    float exposure_scale;
} PrismaMetalColorUniforms;

@interface PrismaAppleVideoBridge () {
    os_unfair_lock _pixelBufferLock;
    CVPixelBufferRef _latestOutputBuffer;
    CVPixelBufferRef _pendingPrimaryNv12;
    CVPixelBufferRef _pendingAuxNv12;
    uint32_t _pendingPrimaryFrameId;
    uint32_t _pendingAuxFrameId;

    VTDecompressionSessionRef _primarySession;
    VTDecompressionSessionRef _auxSession;
    CMVideoFormatDescriptionRef _primaryFormatDesc;
    CMVideoFormatDescriptionRef _auxFormatDesc;
    CVMetalTextureCacheRef _metalTextureCache;

    uint8_t _activeCodec;
    uint8_t _activeChroma;
    uint64_t _lastCursorShapeHash;
}

@property (nonatomic, strong) id<MTLDevice> metalDevice;
@property (nonatomic, strong) id<MTLCommandQueue> commandQueue;
@property (nonatomic, strong, nullable) id<MTLComputePipelineState> dualNv12Pipeline;
@property (nonatomic, strong, nullable) id<MTLComputePipelineState> triplanar444Pipeline;
@property (nonatomic, strong, nullable) id<MTLComputePipelineState> biplanar444Pipeline;
#if TARGET_OS_OSX
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, NSCursor *> *cursorCache;
#endif

- (void)handleDecodedPixelBuffer:(CVPixelBufferRef)pixelBuffer
                         isAux:(BOOL)isAux
                       frameId:(uint32_t)frameId;

@end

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

- (void)dealloc {
    [self invalidate];
}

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

- (void)handleDecodedPixelBuffer:(CVPixelBufferRef)pixelBuffer
                           isAux:(BOOL)isAux
                         frameId:(uint32_t)frameId {
    if (_activeChroma == 1) {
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

- (CVPixelBufferRef _Nullable)copyPixelBuffer {
    os_unfair_lock_lock(&_pixelBufferLock);
    CVPixelBufferRef out = _latestOutputBuffer ? (CVPixelBufferRef)CFRetain(_latestOutputBuffer) : NULL;
    os_unfair_lock_unlock(&_pixelBufferLock);
    return out;
}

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
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!visible) {
            [NSCursor hide];
            return;
        }
        [NSCursor unhide];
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
