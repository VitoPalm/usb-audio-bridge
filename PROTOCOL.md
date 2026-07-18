# Wire Protocol v1 (M0)

Transport: TCP over `adb forward tcp:28100 tcp:28100`.
- Android app listens on `127.0.0.1:28100` (localhost ONLY — never bind 0.0.0.0).
- Windows app runs the adb forward, then connects to `127.0.0.1:28100` on the PC side.
- All integers little-endian. TCP_NODELAY enabled on both ends.

## Handshake (PC → phone, once per connection)

12 bytes immediately after connect:

| offset | type | value |
|---|---|---|
| 0 | 4 bytes | magic `"PAB1"` (0x50 0x41 0x42 0x31) |
| 4 | u32 | sample rate (48000) |
| 8 | u8 | channels (2) |
| 9 | u8 | bits per sample (16) |
| 10 | u16 | reserved (0) |

Phone validates magic and format; closes the connection if magic is wrong or format
unsupported (M0 supports exactly 48000/2/16).

## Audio packets (PC → phone, continuous)

| offset | type | value |
|---|---|---|
| 0 | u16 | seq — wrapping counter, +1 per packet |
| 2 | u16 | frames — sample frames in payload (default 240 = 5 ms) |
| 4 | bytes | payload: `frames × 4` bytes, interleaved s16le stereo (L,R) |

No acks; phone never writes after accepting. On any read error/EOF, phone closes
and returns to listening. PC reconnects (fresh handshake) whenever the connection drops.

Additions in v1.1 (M1) — same wire format, clarified semantics:
- `frames` may be **less than 240**: the PC flushes a partial packet when capture goes
  silent so trailing audio is never stuck in staging.
- `frames` may be **0**: a heartbeat sent every 500 ms while the PC is silent (WASAPI
  loopback delivers nothing during silence). Phone treats it as a no-op keep-alive.

Rules for implementers:
- Payload is raw PCM. Never recompute or "fix" audio data — pass through untouched.
- One packet per write is fine; do NOT buffer multiple packets before sending.
- Phone side: a `seq` jump means packets were lost/reconnected — log it, keep playing.
