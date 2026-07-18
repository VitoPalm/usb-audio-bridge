//! Lock-free-ish single-producer/single-consumer ring buffer of interleaved
//! stereo i16 frames. Producer is the audio capture callback thread, consumer
//! is the network sender thread.
//!
//! On overflow, the producer drops the *oldest* buffered frames to make room
//! for the newest capture (never blocks, never allocates in the push path).

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU64, Ordering};

pub struct FrameRing {
    // Interleaved L,R i16 samples. Length = capacity_frames * 2.
    // UnsafeCell gives legal interior mutability through a shared reference;
    // the head/tail atomics (Acquire/Release) establish happens-before edges
    // between producer writes and consumer reads of disjoint regions.
    buf: UnsafeCell<Box<[i16]>>,
    capacity_frames: usize,
    // Monotonically increasing frame counters (never wrap in practice).
    head: AtomicU64, // total frames written by producer
    tail: AtomicU64, // total frames consumed (or dropped) - moves forward only
    dropped_frames: AtomicU64,
}

// SAFETY: exactly one producer thread ever calls push(), and exactly one
// consumer thread ever calls pop()/drain_all(). The only overlapping access
// to the same index happens in the rare drop-oldest overflow case, which is
// benign for best-effort audio (a torn sample, never an out-of-bounds access
// since all indices are always taken mod capacity_frames).
unsafe impl Sync for FrameRing {}

impl FrameRing {
    pub fn new(capacity_frames: usize) -> Self {
        FrameRing {
            buf: UnsafeCell::new(vec![0i16; capacity_frames * 2].into_boxed_slice()),
            capacity_frames,
            head: AtomicU64::new(0),
            tail: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
        }
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// Total frames ever pushed by the producer (diagnostic only).
    pub fn produced_frames(&self) -> u64 {
        self.head.load(Ordering::Relaxed)
    }

    /// Frames currently buffered (head - tail). Diagnostic only: racy with
    /// respect to a concurrently-running producer/consumer, but always a
    /// safe, in-bounds snapshot since both counters only move forward.
    pub fn depth_frames(&self) -> u64 {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Relaxed);
        head.saturating_sub(tail)
    }

    /// Push `frames` interleaved LR i16 samples (len = frame_count * 2).
    /// Never blocks, never allocates. Drops oldest data on overflow.
    pub fn push(&self, frames: &[i16]) {
        let frame_count = frames.len() / 2;
        if frame_count == 0 {
            return;
        }
        // If a single push is larger than the whole ring, only keep the tail
        // end of it (still respects "drop oldest").
        let frame_count = frame_count.min(self.capacity_frames);
        let frames = &frames[frames.len() - frame_count * 2..];

        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let used = head.saturating_sub(tail) as usize;
        let free = self.capacity_frames - used;

        if frame_count > free {
            let need_to_drop = (frame_count - free) as u64;
            self.dropped_frames.fetch_add(need_to_drop, Ordering::Relaxed);
            // Move tail forward (monotonic) to make room; fetch_max keeps it
            // safe even if the consumer is concurrently advancing tail too.
            self.tail.fetch_max(tail + need_to_drop, Ordering::AcqRel);
        }

        // SAFETY: buf is only ever mutated here (single producer thread).
        unsafe {
            let buf_ptr = (*self.buf.get()).as_mut_ptr();
            for i in 0..frame_count {
                let idx = ((head as usize + i) % self.capacity_frames) * 2;
                *buf_ptr.add(idx) = frames[i * 2];
                *buf_ptr.add(idx + 1) = frames[i * 2 + 1];
            }
        }
        self.head.store(head + frame_count as u64, Ordering::Release);
    }

    /// Pop up to `out.len()/2` frames into `out`. Returns frames popped.
    pub fn pop(&self, out: &mut [i16]) -> usize {
        let want_frames = out.len() / 2;
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let avail = head.saturating_sub(tail) as usize;
        let n = want_frames.min(avail);
        if n == 0 {
            return 0;
        }
        // SAFETY: this is the only reader (single consumer thread); the
        // producer only writes ahead of `head`, which we've just observed
        // via an Acquire load establishing happens-before for [tail, head).
        unsafe {
            let buf_ptr = (*self.buf.get()).as_ptr();
            for i in 0..n {
                let idx = ((tail as usize + i) % self.capacity_frames) * 2;
                out[i * 2] = *buf_ptr.add(idx);
                out[i * 2 + 1] = *buf_ptr.add(idx + 1);
            }
        }
        self.tail.fetch_max(tail + n as u64, Ordering::AcqRel);
        n
    }

    /// Discard all currently buffered frames (used while disconnected).
    pub fn drain_all(&self) {
        let head = self.head.load(Ordering::Acquire);
        self.tail.fetch_max(head, Ordering::AcqRel);
    }
}
