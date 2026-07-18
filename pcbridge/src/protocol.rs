//! Wire protocol v1 (M0), matching PROTOCOL.md exactly.

pub const MAGIC: [u8; 4] = *b"PAB1";
pub const PACKET_FRAMES: usize = 240; // 5ms @ 48kHz

/// Build the 12-byte handshake sent once per connection (PC -> phone).
pub fn build_handshake(sample_rate: u32, channels: u8, bits_per_sample: u8) -> [u8; 12] {
    let mut buf = [0u8; 12];
    buf[0..4].copy_from_slice(&MAGIC);
    buf[4..8].copy_from_slice(&sample_rate.to_le_bytes());
    buf[8] = channels;
    buf[9] = bits_per_sample;
    buf[10..12].copy_from_slice(&0u16.to_le_bytes()); // reserved
    buf
}

/// Build one audio packet header+payload into `out`.
/// `out` must be exactly `4 + frames.len()*2` bytes (frames.len() = frame_count*2 i16 samples).
/// Payload is raw interleaved s16le stereo, passed through untouched.
pub fn build_packet(out: &mut [u8], seq: u16, frame_count: u16, interleaved_lr: &[i16]) {
    debug_assert_eq!(out.len(), 4 + interleaved_lr.len() * 2);
    out[0..2].copy_from_slice(&seq.to_le_bytes());
    out[2..4].copy_from_slice(&frame_count.to_le_bytes());
    // s16le passthrough: on x86/x86_64 (the only targets this binary runs
    // on) i16's native representation IS little-endian, but we still go
    // through to_le_bytes per-sample to be explicit/correct regardless of
    // host endianness.
    for (i, sample) in interleaved_lr.iter().enumerate() {
        let b = sample.to_le_bytes();
        out[4 + i * 2] = b[0];
        out[4 + i * 2 + 1] = b[1];
    }
}
