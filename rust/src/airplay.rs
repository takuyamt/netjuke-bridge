use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes::cipher::{generic_array::GenericArray, BlockDecryptMut, KeyIvInit};
use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine;
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::{Oaep, Pkcs1v15Sign, RsaPrivateKey};
use sha1::Sha1;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::audio::{AudioEngine, PlayerState};
use crate::automation::{AutomationRunner, AutomationStartOptions};
use crate::config::{lock_or_recover, AppConfig, FRIENDLY_NAME};
use crate::nasne::Track;
use crate::remo::RemoClient;

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

/// Hardware address advertised in `<MAC>@<FriendlyName>._raop._tcp.local.` and `Apple-Response`.
const AIRPLAY_MAC: [u8; 6] = [0xA1, 0xB2, 0xC3, 0xD4, 0x55, 0x44];
const AIRPLAY_MAC_HEX: &str = "A1B2C3D45544";

#[derive(Debug, Clone)]
enum CodecConfig {
    Alac(Vec<u8>), // 24-byte big-endian ALAC magic cookie
    Lpcm,
}

#[derive(Debug, Clone)]
struct StreamCrypto {
    key: [u8; 16],
    iv: [u8; 16],
}

fn load_rsa_key_from_file(path: &Path) -> Result<RsaPrivateKey, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("read failed: {e}"))?;
    parse_rsa_pem_flexible(&raw)
}

fn parse_rsa_pem_flexible(pem: &str) -> Result<RsaPrivateKey, String> {
    if let Ok(k) = RsaPrivateKey::from_pkcs1_pem(pem) {
        return Ok(k);
    }
    if let Ok(k) = RsaPrivateKey::from_pkcs8_pem(pem) {
        return Ok(k);
    }
    // Fallback for non-64-column PEM files: extract base64 body between BEGIN/END lines and parse DER
    let b64: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    let der = decode_b64_flexible(&b64)?;
    RsaPrivateKey::from_pkcs1_der(&der)
        .or_else(|_| RsaPrivateKey::from_pkcs8_der(&der))
        .map_err(|e| format!("invalid RSA private key: {e}"))
}

const AIRPLAY_AUTO_BOOT_COOLDOWN: Duration = Duration::from_secs(15);
const AIRPLAY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const AIRPLAY_WATCHDOG_INTERVAL: Duration = Duration::from_secs(5);

pub struct AirPlayHandle {
    mdns: Arc<Mutex<Option<ServiceDaemon>>>,
}

impl AirPlayHandle {
    pub fn new() -> Self {
        Self {
            mdns: Arc::new(Mutex::new(None)),
        }
    }

    pub fn shutdown(&self) {
        if let Some(daemon) = lock_or_recover(&self.mdns).take() {
            match daemon.shutdown() {
                Ok(rx) => {
                    let _ = rx.recv_timeout(Duration::from_millis(500));
                    println!("[AirPlay] mDNS daemon shut down (goodbye sent)");
                }
                Err(err) => eprintln!("[AirPlay] mDNS shutdown warning: {err}"),
            }
        }
    }
}

struct ActivityTracker {
    started: Instant,
    last_ms: AtomicU64,
}

impl ActivityTracker {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            last_ms: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        let ms = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        self.last_ms.store(ms, Ordering::Relaxed);
    }

    fn idle_duration(&self) -> Duration {
        let now_ms = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let last_ms = self.last_ms.load(Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }
}

fn configure_rtsp_keepalive(stream: &TcpStream) {
    let sock_ref = socket2::SockRef::from(stream);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(5));
    if let Err(err) = sock_ref.set_tcp_keepalive(&keepalive) {
        eprintln!("[AirPlay] Failed to set TCP keepalive: {err}");
    }
}

type SessionCancelSlot = Arc<Mutex<Option<(u64, Arc<Notify>)>>>;

struct AirPlayCtx {
    cfg: Arc<AppConfig>,
    audio: Arc<AudioEngine>,
    remo: Arc<RemoClient>,
    automation: Arc<AutomationRunner>,
    last_auto_boot: Arc<Mutex<Option<Instant>>>,
    auto_off_seq: Arc<AtomicU64>,
    active_sessions: Arc<AtomicUsize>,
    next_session_id: Arc<AtomicU64>,
    current_session_cancel: SessionCancelSlot,
    rsa_key: Option<Arc<RsaPrivateKey>>,
}

pub fn spawn_airplay(
    cfg: Arc<AppConfig>,
    audio: Arc<AudioEngine>,
    remo: Arc<RemoClient>,
    automation: Arc<AutomationRunner>,
    handle: Arc<AirPlayHandle>,
) {
    if cfg.disable_airplay {
        println!("[AirPlay] Disabled via DISABLE_AIRPLAY");
        return;
    }

    let rsa_key: Option<Arc<RsaPrivateKey>> = if cfg.airplay_key_path.exists() {
        match load_rsa_key_from_file(&cfg.airplay_key_path) {
            Ok(k) => {
                println!(
                    "[AirPlay] Loaded RSA key from {}",
                    cfg.airplay_key_path.display()
                );
                Some(Arc::new(k))
            }
            Err(err) => {
                eprintln!(
                    "[AirPlay] Failed to load RSA key ({}): {err}",
                    cfg.airplay_key_path.display()
                );
                None
            }
        }
    } else {
        println!(
            "[AirPlay] {} not found; running in unencrypted mode (et=0). For iOS AirPlay 1 support, place airport.key in the project root or set AIRPLAY_KEY_PATH.",
            cfg.airplay_key_path.display()
        );
        None
    };

    tokio::spawn(async move {
        let bind_addr = SocketAddr::from(([0, 0, 0, 0], cfg.airplay_port));
        let listener = match TcpListener::bind(bind_addr).await {
            Ok(l) => l,
            Err(err) => {
                eprintln!("[AirPlay] Failed to bind RTSP on {bind_addr}: {err}");
                return;
            }
        };

        // Store ServiceDaemon in AirPlayHandle so mDNS stays registered and sends goodbye on shutdown
        match register_raop_mdns(cfg.local_ip, cfg.airplay_port, rsa_key.is_some()) {
            Ok(d) => {
                *lock_or_recover(&handle.mdns) = Some(d);
            }
            Err(err) => {
                eprintln!("[AirPlay] mDNS registration failed: {err}");
            }
        }

        println!(
            "[AirPlay] RAOP receiver listening on {}:{} (rsa={}, sync_volume={}, gain_db=+{:.1}dB)",
            cfg.local_ip,
            cfg.airplay_port,
            rsa_key.is_some(),
            cfg.airplay_sync_volume,
            cfg.airplay_gain_db
        );

        let ctx = Arc::new(AirPlayCtx {
            cfg: Arc::clone(&cfg),
            audio: Arc::clone(&audio),
            remo: Arc::clone(&remo),
            automation: Arc::clone(&automation),
            last_auto_boot: Arc::new(Mutex::new(None)),
            auto_off_seq: Arc::new(AtomicU64::new(0)),
            active_sessions: Arc::new(AtomicUsize::new(0)),
            next_session_id: Arc::new(AtomicU64::new(0)),
            current_session_cancel: Arc::new(Mutex::new(None)),
            rsa_key,
        });

        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    println!("[AirPlay] RTSP client connected: {peer}");
                    let ctx_c = Arc::clone(&ctx);
                    tokio::spawn(async move {
                        if let Err(err) = handle_rtsp_client(stream, peer, ctx_c).await {
                            eprintln!("[AirPlay] RTSP session ({peer}) ended: {err}");
                        }
                    });
                }
                Err(err) => {
                    eprintln!("[AirPlay] Accept error: {err}");
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    });
}

fn register_raop_mdns(
    local_ip: Ipv4Addr,
    port: u16,
    has_rsa_key: bool,
) -> Result<ServiceDaemon, String> {
    let mdns = ServiceDaemon::new().map_err(|e| e.to_string())?;
    // Restrict mDNS to the configured local IPv4 interface so unrelated/virtual NICs
    // and IPv6 interfaces do not bind UDP 5353 unnecessarily.
    if let Err(err) = mdns.disable_interface(IfKind::All) {
        eprintln!("[AirPlay] mDNS disable_interface(All) warning: {err}");
    } else if let Err(err) = mdns.enable_interface(IpAddr::V4(local_ip)) {
        eprintln!("[AirPlay] mDNS enable_interface({local_ip}) failed ({err}); falling back to IPv4");
        let _ = mdns.enable_interface(IfKind::IPv4);
    }
    let instance_name = format!("{AIRPLAY_MAC_HEX}@{FRIENDLY_NAME}");
    let host_name = "netjuke-bridge.local.";
    let et = if has_rsa_key { "0,1" } else { "0" };
    let properties = [
        ("txtvers", "1"),
        ("ch", "2"),
        ("cn", "0,1"),
        ("da", "true"),
        ("et", et),
        ("md", "0,1,2"),
        ("pw", "false"),
        ("sm", "false"),
        ("sr", "44100"),
        ("ss", "16"),
        ("sv", "false"),
        ("tp", "UDP"),
        ("vn", "3"),
        ("vs", "130.14"),
        ("am", "Airport4,107"),
        ("sf", "0x4"),
    ];
    let info = ServiceInfo::new(
        "_raop._tcp.local.",
        &instance_name,
        host_name,
        IpAddr::V4(local_ip),
        port,
        &properties[..],
    )
    .map_err(|e| e.to_string())?;
    mdns.register(info).map_err(|e| e.to_string())?;
    println!("[AirPlay] mDNS advertised: {instance_name}._raop._tcp.local. ({local_ip}:{port})");
    Ok(mdns)
}

struct ActiveSession {
    codec: CodecConfig,
    crypto: Option<StreamCrypto>,
    live_gen: Arc<AtomicU64>,
    flush_notify: Arc<Notify>,
    flush_seq: Arc<Mutex<Option<u16>>>,
    established: bool,
    saved_volume_pct: Option<f64>,
    tasks: Vec<JoinHandle<()>>,
}

impl ActiveSession {
    fn new() -> Self {
        Self {
            codec: CodecConfig::Lpcm,
            crypto: None,
            live_gen: Arc::new(AtomicU64::new(0)),
            flush_notify: Arc::new(Notify::new()),
            flush_seq: Arc::new(Mutex::new(None)),
            established: false,
            saved_volume_pct: None,
            tasks: Vec::new(),
        }
    }

    fn stop_tasks_and_audio(&mut self, audio: &AudioEngine) {
        self.established = false;
        for h in self.tasks.drain(..) {
            h.abort();
        }
        let gen = self.live_gen.swap(0, Ordering::SeqCst);
        let stopped_active = gen != 0 && audio.stop_live_source(gen);
        if let Some(prev_vol) = self.saved_volume_pct.take() {
            if stopped_active || (gen == 0 && audio.snapshot().state == PlayerState::Stopped) {
                audio.set_volume(prev_vol);
            }
        }
    }
}

async fn handle_rtsp_client(
    stream: TcpStream,
    peer: SocketAddr,
    ctx: Arc<AirPlayCtx>,
) -> Result<(), String> {
    let AirPlayCtx {
        cfg,
        audio,
        remo,
        automation,
        last_auto_boot,
        auto_off_seq,
        active_sessions,
        next_session_id,
        current_session_cancel,
        rsa_key,
    } = ctx.as_ref();
    configure_rtsp_keepalive(&stream);
    let local_ip = stream
        .local_addr()
        .map(|a| a.ip())
        .unwrap_or(IpAddr::V4(cfg.local_ip));
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut session = ActiveSession::new();
    let mut had_session = false;
    let session_id = next_session_id.fetch_add(1, Ordering::SeqCst) + 1;
    let session_cancel = Arc::new(Notify::new());
    let activity = Arc::new(ActivityTracker::new());
    let mut watchdog = tokio::time::interval(AIRPLAY_WATCHDOG_INTERVAL);
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut request_line = String::new();

    let result = loop {
        let n = tokio::select! {
            _ = session_cancel.notified() => {
                println!("[AirPlay] RTSP session ({peer}) preempted by a newer client");
                break Ok(());
            }
            _ = watchdog.tick() => {
                if activity.idle_duration() >= AIRPLAY_IDLE_TIMEOUT {
                    break Err(format!(
                        "session timed out after {}s without RTSP/RTP/Timing activity",
                        AIRPLAY_IDLE_TIMEOUT.as_secs()
                    ));
                }
                continue;
            }
            res = reader.read_line(&mut request_line) => {
                match res {
                    Ok(n) => n,
                    Err(e) => break Err(format!("read error: {e}")),
                }
            }
        };
        if n == 0 {
            break Ok(());
        }
        activity.touch();
        let req_trimmed = request_line.trim().to_string();
        request_line.clear();
        if req_trimmed.is_empty() {
            continue;
        }
        let method = req_trimmed
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();

        let mut headers: HashMap<String, String> = HashMap::new();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    let t = line.trim_end_matches(['\r', '\n']);
                    if t.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = t.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                Err(_) => break,
            }
        }

        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
            .min(2 * 1024 * 1024);
        let mut body = vec![0u8; content_len];
        if content_len > 0 {
            if let Err(e) = reader.read_exact(&mut body).await {
                break Err(format!("body read error: {e}"));
            }
        }

        let cseq = headers.get("cseq").cloned().unwrap_or_else(|| "1".to_string());
        println!("[AirPlay] RTSP {method} (CSeq={cseq}) from {peer}");
        let mut extra_headers: Vec<(String, String)> = Vec::new();

        if let (Some(challenge), Some(ref key)) = (headers.get("apple-challenge"), &rsa_key) {
            match build_apple_response(challenge, local_ip, &AIRPLAY_MAC, key) {
                Ok(resp) => extra_headers.push(("Apple-Response".to_string(), resp)),
                Err(err) => eprintln!("[AirPlay] Apple-Challenge sign error: {err}"),
            }
        }

        let mut status_line = "RTSP/1.0 200 OK";
        let mut resp_body: Option<String> = None;
        let mut close_after = false;
        let had_established_before = session.established;

        match method.as_str() {
            "OPTIONS" => {
                extra_headers.push((
                    "Public".to_string(),
                    "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER".to_string(),
                ));
                extra_headers.push((
                    "Audio-Jack-Status".to_string(),
                    "connected; type=analog".to_string(),
                ));
            }
            "ANNOUNCE" => {
                let sdp = String::from_utf8_lossy(&body);
                match parse_announce_sdp(&sdp, rsa_key.as_deref()) {
                    Ok((codec, crypto)) => {
                        println!(
                            "[AirPlay] ANNOUNCE from {peer}: codec={}, encrypted={}",
                            match codec {
                                CodecConfig::Alac(_) => "ALAC",
                                CodecConfig::Lpcm => "LPCM",
                            },
                            crypto.is_some()
                        );
                        session.codec = codec;
                        session.crypto = crypto;
                    }
                    Err(err) => {
                        eprintln!("[AirPlay] ANNOUNCE parse error: {err}");
                        status_line = "RTSP/1.0 400 Bad Request";
                    }
                }
            }
            "SETUP" => {
                let req_transport = headers.get("transport").cloned().unwrap_or_default();
                println!("[AirPlay] SETUP Transport from {peer}: {req_transport}");
                let has_interleaved = req_transport.contains("interleaved=0-1");
                let client_timing_port = parse_transport_port(&req_transport, "timing_port");
                let client_control_port = parse_transport_port(&req_transport, "control_port");

                session.stop_tasks_and_audio(audio);
                let audio_sock = match UdpSocket::bind("0.0.0.0:0").await {
                    Ok(s) => s,
                    Err(e) => break Err(format!("UDP audio bind failed: {e}")),
                };
                let control_sock = match UdpSocket::bind("0.0.0.0:0").await {
                    Ok(s) => s,
                    Err(e) => break Err(format!("UDP control bind failed: {e}")),
                };
                let timing_sock = match UdpSocket::bind("0.0.0.0:0").await {
                    Ok(s) => s,
                    Err(e) => break Err(format!("UDP timing bind failed: {e}")),
                };

                let audio_port = audio_sock.local_addr().map(|a| a.port()).unwrap_or(0);
                let control_port = control_sock.local_addr().map(|a| a.port()).unwrap_or(0);
                let timing_port = timing_sock.local_addr().map(|a| a.port()).unwrap_or(0);

                let timing_peer = client_timing_port.map(|p| SocketAddr::new(peer.ip(), p));
                let control_peer = client_control_port.map(|p| SocketAddr::new(peer.ip(), p));
                // Spawn periodic timing poller/responder (NTP-style AirPlay clock sync)
                session.tasks.push(tokio::spawn(run_timing_loop(
                    timing_sock,
                    timing_peer,
                    Arc::clone(&activity),
                )));
                // Spawn RTP audio + control (0x55 resend request / 0x56 retransmitted audio) receiver
                session.tasks.push(tokio::spawn(run_rtp_audio_loop(
                    audio_sock,
                    control_sock,
                    control_peer,
                    session.codec.clone(),
                    session.crypto.clone(),
                    cfg.airplay_gain_db,
                    Arc::clone(audio),
                    Arc::clone(&session.live_gen),
                    Arc::clone(&session.flush_notify),
                    Arc::clone(&session.flush_seq),
                    Arc::clone(&activity),
                )));

                let interleaved_part = if has_interleaved {
                    "interleaved=0-1;"
                } else {
                    ""
                };
                extra_headers.push((
                    "Transport".to_string(),
                    format!(
                        "RTP/AVP/UDP;unicast;{interleaved_part}mode=record;server_port={audio_port};control_port={control_port};timing_port={timing_port}"
                    ),
                ));
                extra_headers.push((
                    "Audio-Jack-Status".to_string(),
                    "connected; type=analog".to_string(),
                ));
                session.established = true;
                if !had_session {
                    had_session = true;
                    active_sessions.fetch_add(1, Ordering::SeqCst);
                    let prev = lock_or_recover(current_session_cancel)
                        .replace((session_id, Arc::clone(&session_cancel)));
                    if let Some((prev_id, prev_cancel)) = prev {
                        if prev_id != session_id {
                            prev_cancel.notify_one();
                        }
                    }
                }
                // Cancel any pending disconnect auto power-off when a new AirPlay session sets up.
                auto_off_seq.fetch_add(1, Ordering::SeqCst);
                maybe_trigger_airplay_auto_boot(audio, remo, automation, last_auto_boot);
                println!(
                    "[AirPlay] SETUP complete: audio={audio_port}, control={control_port}, timing={timing_port}"
                );
            }
            "RECORD" => {
                let track = Track {
                    id: "airplay:live".to_string(),
                    nasne_ip: "AirPlay".to_string(),
                    title: "AirPlay 受信中".to_string(),
                    artist: "AirPlay".to_string(),
                    album: String::new(),
                    track_number: None,
                    duration: "LIVE".to_string(),
                    format: "AIRPLAY".to_string(),
                    url: "live:airplay".to_string(),
                };
                let gen = audio.start_live_source(track);
                session.live_gen.store(gen, Ordering::SeqCst);
                if !had_session {
                    had_session = true;
                    active_sessions.fetch_add(1, Ordering::SeqCst);
                    let prev = lock_or_recover(current_session_cancel)
                        .replace((session_id, Arc::clone(&session_cancel)));
                    if let Some((prev_id, prev_cancel)) = prev {
                        if prev_id != session_id {
                            prev_cancel.notify_one();
                        }
                    }
                }
                auto_off_seq.fetch_add(1, Ordering::SeqCst);
                maybe_trigger_airplay_auto_boot(audio, remo, automation, last_auto_boot);
                extra_headers.push(("Audio-Latency".to_string(), "11025".to_string()));
            }
            "FLUSH" => {
                let next_seq = headers
                    .get("rtp-info")
                    .and_then(|v| parse_rtp_info_seq(v));
                *lock_or_recover(&session.flush_seq) = next_seq;
                let gen = session.live_gen.load(Ordering::SeqCst);
                if gen != 0 {
                    audio.flush_live_pcm(gen);
                }
                session.flush_notify.notify_one();
            }
            "SET_PARAMETER" => {
                let ct = headers
                    .get("content-type")
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                if ct.starts_with("text/parameters") {
                    let text = String::from_utf8_lossy(&body);
                    if cfg.airplay_sync_volume {
                        if let Some(vol_db) = parse_airplay_volume_db(&text) {
                            if session.saved_volume_pct.is_none() {
                                session.saved_volume_pct =
                                    Some(f64::from(audio.snapshot().volume_pct));
                            }
                            let pct = airplay_db_to_volume_pct(vol_db);
                            println!("[AirPlay] Volume: {vol_db:.1} dB -> {pct:.0}%");
                            audio.set_volume(pct);
                        }
                    }
                } else if ct.starts_with("application/x-dmap-tagged") {
                    let gen = session.live_gen.load(Ordering::SeqCst);
                    if gen != 0 {
                        let meta = parse_dmap_metadata(&body);
                        if meta.title.is_some() || meta.artist.is_some() || meta.album.is_some() {
                            audio.update_live_track_meta(gen, meta.title, meta.artist, meta.album);
                        }
                    }
                }
            }
            "GET_PARAMETER" => {
                let req_body = String::from_utf8_lossy(&body);
                if req_body.lines().any(|l| l.trim().eq_ignore_ascii_case("volume")) {
                    let cur_pct = f64::from(audio.snapshot().volume_pct);
                    let vol_db = volume_pct_to_airplay_db(cur_pct);
                    let payload = format!("volume: {vol_db:.6}\r\n");
                    extra_headers.push(("Content-Type".to_string(), "text/parameters".to_string()));
                    extra_headers.push(("Content-Length".to_string(), payload.len().to_string()));
                    resp_body = Some(payload);
                }
            }
            "PAUSE" => {}
            "TEARDOWN" => {
                session.stop_tasks_and_audio(audio);
                extra_headers.push(("Connection".to_string(), "close".to_string()));
                close_after = true;
            }
            other => {
                println!("[AirPlay] Unhandled RTSP method: {other}");
            }
        }

        if session.established || (method == "TEARDOWN" && had_established_before) {
            extra_headers.push(("Session".to_string(), "1".to_string()));
        }

        let mut resp = format!("{status_line}\r\nCSeq: {cseq}\r\nServer: AirTunes/130.14\r\n");
        for (k, v) in extra_headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        if let Some(ref b) = resp_body {
            resp.push_str(b);
        }
        if let Err(e) = write_half.write_all(resp.as_bytes()).await {
            break Err(format!("write error: {e}"));
        }
        if close_after {
            let _ = write_half.shutdown().await;
            break Ok(());
        }
    };

    session.stop_tasks_and_audio(audio);
    if had_session {
        {
            let mut cur = lock_or_recover(current_session_cancel);
            if cur.as_ref().is_some_and(|(id, _)| *id == session_id) {
                *cur = None;
            }
        }
        let remaining = active_sessions
            .fetch_sub(1, Ordering::SeqCst)
            .saturating_sub(1);
        if remaining == 0 {
            schedule_airplay_auto_off(audio, remo, automation, auto_off_seq, active_sessions);
        }
    }
    println!("[AirPlay] RTSP client disconnected: {peer}");
    result
}

fn schedule_airplay_auto_off(
    audio: &Arc<AudioEngine>,
    remo: &Arc<RemoClient>,
    automation: &Arc<AutomationRunner>,
    auto_off_seq: &Arc<AtomicU64>,
    active_sessions: &Arc<AtomicUsize>,
) {
    let delay_sec = remo.get_airplay_auto_off_delay_sec();
    if delay_sec == 0 {
        return;
    }
    let my_seq = auto_off_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let audio = Arc::clone(audio);
    let remo = Arc::clone(remo);
    let automation = Arc::clone(automation);
    let seq = Arc::clone(auto_off_seq);
    let active_sessions = Arc::clone(active_sessions);

    println!("[AirPlay] Auto power-off scheduled in {delay_sec}s (seq={my_seq})");
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(delay_sec)).await;
        if seq.load(Ordering::SeqCst) != my_seq || active_sessions.load(Ordering::SeqCst) > 0 {
            println!("[AirPlay] Auto power-off cancelled (reconnected, seq={my_seq})");
            return;
        }
        if remo.get_airplay_auto_off_delay_sec() == 0 {
            return;
        }
        if automation.get_status().state == "running" {
            let _ = automation.cancel();
            return;
        }
        // Only send toggle `power` when NAS-D55HD is actually connected and nothing else is playing.
        if !audio.is_connected() || audio.snapshot().state != PlayerState::Stopped {
            println!("[AirPlay] Auto power-off skipped (connected={}, state={})", audio.is_connected(), audio.snapshot().state.as_str());
            return;
        }
        audio.stop();
        remo.warmup_local().await;
        if seq.load(Ordering::SeqCst) != my_seq
            || active_sessions.load(Ordering::SeqCst) > 0
            || remo.get_airplay_auto_off_delay_sec() == 0
            || automation.get_status().state == "running"
            || !audio.is_connected()
            || audio.snapshot().state != PlayerState::Stopped
        {
            return;
        }
        match remo.send_key("power").await {
            Ok(_) => println!("[AirPlay] Auto power-off sent (seq={my_seq})"),
            Err(err) => eprintln!("[AirPlay] Auto power-off failed: {err}"),
        }
    });
}

fn maybe_trigger_airplay_auto_boot(
    audio: &AudioEngine,
    remo: &RemoClient,
    automation: &Arc<AutomationRunner>,
    last_auto_boot: &Mutex<Option<Instant>>,
) {
    let mode = remo.get_airplay_auto_boot();
    if mode == "off" || audio.is_connected() {
        return;
    }
    if automation.get_status().state == "running" {
        return;
    }
    {
        let mut last = lock_or_recover(last_auto_boot);
        if let Some(prev) = *last {
            if prev.elapsed() < AIRPLAY_AUTO_BOOT_COOLDOWN {
                println!(
                    "[AirPlay] Auto-boot skipped (cooldown {}s remaining)",
                    AIRPLAY_AUTO_BOOT_COOLDOWN
                        .saturating_sub(prev.elapsed())
                        .as_secs()
                );
                return;
            }
        }
        *last = Some(Instant::now());
    }
    let skip_power_on = mode == "dlna_only";
    println!("[AirPlay] Auto-boot triggered (mode={mode}, skip_power_on={skip_power_on})");
    let res = automation.start(AutomationStartOptions {
        skip_power_on,
        ..Default::default()
    });
    if res.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        let err = res
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        eprintln!("[AirPlay] Auto-boot failed to start: {err}");
    }
}

fn parse_transport_port(transport: &str, key: &str) -> Option<u16> {
    let prefix = format!("{key}=");
    for part in transport.split(';') {
        let t = part.trim();
        if let Some(val) = t.strip_prefix(&prefix) {
            if let Ok(p) = val.trim().parse::<u16>() {
                if p > 0 {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn parse_rtp_info_seq(rtp_info: &str) -> Option<u16> {
    for part in rtp_info.split(';') {
        let t = part.trim();
        if let Some(val) = t.strip_prefix("seq=") {
            if let Ok(seq) = val.trim().parse::<u16>() {
                return Some(seq);
            }
        }
    }
    None
}

fn build_resend_request(first_seq: u16, count: u16) -> [u8; 8] {
    let mut pkt = [0u8; 8];
    pkt[0] = 0x80;
    pkt[1] = 0xD5; // 0x80 | 0x55 RAOP resend request
    pkt[2] = 0x00;
    pkt[3] = 0x01;
    pkt[4..6].copy_from_slice(&first_seq.to_be_bytes());
    pkt[6..8].copy_from_slice(&count.to_be_bytes());
    pkt
}

async fn send_timing_request(sock: &UdpSocket, dest: SocketAddr) {
    let now_ntp = current_ntp_timestamp();
    let mut req = [0u8; 32];
    req[0] = 0x80;
    req[1] = 0xD2; // 0x80 | 0x52 timing request
    req[2] = 0x00;
    req[3] = 0x07;
    req[24..32].copy_from_slice(&now_ntp.to_be_bytes());
    let _ = sock.send_to(&req, dest).await;
}

async fn run_timing_loop(
    sock: UdpSocket,
    client_timing: Option<SocketAddr>,
    activity: Arc<ActivityTracker>,
) {
    let mut poll_interval = tokio::time::interval(Duration::from_secs(3));
    poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut logged_first = false;
    let mut buf = [0u8; 64];

    loop {
        tokio::select! {
            _ = poll_interval.tick(), if client_timing.is_some() => {
                if let Some(dest) = client_timing {
                    send_timing_request(&sock, dest).await;
                }
            }
            res = sock.recv_from(&mut buf) => {
                let Ok((len, peer)) = res else {
                    continue;
                };
                activity.touch();
                if !logged_first {
                    logged_first = true;
                    println!(
                        "[AirPlay] Timing UDP packet received from {peer} ({len}B, pt=0x{:02x})",
                        if len > 1 { buf[1] & 0x7F } else { 0 }
                    );
                }
                // AirPlay timing request: 32 bytes, payload type 0x52 (0x80 0xD2 ...)
                if len >= 32 && (buf[1] & 0x7F) == 0x52 {
                    let now_ntp = current_ntp_timestamp();
                    let mut resp = [0u8; 32];
                    resp[0] = 0x80;
                    resp[1] = 0xD3; // 0x80 | 0x53 timing response
                    resp[2] = 0x00;
                    resp[3] = 0x07;
                    // Reference timestamp <- client's transmit timestamp (bytes 24..32)
                    resp[8..16].copy_from_slice(&buf[24..32]);
                    // Receive timestamp & Transmit timestamp <- now
                    resp[16..24].copy_from_slice(&now_ntp.to_be_bytes());
                    resp[24..32].copy_from_slice(&now_ntp.to_be_bytes());
                    let _ = sock.send_to(&resp, peer).await;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_rtp_audio_loop(
    audio_sock: UdpSocket,
    control_sock: UdpSocket,
    client_control: Option<SocketAddr>,
    codec: CodecConfig,
    crypto: Option<StreamCrypto>,
    gain_db: f64,
    audio: Arc<AudioEngine>,
    live_gen: Arc<AtomicU64>,
    flush_notify: Arc<Notify>,
    flush_seq: Arc<Mutex<Option<u16>>>,
    activity: Arc<ActivityTracker>,
) {
    let mut alac_decoder = match &codec {
        CodecConfig::Alac(cookie) => match alac::AlacConfig::from_cookie(cookie) {
            Ok(info) => Some(alac::Decoder::new(info)),
            Err(err) => {
                eprintln!("[AirPlay] Failed to initialize ALAC decoder: {err:?}");
                return;
            }
        },
        CodecConfig::Lpcm => None,
    };

    const JITTER_PACKETS: usize = 6; // ~48ms reorder window (352 samples/pkt @ 44.1kHz ≈ 8ms/pkt)
    const MAX_RESEND_COUNT: u16 = 16;
    let mut reorder: BTreeMap<u16, Vec<u8>> = BTreeMap::new();
    let mut expected_seq: Option<u16> = None;
    let mut last_resend_seq: Option<u16> = None;
    let mut audio_buf = [0u8; 8192];
    let mut ctrl_buf = [0u8; 8192];
    let mut alac_out = vec![0i16; 4096 * 2];
    let mut pcm_out: Vec<u8> = Vec::with_capacity(4096);
    let gain_linear = if gain_db > 0.01 {
        10.0_f64.powf(gain_db / 20.0)
    } else {
        1.0
    };

    loop {
        let packet_opt: Option<(u16, Vec<u8>)> = tokio::select! {
            _ = flush_notify.notified() => {
                reorder.clear();
                expected_seq = lock_or_recover(&flush_seq).take();
                last_resend_seq = None;
                continue;
            }
            res = audio_sock.recv_from(&mut audio_buf) => {
                res.ok().and_then(|(len, _)| extract_rtp_audio(&audio_buf[..len]))
            }
            res = control_sock.recv_from(&mut ctrl_buf) => {
                // Sync (pt == 0x54) and retransmitted audio (pt == 0x56) arrive on control_sock
                res.ok().and_then(|(len, _)| {
                    activity.touch();
                    extract_rtp_audio(&ctrl_buf[..len])
                })
            }
        };

        let Some((seq, mut payload)) = packet_opt else {
            continue;
        };
        activity.touch();

        let gen = live_gen.load(Ordering::SeqCst);
        if gen == 0 {
            continue;
        }

        if let Some(ref c) = crypto {
            decrypt_raop_payload(&c.key, &c.iv, &mut payload);
        }

        if let Some(exp) = expected_seq {
            if !should_accept_rtp_seq(seq, exp, &reorder) {
                continue;
            }
            // Request retransmission if a gap is detected on the wire
            let gap = seq.wrapping_sub(exp);
            if gap > 0 && gap <= MAX_RESEND_COUNT && last_resend_seq != Some(exp) {
                if let Some(dest) = client_control {
                    let req = build_resend_request(exp, gap);
                    let _ = control_sock.send_to(&req, dest).await;
                    last_resend_seq = Some(exp);
                }
            }
        } else {
            expected_seq = Some(seq);
        }
        reorder.insert(seq, payload);

        // Drain in-order packets once reorder buffer has enough depth (or next expected is ready)
        while let Some(exp) = expected_seq {
            if let Some(pkt) = reorder.remove(&exp) {
                pcm_out.clear();
                decode_audio_packet(
                    &pkt,
                    &mut alac_decoder,
                    &mut alac_out,
                    gain_linear,
                    &mut pcm_out,
                );
                if !pcm_out.is_empty() && !audio.push_live_pcm(gen, &pcm_out) {
                    // Superseded by another source (nasne/YouTube) or stopped
                    live_gen
                        .compare_exchange(gen, 0, Ordering::SeqCst, Ordering::SeqCst)
                        .ok();
                    reorder.clear();
                    expected_seq = None;
                    last_resend_seq = None;
                    break;
                }
                expected_seq = Some(exp.wrapping_add(1));
                if last_resend_seq == Some(exp) {
                    last_resend_seq = None;
                }
            } else if reorder.len() >= JITTER_PACKETS {
                // Missing packet exceeded jitter window -> advance to earliest future buffered seq
                let next_avail = find_earliest_seq(&reorder, exp);
                reorder.retain(|&k, _| k.wrapping_sub(next_avail) < 0x8000);
                expected_seq = Some(next_avail);
                last_resend_seq = None;
            } else {
                break;
            }
        }
    }
}

fn extract_rtp_audio(buf: &[u8]) -> Option<(u16, Vec<u8>)> {
    if buf.len() <= 12 {
        return None;
    }
    let pt = buf[1] & 0x7F;
    // 0x60 = realtime audio, 0x56 = retransmitted audio (has extra 4-byte header)
    if pt == 0x60 {
        let seq = u16::from_be_bytes([buf[2], buf[3]]);
        Some((seq, buf[12..].to_vec()))
    } else if pt == 0x56 && buf.len() > 16 {
        let seq = u16::from_be_bytes([buf[6], buf[7]]);
        Some((seq, buf[16..].to_vec()))
    } else {
        None
    }
}

fn should_accept_rtp_seq(seq: u16, expected: u16, reorder: &BTreeMap<u16, Vec<u8>>) -> bool {
    let delta = seq.wrapping_sub(expected);
    if delta >= 0x8000 {
        return false; // Late / past packet
    }
    if reorder.contains_key(&seq) {
        return false; // Duplicate packet
    }
    true
}

fn find_earliest_seq(map: &BTreeMap<u16, Vec<u8>>, base: u16) -> u16 {
    map.keys()
        .copied()
        .filter(|&k| k.wrapping_sub(base) < 0x8000)
        .min_by_key(|&k| k.wrapping_sub(base))
        .unwrap_or(base)
}

/// Apply optional makeup gain with a smooth C1 soft-knee limiter above -1.4 dBFS
/// so quiet AirPlay streams match loudnorm (-16 LUFS) loudness without hard-clipping peaks.
#[inline]
fn apply_soft_gain_i16(sample: i16, gain_linear: f64) -> i16 {
    if (gain_linear - 1.0).abs() < 1e-6 {
        return sample;
    }
    const THRESHOLD: f64 = 0.85;
    const HEADROOM: f64 = 1.0 - THRESHOLD;
    let x = (sample as f64 / 32768.0) * gain_linear;
    let ax = x.abs();
    let y = if ax <= THRESHOLD {
        x
    } else {
        x.signum() * (THRESHOLD + HEADROOM * ((ax - THRESHOLD) / HEADROOM).tanh())
    };
    (y * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

fn decode_audio_packet(
    payload: &[u8],
    alac_decoder: &mut Option<alac::Decoder>,
    alac_out: &mut [i16],
    gain_linear: f64,
    pcm_s16be_out: &mut Vec<u8>,
) {
    if let Some(dec) = alac_decoder.as_mut() {
        match dec.decode_packet(payload, alac_out) {
            Ok(decoded) => {
                pcm_s16be_out.reserve(decoded.len() * 2);
                for &s in decoded {
                    let out = apply_soft_gain_i16(s, gain_linear);
                    pcm_s16be_out.extend_from_slice(&out.to_be_bytes());
                }
            }
            Err(err) => {
                eprintln!("[AirPlay] ALAC decode error: {err:?}");
            }
        }
    } else if (gain_linear - 1.0).abs() < 1e-6 {
        // L16 RTP payload is already big-endian s16be
        pcm_s16be_out.extend_from_slice(payload);
    } else {
        pcm_s16be_out.reserve(payload.len());
        for chunk in payload.as_chunks::<2>().0 {
            let s = i16::from_be_bytes([chunk[0], chunk[1]]);
            let out = apply_soft_gain_i16(s, gain_linear);
            pcm_s16be_out.extend_from_slice(&out.to_be_bytes());
        }
    }
}

/// Decrypt an AirPlay 1 RTP audio payload in-place with AES-128-CBC.
/// Per RAOP spec, only full 16-byte blocks are decrypted; trailing `< 16` bytes remain plaintext.
fn decrypt_raop_payload(key: &[u8; 16], iv: &[u8; 16], payload: &mut [u8]) {
    let full_blocks = payload.len() / 16;
    if full_blocks == 0 {
        return;
    }
    let mut dec = Aes128CbcDec::new(key.into(), iv.into());
    for i in 0..full_blocks {
        let block = GenericArray::from_mut_slice(&mut payload[i * 16..(i + 1) * 16]);
        dec.decrypt_block_mut(block);
    }
}

fn decode_b64_flexible(raw: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '=')
        .collect();
    STANDARD_NO_PAD
        .decode(cleaned)
        .map_err(|e| format!("base64 decode error: {e}"))
}

fn build_apple_response(
    challenge_b64: &str,
    local_ip: IpAddr,
    mac: &[u8; 6],
    rsa_key: &RsaPrivateKey,
) -> Result<String, String> {
    let mut buf = decode_b64_flexible(challenge_b64)?;
    match local_ip {
        IpAddr::V4(v4) => buf.extend_from_slice(&v4.octets()),
        IpAddr::V6(v6) => buf.extend_from_slice(&v6.octets()),
    }
    buf.extend_from_slice(mac);
    if buf.len() < 32 {
        buf.resize(32, 0);
    }
    let sig = rsa_key
        .sign(Pkcs1v15Sign::new_unprefixed(), &buf)
        .map_err(|e| format!("RSA sign failed: {e}"))?;
    Ok(STANDARD_NO_PAD.encode(sig))
}

fn parse_announce_sdp(
    sdp: &str,
    rsa_key: Option<&RsaPrivateKey>,
) -> Result<(CodecConfig, Option<StreamCrypto>), String> {
    let mut is_alac = false;
    let mut fmtp_line: Option<&str> = None;
    let mut rsaaeskey_b64: Option<&str> = None;
    let mut aesiv_b64: Option<&str> = None;

    for raw_line in sdp.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            if rest.contains("AppleLossless") {
                is_alac = true;
            }
        } else if let Some(rest) = line.strip_prefix("a=fmtp:") {
            fmtp_line = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("a=rsaaeskey:") {
            rsaaeskey_b64 = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("a=aesiv:") {
            aesiv_b64 = Some(rest.trim());
        }
    }

    let codec = if is_alac {
        let fmtp = fmtp_line.ok_or_else(|| "Missing a=fmtp for AppleLossless".to_string())?;
        let cookie = build_alac_cookie_from_fmtp(fmtp)?;
        CodecConfig::Alac(cookie)
    } else {
        CodecConfig::Lpcm
    };

    let crypto = match (rsaaeskey_b64, aesiv_b64) {
        (Some(k_b64), Some(iv_b64)) => {
            let key_ref = rsa_key.ok_or_else(|| {
                "Encrypted AirPlay stream received but airport.key is not configured".to_string()
            })?;
            let enc_key = decode_b64_flexible(k_b64)?;
            let dec_key = key_ref
                .decrypt(Oaep::new::<Sha1>(), &enc_key)
                .map_err(|e| format!("RSA-OAEP decrypt rsaaeskey failed: {e}"))?;
            let iv_vec = decode_b64_flexible(iv_b64)?;
            if dec_key.len() != 16 || iv_vec.len() != 16 {
                return Err(format!(
                    "Unexpected AES key/iv length: key={}, iv={}",
                    dec_key.len(),
                    iv_vec.len()
                ));
            }
            let mut key = [0u8; 16];
            let mut iv = [0u8; 16];
            key.copy_from_slice(&dec_key);
            iv.copy_from_slice(&iv_vec);
            Some(StreamCrypto { key, iv })
        }
        _ => None,
    };

    Ok((codec, crypto))
}

/// Convert SDP `a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100` into a 24-byte ALAC magic cookie.
fn build_alac_cookie_from_fmtp(fmtp: &str) -> Result<Vec<u8>, String> {
    let nums: Vec<u32> = fmtp
        .split_whitespace()
        .skip(1) // skip payload type "96"
        .map(|s| s.parse::<u32>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Invalid ALAC fmtp number: {e}"))?;

    if nums.len() < 11 {
        return Err(format!("ALAC fmtp expected 11 params, got {}", nums.len()));
    }

    let mut cookie = Vec::with_capacity(24);
    cookie.extend_from_slice(&nums[0].to_be_bytes()); // frameLength (352)
    cookie.push(nums[1] as u8); // compatibleVersion (0)
    cookie.push(nums[2] as u8); // bitDepth (16)
    cookie.push(nums[3] as u8); // pb (40)
    cookie.push(nums[4] as u8); // mb (10)
    cookie.push(nums[5] as u8); // kb (14)
    cookie.push(nums[6] as u8); // numChannels (2)
    cookie.extend_from_slice(&(nums[7] as u16).to_be_bytes()); // maxRun (255)
    cookie.extend_from_slice(&nums[8].to_be_bytes()); // maxFrameBytes
    cookie.extend_from_slice(&nums[9].to_be_bytes()); // avgBitRate
    cookie.extend_from_slice(&nums[10].to_be_bytes()); // sampleRate (44100)
    Ok(cookie)
}

fn parse_airplay_volume_db(text: &str) -> Option<f64> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("volume") {
                return v.trim().parse::<f64>().ok().filter(|n| n.is_finite());
            }
        }
    }
    None
}

/// Map AirPlay volume (-144.0 = mute, -30.0..=0.0 dB) to Netjuke-Bridge slider (0..=100, -48dB..0dB).
/// Uses a gentler 0.6x attenuation curve (-30 dB on iPhone -> -18 dB on slider) so mid-range iPhone
/// volume stays comfortably audible alongside loudnorm-normalized nasne/YouTube tracks.
fn airplay_db_to_volume_pct(db: f64) -> f64 {
    if db <= -144.0 {
        return 0.0;
    }
    if db >= 0.0 {
        return 100.0;
    }
    let effective_db = (db * 0.6).clamp(-30.0, 0.0);
    ((1.0 + effective_db / 48.0) * 100.0).clamp(0.0, 100.0).round()
}

/// Map Netjuke-Bridge slider (0..=100) back to AirPlay volume dB (-144.0 = mute, -30.0..=0.0).
fn volume_pct_to_airplay_db(pct: f64) -> f64 {
    if pct <= 0.0 {
        return -144.0;
    }
    if pct >= 100.0 {
        return 0.0;
    }
    let slider_db = -48.0 * (1.0 - pct / 100.0);
    (slider_db / 0.6).clamp(-30.0, 0.0)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct DmapMetadata {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
}

fn parse_dmap_metadata(data: &[u8]) -> DmapMetadata {
    let mut out = DmapMetadata::default();
    parse_dmap_recursive(data, &mut out);
    out
}

fn parse_dmap_recursive(data: &[u8], out: &mut DmapMetadata) {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let tag = &data[pos..pos + 4];
        let len = u32::from_be_bytes([
            data[pos + 4],
            data[pos + 5],
            data[pos + 6],
            data[pos + 7],
        ]) as usize;
        pos += 8;
        if pos + len > data.len() {
            break;
        }
        let val = &data[pos..pos + len];
        pos += len;

        match tag {
            b"mlit" | b"mdcl" | b"mcon" => parse_dmap_recursive(val, out),
            b"minm" => {
                if let Ok(s) = std::str::from_utf8(val) {
                    out.title = Some(s.to_string());
                }
            }
            b"asar" => {
                if let Ok(s) = std::str::from_utf8(val) {
                    out.artist = Some(s.to_string());
                }
            }
            b"asal" => {
                if let Ok(s) = std::str::from_utf8(val) {
                    out.album = Some(s.to_string());
                }
            }
            _ => {}
        }
    }
}

fn current_ntp_timestamp() -> u64 {
    const NTP_EPOCH_OFFSET: u64 = 2_208_988_800; // 1900 -> 1970
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs() + NTP_EPOCH_OFFSET;
    let frac = ((dur.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs << 32) | frac
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_alac_cookie_from_fmtp_and_decoder_init() {
        let cookie = build_alac_cookie_from_fmtp("96 352 0 16 40 10 14 2 255 0 0 44100").unwrap();
        assert_eq!(cookie.len(), 24);
        let info = alac::AlacConfig::from_cookie(&cookie).unwrap();
        let _dec = alac::Decoder::new(info);
    }

    #[test]
    fn test_apple_response_signing_and_sdp_rsa_oaep() {
        use rsa::RsaPublicKey;
        let mut rng = rand::thread_rng();
        let key = RsaPrivateKey::new(&mut rng, 1024).unwrap();
        let resp = build_apple_response(
            "MTIzNDU2Nzg5MDEyMzQ1Ng",
            IpAddr::V4(Ipv4Addr::new(192, 168, 11, 53)),
            &AIRPLAY_MAC,
            &key,
        )
        .unwrap();
        let raw = decode_b64_flexible(&resp).unwrap();
        assert_eq!(raw.len(), 128); // RSA-1024 signature = 128 bytes

        // Also verify ANNOUNCE SDP RSA-OAEP-SHA1 decryption round-trip
        let aes_key = [0x42u8; 16];
        let aes_iv = [0x99u8; 16];
        let pub_key = RsaPublicKey::from(&key);
        let enc_key = pub_key.encrypt(&mut rng, Oaep::new::<Sha1>(), &aes_key).unwrap();
        let sdp = format!(
            "a=rtpmap:96 AppleLossless\r\n\
             a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n\
             a=rsaaeskey:{}\r\n\
             a=aesiv:{}\r\n",
            STANDARD_NO_PAD.encode(&enc_key),
            STANDARD_NO_PAD.encode(aes_iv),
        );
        let (codec, crypto) = parse_announce_sdp(&sdp, Some(&key)).unwrap();
        assert!(matches!(codec, CodecConfig::Alac(_)));
        let c = crypto.unwrap();
        assert_eq!(c.key, aes_key);
        assert_eq!(c.iv, aes_iv);
    }

    #[test]
    fn test_raop_aes_cbc_leaves_trailing_bytes_plaintext() {
        let key = [0x11u8; 16];
        let iv = [0x22u8; 16];
        let mut buf = vec![0xAAu8; 21]; // 1 full block (16B) + 5 trailing plaintext bytes
        decrypt_raop_payload(&key, &iv, &mut buf);
        assert_ne!(&buf[..16], &[0xAAu8; 16]);
        assert_eq!(&buf[16..], &[0xAAu8; 5]);
    }

    #[test]
    fn test_dmap_metadata_parsing() {
        let mut inner = Vec::new();
        for (tag, val) in [(b"minm", "Song A"), (b"asar", "Artist B"), (b"asal", "Album C")] {
            inner.extend_from_slice(tag);
            inner.extend_from_slice(&(val.len() as u32).to_be_bytes());
            inner.extend_from_slice(val.as_bytes());
        }
        let mut packet = Vec::new();
        packet.extend_from_slice(b"mlit");
        packet.extend_from_slice(&(inner.len() as u32).to_be_bytes());
        packet.extend_from_slice(&inner);

        let meta = parse_dmap_metadata(&packet);
        assert_eq!(
            meta,
            DmapMetadata {
                title: Some("Song A".to_string()),
                artist: Some("Artist B".to_string()),
                album: Some("Album C".to_string()),
            }
        );
    }

    #[test]
    fn test_airplay_volume_mapping() {
        assert_eq!(airplay_db_to_volume_pct(-144.0), 0.0);
        assert_eq!(airplay_db_to_volume_pct(0.0), 100.0);
        // -20 dB * 0.6 = -12 dB -> 75% on -48dB slider
        assert_eq!(airplay_db_to_volume_pct(-20.0), 75.0);
        assert_eq!(parse_airplay_volume_db("volume: -12.5\r\n"), Some(-12.5));
        assert_eq!(volume_pct_to_airplay_db(0.0), -144.0);
        assert_eq!(volume_pct_to_airplay_db(100.0), 0.0);
        assert!((volume_pct_to_airplay_db(75.0) - (-20.0)).abs() < 1e-6);

        // Soft-knee makeup gain: 1.0 is bit-perfect; +3dB boosts quiet linearly and limits peaks
        assert_eq!(apply_soft_gain_i16(12345, 1.0), 12345);
        let gain_3db = 10.0_f64.powf(3.0 / 20.0);
        let boosted = apply_soft_gain_i16(1000, gain_3db);
        assert!((boosted - 1413).abs() <= 1, "boosted={boosted}");
        let limited = apply_soft_gain_i16(i16::MAX, gain_3db);
        assert!(limited < i16::MAX && limited > 30000, "limited={limited}");
    }

    #[test]
    fn test_rtp_seq_guard_and_wraparound() {
        let mut reorder: BTreeMap<u16, Vec<u8>> = BTreeMap::new();
        // Normal & future packets accepted
        assert!(should_accept_rtp_seq(100, 100, &reorder));
        assert!(should_accept_rtp_seq(105, 100, &reorder));
        // Past packet rejected
        assert!(!should_accept_rtp_seq(99, 100, &reorder));
        // Wraparound across u16::MAX
        assert!(should_accept_rtp_seq(2, 65534, &reorder));
        assert!(!should_accept_rtp_seq(65533, 65534, &reorder));
        // Duplicate rejected
        reorder.insert(102, vec![1]);
        assert!(!should_accept_rtp_seq(102, 100, &reorder));
        // Earliest future seq ignores stale entries
        reorder.insert(95, vec![0]);
        reorder.insert(104, vec![2]);
        assert_eq!(find_earliest_seq(&reorder, 100), 102);

        // FLUSH RTP-Info seq & resend request packet
        assert_eq!(parse_rtp_info_seq("seq=12345;rtptime=98765432"), Some(12345));
        assert_eq!(parse_rtp_info_seq("rtptime=98765432"), None);
        let req = build_resend_request(0x1234, 3);
        assert_eq!(req, [0x80, 0xD5, 0x00, 0x01, 0x12, 0x34, 0x00, 0x03]);
    }

    #[test]
    fn test_activity_tracker_and_handle_shutdown() {
        let tracker = ActivityTracker::new();
        std::thread::sleep(Duration::from_millis(25));
        assert!(tracker.idle_duration() >= Duration::from_millis(20));
        tracker.touch();
        assert!(tracker.idle_duration() < Duration::from_millis(20));

        // Shutting down an AirPlayHandle without a registered daemon must be a safe no-op.
        let handle = AirPlayHandle::new();
        handle.shutdown();
    }
}
