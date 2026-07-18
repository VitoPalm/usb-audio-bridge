# USB Audio Bridge

Stream all of your Windows PC's audio to an Android phone over a plain USB cable — no
tethering, no Wi-Fi, no network interfaces — so headphones paired to the phone become
your PC's headphones. Built for the case where the PC's Bluetooth/Wi-Fi is dead but you
still want wireless earbuds while gaming.

```
Windows audio → WASAPI loopback capture → raw PCM 48 kHz s16le stereo
      → TCP through `adb forward` (USB) → Android foreground service
      → jitter buffer → AudioTrack → your earbuds
```

- **Latency:** ~85 ms PC-to-phone at rest (plus whatever your Bluetooth earbuds add).
  The jitter buffer adapts: it holds a tight 20 ms target normally and widens
  automatically (up to 60 ms) if packet delivery gets bursty, then shrinks back.
- **No codec:** audio is raw PCM (~1.5 Mbit/s). USB has bandwidth to spare; zero
  encode/decode latency.
- **No network:** the stream rides adb's USB tunnel. Windows never sees a network
  adapter, so it can't try to route your internet through the phone.
- **Self-defending:** the Windows side raises itself and adb to High priority so a
  focused game can't starve the stream, survives device unplugs / adb restarts /
  reconnects on its own, and can pin capture to a specific output device.

## Components

| Path | What it is |
|---|---|
| `pcbridge/` | Windows capture/sender. Rust, no GUI, single small binary. |
| `android/` | "AudioSink" Android app. Kotlin, foreground service + minimal UI. |
| `PROTOCOL.md` | The wire protocol between the two. |

## Requirements

**Windows side**
- Windows 10/11
- [Rust](https://rustup.rs/) (the `stable-x86_64-pc-windows-gnu` toolchain builds
  without Visual Studio; MSVC works too if you have it)
- [Android platform-tools](https://developer.android.com/tools/releases/platform-tools)
  (`adb.exe`) anywhere on disk
- Optional but recommended: [VB-CABLE](https://vb-audio.com/Cable/) — a virtual output
  device to capture from, so your PC speakers stay silent while the bridge runs

**Android side**
- A phone with Developer options + USB debugging enabled, connected over USB
- To build: JDK 17 and the Android SDK (or just Android Studio). `minSdk` is 34.

## Build

```powershell
# Windows binary  →  pcbridge\target\release\pcbridge.exe
cd pcbridge
cargo build --release

# Android APK  →  android\app\build\outputs\apk\debug\app-debug.apk
cd ..\android
.\gradlew assembleDebug
```

## Deploy & run

1. Install and launch the app (the service starts itself and waits):

   ```powershell
   adb install -r android\app\build\outputs\apk\debug\app-debug.apk
   adb shell am start -n dev.local.audiosink/.MainActivity
   ```

   Grant the notification permission it asks for, and exempt the app from battery
   optimization if you plan long sessions. When the phone asks "Allow USB debugging?",
   check **Always allow from this computer** — otherwise you'll re-authorize every time
   the adb server restarts.

2. Run the bridge on the PC:

   ```powershell
   pcbridge.exe --device VB-Audio --route
   ```

   That's it. Play audio on the PC; it comes out of the phone.

### pcbridge flags

| Flag | Meaning |
|---|---|
| `--device <substring>` | Capture the output device whose name contains this (case-insensitive) instead of the Windows default. |
| `--route` | Make the captured device the Windows default output on start; restore the previous default on exit / Ctrl+C. (A hard kill skips the restore.) |
| `--adb <path>` | Path to `adb.exe`. If omitted, pcbridge looks for `adb` on PATH, then under `ANDROID_HOME`/`ANDROID_SDK_ROOT`, then the default SDK location in `%LOCALAPPDATA%`. |
| `--port <n>` | TCP port for the adb forward (default 28100). |
| `--quiet` | Suppress the 5-second stats log. |
| `--dump <secs> <file>` | Debug: capture raw PCM to a file instead of streaming, then exit. |

The Android app shows connection state, buffer depth, and underrun counters; the same
numbers are logged to logcat under the tag `AudioSink` every 5 s.

## Latency tips

Most of what you'll feel is your earbuds, not the bridge:

- **Disable LDAC** ("HD audio" in the phone's Bluetooth device settings) — LDAC alone
  can cost 150–250 ms. AAC or SBC are much snappier.
- **Disable Spatial Audio** for the earbuds — on some phones it routes all audio
  through a spatializer pipeline that adds latency and blocks the low-latency path.
- Earbuds with a "game mode" beat any software tweak on this list.

## Design notes (for development)

- The wire format is deliberately dumb: see [PROTOCOL.md](PROTOCOL.md). Raw framed PCM,
  one handshake, heartbeats during silence. All the intelligence is in buffer
  management at the two ends.
- The phone reads the socket **greedily** into its own ring buffer so backlog can never
  hide in TCP/adb buffers where it can't be measured or dropped. The playback side
  keeps the AudioTrack's internal fill capped (and sets an explicit start threshold —
  Android's default is "fill the whole buffer before playing", which on some routes
  means ~800 ms of surprise latency).
- On overload the buffer drops oldest audio and self-trims back to target using the
  windowed-minimum of its depth; on stress bursts the target widens adaptively.
- WASAPI loopback delivers nothing while the PC is silent — that's why heartbeats and
  the partial-packet flush exist.
