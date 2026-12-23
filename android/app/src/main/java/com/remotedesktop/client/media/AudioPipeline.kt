package com.remotedesktop.client.media

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.os.Process
import android.util.Log
import uniffi.core_client_ffi.FfiAudioCodec
import uniffi.core_client_ffi.FfiAudioConfig
import uniffi.core_client_ffi.FfiAudioFrame
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.LinkedBlockingDeque
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

internal fun buildOpusHeadCsd0(
    sampleRate: Int,
    channels: Int,
    preSkipSamples: Int = 312,
): ByteArray {
    val buf = ByteBuffer.allocate(19).order(ByteOrder.LITTLE_ENDIAN)
    buf.put("OpusHead".toByteArray(Charsets.US_ASCII)) // 0..7
    buf.put(1.toByte()) // version = 1
    buf.put(channels.coerceIn(1, 2).toByte()) // channel count
    buf.putShort(preSkipSamples.coerceIn(0, 65535).toShort()) // pre-skip
    buf.putInt(sampleRate.coerceAtLeast(8000)) // input sample rate
    buf.putShort(0.toShort()) // output gain
    buf.put(0.toByte()) // channel mapping family 0 (mono/stereo)
    return buf.array()
}

internal fun buildOpusCsdLongNs(ns: Long): ByteArray =
    ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(ns).array()

internal interface AudioDecoderAdapter {
    fun queueInput(data: ByteArray, ptsUs: Long): Boolean
    fun drainOutputPcm(): List<ByteArray>
    fun flush()
    fun stopAndRelease()
}

internal interface AudioOutputSink {
    fun writePcm16(data: ByteArray, shouldContinue: () -> Boolean)
    fun flush()
    fun pause()
    fun play()
    fun release()
}

internal fun interface AudioCodecFactory {
    fun create(sampleRate: Int, channels: Int): Pair<AudioDecoderAdapter, AudioOutputSink>?
}

private object AndroidAudioFactory : AudioCodecFactory {
    private const val OPUS_CODEC_DELAY_NS = 6_500_000L // 6.5 ms
    private const val OPUS_SEEK_PREROLL_NS = 80_000_000L // 80 ms

    override fun create(sampleRate: Int, channels: Int): Pair<AudioDecoderAdapter, AudioOutputSink>? {
        val safeRate = sampleRate.coerceIn(8_000, 48_000)
        val safeCh = channels.coerceIn(1, 2)
        var codec: MediaCodec? = null
        var track: AudioTrack? = null
        return try {
            val format = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, safeRate, safeCh).apply {
                setByteBuffer("csd-0", ByteBuffer.wrap(buildOpusHeadCsd0(safeRate, safeCh)))
                setByteBuffer("csd-1", ByteBuffer.wrap(buildOpusCsdLongNs(OPUS_CODEC_DELAY_NS)))
                setByteBuffer("csd-2", ByteBuffer.wrap(buildOpusCsdLongNs(OPUS_SEEK_PREROLL_NS)))
            }
            val createdCodec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
            codec = createdCodec
            createdCodec.configure(format, null, null, 0)
            createdCodec.start()

            val chMask = if (safeCh == 1) AudioFormat.CHANNEL_OUT_MONO else AudioFormat.CHANNEL_OUT_STEREO
            val minBuf = AudioTrack.getMinBufferSize(safeRate, chMask, AudioFormat.ENCODING_PCM_16BIT)
                .coerceAtLeast(safeRate * safeCh * 2 / 25)
            val attrs = AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_MEDIA)
                .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                .build()
            val audioFormat = AudioFormat.Builder()
                .setSampleRate(safeRate)
                .setChannelMask(chMask)
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .build()
            val trackBuilder = AudioTrack.Builder()
                .setAudioAttributes(attrs)
                .setAudioFormat(audioFormat)
                .setBufferSizeInBytes(minBuf * 2)
                .setTransferMode(AudioTrack.MODE_STREAM)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                trackBuilder.setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            }
            val createdTrack = trackBuilder.build()
            track = createdTrack
            createdTrack.play()

            val bufInfo = MediaCodec.BufferInfo()
            val decoder = object : AudioDecoderAdapter {
                override fun queueInput(data: ByteArray, ptsUs: Long): Boolean {
                    val idx = createdCodec.dequeueInputBuffer(5_000L)
                    if (idx < 0) return false
                    val buf = createdCodec.getInputBuffer(idx)
                    if (buf == null) {
                        createdCodec.queueInputBuffer(idx, 0, 0, 0L, 0)
                        return false
                    }
                    buf.clear()
                    if (data.size > buf.remaining()) {
                        createdCodec.queueInputBuffer(idx, 0, 0, 0L, 0)
                        return false
                    }
                    buf.put(data)
                    createdCodec.queueInputBuffer(idx, 0, data.size, ptsUs, 0)
                    return true
                }

                override fun drainOutputPcm(): List<ByteArray> {
                    val out = ArrayList<ByteArray>(2)
                    while (true) {
                        val outIdx = createdCodec.dequeueOutputBuffer(bufInfo, 0L)
                        when {
                            outIdx >= 0 -> {
                                val ob = createdCodec.getOutputBuffer(outIdx)
                                if (ob != null && bufInfo.size > 0) {
                                    val pcm = ByteArray(bufInfo.size)
                                    ob.position(bufInfo.offset)
                                    ob.limit(bufInfo.offset + bufInfo.size)
                                    ob.get(pcm)
                                    out.add(pcm)
                                }
                                createdCodec.releaseOutputBuffer(outIdx, false)
                            }
                            outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> continue
                            else -> break
                        }
                    }
                    return out
                }

                override fun flush() {
                    runCatching { createdCodec.flush() }
                }

                override fun stopAndRelease() {
                    runCatching { createdCodec.stop() }
                    runCatching { createdCodec.release() }
                }
            }

            val sink = object : AudioOutputSink {
                override fun writePcm16(data: ByteArray, shouldContinue: () -> Boolean) {
                    var offset = 0
                    var stalls = 0
                    while (offset < data.size && shouldContinue() && stalls < 15) {
                        val written = createdTrack.write(
                            data,
                            offset,
                            data.size - offset,
                            AudioTrack.WRITE_NON_BLOCKING,
                        )
                        if (written > 0) {
                            offset += written
                            stalls = 0
                        } else if (written == 0) {
                            stalls++
                            try {
                                Thread.sleep(2L)
                            } catch (_: InterruptedException) {
                                Thread.currentThread().interrupt()
                                break
                            }
                        } else {
                            break
                        }
                    }
                }

                override fun flush() {
                    runCatching { createdTrack.flush() }
                }

                override fun pause() {
                    runCatching { createdTrack.pause() }
                }

                override fun play() {
                    runCatching { createdTrack.play() }
                }

                override fun release() {
                    runCatching { createdTrack.pause() }
                    runCatching { createdTrack.flush() }
                    runCatching { createdTrack.stop() }
                    runCatching { createdTrack.release() }
                }
            }
            decoder to sink
        } catch (t: Throwable) {
            runCatching { track?.release() }
            runCatching { codec?.release() }
            Log.w("AudioPipeline", "Failed to initialize Opus decoder / AudioTrack", t)
            null
        }
    }
}

/**
 * Low-latency remote desktop Opus audio playback pipeline with a bounded drop-oldest queue
 * (`MAX_QUEUED_AUDIO_PACKETS = 8`) so audio latency stays tightly bounded during WAN jitter.
 */
class AudioPipeline internal constructor(
    private val factory: AudioCodecFactory,
) {
    constructor() : this(AndroidAudioFactory)

    companion object {
        private const val TAG = "AudioPipeline"
        internal const val MAX_QUEUED_AUDIO_PACKETS = 8
    }

    private sealed class AudioItem {
        data class Config(val sampleRate: Int, val channels: Int) : AudioItem()
        data class Packet(val data: ByteArray) : AudioItem()
        data class MuteChanged(val muted: Boolean) : AudioItem()
        object Reset : AudioItem()
        object Shutdown : AudioItem()
    }

    private val queueLock = Any()
    private val queue = LinkedBlockingDeque<AudioItem>(MAX_QUEUED_AUDIO_PACKETS * 2 + 8)
    private var queuedPackets = 0
    private val running = AtomicBoolean(false)
    private val stopped = AtomicBoolean(false)
    private val muted = AtomicBoolean(false)
    @Volatile
    private var activeConfig: FfiAudioConfig? = null
    @Volatile
    private var activeSink: AudioOutputSink? = null
    @Volatile
    private var workerThread: Thread? = null

    fun start() {
        stopped.set(false)
        if (!running.compareAndSet(false, true)) return
        workerThread = Thread(::audioLoop, "AudioDecoderThread").apply {
            isDaemon = true
            start()
        }
    }

    fun onAudioConfig(config: FfiAudioConfig) {
        if (stopped.get() || config.codec != FfiAudioCodec.OPUS) return
        activeConfig = config
        if (!running.get()) start()
        synchronized(queueLock) {
            queue.offerLast(AudioItem.Config(config.sampleRate.toInt(), config.channels.toInt()))
        }
    }

    fun onAudioFrame(frame: FfiAudioFrame) {
        if (stopped.get() || muted.get() || frame.data.isEmpty()) return
        if (activeConfig == null) {
            onAudioConfig(FfiAudioConfig(FfiAudioCodec.OPUS, 48_000u, 2u))
        }
        if (!running.get()) return
        synchronized(queueLock) {
            while (queuedPackets >= MAX_QUEUED_AUDIO_PACKETS) {
                if (!dropOldestPacketLocked()) break
            }
            if (queue.offerLast(AudioItem.Packet(frame.data))) {
                queuedPackets++
            }
        }
    }

    fun setMuted(isMuted: Boolean) {
        val prev = muted.getAndSet(isMuted)
        if (prev == isMuted) return
        synchronized(queueLock) {
            if (isMuted) {
                dropAllPacketsLocked()
            }
            queue.offerLast(AudioItem.MuteChanged(isMuted))
        }
        if (isMuted) {
            runCatching { activeSink?.pause() }
        }
    }

    fun resetSession() {
        activeConfig = null
        synchronized(queueLock) {
            dropAllPacketsLocked()
            queue.offerLast(AudioItem.Reset)
        }
    }

    fun stop() {
        stopped.set(true)
        if (!running.compareAndSet(true, false)) return
        synchronized(queueLock) {
            dropAllPacketsLocked()
            queue.offerFirst(AudioItem.Shutdown)
        }
        runCatching { activeSink?.pause() }
        workerThread?.interrupt()
        runCatching { workerThread?.join(500L) }
        workerThread = null
    }

    internal fun queuedPacketCountForTest(): Int = synchronized(queueLock) { queuedPackets }

    private fun dropOldestPacketLocked(): Boolean {
        val it = queue.iterator()
        while (it.hasNext()) {
            if (it.next() is AudioItem.Packet) {
                it.remove()
                queuedPackets = (queuedPackets - 1).coerceAtLeast(0)
                return true
            }
        }
        return false
    }

    private fun dropAllPacketsLocked() {
        val it = queue.iterator()
        while (it.hasNext()) {
            if (it.next() is AudioItem.Packet) {
                it.remove()
            }
        }
        queuedPackets = 0
    }

    private fun audioLoop() {
        runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO) }
        var decoder: AudioDecoderAdapter? = null
        var sink: AudioOutputSink? = null
        var curRate = 0
        var curCh = 0
        var ptsUs = 0L

        fun releaseAll() {
            val d = decoder
            val s = sink
            decoder = null
            sink = null
            activeSink = null
            curRate = 0
            curCh = 0
            runCatching { d?.stopAndRelease() }
            runCatching { s?.release() }
        }

        try {
            while (running.get()) {
                val item = try {
                    queue.poll(100L, TimeUnit.MILLISECONDS)
                } catch (_: InterruptedException) {
                    break
                } ?: continue

                when (item) {
                    is AudioItem.Shutdown -> break

                    is AudioItem.Reset -> {
                        releaseAll()
                        ptsUs = 0L
                    }

                    is AudioItem.MuteChanged -> {
                        if (item.muted) {
                            sink?.pause()
                            sink?.flush()
                            decoder?.flush()
                        } else {
                            sink?.play()
                        }
                    }

                    is AudioItem.Config -> {
                        val rate = item.sampleRate.coerceIn(8_000, 48_000)
                        val ch = item.channels.coerceIn(1, 2)
                        if (decoder == null || curRate != rate || curCh != ch) {
                            releaseAll()
                            val created = factory.create(rate, ch)
                            if (created != null) {
                                decoder = created.first
                                sink = created.second
                                activeSink = created.second
                                curRate = rate
                                curCh = ch
                                if (muted.get()) sink?.pause()
                            } else {
                                Log.w(TAG, "Audio decoder unavailable for ${rate}Hz ${ch}ch")
                            }
                        }
                    }

                    is AudioItem.Packet -> {
                        synchronized(queueLock) {
                            queuedPackets = (queuedPackets - 1).coerceAtLeast(0)
                        }
                        if (muted.get()) continue
                        val d = decoder ?: continue
                        val s = sink ?: continue
                        runCatching {
                            if (d.queueInput(item.data, ptsUs)) {
                                ptsUs += 20_000L
                            }
                            for (pcm in d.drainOutputPcm()) {
                                if (!muted.get() && running.get()) {
                                    s.writePcm16(pcm) { !muted.get() && running.get() }
                                }
                            }
                        }.onFailure { t ->
                            Log.w(TAG, "Audio decode error; resetting pipeline", t)
                            releaseAll()
                        }
                    }
                }
            }
        } finally {
            releaseAll()
        }
    }
}
