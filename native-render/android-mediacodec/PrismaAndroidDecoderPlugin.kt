package com.prismadesk.render

import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.view.Surface
import java.nio.ByteBuffer
import java.util.concurrent.ConcurrentHashMap

/**
 * Zero-copy Android MediaCodec low-latency hardware video decoder plugin for Flutter's
 * texture registry.
 *
 * - Enables Android 11+ `MediaFormat.KEY_LOW_LATENCY = 1` plus vendor low-latency keys
 *   (Qualcomm `vendor.qti-ext-dec-low-latency.enable` and `vendor.low-latency.enable`) for
 *   low decode latency.
 * - Supports single-stream HEVC/AV1/H.264 decode rendering straight into a `SurfaceTexture`,
 *   and synchronized Dual-NV12 decode where the primary substream renders into the Flutter
 *   texture while the auxiliary chroma substream decodes into an offscreen `SurfaceTexture`
 *   for `PrismaAndroidDual444.glsl` to reconstruct 1:1 4:4:4 chroma.
 *
 * Decoder setup failures from `MediaCodec.createDecoderByType`, `configure` or `start` are not
 * caught and propagate to the caller.
 */
class PrismaAndroidDecoderPlugin {

    /**
     * State of one active video track: the decoder pair and the surfaces it renders into.
     *
     * @property trackId Logical video track identifier.
     * @property codecMime MIME type passed to `MediaCodec.createDecoderByType`.
     * @property dualNv12 True when an auxiliary chroma decoder and offscreen surface are in use.
     * @property width Configured frame width in pixels.
     * @property height Configured frame height in pixels.
     * @property primaryCodec Decoder rendering primary frames into [outputSurface].
     * @property auxCodec Auxiliary chroma decoder, or null outside Dual-NV12 mode.
     * @property outputSurface Surface wrapping the Flutter `SurfaceTexture`.
     * @property auxSurfaceTexture Offscreen `SurfaceTexture` receiving auxiliary chroma frames,
     *   or null outside Dual-NV12 mode.
     * @property auxSurface Surface wrapping [auxSurfaceTexture], or null outside Dual-NV12 mode.
     */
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

    /**
     * Active decoder sessions keyed by track id; entries are added by [configureTrack] and
     * removed by [releaseTrack].
     */
    private val sessions = ConcurrentHashMap<Int, TrackDecoderSession>()

    /**
     * (Re)configures the decoder(s) for one track and binds the primary output to
     * [flutterSurfaceTexture].
     *
     * Releases any existing session for [trackId] first. Creates the primary low-latency
     * decoder rendering into a surface backed by [flutterSurfaceTexture] (whose default buffer
     * size is set to [width] x [height]). When [chromaId] is `1`, also creates an auxiliary
     * decoder rendering into an offscreen `SurfaceTexture(0)` of the same size for Dual-NV12
     * chroma reconstruction. MediaCodec setup exceptions propagate to the caller.
     *
     * @param trackId Logical video track identifier.
     * @param codecId Codec selector: `0` = HEVC, `1` = AV1, any other value = H.264.
     * @param chromaId Chroma selector: `1` = Dual-NV12, otherwise single stream.
     * @param width Frame width in pixels.
     * @param height Frame height in pixels.
     * @param flutterSurfaceTexture Flutter texture surface that receives primary decoded frames.
     * @return Always `true` on success.
     */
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

    /**
     * Creates, configures and starts a low-latency decoder rendering into [surface].
     *
     * Requests real-time priority (`KEY_PRIORITY = 0`), `KEY_LOW_LATENCY = 1` on Android 11+,
     * the vendor low-latency hints above, and `KEY_OPERATING_RATE = Short.MAX_VALUE`.
     * Unsupported vendor keys are ignored by the platform.
     *
     * @param mime MIME type of the video codec.
     * @param width Frame width in pixels.
     * @param height Frame height in pixels.
     * @param surface Output surface for decoded frames.
     * @return The started [MediaCodec] instance.
     */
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
     * Submits a complete frame (and optional Dual-NV12 auxiliary chroma frame) received from the
     * `prismadesk-client-core` FFI callback into MediaCodec and drains decoded output to the
     * surfaces.
     *
     * The primary frame is queued first; when that succeeds and the session is in Dual-NV12 mode
     * with non-null [auxChromaData], the auxiliary frame is queued too and its result is
     * returned.
     *
     * @param trackId Track whose decoder session receives the frame.
     * @param primaryData Primary encoded frame bytes.
     * @param auxChromaData Auxiliary chroma bitstream for Dual-NV12, or null when absent.
     * @param ptsUs Presentation timestamp in microseconds passed to MediaCodec.
     * @param isKeyframe True to queue the frame with `BUFFER_FLAG_KEY_FRAME`.
     * @return False when no session exists for [trackId], or the queue result (in Dual-NV12
     *   mode the auxiliary frame's result).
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

    /**
     * Queues one encoded payload into [codec] and releases every output buffer that is
     * immediately available.
     *
     * Waits up to 2 ms for an input buffer; if none becomes available the call returns false
     * without queuing. Output buffers are dequeued with zero timeout and released with
     * `render = true`, which hands their graphic buffers to the codec's output surface.
     *
     * @param codec Started decoder to feed.
     * @param payload Encoded frame bytes copied into the input buffer.
     * @param ptsUs Presentation timestamp in microseconds.
     * @param flags MediaCodec buffer flags, e.g. `BUFFER_FLAG_KEY_FRAME`.
     * @return False when no input buffer became available within 2 ms; true otherwise
     *   (including when `getInputBuffer` returned null and nothing was queued).
     */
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

    /**
     * Stops and releases the codecs, surfaces and offscreen texture of the session for
     * [trackId] and removes it from [sessions]. Does nothing when no session exists; release
     * failures are ignored.
     *
     * @param trackId Track to tear down.
     */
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

    /** Releases every active decoder session. */
    fun releaseAll() {
        sessions.keys.toList().forEach { releaseTrack(it) }
    }
}
