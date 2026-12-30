use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::Serialize;

/// Lock a `Mutex`, recovering the inner value if a previous holder panicked.
pub fn lock_or_recover<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub const UDN: &str = "uuid:a1b2c3d4-5555-4444-8888-001122334466";
pub const FRIENDLY_NAME: &str = "Netjuke-Bridge";
pub const CHANNELS: u32 = 2;
pub const BYTES_PER_SAMPLE: u32 = 2;
pub const FRAME_BYTES: usize = (CHANNELS * BYTES_PER_SAMPLE) as usize; // 4 bytes
pub const LIVE_CONTENT_LENGTH: u64 = 2_147_480_000; // ~2GB continuous LPCM

pub const NASNES: &[(&str, &str)] = &[
    ("192.168.11.4", "nasne-1 (.4)"),
    ("192.168.11.5", "nasne-2 (.5)"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DlnaStreamMode {
    Default,
    LiveFlags,
    Chunked,
}

impl DlnaStreamMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            DlnaStreamMode::Default => "default",
            DlnaStreamMode::LiveFlags => "live_flags",
            DlnaStreamMode::Chunked => "chunked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormMode {
    Off,
    Loudnorm,
    Dynaudnorm,
}

impl NormMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            NormMode::Off => "off",
            NormMode::Loudnorm => "loudnorm",
            NormMode::Dynaudnorm => "dynaudnorm",
        }
    }

    pub fn parse_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Some(NormMode::Off),
            "loudnorm" => Some(NormMode::Loudnorm),
            "dynaudnorm" => Some(NormMode::Dynaudnorm),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub http_port: u16,
    pub local_ip: Ipv4Addr,
    pub sample_rate: u32,
    pub stream_mode: DlnaStreamMode,
    pub norm_mode: NormMode,
    pub norm_target_lufs: f64,
    pub byte_rate: usize,
    pub tick_ms: u64,
    pub chunk_bytes: usize,
    pub prefill_ms: u64,
    pub prefill_bytes: usize,
    pub ffmpeg_path: PathBuf,
    pub ytdlp_path: PathBuf,
    pub ytdlp_available: bool,
    pub remo_config_path: PathBuf,
    pub youtube_bookmarks_path: PathBuf,
    pub yt_warmup_interval_mins: u64,
    pub disable_ssdp: bool,
    pub airplay_port: u16,
    pub airplay_key_path: PathBuf,
    pub airplay_sync_volume: bool,
    pub airplay_gain_db: f64,
    pub disable_airplay: bool,
}

impl AppConfig {
    pub fn from_env() -> Self {
        let http_port = std::env::var("HTTP_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(49200);

        let sample_rate = match std::env::var("SAMPLE_RATE")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
        {
            Some(44100) | None => 44100,
            Some(48000) => 48000,
            Some(other) => {
                eprintln!("[Audio] Unsupported SAMPLE_RATE={other}, falling back to 44100");
                44100
            }
        };

        // Default to chunked based on verified NAS-D55HD behavior (no 2GB limit)
        let stream_mode = match std::env::var("DLNA_STREAM_MODE")
            .unwrap_or_else(|_| "chunked".to_string())
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "chunked" => DlnaStreamMode::Chunked,
            "default" => DlnaStreamMode::Default,
            "live_flags" => DlnaStreamMode::LiveFlags,
            other => {
                eprintln!("[Audio] Unsupported DLNA_STREAM_MODE={other}, falling back to chunked");
                DlnaStreamMode::Chunked
            }
        };

        let norm_mode = match std::env::var("LOUDNORM_MODE") {
            Ok(v) if !v.trim().is_empty() => match NormMode::parse_opt(&v) {
                Some(m) => m,
                None => {
                    eprintln!("[Audio] Unsupported LOUDNORM_MODE={v}, falling back to loudnorm");
                    NormMode::Loudnorm
                }
            },
            _ => NormMode::Loudnorm,
        };

        let norm_target_lufs = std::env::var("LOUDNORM_TARGET_LUFS")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(-24.0, -10.0))
            .unwrap_or(-16.0);

        let byte_rate = (sample_rate as usize) * FRAME_BYTES;

        let tick_ms = resolve_tick_ms(byte_rate);
        let chunk_bytes = (byte_rate * tick_ms as usize) / 1000;

        let prefill_ms = std::env::var("PREFILL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v <= 1000)
            .unwrap_or(150);
        let prefill_bytes = (((byte_rate * prefill_ms as usize) / 1000) / FRAME_BYTES) * FRAME_BYTES;

        let local_ip = detect_local_ip();
        let ffmpeg_path = resolve_ffmpeg_path();
        let (ytdlp_path, ytdlp_available) = resolve_ytdlp_path();
        let remo_config_path = resolve_data_file_path("REMO_CONFIG_PATH", "remo-config.json");
        let youtube_bookmarks_path =
            resolve_data_file_path("YOUTUBE_BOOKMARKS_PATH", "youtube-bookmarks.json");
        let yt_warmup_interval_mins = std::env::var("YT_WARMUP_INTERVAL_MINS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(180); // Default: 3 hours (0 = startup once only)
        let disable_ssdp = std::env::var("DISABLE_SSDP")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let airplay_port = std::env::var("AIRPLAY_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(5000);
        let airplay_key_path = resolve_data_file_path("AIRPLAY_KEY_PATH", "airport.key");
        let airplay_sync_volume = std::env::var("AIRPLAY_SYNC_VOLUME")
            .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
            .unwrap_or(true);
        let airplay_gain_db = std::env::var("AIRPLAY_GAIN_DB")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 9.0))
            .unwrap_or(3.0);
        let disable_airplay = std::env::var("DISABLE_AIRPLAY")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        Self {
            http_port,
            local_ip,
            sample_rate,
            stream_mode,
            norm_mode,
            norm_target_lufs,
            byte_rate,
            tick_ms,
            chunk_bytes,
            prefill_ms,
            prefill_bytes,
            ffmpeg_path,
            ytdlp_path,
            ytdlp_available,
            remo_config_path,
            youtube_bookmarks_path,
            yt_warmup_interval_mins,
            disable_ssdp,
            airplay_port,
            airplay_key_path,
            airplay_sync_volume,
            airplay_gain_db,
            disable_airplay,
        }
    }

    pub fn location_url(&self) -> String {
        format!("http://{}:{}/description.xml", self.local_ip, self.http_port)
    }

    pub fn audio_mime(&self) -> String {
        format!("audio/L16;rate={};channels={}", self.sample_rate, CHANNELS)
    }

    pub fn dlna_content_features(&self) -> &'static str {
        match self.stream_mode {
            DlnaStreamMode::Default => "DLNA.ORG_PN=LPCM;DLNA.ORG_OP=01;DLNA.ORG_CI=0",
            DlnaStreamMode::LiveFlags | DlnaStreamMode::Chunked => {
                "DLNA.ORG_PN=LPCM;DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000"
            }
        }
    }

    pub fn dlna_protocol_info(&self) -> String {
        format!("http-get:*:{}:{}", self.audio_mime(), self.dlna_content_features())
    }

    pub fn live_duration_str(&self) -> String {
        let total_sec = (LIVE_CONTENT_LENGTH as f64) / (self.byte_rate as f64);
        let h = (total_sec / 3600.0).floor() as u64;
        let m = ((total_sec % 3600.0) / 60.0).floor() as u64;
        let s = (total_sec % 60.0).floor() as u64;
        format!("{h}:{m:02}:{s:02}.000")
    }
}

fn resolve_tick_ms(byte_rate: usize) -> u64 {
    if let Ok(raw_str) = std::env::var("TICK_MS") {
        if let Ok(raw) = raw_str.parse::<u64>() {
            if (10..=200).contains(&raw) {
                let num = byte_rate * (raw as usize);
                if num.is_multiple_of(1000) && (num / 1000).is_multiple_of(FRAME_BYTES) {
                    return raw;
                }
                eprintln!("[Audio] Invalid TICK_MS={raw} (not 4B-aligned), falling back to 20ms");
            }
        }
    }
    20
}

fn detect_local_ip() -> Ipv4Addr {
    if let Ok(ip_str) = std::env::var("LOCAL_IP") {
        if let Ok(ip) = ip_str.trim().parse::<Ipv4Addr>() {
            return ip;
        }
    }
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let std::net::IpAddr::V4(v4) = iface.ip() {
                if !v4.is_loopback() && v4.octets()[0..3] == [192, 168, 11] {
                    return v4;
                }
            }
        }
    }
    Ipv4Addr::new(192, 168, 11, 53)
}

fn resolve_ffmpeg_path() -> PathBuf {
    if let Ok(p) = std::env::var("FFMPEG_PATH") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let candidates = [
        "./ffmpeg.exe",
        "./ffmpeg",
        "./node_modules/ffmpeg-static/ffmpeg.exe",
        "../node_modules/ffmpeg-static/ffmpeg.exe",
        "./node_modules/ffmpeg-static/ffmpeg",
        "../node_modules/ffmpeg-static/ffmpeg",
    ];
    for c in candidates {
        let path = Path::new(c);
        if path.exists() {
            return path.to_path_buf();
        }
    }
    PathBuf::from("ffmpeg")
}

fn resolve_ytdlp_path() -> (PathBuf, bool) {
    if let Ok(p) = std::env::var("YTDLP_PATH") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            let pb = PathBuf::from(trimmed);
            let exists = pb.exists() || find_in_path(trimmed).is_some();
            return (pb, exists);
        }
    }
    let candidates = [
        "./yt-dlp.exe",
        "./yt-dlp",
        "../yt-dlp.exe",
        "../yt-dlp",
    ];
    for c in candidates {
        let path = Path::new(c);
        if path.exists() {
            return (path.to_path_buf(), true);
        }
    }
    for name in ["yt-dlp.exe", "yt-dlp"] {
        if let Some(found) = find_in_path(name) {
            return (found, true);
        }
    }
    (PathBuf::from("yt-dlp"), false)
}

fn find_in_path(bin_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn resolve_data_file_path(env_key: &str, file_name: &str) -> PathBuf {
    if let Ok(p) = std::env::var(env_key) {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let local = Path::new(file_name);
    if local.exists() {
        return local.to_path_buf();
    }
    let parent = Path::new("..").join(file_name);
    if parent.exists() {
        return parent;
    }
    local.to_path_buf()
}

/// Atomically serialize `value` as pretty JSON and write it to `path`,
/// falling back to direct overwrite on Windows permission/sharing errors (OS error 5 / 32).
pub fn atomic_write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), String> {
    let mut content = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    content.push('\n');
    let tmp_path = PathBuf::from(format!("{}.tmp", path.display()));
    fs::write(&tmp_path, &content).map_err(|e| e.to_string())?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        if err.kind() == std::io::ErrorKind::PermissionDenied
            || err.raw_os_error() == Some(5)
            || err.raw_os_error() == Some(32)
        {
            fs::write(path, &content).map_err(|e| e.to_string())?;
            let _ = fs::remove_file(&tmp_path);
        } else {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.to_string());
        }
    }
    Ok(())
}
