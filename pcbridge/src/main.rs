mod mmcss;
mod priority;
mod protocol;
mod ring;
mod route;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ring::FrameRing;
use std::io::Write;
use std::net::TcpStream;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Resolve adb.exe without hardcoding any machine-specific path. Order:
/// explicit --adb flag, `adb` on PATH, ANDROID_HOME / ANDROID_SDK_ROOT,
/// then the default SDK install location under %LOCALAPPDATA%.
fn find_adb(explicit: Option<String>) -> String {
    if let Some(path) = explicit {
        return path;
    }
    if Command::new("adb")
        .arg("version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return "adb".to_string();
    }
    let sdk_roots = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .iter()
        .filter_map(|v| std::env::var(*v).ok())
        .chain(
            std::env::var("LOCALAPPDATA")
                .ok()
                .map(|l| format!(r"{l}\Android\Sdk")),
        );
    for root in sdk_roots {
        let candidate = format!(r"{root}\platform-tools\adb.exe");
        if std::path::Path::new(&candidate).exists() {
            return candidate;
        }
    }
    eprintln!(
        "fatal: could not find adb.exe. Add platform-tools to PATH, set ANDROID_HOME, \
         or pass --adb <path-to-adb.exe>."
    );
    std::process::exit(2);
}
const DEFAULT_PORT: u16 = 28100;
// Dump mode (debug capture-to-file) only; unrelated to the network latency
// budget, so it keeps its own generously-sized buffer.
const RING_SECONDS: usize = 2;
// M1 latency budget: bound the PC-side ring to 150 ms so backlog can never
// silently accumulate ahead of the network sender (drop-oldest on overflow).
const RING_CAPACITY_FRAMES: usize = 7200; // 150 ms @ 48 kHz
// M1: keep the OS TCP send buffer small (~83 ms of audio) so backlog can't
// hide there either.
const SEND_BUFFER_BYTES: usize = 16 * 1024;
// M1: partial-packet flush debounce and silence heartbeat interval.
const PARTIAL_FLUSH_TIMEOUT: Duration = Duration::from_millis(20);
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);

struct Args {
    adb: String,
    port: u16,
    dump: Option<(u32, String)>, // (seconds, file)
    quiet: bool,
    device: Option<String>,
    route: bool,
}

fn parse_args() -> Args {
    let mut adb: Option<String> = None;
    let mut port = DEFAULT_PORT;
    let mut dump = None;
    let mut quiet = false;
    let mut device: Option<String> = None;
    let mut route = false;

    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--adb" => {
                i += 1;
                adb = Some(raw.get(i).cloned().unwrap_or_else(|| {
                    eprintln!("--adb requires a path argument");
                    std::process::exit(2);
                }));
            }
            "--port" => {
                i += 1;
                let v = raw.get(i).unwrap_or_else(|| {
                    eprintln!("--port requires a number argument");
                    std::process::exit(2);
                });
                port = v.parse().unwrap_or_else(|_| {
                    eprintln!("--port value '{v}' is not a valid u16");
                    std::process::exit(2);
                });
            }
            "--device" => {
                i += 1;
                device = Some(raw.get(i).cloned().unwrap_or_else(|| {
                    eprintln!("--device requires a substring argument");
                    std::process::exit(2);
                }));
            }
            "--route" => route = true,
            "--dump" => {
                i += 1;
                let secs: u32 = raw
                    .get(i)
                    .unwrap_or_else(|| {
                        eprintln!("--dump requires <seconds> <file>");
                        std::process::exit(2);
                    })
                    .parse()
                    .unwrap_or_else(|_| {
                        eprintln!("--dump <seconds> must be a number");
                        std::process::exit(2);
                    });
                i += 1;
                let file = raw
                    .get(i)
                    .unwrap_or_else(|| {
                        eprintln!("--dump requires <seconds> <file>");
                        std::process::exit(2);
                    })
                    .clone();
                dump = Some((secs, file));
            }
            "--quiet" => quiet = true,
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown argument: {other}");
                print_help();
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let adb = find_adb(adb);
    Args {
        adb,
        port,
        dump,
        quiet,
        device,
        route,
    }
}

fn print_help() {
    println!(
        "pcbridge - PC to Android USB audio bridge (Windows capture app)\n\n\
         USAGE:\n    pcbridge.exe [OPTIONS]\n\n\
         OPTIONS:\n\
         \x20   --adb <path>            Path to adb.exe. If omitted, pcbridge looks for adb on\n\
         \x20                           PATH, then under ANDROID_HOME / ANDROID_SDK_ROOT, then\n\
         \x20                           the default SDK location in %LOCALAPPDATA%.\n\
         \x20   --port <n>              TCP port for adb forward + connect (default: {DEFAULT_PORT})\n\
         \x20   --device <substring>    Case-insensitive substring match against output\n\
         \x20                           device names; capture WASAPI loopback from the first\n\
         \x20                           match instead of the Windows default output device.\n\
         \x20                           If no device matches, pcbridge logs the available\n\
         \x20                           device names and retries every 2s - it never silently\n\
         \x20                           falls back to the default device when --device is given.\n\
         \x20   --route                 On startup, once a capture device is found, set the\n\
         \x20                           Windows default render endpoint (Console + Multimedia\n\
         \x20                           roles) to it, remembering the previous default so it\n\
         \x20                           can be restored on clean exit or Ctrl+C. NOTE: a hard\n\
         \x20                           kill (Task Manager 'End task', taskkill /F, power loss)\n\
         \x20                           skips the restore - the routed device stays the\n\
         \x20                           Windows default until changed by hand.\n\
         \x20   --dump <seconds> <file> Debug: skip networking, capture N seconds of raw s16le\n\
         \x20                           stereo PCM to <file>, then exit\n\
         \x20   --quiet                 Suppress the periodic 5s stats log\n"
    );
}

/// Captured audio format actually negotiated with the WASAPI mix format.
#[derive(Clone, Copy, Debug)]
struct CaptureFormat {
    sample_rate: u32,
    channels: u16,
}

/// Convert one callback buffer of arbitrary-channel samples (already f32/i16/u16
/// normalized to f32 in the caller) into interleaved stereo i16 and push to ring.
/// Downmix rule for >2 channels: take channels 0 and 1 as L/R (common layouts put
/// front L/R first). Upmix rule for mono: duplicate to L and R.
fn push_f32_as_stereo_i16(ring: &FrameRing, data: &[f32], channels: usize, scratch: &mut Vec<i16>) {
    if channels == 0 {
        return;
    }
    let frame_count = data.len() / channels;
    scratch.clear();
    scratch.reserve(frame_count * 2);
    for f in 0..frame_count {
        let base = f * channels;
        let (l, r) = if channels == 1 {
            (data[base], data[base])
        } else {
            (data[base], data[base + 1])
        };
        scratch.push(f32_to_i16(l));
        scratch.push(f32_to_i16(r));
    }
    ring.push(scratch);
}

#[inline]
fn f32_to_i16(s: f32) -> i16 {
    let clamped = s.clamp(-1.0, 1.0);
    (clamped * i16::MAX as f32).round() as i16
}

fn push_i16_as_stereo(ring: &FrameRing, data: &[i16], channels: usize, scratch: &mut Vec<i16>) {
    if channels == 0 {
        return;
    }
    let frame_count = data.len() / channels;
    scratch.clear();
    scratch.reserve(frame_count * 2);
    for f in 0..frame_count {
        let base = f * channels;
        let (l, r) = if channels == 1 {
            (data[base], data[base])
        } else {
            (data[base], data[base + 1])
        };
        scratch.push(l);
        scratch.push(r);
    }
    ring.push(scratch);
}

fn push_u16_as_stereo(ring: &FrameRing, data: &[u16], channels: usize, scratch: &mut Vec<i16>) {
    if channels == 0 {
        return;
    }
    let frame_count = data.len() / channels;
    scratch.clear();
    scratch.reserve(frame_count * 2);
    let conv = |u: u16| -> i16 { (u as i32 - 32768) as i16 };
    for f in 0..frame_count {
        let base = f * channels;
        let (l, r) = if channels == 1 {
            (data[base], data[base])
        } else {
            (data[base], data[base + 1])
        };
        scratch.push(conv(l));
        scratch.push(conv(r));
    }
    ring.push(scratch);
}

/// A successfully-built capture stream plus the metadata callers need
/// alongside it: the negotiated format (for the handshake/ring math) and the
/// friendly name actually matched (for --route and for logging).
struct StreamHandle {
    stream: cpal::Stream,
    fmt: CaptureFormat,
    device_name: String,
}

/// Build the per-sample-format cpal input stream. Split out of
/// `build_loopback_stream_once` purely to keep that function's device
/// selection / logging readable; behavior (MMCSS self-registration on first
/// callback, downmix/upmix to stereo i16) is unchanged from before. The one
/// new piece: `error_flag` is set from the error callback so the resilience
/// loop in `run_stream_mode` can detect a dead/vanished device and rebuild
/// instead of the stream silently going quiet forever.
fn build_stream_for_format(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    sample_format: cpal::SampleFormat,
    ring: Arc<FrameRing>,
    error_flag: Arc<AtomicBool>,
) -> Result<cpal::Stream, String> {
    let channels = config.channels as usize;

    match sample_format {
        cpal::SampleFormat::F32 => {
            let ring = ring.clone();
            let mut scratch: Vec<i16> = Vec::with_capacity(4096);
            let mut mmcss_registered = false;
            let flag = error_flag.clone();
            let err_fn = move |err| {
                eprintln!("audio stream error: {err}; will rebuild capture stream");
                flag.store(true, Ordering::Relaxed);
            };
            device
                .build_input_stream(
                    config,
                    move |data: &[f32], _: &cpal::InputCallbackInfo| {
                        if !mmcss_registered {
                            mmcss::register_pro_audio("capture");
                            mmcss_registered = true;
                        }
                        push_f32_as_stereo_i16(&ring, data, channels, &mut scratch);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| e.to_string())
        }
        cpal::SampleFormat::I16 => {
            let ring = ring.clone();
            let mut scratch: Vec<i16> = Vec::with_capacity(4096);
            let mut mmcss_registered = false;
            let flag = error_flag.clone();
            let err_fn = move |err| {
                eprintln!("audio stream error: {err}; will rebuild capture stream");
                flag.store(true, Ordering::Relaxed);
            };
            device
                .build_input_stream(
                    config,
                    move |data: &[i16], _: &cpal::InputCallbackInfo| {
                        if !mmcss_registered {
                            mmcss::register_pro_audio("capture");
                            mmcss_registered = true;
                        }
                        push_i16_as_stereo(&ring, data, channels, &mut scratch);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| e.to_string())
        }
        cpal::SampleFormat::U16 => {
            let ring = ring.clone();
            let mut scratch: Vec<i16> = Vec::with_capacity(4096);
            let mut mmcss_registered = false;
            let flag = error_flag.clone();
            let err_fn = move |err| {
                eprintln!("audio stream error: {err}; will rebuild capture stream");
                flag.store(true, Ordering::Relaxed);
            };
            device
                .build_input_stream(
                    config,
                    move |data: &[u16], _: &cpal::InputCallbackInfo| {
                        if !mmcss_registered {
                            mmcss::register_pro_audio("capture");
                            mmcss_registered = true;
                        }
                        push_u16_as_stereo(&ring, data, channels, &mut scratch);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| e.to_string())
        }
        other => Err(format!("unsupported WASAPI sample format: {other:?}")),
    }
}

/// Pick the capture (output) device: the first cpal output device whose name
/// contains `device_filter` case-insensitively, or the Windows default
/// output device if `device_filter` is `None`. Per the --device contract,
/// a non-matching filter is an error (never silently falls back to
/// default) - the caller (`build_loopback_stream_retrying`) is what turns
/// that error into a wait-and-retry.
fn select_output_device(host: &cpal::Host, device_filter: Option<&str>) -> Result<(cpal::Device, String), String> {
    match device_filter {
        Some(filter) => {
            let needle = filter.to_lowercase();
            let devices = host
                .output_devices()
                .map_err(|e| format!("failed to enumerate output devices: {e}"))?;
            let mut found = None;
            let mut all_names = Vec::new();
            for d in devices {
                let n = d.name().unwrap_or_else(|_| "<unknown>".to_string());
                if found.is_none() && n.to_lowercase().contains(&needle) {
                    found = Some((d, n.clone()));
                }
                all_names.push(n);
            }
            found.ok_or_else(|| {
                let listing = if all_names.is_empty() {
                    "<no output devices enumerated>".to_string()
                } else {
                    all_names.join(", ")
                };
                format!("--device '{filter}' matched no output device. Available output devices: {listing}")
            })
        }
        None => {
            let d = host
                .default_output_device()
                .ok_or_else(|| "no default output device found".to_string())?;
            let n = d.name().unwrap_or_else(|_| "<unknown>".to_string());
            Ok((d, n))
        }
    }
}

/// Build the WASAPI loopback input stream on the selected render (output)
/// device. cpal's WASAPI backend automatically sets AUDCLNT_STREAMFLAGS_LOOPBACK
/// when you build an *input* stream against a device whose data flow is
/// eRender (i.e. an output device) - see cpal windows host implementation.
///
/// Returns `Err` (never panics/exits) on any failure: no matching --device,
/// unsupported mix format, device vanished mid-setup, etc. Callers use
/// `build_loopback_stream_retrying` below to turn that into infinite
/// wait-and-retry instead of a fatal exit (resilience item 3).
fn build_loopback_stream_once(
    ring: Arc<FrameRing>,
    device_filter: Option<&str>,
    error_flag: Arc<AtomicBool>,
) -> Result<StreamHandle, String> {
    let host = cpal::default_host();
    let (device, name) = select_output_device(&host, device_filter)?;

    let supported = device
        .default_output_config()
        .map_err(|e| format!("failed to query default config for \"{name}\": {e}"))?;
    let sample_format = supported.sample_format();
    let config: cpal::StreamConfig = supported.clone().into();
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate.0;

    eprintln!(
        "capture device: \"{name}\" mix format: {sample_rate} Hz, {channels} ch, {:?}",
        sample_format
    );

    if sample_rate != 48000 {
        eprintln!(
            "WARNING: capture device mix rate is {sample_rate} Hz, not 48000 Hz. M0 does not \
             resample. Set this device's format to 48000 Hz (Sound settings -> device -> \
             Properties -> Advanced) for the bridge to work with the phone app, which only \
             accepts 48000/2/16 in M0."
        );
    }

    let stream = build_stream_for_format(&device, &config, sample_format, ring, error_flag)
        .map_err(|e| format!("failed to build capture stream on \"{name}\": {e}"))?;

    stream
        .play()
        .map_err(|e| format!("failed to start capture stream on \"{name}\": {e}"))?;

    Ok(StreamHandle {
        stream,
        fmt: CaptureFormat {
            sample_rate,
            channels: 2, // we always normalize to stereo before the ring
        },
        device_name: name,
    })
}

/// Resilience item 3: never fatal-exit on a capture build failure (no
/// --device match, unsupported config, device vanished, ...). Log the
/// reason, wait 2s, re-enumerate, try again - forever.
fn build_loopback_stream_retrying(
    ring: Arc<FrameRing>,
    device_filter: Option<&str>,
    error_flag: Arc<AtomicBool>,
) -> StreamHandle {
    loop {
        match build_loopback_stream_once(ring.clone(), device_filter, error_flag.clone()) {
            Ok(handle) => return handle,
            Err(e) => {
                eprintln!("{e}; retrying in 2s");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

fn run_adb_forward(adb: &str, port: u16) {
    let target = format!("tcp:{port}");
    match Command::new(adb)
        .args(["forward", &target, &target])
        .output()
    {
        Ok(out) if out.status.success() => {
            eprintln!("adb forward tcp:{port} tcp:{port} OK");
        }
        Ok(out) => {
            eprintln!(
                "adb forward failed (exit {:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) => {
            eprintln!("failed to launch adb at '{adb}': {e}");
        }
    }
    // The adb server may have just been (re)spawned by the forward call
    // above, so re-check/re-raise its priority every time.
    priority::raise_adb_priority();
}

/// M1 item 3: shrink the OS TCP send buffer to `size` bytes so backlog can't
/// hide there. Always hands back a usable `TcpStream` (the socket2 round
/// trip is just a raw-handle wrap/unwrap, it cannot itself fail); a failure
/// to actually set the option is logged and otherwise non-fatal.
fn configure_send_buffer(stream: TcpStream, size: usize) -> TcpStream {
    let socket = socket2::Socket::from(stream);
    if let Err(e) = socket.set_send_buffer_size(size) {
        eprintln!("warning: failed to set SO_SNDBUF to {size} bytes: {e}");
    }
    socket.into()
}

/// Connect (retrying forever) and send the handshake. Re-runs adb forward
/// before every connection attempt. Per M1 item 1, drains any audio that
/// accumulated in `ring` while we were disconnected/reconnecting, so the
/// very first packet sent after connecting is always fresh.
fn connect_forever(ring: &FrameRing, adb: &str, port: u16, fmt: CaptureFormat, quiet: bool) -> TcpStream {
    loop {
        run_adb_forward(adb, port);
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => {
                let mut stream = configure_send_buffer(stream, SEND_BUFFER_BYTES);
                if let Err(e) = stream.set_nodelay(true) {
                    eprintln!("warning: failed to set TCP_NODELAY: {e}");
                }
                let handshake = protocol::build_handshake(fmt.sample_rate, fmt.channels as u8, 16);
                match stream.write_all(&handshake) {
                    Ok(()) => {
                        // Drop anything captured while we weren't connected
                        // (including whatever built up during this connect
                        // attempt itself) before the first audio packet.
                        ring.drain_all();
                        if !quiet {
                            eprintln!("connected to 127.0.0.1:{port}, handshake sent, ring drained");
                        }
                        return stream;
                    }
                    Err(e) => {
                        eprintln!("handshake send failed: {e}; retrying in 1s");
                    }
                }
            }
            Err(e) => {
                eprintln!("connect to 127.0.0.1:{port} failed: {e}; retrying in 1s");
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Build one packet (header + `frames` payload, `frames.len()/2` frame
/// count - may be 0 for a heartbeat or less than `PACKET_FRAMES` for a
/// partial flush) into the front of `packet_buf` and write exactly that
/// many bytes. `packet_buf` must be at least `4 + frames.len()*2` bytes.
fn send_frames(
    stream: &mut TcpStream,
    packet_buf: &mut [u8],
    seq: u16,
    frames: &[i16],
) -> std::io::Result<()> {
    let frame_count = (frames.len() / 2) as u16;
    let len = 4 + frames.len() * 2;
    protocol::build_packet(&mut packet_buf[..len], seq, frame_count, frames);
    stream.write_all(&packet_buf[..len])
}

/// Network sender thread body: pulls packet-sized frame batches from the
/// ring and streams them, reconnecting forever on error.
///
/// Waiting logic (M1 items 4 & 5): each loop iteration tops up `staging`
/// from the ring (no per-iteration allocation - `pop_buf` is preallocated
/// once), then does exactly one of:
///   - staging reached a full packet -> send it now.
///   - staging is non-empty but hasn't reached a full packet and no new
///     capture data has arrived for `PARTIAL_FLUSH_TIMEOUT` -> flush the
///     partial packet (frames < PACKET_FRAMES).
///   - staging is empty and nothing has been sent for `HEARTBEAT_INTERVAL`
///     -> send a frames=0 heartbeat (also probes for a dead connection).
///   - otherwise -> short sleep, avoid busy-spinning.
fn network_thread(
    ring: Arc<FrameRing>,
    adb: String,
    port: u16,
    fmt: CaptureFormat,
    quiet: bool,
    packets_sent: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    mmcss::register_pro_audio("network sender");

    let mut stream = connect_forever(&ring, &adb, port, fmt, quiet);

    let mut staging: Vec<i16> = Vec::with_capacity(protocol::PACKET_FRAMES * 2);
    // Preallocated top-up scratch buffer (M1 item 7: no per-iteration vec![]).
    let mut pop_buf: Vec<i16> = vec![0i16; protocol::PACKET_FRAMES * 2];
    let mut packet_buf = vec![0u8; 4 + protocol::PACKET_FRAMES * 2 * 2];
    let mut seq: u16 = 0;
    let mut last_send = Instant::now();
    // Set the moment staging last received *new* data while still short of a
    // full packet; cleared whenever staging is flushed or empties out. A
    // partial flush fires PARTIAL_FLUSH_TIMEOUT after the last new data, not
    // from when staging first became non-empty (debounce, not a hard cap).
    let mut partial_since: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        let need = protocol::PACKET_FRAMES - staging.len() / 2;
        let mut got_new_data = false;
        if need > 0 {
            let got = ring.pop(&mut pop_buf[..need * 2]);
            if got > 0 {
                staging.extend_from_slice(&pop_buf[..got * 2]);
                got_new_data = true;
            }
        }

        let to_send: Option<std::io::Result<()>> = if staging.len() / 2 >= protocol::PACKET_FRAMES {
            let r = send_frames(&mut stream, &mut packet_buf, seq, &staging);
            staging.clear();
            partial_since = None;
            Some(r)
        } else if !staging.is_empty() {
            if got_new_data {
                partial_since = Some(Instant::now());
                None
            } else {
                let since = *partial_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= PARTIAL_FLUSH_TIMEOUT {
                    let r = send_frames(&mut stream, &mut packet_buf, seq, &staging);
                    staging.clear();
                    partial_since = None;
                    Some(r)
                } else {
                    None
                }
            }
        } else if last_send.elapsed() >= HEARTBEAT_INTERVAL {
            Some(send_frames(&mut stream, &mut packet_buf, seq, &[]))
        } else {
            None
        };

        match to_send {
            Some(Ok(())) => {
                seq = seq.wrapping_add(1);
                packets_sent.fetch_add(1, Ordering::Relaxed);
                last_send = Instant::now();
            }
            Some(Err(e)) => {
                eprintln!("send error: {e}; closing connection and reconnecting");
                drop(stream);
                std::thread::sleep(Duration::from_secs(1));
                stream = connect_forever(&ring, &adb, port, fmt, quiet);
                seq = 0;
                staging.clear();
                partial_since = None;
                last_send = Instant::now();
            }
            None => {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn run_dump_mode(seconds: u32, file: String, device_filter: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
    let ring = Arc::new(FrameRing::new(48000 * RING_SECONDS.max(4)));
    let error_flag = Arc::new(AtomicBool::new(false));
    let handle = build_loopback_stream_retrying(ring.clone(), device_filter.as_deref(), error_flag);
    let _stream = handle.stream;
    let fmt = handle.fmt;

    eprintln!("dump mode: capturing {seconds}s to '{file}' ...");
    let total_frames_target = fmt.sample_rate as usize * seconds as usize;
    let mut captured: Vec<i16> = Vec::with_capacity(total_frames_target * 2 + 4096);

    let start = std::time::Instant::now();
    let deadline = Duration::from_secs(seconds as u64);
    let mut chunk = vec![0i16; 4800]; // 2400 frames per drain

    while start.elapsed() < deadline {
        let got = ring.pop(&mut chunk);
        if got > 0 {
            captured.extend_from_slice(&chunk[..got * 2]);
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    // Final drain to catch any remaining buffered audio.
    loop {
        let got = ring.pop(&mut chunk);
        if got == 0 {
            break;
        }
        captured.extend_from_slice(&chunk[..got * 2]);
    }

    drop(_stream);

    let mut bytes = Vec::with_capacity(captured.len() * 2);
    for s in &captured {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(&file, &bytes)?;

    let frames = captured.len() / 2;
    eprintln!(
        "dump complete: {} frames ({} bytes) written to '{file}' (mix format was {} Hz / {} ch, \
         producer_pushed_frames={}, ring_drops_frames={})",
        frames,
        bytes.len(),
        fmt.sample_rate,
        fmt.channels,
        ring.produced_frames(),
        ring.dropped_frames(),
    );
    Ok(())
}

fn run_stream_mode(
    adb: String,
    port: u16,
    quiet: bool,
    device_filter: Option<String>,
    route: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // M1 item 2: bounded ring (150 ms), drop-oldest on overflow (unchanged
    // semantics in ring.rs) so backlog can never silently accumulate.
    let ring = Arc::new(FrameRing::new(RING_CAPACITY_FRAMES));

    if route {
        route::install_ctrl_handler();
    }
    // Belt-and-braces restore: covers every early `?` return out of this
    // function (normal Rust unwinding runs this destructor). main()'s fatal
    // path additionally calls route::restore_route() explicitly, because
    // std::process::exit() there would otherwise skip this Drop entirely.
    let _route_guard = if route { Some(route::RouteGuard) } else { None };

    let error_flag = Arc::new(AtomicBool::new(false));
    let handle = build_loopback_stream_retrying(ring.clone(), device_filter.as_deref(), error_flag.clone());
    let mut stream = handle.stream;
    let fmt = handle.fmt;

    if route {
        if let Err(e) = route::apply_route(&handle.device_name) {
            eprintln!("{e}");
        }
    }

    let packets_sent = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    let net_ring = ring.clone();
    let net_packets_sent = packets_sent.clone();
    let net_stop = stop.clone();
    let net_adb = adb.clone();
    // Owned for the process lifetime; M0 has no graceful-shutdown join point
    // (see note below), so the handle itself is intentionally unused after spawn.
    let _handle = std::thread::spawn(move || {
        network_thread(net_ring, net_adb, port, fmt, quiet, net_packets_sent, net_stop);
    });

    if !quiet {
        eprintln!("pcbridge running. Ctrl+C to stop.");
    }

    // `stop`/`handle` are reserved for a future graceful-shutdown path;
    // process termination is sufficient for M0. This loop now does double
    // duty: periodic stats logging (every 5s, unchanged cadence) AND, at a
    // finer 250ms cadence, checking `error_flag` so a runtime capture-stream
    // error (device unplugged, etc. - resilience item 3) gets torn down and
    // rebuilt via the same retry loop used at startup, instead of the
    // capture side going silently dead for the rest of the process lifetime.
    let mut last_packets = 0u64;
    let mut last_stats = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(250));

        if error_flag.swap(false, Ordering::Relaxed) {
            eprintln!("capture stream error detected; tearing down and rebuilding");
            drop(stream);
            let new_handle =
                build_loopback_stream_retrying(ring.clone(), device_filter.as_deref(), error_flag.clone());
            if new_handle.fmt.sample_rate != fmt.sample_rate || new_handle.fmt.channels != fmt.channels {
                eprintln!(
                    "warning: rebuilt capture format ({} Hz / {} ch) differs from the format \
                     already negotiated with the phone ({} Hz / {} ch); restart pcbridge to \
                     pick up the new format cleanly",
                    new_handle.fmt.sample_rate, new_handle.fmt.channels, fmt.sample_rate, fmt.channels
                );
            }
            stream = new_handle.stream;
            eprintln!("capture stream rebuilt on \"{}\"", new_handle.device_name);
        }

        if !quiet && last_stats.elapsed() >= Duration::from_secs(5) {
            last_stats = Instant::now();
            let total_packets = packets_sent.load(Ordering::Relaxed);
            let drops = ring.dropped_frames();
            // M1 item 8: current ring depth in ms - the PC-side half of the
            // standing-latency health number.
            let depth_ms = ring.depth_frames() as f64 * 1000.0 / fmt.sample_rate as f64;
            eprintln!(
                "stats: packets_sent={} (+{}) ring_drops_frames={} ring_depth_ms={:.1}",
                total_packets,
                total_packets - last_packets,
                drops,
                depth_ms
            );
            last_packets = total_packets;
        }
    }
}

fn main() {
    let args = parse_args();

    // Anti-starvation priority armor: bake in the manual "set pcbridge and
    // adb.exe to High priority" fix for game-focus scheduler starvation
    // (audible crackling) so it survives restarts. Applies in both stream
    // and dump modes.
    priority::raise_own_priority();

    let result = if let Some((secs, file)) = args.dump {
        run_dump_mode(secs, file, args.device)
    } else {
        run_stream_mode(args.adb, args.port, args.quiet, args.device, args.route)
    };

    if let Err(e) = result {
        eprintln!("fatal error: {e}");
        // std::process::exit() below skips Drop entirely, so RouteGuard
        // (a local inside run_stream_mode, already out of scope by the time
        // we get here) never runs for this path - restore explicitly.
        route::restore_route();
        std::process::exit(1);
    }
}
