package dev.local.audiosink

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.os.Binder
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import androidx.core.app.NotificationCompat
import java.io.IOException
import java.io.InputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/**
 * Foreground service that listens on 127.0.0.1:28100 for a single PC client (see
 * PROTOCOL.md, Wire Protocol v1.1 / M1) and plays received PCM through an AudioTrack.
 *
 * Reading off the socket and playback are decoupled (M1 #1/#2): a reader thread greedily
 * drains the socket into an app-owned jitter ring ([JitterRing]) and never blocks on anything
 * but the socket read itself; a separate playback thread — running continuously from handshake
 * to disconnect — drains the ring into the AudioTrack on its own pace, applying a depth policy
 * (target 20 ms, high watermark target+60 ms, drop-to-target on overflow) and silence-filling
 * the AudioTrack when the ring runs dry so it never underruns waiting for data. Silence-fill has
 * a hold-off (M1.5 #1) so transient empty moments don't each permanently add latency, and a
 * rolling windowed-min trim (M1.5 #2) decays any standing excess depth back to target.
 *
 * The target itself is adaptive (task #11), per connection: it starts at BASE 20 ms and widens
 * in 10 ms steps (capped at 60 ms) when CPU-starvation-induced stress (hard-watermark drops,
 * AudioTrack underruns) clusters — >=2 stress events within a rolling 10 s window — then decays
 * back down 5 ms at a time after 30 s of calm. With zero stress this never fires, so calm-state
 * behavior is byte-identical to the old fixed 20 ms target.
 */
class PlaybackService : Service() {

    enum class State { STOPPED, LISTENING, CONNECTED }

    data class Status(
        val state: State,
        val packetsReceived: Long,
        val framesWritten: Long,
        val underrunCount: Int,
        val seqGaps: Long
    )

    inner class LocalBinder : Binder() {
        fun getService(): PlaybackService = this@PlaybackService
    }

    private val binder = LocalBinder()

    @Volatile private var state: State = State.STOPPED
    private val packetsReceived = AtomicLong(0)
    private val framesWritten = AtomicLong(0)
    private val seqGaps = AtomicLong(0)
    private val totalDroppedFrames = AtomicLong(0)

    private var serverSocket: ServerSocket? = null
    private var acceptThread: Thread? = null
    @Volatile private var currentClient: Socket? = null
    @Volatile private var running = false

    private var audioTrack: AudioTrack? = null

    // Jitter ring: app-owned SPSC buffer between the socket reader (producer) and the
    // playback thread (consumer). Capacity is a 2 s drop-oldest safety net (M1 #1); the
    // playback thread applies its own tighter target/high-watermark policy on top (M1 #2).
    private val jitterRing = JitterRing(RING_CAPACITY_FRAMES, CHANNELS)

    // Depth stats window (min/avg/max over the current 5 s logging window). Sampled by the
    // playback thread every loop iteration, consumed/reset by the 5 s stats log.
    private val statsLock = Any()
    private var depthMinFrames = Int.MAX_VALUE
    private var depthMaxFrames = 0
    private var depthSumFrames = 0L
    private var depthSampleCount = 0L

    // AudioTrack fill stats window (M1.6 #2): same min/avg/max-over-window treatment as depth,
    // but tracking the AudioTrack's own internal fill rather than jitter ring depth.
    private var fillMinFrames = Int.MAX_VALUE
    private var fillMaxFrames = 0
    private var fillSumFrames = 0L
    private var fillSampleCount = 0L

    // Adaptive jitter-buffer target (task #11): owned by the playback thread, mirrored here
    // (volatile) just so the stats log (main-thread Handler) can report it.
    @Volatile private var currentTargetMs: Int = BASE_TARGET_MS

    private val logHandler = Handler(Looper.getMainLooper())
    private val logRunnable = object : Runnable {
        override fun run() {
            val track = audioTrack
            val underruns = if (track != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                track.underrunCount
            } else 0
            val depth = consumeDepthWindow()
            val fill = consumeFillWindow()
            Log.i(
                TAG,
                "stats: state=$state packets=${packetsReceived.get()} frames=${framesWritten.get()} " +
                    "depthMs(min/avg/max)=${depth.minMs}/${depth.avgMs}/${depth.maxMs} " +
                    "trackFillMs(min/avg/max)=${fill.minMs}/${fill.avgMs}/${fill.maxMs} " +
                    "droppedMs=${framesToMs(totalDroppedFrames.get())} underruns=$underruns seqGaps=${seqGaps.get()} " +
                    "target=${currentTargetMs}ms"
            )
            logHandler.postDelayed(this, 5000)
        }
    }

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        startForeground(NOTIFICATION_ID, buildNotification(), foregroundServiceType())
        if (!running) {
            startListening()
        }
        logHandler.removeCallbacks(logRunnable)
        logHandler.postDelayed(logRunnable, 5000)
        return START_STICKY
    }

    override fun onBind(intent: Intent?): IBinder = binder

    override fun onDestroy() {
        stopListening()
        logHandler.removeCallbacks(logRunnable)
        releaseAudioTrack()
        super.onDestroy()
    }

    fun getStatus(): Status = Status(
        state = state,
        packetsReceived = packetsReceived.get(),
        framesWritten = framesWritten.get(),
        underrunCount = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            audioTrack?.underrunCount ?: 0
        } else 0,
        seqGaps = seqGaps.get()
    )

    // ---------------------------------------------------------------------
    // Accept loop
    // ---------------------------------------------------------------------

    private fun startListening() {
        running = true
        acceptThread = Thread({ acceptLoop() }, "AudioSink-Accept").apply { start() }
    }

    private fun stopListening() {
        running = false
        try {
            serverSocket?.close()
        } catch (e: IOException) {
            Log.w(TAG, "error closing server socket", e)
        }
        try {
            currentClient?.close()
        } catch (e: IOException) {
            Log.w(TAG, "error closing client socket", e)
        }
        acceptThread?.interrupt()
        acceptThread = null
        state = State.STOPPED
    }

    private fun acceptLoop() {
        try {
            val socket = ServerSocket()
            socket.reuseAddress = true
            socket.bind(java.net.InetSocketAddress(InetAddress.getByName("127.0.0.1"), PORT))
            serverSocket = socket
            state = State.LISTENING
            Log.i(TAG, "listening on 127.0.0.1:$PORT")

            while (running) {
                val client = try {
                    socket.accept()
                } catch (e: IOException) {
                    if (running) Log.w(TAG, "accept() failed", e)
                    break
                }

                // A new connection replaces the old one.
                val previous = currentClient
                currentClient = client
                if (previous != null) {
                    try {
                        previous.close()
                    } catch (e: IOException) {
                        // ignore - we're replacing it anyway
                    }
                }

                try {
                    client.tcpNoDelay = true
                } catch (e: IOException) {
                    Log.w(TAG, "failed to set TCP_NODELAY", e)
                }

                Thread({ handleClient(client) }, "AudioSink-Client").start()
            }
        } catch (e: IOException) {
            Log.e(TAG, "accept loop failed to bind/run", e)
        } finally {
            state = State.STOPPED
        }
    }

    // ---------------------------------------------------------------------
    // Per-connection handling — this thread is the reader/producer (M1 #1). It greedily reads
    // packets off the socket and pushes payloads into the jitter ring; it never touches the
    // AudioTrack directly and never blocks on anything but the socket read.
    // ---------------------------------------------------------------------

    private fun handleClient(client: Socket) {
        var lastSeq: Int = -1
        var playbackThread: Thread? = null
        val connActive = AtomicBoolean(false)
        try {
            val input = client.getInputStream()

            val handshake = ByteArray(12)
            if (!readFully(input, handshake, 12)) {
                Log.w(TAG, "client disconnected before completing handshake")
                return
            }

            if (handshake[0] != 'P'.code.toByte() || handshake[1] != 'A'.code.toByte() ||
                handshake[2] != 'B'.code.toByte() || handshake[3] != '1'.code.toByte()
            ) {
                Log.w(TAG, "bad handshake magic, closing connection")
                return
            }

            val sampleRate = (handshake[4].toInt() and 0xFF) or
                ((handshake[5].toInt() and 0xFF) shl 8) or
                ((handshake[6].toInt() and 0xFF) shl 16) or
                ((handshake[7].toInt() and 0xFF) shl 24)
            val channels = handshake[8].toInt() and 0xFF
            val bits = handshake[9].toInt() and 0xFF

            if (sampleRate != 48000 || channels != 2 || bits != 16) {
                Log.w(TAG, "unsupported format sampleRate=$sampleRate channels=$channels bits=$bits, closing")
                return
            }

            Log.i(TAG, "handshake OK, client connected")
            state = State.CONNECTED
            jitterRing.reset()
            resetDepthWindow()
            currentTargetMs = BASE_TARGET_MS

            // Playback thread runs continuously from handshake to disconnect (M1 #2).
            ensureAudioTrack()
            connActive.set(true)
            playbackThread = Thread({ playbackLoop(connActive) }, "AudioSink-Playback").apply { start() }

            val header = ByteArray(4)
            var payload = ByteArray(4096)
            var shortScratch = ShortArray(payload.size / 2)

            while (running) {
                if (!readFully(input, header, 4)) {
                    Log.i(TAG, "client EOF/closed, returning to listening")
                    break
                }
                val seq = (header[0].toInt() and 0xFF) or ((header[1].toInt() and 0xFF) shl 8)
                val frames = (header[2].toInt() and 0xFF) or ((header[3].toInt() and 0xFF) shl 8)
                val bytesNeeded = frames * 4

                if (payload.size < bytesNeeded) {
                    payload = ByteArray(bytesNeeded)
                }

                if (bytesNeeded > 0) {
                    if (!readFully(input, payload, bytesNeeded)) {
                        Log.i(TAG, "client EOF/closed mid-payload, returning to listening")
                        break
                    }
                }

                if (lastSeq >= 0) {
                    val expected = (lastSeq + 1) and 0xFFFF
                    if (seq != expected) {
                        seqGaps.incrementAndGet()
                        Log.w(TAG, "seq gap: expected=$expected got=$seq")
                    }
                }
                lastSeq = seq

                packetsReceived.incrementAndGet()

                // Protocol v1.1 (M1 #3): frames < 240 is a partial packet (handled naturally,
                // since we always trust the header's frame count); frames == 0 is a heartbeat —
                // no payload, no-op beyond counting as received activity above.
                if (frames > 0) {
                    val neededShorts = frames * CHANNELS
                    if (shortScratch.size < neededShorts) {
                        shortScratch = ShortArray(neededShorts)
                    }
                    ByteBuffer.wrap(payload, 0, bytesNeeded)
                        .order(ByteOrder.LITTLE_ENDIAN)
                        .asShortBuffer()
                        .get(shortScratch, 0, neededShorts)

                    val dropped = jitterRing.write(shortScratch, 0, frames)
                    if (dropped > 0) {
                        // Ring hit its 2 s safety-net capacity — the playback thread's own
                        // (much tighter) high-watermark policy should normally prevent this.
                        totalDroppedFrames.addAndGet(dropped.toLong())
                        Log.w(TAG, "jitter ring at capacity: dropped ${framesToMs(dropped.toLong())}ms")
                    }
                }
            }
        } catch (e: IOException) {
            Log.i(TAG, "client connection error: ${e.message}")
        } finally {
            connActive.set(false)
            try {
                playbackThread?.join(1000)
            } catch (e: InterruptedException) {
                Thread.currentThread().interrupt()
            }
            try {
                client.close()
            } catch (e: IOException) {
                // ignore
            }
            if (currentClient === client) {
                currentClient = null
            }
            audioTrack?.let {
                try {
                    it.pause()
                    it.flush()
                } catch (e: IllegalStateException) {
                    // ignore - track may already be stopped
                }
            }
            if (running) {
                state = State.LISTENING
            }
        }
    }

    private fun readFully(input: InputStream, buf: ByteArray, len: Int): Boolean {
        var off = 0
        while (off < len) {
            val n = try {
                input.read(buf, off, len - off)
            } catch (e: IOException) {
                return false
            }
            if (n == -1) return false
            off += n
        }
        return true
    }

    // ---------------------------------------------------------------------
    // Playback thread — the consumer (M1 #2). Runs from handshake to disconnect, draining the
    // jitter ring into the AudioTrack. Applies the depth policy (drop-to-target above the high
    // watermark) and silence-fills when the ring is empty so the AudioTrack never underruns
    // waiting on data.
    // ---------------------------------------------------------------------

    private fun playbackLoop(active: AtomicBoolean) {
        val track = audioTrack
        if (track == null) {
            Log.e(TAG, "playback thread started with no AudioTrack")
            return
        }
        try {
            track.play()
        } catch (e: IllegalStateException) {
            Log.e(TAG, "AudioTrack.play() failed", e)
            return
        }

        val chunkShorts = ShortArray(SILENCE_CHUNK_FRAMES * CHANNELS)
        val silenceShorts = ShortArray(SILENCE_CHUNK_FRAMES * CHANNELS) // all zero, reused

        // M1.5 #1: silence hold-off. 0 means "not currently empty"; set the instant the ring
        // is first observed empty, only actually written as silence once it's stayed empty
        // continuously past SILENCE_HOLDOFF_MS (a genuine source gap, not transient jitter).
        var emptySinceMs = 0L

        // M1.5 #2: rolling windowed-min trim. Tracks the minimum ring depth observed anywhere
        // in the current window; any depth above target that persisted for the WHOLE window is
        // dead standing latency (never needed to avoid an underrun) and gets trimmed away.
        var windowMinFrames = Int.MAX_VALUE
        var windowStartMs = SystemClock.elapsedRealtime()

        // M1.6 #1: fill cap. Per-connection count of frames written to the AudioTrack
        // (audio + silence), plain Int so it wraps exactly like getPlaybackHeadPosition().
        var writtenFrames = 0

        // Defensive escape valve for the fill cap. The M1.6 safety note assumes fill >= cap
        // always implies the head position is advancing (can't deadlock) — true in general,
        // but getPlaybackHeadPosition() has been observed to stay frozen at 0 indefinitely on
        // some device/output-route combinations (e.g. this device routed to Bluetooth A2DP,
        // where the output thread can sit in standby well after AudioTrack reports PLAYING).
        // If the wait ever exceeds the stall timeout, stop trusting head position for the rest
        // of this connection and fall back to uncapped writes — the jitter ring's own
        // watermark/trim policies still bound standing latency in that case.
        var fillCapStalled = false

        // Adaptive jitter-buffer target (task #11), all per-connection local state (this
        // function is re-entered fresh on every new connection, same as the state above).
        // targetMs starts at BASE and only ever moves in response to observed stress; with
        // zero stress it never changes, so calm-state behavior (watermark = target+60,
        // trim threshold = target+10) is byte-identical to the old fixed-20ms constants.
        var targetMs = BASE_TARGET_MS
        var stressEventCount = 0
        var stressWindowStartMs = SystemClock.elapsedRealtime()
        var lastStressMs = SystemClock.elapsedRealtime()
        var lastUnderrunCount = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            track.underrunCount
        } else 0
        var lastUnderrunPollMs = SystemClock.elapsedRealtime()
        currentTargetMs = targetMs

        fun registerStress(nowMs: Long) {
            if (nowMs - stressWindowStartMs > STRESS_WINDOW_MS) {
                stressWindowStartMs = nowMs
                stressEventCount = 0
            }
            stressEventCount++
            lastStressMs = nowMs
            if (stressEventCount >= STRESS_THRESHOLD) {
                if (targetMs < MAX_TARGET_MS) {
                    targetMs = minOf(MAX_TARGET_MS, targetMs + WIDEN_STEP_MS)
                    currentTargetMs = targetMs
                    Log.i(TAG, "adaptive: target -> ${targetMs}ms (stress)")
                }
                stressEventCount = 0
                stressWindowStartMs = nowMs
            }
        }

        while (active.get()) {
            // M1.6 #1: before reading the ring or writing anything (audio OR silence), make
            // sure the AudioTrack itself isn't already holding >= 50 ms of buffered fill.
            // Blocking writes only push back once the track is FULL (~800 ms on this device),
            // which would hide backlog from the ring-depth stats entirely; capping here forces
            // any backlog to accumulate in the jitter ring instead, where the watermark/trim
            // policies already govern it.
            var fillFrames = writtenFrames - track.playbackHeadPosition
            if (!fillCapStalled && fillFrames >= FILL_CAP_FRAMES) {
                val waitStartMs = SystemClock.elapsedRealtime()
                while (fillFrames >= FILL_CAP_FRAMES) {
                    try {
                        Thread.sleep(FILL_CAP_POLL_MS)
                    } catch (e: InterruptedException) {
                        Thread.currentThread().interrupt()
                        return
                    }
                    if (!active.get()) return
                    fillFrames = writtenFrames - track.playbackHeadPosition
                    if (fillFrames >= FILL_CAP_FRAMES &&
                        SystemClock.elapsedRealtime() - waitStartMs >= FILL_CAP_STALL_TIMEOUT_MS
                    ) {
                        Log.w(
                            TAG,
                            "fill cap: playbackHeadPosition not advancing after " +
                                "${FILL_CAP_STALL_TIMEOUT_MS}ms wait (stuck fill=" +
                                "${framesToMs(fillFrames.toLong())}ms) — disabling fill cap " +
                                "for the rest of this connection"
                        )
                        fillCapStalled = true
                        break
                    }
                }
            }
            recordFillSample(fillFrames)

            val now = SystemClock.elapsedRealtime()

            // Adaptive target (task #11): watermark and trim threshold are always derived from
            // the current targetMs, which only moves in response to observed stress below.
            val targetFrames = SAMPLE_RATE * targetMs / 1000
            val highWatermarkFrames = SAMPLE_RATE * (targetMs + WATERMARK_OFFSET_MS) / 1000
            val trimThresholdFrames = SAMPLE_RATE * (targetMs + TRIM_THRESHOLD_OFFSET_MS) / 1000

            val depthFrames = jitterRing.available()
            recordDepthSample(depthFrames)
            if (depthFrames < windowMinFrames) windowMinFrames = depthFrames

            if (depthFrames > highWatermarkFrames) {
                val toDrop = depthFrames - targetFrames
                val dropped = jitterRing.skip(toDrop)
                if (dropped > 0) {
                    totalDroppedFrames.addAndGet(dropped.toLong())
                    Log.i(
                        TAG,
                        "jitter drop-to-target: depth was ${framesToMs(depthFrames.toLong())}ms, " +
                            "dropped ${framesToMs(dropped.toLong())}ms, target ${targetMs}ms"
                    )
                }
                registerStress(now)
            }

            // Stress source #2: AudioTrack underruns (delta of getUnderrunCount), polled
            // periodically rather than every iteration to keep the binder call off the hot path.
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N &&
                now - lastUnderrunPollMs >= UNDERRUN_POLL_MS
            ) {
                lastUnderrunPollMs = now
                val underruns = track.underrunCount
                val delta = underruns - lastUnderrunCount
                if (delta > 0) {
                    lastUnderrunCount = underruns
                    repeat(delta) { registerStress(now) }
                }
            }

            if (now - windowStartMs >= TRIM_WINDOW_MS) {
                if (windowMinFrames != Int.MAX_VALUE && windowMinFrames > trimThresholdFrames) {
                    val toSkip = windowMinFrames - targetFrames
                    val skipped = jitterRing.skip(toSkip)
                    if (skipped > 0) {
                        totalDroppedFrames.addAndGet(skipped.toLong())
                        Log.i(
                            TAG,
                            "trim: skipped ${framesToMs(skipped.toLong())}ms " +
                                "(windowMin=${framesToMs(windowMinFrames.toLong())}ms)"
                        )
                    }
                }
                windowMinFrames = Int.MAX_VALUE
                windowStartMs = now
            }

            // Decay (task #11): after a sustained calm period, ease the target back toward
            // BASE. windowed-min trim (above) naturally shaves the resulting excess depth down
            // to target+10 over the following trim window(s) — no separate aggressive trim here.
            if (now - lastStressMs >= DECAY_WINDOW_MS) {
                if (targetMs > BASE_TARGET_MS) {
                    targetMs = maxOf(BASE_TARGET_MS, targetMs - DECAY_STEP_MS)
                    currentTargetMs = targetMs
                    Log.i(TAG, "adaptive: target -> ${targetMs}ms (calm)")
                }
                lastStressMs = now
            }

            val avail = jitterRing.available()
            if (avail <= 0) {
                if (emptySinceMs == 0L) {
                    emptySinceMs = now
                }
                if (now - emptySinceMs > SILENCE_HOLDOFF_MS) {
                    writeShorts(track, silenceShorts, silenceShorts.size)
                    writtenFrames += SILENCE_CHUNK_FRAMES
                } else {
                    try {
                        Thread.sleep(SILENCE_HOLDOFF_POLL_MS)
                    } catch (e: InterruptedException) {
                        Thread.currentThread().interrupt()
                        return
                    }
                }
            } else {
                emptySinceMs = 0L
                val toRead = minOf(avail, SILENCE_CHUNK_FRAMES)
                val n = jitterRing.read(chunkShorts, 0, toRead)
                if (n > 0) {
                    writeShorts(track, chunkShorts, n * CHANNELS)
                    framesWritten.addAndGet(n.toLong())
                    writtenFrames += n
                }
            }
        }
    }

    private fun writeShorts(track: AudioTrack, data: ShortArray, lengthShorts: Int) {
        var written = 0
        while (written < lengthShorts) {
            val n = try {
                track.write(data, written, lengthShorts - written)
            } catch (e: IllegalStateException) {
                Log.w(TAG, "AudioTrack.write failed", e)
                return
            }
            if (n <= 0) {
                Log.w(TAG, "AudioTrack.write returned $n")
                return
            }
            written += n
        }
    }

    // ---------------------------------------------------------------------
    // Depth stats window (M1 #5)
    // ---------------------------------------------------------------------

    private data class DepthWindow(val minMs: Long, val avgMs: Long, val maxMs: Long)

    private fun recordDepthSample(depthFrames: Int) {
        synchronized(statsLock) {
            if (depthFrames < depthMinFrames) depthMinFrames = depthFrames
            if (depthFrames > depthMaxFrames) depthMaxFrames = depthFrames
            depthSumFrames += depthFrames
            depthSampleCount++
        }
    }

    private fun resetDepthWindow() {
        synchronized(statsLock) {
            depthMinFrames = Int.MAX_VALUE
            depthMaxFrames = 0
            depthSumFrames = 0
            depthSampleCount = 0
            fillMinFrames = Int.MAX_VALUE
            fillMaxFrames = 0
            fillSumFrames = 0
            fillSampleCount = 0
        }
    }

    private fun consumeDepthWindow(): DepthWindow {
        synchronized(statsLock) {
            val window = if (depthSampleCount > 0) {
                DepthWindow(
                    minMs = framesToMs(depthMinFrames.toLong()),
                    avgMs = framesToMs(depthSumFrames / depthSampleCount),
                    maxMs = framesToMs(depthMaxFrames.toLong())
                )
            } else {
                DepthWindow(0, 0, 0)
            }
            depthMinFrames = Int.MAX_VALUE
            depthMaxFrames = 0
            depthSumFrames = 0
            depthSampleCount = 0
            return window
        }
    }

    // M1.6 #2: AudioTrack fill stats window — same min/avg/max-over-window treatment as depth.
    private fun recordFillSample(fillFrames: Int) {
        val f = if (fillFrames < 0) 0 else fillFrames
        synchronized(statsLock) {
            if (f < fillMinFrames) fillMinFrames = f
            if (f > fillMaxFrames) fillMaxFrames = f
            fillSumFrames += f
            fillSampleCount++
        }
    }

    private fun consumeFillWindow(): DepthWindow {
        synchronized(statsLock) {
            val window = if (fillSampleCount > 0) {
                DepthWindow(
                    minMs = framesToMs(fillMinFrames.toLong()),
                    avgMs = framesToMs(fillSumFrames / fillSampleCount),
                    maxMs = framesToMs(fillMaxFrames.toLong())
                )
            } else {
                DepthWindow(0, 0, 0)
            }
            fillMinFrames = Int.MAX_VALUE
            fillMaxFrames = 0
            fillSumFrames = 0
            fillSampleCount = 0
            return window
        }
    }

    private fun framesToMs(frames: Long): Long = frames * 1000 / SAMPLE_RATE

    // ---------------------------------------------------------------------
    // AudioTrack
    // ---------------------------------------------------------------------

    private fun ensureAudioTrack() {
        if (audioTrack != null) return

        val sampleRate = SAMPLE_RATE
        val channelConfig = AudioFormat.CHANNEL_OUT_STEREO
        val encoding = AudioFormat.ENCODING_PCM_16BIT
        val minBuf = AudioTrack.getMinBufferSize(sampleRate, channelConfig, encoding)
        val fortyMs = (sampleRate * 2 /* channels */ * 2 /* bytes/sample */ * 40) / 1000
        val bufferSize = maxOf(minBuf * 4, fortyMs)

        val attributes = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_GAME)
            .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
            .setSpatializationBehavior(AudioAttributes.SPATIALIZATION_BEHAVIOR_NEVER)
            .build()

        val format = AudioFormat.Builder()
            .setSampleRate(sampleRate)
            .setChannelMask(channelConfig)
            .setEncoding(encoding)
            .build()

        val track = AudioTrack.Builder()
            .setAudioAttributes(attributes)
            .setAudioFormat(format)
            .setBufferSizeInBytes(bufferSize)
            .setTransferMode(AudioTrack.MODE_STREAM)
            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            .build()
        audioTrack = track

        // M1.7 #1: a streaming AudioTrack won't start playback (playbackHeadPosition stays 0)
        // until its buffer holds startThresholdInFrames, which defaults to the FULL buffer
        // capacity (~800 ms here). That's both the original ~1 s latency source and the reason
        // the M1.6 fill-cap wait stalled — the head position never moved because the track
        // never started. Lower the threshold so the track starts almost immediately.
        val appliedThreshold = track.setStartThresholdInFrames(START_THRESHOLD_FRAMES)
        Log.i(
            TAG,
            "AudioTrack created: minBuf=$minBuf bufferSize=$bufferSize " +
                "startThresholdInFrames(requested=$START_THRESHOLD_FRAMES, applied=$appliedThreshold)"
        )
    }

    private fun releaseAudioTrack() {
        audioTrack?.let {
            try {
                it.stop()
            } catch (e: IllegalStateException) {
                // ignore
            }
            it.release()
        }
        audioTrack = null
    }

    // ---------------------------------------------------------------------
    // Notification
    // ---------------------------------------------------------------------

    private fun createNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val channel = NotificationChannel(
                CHANNEL_ID,
                "AudioSink playback",
                NotificationManager.IMPORTANCE_LOW
            )
            val manager = getSystemService(NotificationManager::class.java)
            manager.createNotificationChannel(channel)
        }
    }

    private fun buildNotification(): Notification {
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("AudioSink")
            .setContentText("Listening on 127.0.0.1:$PORT")
            .setSmallIcon(R.drawable.ic_notification)
            .setOngoing(true)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .build()
    }

    private fun foregroundServiceType(): Int {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
        } else 0
    }

    companion object {
        private const val TAG = "AudioSink"
        private const val CHANNEL_ID = "audiosink_playback"
        private const val NOTIFICATION_ID = 1
        const val PORT = 28100

        private const val SAMPLE_RATE = 48000
        private const val CHANNELS = 2

        // Jitter ring capacity: 2 s safety net, drop-oldest (M1 #1).
        private const val RING_CAPACITY_FRAMES = SAMPLE_RATE * 2

        // Playback depth policy (M1 #2), made adaptive by task #11: target starts at BASE
        // 20 ms; high watermark is always target+60 ms, trim threshold always target+10 ms.
        // Tuned down from 40/100 ms (task #8, attempt 1) — measured link jitter is only
        // 3-10 ms, far under the original conservative sizing.
        private const val BASE_TARGET_MS = 20
        private const val MAX_TARGET_MS = 60
        private const val WATERMARK_OFFSET_MS = 60
        private const val TRIM_THRESHOLD_OFFSET_MS = 10

        // Adaptive jitter-buffer target (task #11): widen in WIDEN_STEP_MS steps (capped at
        // MAX_TARGET_MS) when >= STRESS_THRESHOLD stress events (hard-watermark drops, AudioTrack
        // underruns) land within a rolling STRESS_WINDOW_MS window; decay DECAY_STEP_MS at a time
        // back toward BASE_TARGET_MS after DECAY_WINDOW_MS of zero stress events. With zero
        // stress this machinery never fires, preserving byte-identical calm-state behavior.
        private const val STRESS_WINDOW_MS = 10_000L
        private const val STRESS_THRESHOLD = 2
        private const val WIDEN_STEP_MS = 10
        private const val DECAY_WINDOW_MS = 30_000L
        private const val DECAY_STEP_MS = 5
        private const val UNDERRUN_POLL_MS = 200L

        // Silence-fill chunk when the ring is empty.
        private const val SILENCE_CHUNK_MS = 10
        private const val SILENCE_CHUNK_FRAMES = SAMPLE_RATE * SILENCE_CHUNK_MS / 1000

        // M1.5 #1: silence hold-off — only silence-fill once the ring has been continuously
        // empty for longer than this; otherwise sleep and re-check (rides out transient jitter).
        private const val SILENCE_HOLDOFF_MS = 20L
        private const val SILENCE_HOLDOFF_POLL_MS = 2L

        // M1.5 #2: windowed-min trim — every TRIM_WINDOW_MS, skip any standing depth above
        // target that was present for the entire window (dead latency, never needed to avoid
        // an underrun since the min was always there). Threshold is target+TRIM_THRESHOLD_OFFSET_MS,
        // computed per-iteration in playbackLoop since target is now adaptive (task #11).
        private const val TRIM_WINDOW_MS = 5000L

        // M1.7 #1: AudioTrack start threshold — without this, the track defaults to requiring
        // a full buffer (~800 ms) queued before playback starts at all, which is both the
        // original standing-latency source and the root cause of the M1.6 fill-cap stall.
        private const val START_THRESHOLD_MS = 25
        private const val START_THRESHOLD_FRAMES = SAMPLE_RATE * START_THRESHOLD_MS / 1000

        // M1.6 #1: AudioTrack fill cap — the track's own internal buffer (~800 ms on this
        // device) must never be allowed to hide backlog invisible to ring-depth stats.
        // M1.7 #3: 50 ms produced a one-off underrun on this device's Bluetooth A2DP route
        // (coarse playbackHeadPosition updates); raised to 100 ms per the documented fallback.
        // Task #8 attempt 1: measured link jitter is only 3-10 ms, so lowered to 60 ms.
        private const val FILL_CAP_MS = 60
        private const val FILL_CAP_FRAMES = SAMPLE_RATE * FILL_CAP_MS / 1000
        private const val FILL_CAP_POLL_MS = 2L

        // Escape valve: if the fill-cap wait exceeds this without the head position advancing
        // at all, treat head-position tracking as unreliable for this connection (see the
        // fillCapStalled comment in playbackLoop) rather than waiting forever.
        private const val FILL_CAP_STALL_TIMEOUT_MS = 300L
    }
}
