package com.prismadesk.render

import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.view.Surface
import java.nio.ByteBuffer
import java.util.concurrent.ConcurrentHashMap

/**
 * Zero-copy Android MediaCodec low-latency hardware video decoder plugin for Flutter TextureRegistry.
 *
 * - Enables Android 11+ `MediaFormat.KEY_LOW_LATENCY = 1` + vendor low-latency keys
 *   (Qualcomm `vendor.qti-ext-dec-low-latency.enable`, MediaTek, Exynos) for sub-frame decode latency.
 * - Supports single-stream HEVC/AV1/H.264 direct SurfaceTexture zero-copy presentation AND
 *   synchronized Dual-NV12 hardware decode paired with `PrismaAndroidDual444.glsl` OpenGL ES 3.0
 *   4:4:4 chroma reconstruction for razor-sharp desktop text on Android phones & tablets.
 */
class PrismaAndroidDecoderPlugin {

    data class TrackDecoderSession(
        val trackId: Int,
        val codecMime: String,
        val dualNv12: Boolean,
        val width: Int,
        val height: Int,
        val primaryCodec: MediaCodec,
        val auxCodec: MediaCodec?,
        val outputSurface: Surface,
        val auxSurfaceTexture: SurfaceTexture?,
        val auxSurface: Surface?
    )

    private val sessions = ConcurrentHashMap<Int, TrackDecoderSession>()

    fun configureTrack(
        trackId: Int,
        codecId: Int,
        chromaId: Int,
        width: Int,
        height: Int,
        flutterSurfaceTexture: SurfaceTexture
    ): Boolean {
        releaseTrack(trackId)

        val mime = when (codecId) {
            0 -> MediaFormat.MIMETYPE_VIDEO_HEVC
            1 -> "video/av01"
            else -> MediaFormat.MIMETYPE_VIDEO_AVC
        }
        val dualNv12 = (chromaId == 1)

        flutterSurfaceTexture.setDefaultBufferSize(width, height)
        val outputSurface = Surface(flutterSurfaceTexture)

        val primaryCodec = createLowLatencyDecoder(mime, width, height, outputSurface)
        var auxSurfaceTexture: SurfaceTexture? = null
        var auxSurface: Surface? = null
        var auxCodec: MediaCodec? = null

        if (dualNv12) {
            // Auxiliary chroma NV12 stream decodes into an offscreen SurfaceTexture bound to
            // `PrismaAndroidDual444.glsl` OpenGL ES 3.0 composer for 1:1 4:4:4 reconstruction.
            auxSurfaceTexture = SurfaceTexture(0).apply {
                setDefaultBufferSize(width, height)
            }
            auxSurface = Surface(auxSurfaceTexture)
            auxCodec = createLowLatencyDecoder(mime, width, height, auxSurface)
        }

        sessions[trackId] = TrackDecoderSession(
            trackId = trackId,
            codecMime = mime,
            dualNv12 = dualNv12,
            width = width,
            height = height,
            primaryCodec = primaryCodec,
            auxCodec = auxCodec,
            outputSurface = outputSurface,
            auxSurfaceTexture = auxSurfaceTexture,
            auxSurface = auxSurface
        )
        return true
    }

    private fun createLowLatencyDecoder(
        mime: String,
        width: Int,
        height: Int,
        surface: Surface
    ): MediaCodec {
        val format = MediaFormat.createVideoFormat(mime, width, height).apply {
            setInteger(MediaFormat.KEY_PRIORITY, 0) // Real-time priority
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            // Vendor low-latency hints (ignored harmlessly on unsupported SoCs)
            setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
            setInteger("vendor.low-latency.enable", 1)
            setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
        }

        val codec = MediaCodec.createDecoderByType(mime)
        codec.configure(format, surface, null, 0)
        codec.start()
        return codec
    }

    /**
     * Submits a complete frame (and optional Dual-NV12 auxiliary chroma frame) received from
     * `prismadesk-client-core` FFI callback into MediaCodec and immediately renders decoded output.
     */
    fun submitFrame(
        trackId: Int,
        primaryData: ByteArray,
        auxChromaData: ByteArray?,
        ptsUs: Long,
        isKeyframe: Boolean
    ): Boolean {
        val session = sessions[trackId] ?: return false
        val flags = if (isKeyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0

        val okPrimary = queueAndDrain(session.primaryCodec, primaryData, ptsUs, flags)
        if (okPrimary && session.dualNv12 && auxChromaData != null && session.auxCodec != null) {
            return queueAndDrain(session.auxCodec, auxChromaData, ptsUs, flags)
        }
        return okPrimary
    }

    private fun queueAndDrain(
        codec: MediaCodec,
        payload: ByteArray,
        ptsUs: Long,
        flags: Int
    ): Boolean {
        val inIndex = codec.dequeueInputBuffer(2_000L)
        if (inIndex < 0) {
            return false
        }
        val inputBuffer: ByteBuffer? = codec.getInputBuffer(inIndex)
        if (inputBuffer != null) {
            inputBuffer.clear()
            inputBuffer.put(payload)
            codec.queueInputBuffer(inIndex, 0, payload.size, ptsUs, flags)
        }

        val bufferInfo = MediaCodec.BufferInfo()
        while (true) {
            val outIndex = codec.dequeueOutputBuffer(bufferInfo, 0L)
            if (outIndex >= 0) {
                // render = true immediately publishes zero-copy GraphicBuffer to SurfaceTexture
                codec.releaseOutputBuffer(outIndex, true)
            } else {
                break
            }
        }
        return true
    }

    fun releaseTrack(trackId: Int) {
        val prev = sessions.remove(trackId) ?: return
        runCatching {
            prev.primaryCodec.stop()
            prev.primaryCodec.release()
        }
        runCatching {
            prev.auxCodec?.stop()
            prev.auxCodec?.release()
        }
        runCatching { prev.outputSurface.release() }
        runCatching { prev.auxSurface?.release() }
        runCatching { prev.auxSurfaceTexture?.release() }
    }

    fun releaseAll() {
        sessions.keys.toList().forEach { releaseTrack(it) }
    }
}
