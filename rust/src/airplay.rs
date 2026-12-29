use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes::cipher::{generic_array::GenericArray, BlockDecryptMut, KeyIvInit};
use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::{Oaep, Pkcs1v15Sign, RsaPrivateKey};
use sha1::Sha1;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::audio::AudioEngine;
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

pub fn spawn_airplay(
    cfg: Arc<AppConfig>,
    audio: Arc<AudioEngine>,
    remo: Arc<RemoClient>,
    automation: Arc<AutomationRunner>,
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

        // Keep ServiceDaemon alive for the lifetime of this task so mDNS stays registered
        let _mdns = match register_raop_mdns(cfg.local_ip, cfg.airplay_port, rsa_key.is_some()) {
            Ok(d) => Some(d),
            Err(err) => {
                eprintln!("[AirPlay] mDNS registration failed: {err}");
                None
            }
        };

        println!(
            "[AirPlay] RAOP receiver listening on {}:{} (rsa={}, sync_volume={})",
            cfg.local_ip,
            cfg.airplay_port,
            rsa_key.is_some(),
            cfg.airplay_sync_volume
        );

        let last_auto_boot: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));

        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    println!("[AirPlay] RTSP client connected: {peer}");
                    let cfg_c = Arc::clone(&cfg);
                    let audio_c = Arc::clone(&audio);
                    let remo_c = Arc::clone(&remo);
                    let auto_c = Arc::clone(&automation);
                    let last_boot_c = Arc::clone(&last_auto_boot);
                    let key_c = rsa_key.clone();
                    tokio::spawn(async move {
                        if let Err(err) = handle_rtsp_client(
                            stream,
                            peer,
                            cfg_c,
                            audio_c,
                            remo_c,
                            auto_c,
                            last_boot_c,
                            key_c,
                        )
                        .await
                        {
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
            saved_volume_pct: None,
            tasks: Vec::new(),
        }
    }

    fn stop_tasks_and_audio(&mut self, audio: &AudioEngine) {
        for h in self.tasks.drain(..) {
            h.abort();
        }
        let gen = self.live_gen.swap(0, Ordering::SeqCst);
        let stopped_active = gen != 0 && audio.stop_live_source(gen);
        if let Some(prev_vol) = self.saved_volume_pct.take() {
            if stopped_active {
                audio.set_volume(prev_vol);
            }
        }
    }
}

async fn handle_rtsp_client(
    stream: TcpStream,
    peer: SocketAddr,
    cfg: Arc<AppConfig>,
    audio: Arc<AudioEngine>,
    remo: Arc<RemoClient>,
    automation: Arc<AutomationRunner>,
    last_auto_boot: Arc<Mutex<Option<Instant>>>,
    rsa_key: Option<Arc<RsaPrivateKey>>,
) -> Result<(), String> {
    let local_ip = stream
        .local_addr()
        .map(|a| a.ip())
        .unwrap_or(IpAddr::V4(cfg.local_ip));
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut session = ActiveSession::new();

    let result = loop {
        let mut request_line = String::new();
        let n = match reader.read_line(&mut request_line).await {
            Ok(n) => n,
            Err(e) => break Err(format!("read error: {e}")),
        };
        if n == 0 {
            break Ok(());
        }
        let req_trimmed = request_line.trim();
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
        let mut extra_headers: Vec<(String, String)> = Vec::new();

        if let (Some(challenge), Some(ref key)) = (headers.get("apple-challenge"), &rsa_key) {
            match build_apple_response(challenge, local_ip, &AIRPLAY_MAC, key) {
                Ok(resp) => extra_headers.push(("Apple-Response".to_string(), resp)),
                Err(err) => eprintln!("[AirPlay] Apple-Challenge sign error: {err}"),
            }
        }

        let mut status_line = "RTSP/1.0 200 OK";
        let mut close_after = false;

        match method.as_str() {
            "OPTIONS" => {
                extra_headers.push((
                    "Public".to_string(),
                    "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER".to_string(),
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
                session.stop_tasks_and_audio(&audio);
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

                // Spawn timing responder (NTP-style AirPlay clock sync)
                session.tasks.push(tokio::spawn(run_timing_loop(timing_sock)));
                // Drain control socket cleanly
                session.tasks.push(tokio::spawn(run_control_drain(control_sock)));
                // Spawn RTP audio receiver
                session.tasks.push(tokio::spawn(run_rtp_audio_loop(
                    audio_sock,
                    session.codec.clone(),
                    session.crypto.clone(),
                    Arc::clone(&audio),
                    Arc::clone(&session.live_gen),
                    Arc::clone(&session.flush_notify),
                )));

                extra_headers.push((
                    "Transport".to_string(),
                    format!(
                        "RTP/AVP/UDP;unicast;mode=record;server_port={audio_port};control_port={control_port};timing_port={timing_port}"
                    ),
                ));
                extra_headers.push(("Session".to_string(), "1".to_string()));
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
                    duration: "LIVE".to_string(),
                    format: "AIRPLAY".to_string(),
                    url: "live:airplay".to_string(),
                };
                let gen = audio.start_live_source(track);
                session.live_gen.store(gen, Ordering::SeqCst);
                maybe_trigger_airplay_auto_boot(&audio, &remo, &automation, &last_auto_boot);
                extra_headers.push(("Audio-Latency".to_string(), "11025".to_string()));
            }
            "FLUSH" => {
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
            "GET_PARAMETER" | "PAUSE" => {}
            "TEARDOWN" => {
                session.stop_tasks_and_audio(&audio);
                extra_headers.push(("Connection".to_string(), "close".to_string()));
                close_after = true;
            }
            other => {
                println!("[AirPlay] Unhandled RTSP method: {other}");
            }
        }

        let mut resp = format!("{status_line}\r\nCSeq: {cseq}\r\nServer: AirTunes/130.14\r\n");
        for (k, v) in extra_headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        if let Err(e) = write_half.write_all(resp.as_bytes()).await {
            break Err(format!("write error: {e}"));
        }
        if close_after {
            break Ok(());
        }
    };

    session.stop_tasks_and_audio(&audio);
    println!("[AirPlay] RTSP client disconnected: {peer}");
    result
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

async fn run_timing_loop(sock: UdpSocket) {
    let mut buf = [0u8; 64];
    loop {
        let Ok((len, peer)) = sock.recv_from(&mut buf).await else {
            continue;
        };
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

async fn run_control_drain(sock: UdpSocket) {
    let mut buf = [0u8; 2048];
    loop {
        if sock.recv_from(&mut buf).await.is_err() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

async fn run_rtp_audio_loop(
    sock: UdpSocket,
    codec: CodecConfig,
    crypto: Option<StreamCrypto>,
    audio: Arc<AudioEngine>,
    live_gen: Arc<AtomicU64>,
    flush_notify: Arc<Notify>,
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
    let mut reorder: BTreeMap<u16, Vec<u8>> = BTreeMap::new();
    let mut expected_seq: Option<u16> = None;
    let mut recv_buf = [0u8; 8192];
    let mut alac_out = vec![0i32; 4096 * 2];
    let mut pcm_out: Vec<u8> = Vec::with_capacity(4096);

    loop {
        tokio::select! {
            _ = flush_notify.notified() => {
                reorder.clear();
                expected_seq = None;
                continue;
            }
            res = sock.recv_from(&mut recv_buf) => {
                let Ok((len, _)) = res else {
                    continue;
                };
                if len <= 12 {
                    continue;
                }
                let pt = recv_buf[1] & 0x7F;
                // 0x60 = realtime audio, 0x56 = retransmitted audio (has extra 4-byte header)
                let (seq, payload_offset) = if pt == 0x60 {
                    (u16::from_be_bytes([recv_buf[2], recv_buf[3]]), 12usize)
                } else if pt == 0x56 && len > 16 {
                    (u16::from_be_bytes([recv_buf[6], recv_buf[7]]), 16usize)
                } else {
                    continue;
                };

                let gen = live_gen.load(Ordering::SeqCst);
                if gen == 0 {
                    continue;
                }

                let mut payload = recv_buf[payload_offset..len].to_vec();
                if let Some(ref c) = crypto {
                    decrypt_raop_payload(&c.key, &c.iv, &mut payload);
                }

                if let Some(exp) = expected_seq {
                    if !should_accept_rtp_seq(seq, exp, &reorder) {
                        continue;
                    }
                } else {
                    expected_seq = Some(seq);
                }
                reorder.insert(seq, payload);

                // Drain in-order packets once reorder buffer has enough depth (or next expected is ready)
                while let Some(exp) = expected_seq {
                    if let Some(pkt) = reorder.remove(&exp) {
                        pcm_out.clear();
                        decode_audio_packet(&pkt, &mut alac_decoder, &mut alac_out, &mut pcm_out);
                        if !pcm_out.is_empty() && !audio.push_live_pcm(gen, &pcm_out) {
                            // Superseded by another source (nasne/YouTube) or stopped
                            live_gen.compare_exchange(gen, 0, Ordering::SeqCst, Ordering::SeqCst).ok();
                            reorder.clear();
                            expected_seq = None;
                            break;
                        }
                        expected_seq = Some(exp.wrapping_add(1));
                    } else if reorder.len() >= JITTER_PACKETS {
                        // Missing packet exceeded jitter window -> advance to earliest future buffered seq
                        let next_avail = find_earliest_seq(&reorder, exp);
                        reorder.retain(|&k, _| k.wrapping_sub(next_avail) < 0x8000);
                        expected_seq = Some(next_avail);
                    } else {
                        break;
                    }
                }
            }
        }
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

fn decode_audio_packet(
    payload: &[u8],
    alac_decoder: &mut Option<alac::Decoder>,
    alac_out: &mut [i32],
    pcm_s16be_out: &mut Vec<u8>,
) {
    if let Some(dec) = alac_decoder.as_mut() {
        match dec.decode_packet(payload, alac_out) {
            Ok(decoded) => {
                pcm_s16be_out.reserve(decoded.len() * 2);
                for &sample in decoded {
                    let s = sample.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                    pcm_s16be_out.extend_from_slice(&s.to_be_bytes());
                }
            }
            Err(err) => {
                eprintln!("[AirPlay] ALAC decode error: {err:?}");
            }
        }
    } else {
        // L16 RTP payload is already big-endian s16be
        pcm_s16be_out.extend_from_slice(payload);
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
fn airplay_db_to_volume_pct(db: f64) -> f64 {
    if db <= -144.0 {
        return 0.0;
    }
    if db >= 0.0 {
        return 100.0;
    }
    ((1.0 + db / 48.0) * 100.0).clamp(0.0, 100.0).round()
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
        assert_eq!(airplay_db_to_volume_pct(-24.0), 50.0);
        assert_eq!(parse_airplay_volume_db("volume: -12.5\r\n"), Some(-12.5));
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
    }
}
