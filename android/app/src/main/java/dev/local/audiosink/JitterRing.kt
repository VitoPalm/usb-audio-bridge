package dev.local.audiosink

import java.util.concurrent.atomic.AtomicLong

/**
 * Single-producer / single-consumer ring buffer of interleaved s16 audio frames.
 *
 * The reader thread (producer, see [PlaybackService]) pushes payload frames the instant they
 * arrive off the socket and must never block. The playback thread (consumer) drains frames into
 * the AudioTrack on its own schedule.
 *
 * Capacity is a hard safety net sized well above the playback thread's own depth policy (target
 * / high-watermark, managed by the caller) — it only engages drop-oldest if the consumer falls
 * far enough behind to fill the whole buffer, which should not happen in normal operation.
 *
 * [writePos] is written only by the producer. [readPos] is normally advanced by the consumer as
 * it drains frames, but the producer may also force it forward (skipping frames) when it needs
 * room during an overflow. Both paths go through [advanceReadPosTo], a compare-and-swap loop
 * that only ever moves the position forward, so the two callers can never race each other
 * backwards regardless of interleaving.
 *
 * Note: in the rare case where an overflow drop races a consumer read that is mid-copy of a
 * frame right at the boundary being discarded, that single frame's samples can tear. This is an
 * accepted tradeoff of a lock-free drop-oldest buffer and only affects the handful of frames
 * being discarded anyway.
 */
class JitterRing(private val capacityFrames: Int, private val channels: Int = 2) {

    private val buffer = ShortArray(capacityFrames * channels)

    private val writePos = AtomicLong(0)
    private val readPos = AtomicLong(0)

    /** Frames currently buffered and available to read. */
    fun available(): Int {
        val avail = writePos.get() - readPos.get()
        return if (avail < 0) 0 else avail.toInt()
    }

    /** Resets the ring to empty. Only safe when no producer/consumer activity is in flight. */
    fun reset() {
        writePos.set(0)
        readPos.set(0)
    }

    /**
     * Producer-side: copies [frameCount] interleaved frames from [src] (starting at
     * [srcOffsetFrames]) into the ring. If there isn't room, drops the oldest buffered frames to
     * make space. Returns the number of frames dropped (0 if none).
     */
    fun write(src: ShortArray, srcOffsetFrames: Int, frameCount: Int): Int {
        if (frameCount <= 0) return 0
        val wp = writePos.get()
        val rp = readPos.get()
        val used = (wp - rp).coerceAtLeast(0)
        val free = capacityFrames - used
        var dropped = 0L
        if (frameCount > free) {
            val deficit = frameCount - free
            dropped = advanceReadPosTo(rp + deficit)
        }
        var srcIdx = srcOffsetFrames * channels
        var w = wp
        for (i in 0 until frameCount) {
            val dstBase = (w % capacityFrames).toInt() * channels
            for (c in 0 until channels) {
                buffer[dstBase + c] = src[srcIdx + c]
            }
            srcIdx += channels
            w++
        }
        writePos.set(w)
        return dropped.toInt()
    }

    /**
     * Consumer-side: copies up to [maxFrames] interleaved frames into [dst] (starting at
     * [dstOffsetFrames]). Returns the number of frames actually read (may be less than
     * [maxFrames], including 0, if the ring is empty).
     */
    fun read(dst: ShortArray, dstOffsetFrames: Int, maxFrames: Int): Int {
        val wp = writePos.get()
        val rp = readPos.get()
        val avail = (wp - rp).coerceAtLeast(0)
        val toRead = minOf(avail, maxFrames.toLong()).toInt()
        if (toRead <= 0) return 0
        var r = rp
        var dstIdx = dstOffsetFrames * channels
        for (i in 0 until toRead) {
            val srcBase = (r % capacityFrames).toInt() * channels
            for (c in 0 until channels) {
                dst[dstIdx + c] = buffer[srcBase + c]
            }
            dstIdx += channels
            r++
        }
        advanceReadPosTo(rp + toRead)
        return toRead
    }

    /**
     * Consumer-side: discards up to [frameCount] of the oldest buffered frames without copying
     * them anywhere (used by the playback thread's high-watermark drop-to-target policy).
     * Returns the number of frames actually skipped.
     */
    fun skip(frameCount: Int): Int {
        if (frameCount <= 0) return 0
        val wp = writePos.get()
        val rp = readPos.get()
        val avail = (wp - rp).coerceAtLeast(0)
        val toSkip = minOf(avail, frameCount.toLong())
        return advanceReadPosTo(rp + toSkip).toInt()
    }

    /** CAS loop: moves readPos forward to [target] iff it isn't already there. Returns the delta actually applied. */
    private fun advanceReadPosTo(target: Long): Long {
        while (true) {
            val cur = readPos.get()
            if (target <= cur) return 0
            if (readPos.compareAndSet(cur, target)) return target - cur
        }
    }
}
