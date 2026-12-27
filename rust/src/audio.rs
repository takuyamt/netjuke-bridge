use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rand::Rng;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, Notify};
use tokio::task::AbortHandle;
use tokio::time::MissedTickBehavior;

use crate::config::{AppConfig, DlnaStreamMode, NormMode, CHANNELS, LIVE_CONTENT_LENGTH};
use crate::nasne::{get_all_tracks, CatalogMap, Track};
use crate::youtube::{resolve_single_youtube_video, YoutubeStreamCache, YOUTUBE_URL_PREFIX};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerState {
    Stopped,
    Playing,
    Paused,
}

impl PlayerState {
    pub fn as_str(&self) -> &'static str {
        match self {
            PlayerState::Stopped => "stopped",
            PlayerState::Playing => "playing",
            PlayerState::Paused => "paused",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectedClientInfo {
    pub ip: String,
    pub bytes_sent: u64,
}

#[derive(Debug, Clone)]
pub struct PlayOptions {
    pub track_id: Option<String>,
    pub queue_ids: Option<Vec<String>>,
    pub shuffle: bool,
    pub nasne: Option<String>,
    pub direct_tracks: Option<Vec<Track>>,
}

struct LiveClient {
    ip: String,
    bytes_sent: u64,
    skipped_ticks: u64,
    tx: mpsc::Sender<Bytes>,
}

const MIN_VOLUME_DB: f64 = -48.0;
const INTRO_SOFT_START_DB: f64 = -4.0;
const INTRO_SOFT_HOLD_SEC: f64 = 0.3;
const INTRO_SOFT_RAMP_END_SEC: f64 = 2.5;

/// Gentle gain attenuation for the first ~2.5s of a normalized track to soften 1-pass overshoot.
fn intro_soft_start_gain(elapsed_bytes: u64, byte_rate: usize, norm_mode: NormMode) -> f64 {
    if norm_mode == NormMode::Off || byte_rate == 0 {
        return 1.0;
    }
    let t = (elapsed_bytes as f64) / (byte_rate as f64);
    if t >= INTRO_SOFT_RAMP_END_SEC {
        return 1.0;
    }
    let db = if t <= INTRO_SOFT_HOLD_SEC {
        INTRO_SOFT_START_DB
    } else {
        let ratio = (t - INTRO_SOFT_HOLD_SEC) / (INTRO_SOFT_RAMP_END_SEC - INTRO_SOFT_HOLD_SEC);
        INTRO_SOFT_START_DB * (1.0 - ratio)
    };
    10.0_f64.powf(db / 20.0)
}

/// Convert UI slider percentage (0..=100) to linear amplitude gain via a -48dB..0dB logarithmic curve.
pub fn volume_pct_to_gain(pct: f64) -> f64 {
    if !pct.is_finite() {
        return 0.0;
    }
    let clamped = pct.clamp(0.0, 100.0);
    if clamped <= 0.0 {
        return 0.0;
    }
    if clamped >= 100.0 {
        return 1.0;
    }
    let db = MIN_VOLUME_DB * (1.0 - clamped / 100.0);
    10.0_f64.powf(db / 20.0)
}

/// Fast xorshift64* PRNG for TPDF dithering (no allocation, sub-microsecond per chunk).
struct DitherRng {
    state: u64,
}

impl DitherRng {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed },
        }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform float in [0.0, 1.0)
    #[inline]
    fn next_f64(&mut self) -> f64 {
        // Use top 53 bits for full f64 mantissa precision
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Triangular PDF dither sample in (-1.0, 1.0) LSB (mean 0, variance 1/6 LSB^2)
    #[inline]
    fn next_tpdf(&mut self) -> f64 {
        self.next_f64() - self.next_f64()
    }
}

struct PlayerInner {
    state: PlayerState,
    current_track: Option<Track>,
    queue: VecDeque<Track>,
    history: VecDeque<Track>,
    volume_pct: f64,
    last_applied_gain: f64,
    dither_rng: DitherRng,
    shuffle: bool,
    norm_mode: NormMode,
    active_track_norm_mode: NormMode,
    norm_target_lufs: f64,
    elapsed_bytes: u64,
    generation: u64,
    ffmpeg_abort: Option<AbortHandle>,
    ffmpeg_ended: bool,
    pcm_buf: VecDeque<u8>,
    play_requested_at: Option<Instant>,
    first_pcm_logged: bool,
    first_write_logged: bool,
    pause_requested_at: Option<Instant>,
    live_clients: HashMap<u64, LiveClient>,
    last_stream_client_ip: String,
    last_backpressure_log_at: Option<Instant>,
}

pub struct PlayerSnapshot {
    pub state: PlayerState,
    pub buffering: bool,
    pub current_track: Option<Track>,
    pub elapsed_sec: u64,
    pub volume_pct: u32,
    pub shuffle: bool,
    pub norm_mode: NormMode,
    pub norm_target_lufs: f64,
    pub queue: Vec<Track>,
    pub queue_count: usize,
    pub connected_clients: Vec<ConnectedClientInfo>,
    pub last_stream_client_ip: String,
}

pub struct AudioEngine {
    cfg: Arc<AppConfig>,
    catalog: CatalogMap,
    yt_stream_cache: Arc<YoutubeStreamCache>,
    inner: Mutex<PlayerInner>,
    buf_notify: Arc<Notify>,
    next_client_id: AtomicU64,
    silence_chunk: Bytes,
    max_pcm_buffer: usize,
    low_pcm_buffer: usize,
    client_queue_chunks: usize,
}

impl AudioEngine {
    pub fn new(
        cfg: Arc<AppConfig>,
        catalog: CatalogMap,
        yt_stream_cache: Arc<YoutubeStreamCache>,
    ) -> Arc<Self> {
        let silence_chunk = Bytes::from(vec![0u8; cfg.chunk_bytes]);
        let max_pcm_buffer = cfg.byte_rate * 2;
        let low_pcm_buffer = cfg.byte_rate / 2;
        // Time-based backpressure limit (~0.2s of audio, independent of TICK_MS)
        let client_queue_chunks = ((cfg.byte_rate as f64 * 0.2) / (cfg.chunk_bytes as f64))
            .ceil()
            .max(1.0) as usize
            + 1;
        let init_norm_mode = cfg.norm_mode;
        let init_norm_target = cfg.norm_target_lufs;

        let engine = Arc::new(Self {
            cfg,
            catalog,
            yt_stream_cache,
            inner: Mutex::new(PlayerInner {
                state: PlayerState::Stopped,
                current_track: None,
                queue: VecDeque::new(),
                history: VecDeque::new(),
                volume_pct: 100.0,
                last_applied_gain: 1.0,
                dither_rng: DitherRng::new(0x5eed_cafe_beef_1234),
                shuffle: false,
                norm_mode: init_norm_mode,
                active_track_norm_mode: init_norm_mode,
                norm_target_lufs: init_norm_target,
                elapsed_bytes: 0,
                generation: 0,
                ffmpeg_abort: None,
                ffmpeg_ended: false,
                pcm_buf: VecDeque::with_capacity(max_pcm_buffer),
                play_requested_at: None,
                first_pcm_logged: false,
                first_write_logged: false,
                pause_requested_at: None,
                live_clients: HashMap::new(),
                last_stream_client_ip: String::new(),
                last_backpressure_log_at: None,
            }),
            buf_notify: Arc::new(Notify::new()),
            next_client_id: AtomicU64::new(1),
            silence_chunk,
            max_pcm_buffer,
            low_pcm_buffer,
            client_queue_chunks,
        });

        Self::spawn_pacer(Arc::clone(&engine));
        engine
    }

    pub fn is_connected(&self) -> bool {
        let guard = self.inner.lock().unwrap();
        !guard.live_clients.is_empty()
    }

    pub fn last_stream_client_ip(&self) -> String {
        let guard = self.inner.lock().unwrap();
        guard.last_stream_client_ip.clone()
    }

    pub fn snapshot(&self) -> PlayerSnapshot {
        let guard = self.inner.lock().unwrap();
        PlayerSnapshot {
            state: guard.state,
            buffering: guard.state == PlayerState::Playing && !guard.first_pcm_logged,
            current_track: guard.current_track.clone(),
            elapsed_sec: guard.elapsed_bytes / (self.cfg.byte_rate as u64),
            volume_pct: guard.volume_pct.round() as u32,
            shuffle: guard.shuffle,
            norm_mode: guard.norm_mode,
            norm_target_lufs: guard.norm_target_lufs,
            queue: guard.queue.iter().take(50).cloned().collect(),
            queue_count: guard.queue.len(),
            connected_clients: guard
                .live_clients
                .values()
                .map(|c| ConnectedClientInfo {
                    ip: c.ip.clone(),
                    bytes_sent: c.bytes_sent,
                })
                .collect(),
            last_stream_client_ip: guard.last_stream_client_ip.clone(),
        }
    }

    pub fn register_client(&self, ip: String) -> (u64, mpsc::Receiver<Bytes>) {
        let id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel::<Bytes>(self.client_queue_chunks);

        let mut initial_bytes = 0u64;
        if self.cfg.prefill_bytes > 0 {
            let prefill = Bytes::from(vec![0u8; self.cfg.prefill_bytes]);
            initial_bytes = prefill.len() as u64;
            let _ = tx.try_send(prefill);
        }

        let mut guard = self.inner.lock().unwrap();
        if !ip.is_empty() {
            guard.last_stream_client_ip = ip.clone();
        }
        guard.live_clients.insert(
            id,
            LiveClient {
                ip,
                bytes_sent: initial_bytes,
                skipped_ticks: 0,
                tx,
            },
        );
        (id, rx)
    }

    pub fn unregister_client(&self, id: u64) {
        let mut guard = self.inner.lock().unwrap();
        if let Some(c) = guard.live_clients.remove(&id) {
            println!("[DLNA Stream] Client disconnected: {}", c.ip);
        }
    }

    pub fn play_track(self: &Arc<Self>, track: Track, push_history: bool) {
        if track.url.is_empty() {
            return;
        }
        let gen = {
            let mut guard = self.inner.lock().unwrap();
            if push_history {
                if let Some(prev) = guard.current_track.take() {
                    guard.history.push_back(prev);
                    while guard.history.len() > 50 {
                        guard.history.pop_front();
                    }
                }
            }
            if let Some(abort) = guard.ffmpeg_abort.take() {
                abort.abort();
            }
            guard.generation = guard.generation.wrapping_add(1);
            guard.pcm_buf.clear();
            guard.ffmpeg_ended = false;
            guard.current_track = Some(track.clone());
            guard.state = PlayerState::Playing;
            guard.active_track_norm_mode = guard.norm_mode;
            guard.elapsed_bytes = 0;
            guard.play_requested_at = Some(Instant::now());
            guard.first_pcm_logged = false;
            guard.first_write_logged = false;
            guard.pause_requested_at = None;
            guard.generation
        };
        self.buf_notify.notify_waiters();

        println!(
            "[Player] Playing: {} / {} ({}) -> {}",
            track.title, track.artist, track.format, track.url
        );
        self.spawn_ffmpeg_for_track(track, gen, true);
        self.prefetch_next_youtube_in_queue();
    }

    pub fn prefetch_youtube_url(&self, page_url: String) {
        if !self.yt_stream_cache.try_begin_prefetch(&page_url) {
            return;
        }
        let cache = Arc::clone(&self.yt_stream_cache);
        let ytdlp_path = self.cfg.ytdlp_path.clone();
        tokio::spawn(async move {
            match resolve_single_youtube_video(&ytdlp_path, &page_url).await {
                Ok((track, info)) => {
                    let alias = track.url.strip_prefix(YOUTUBE_URL_PREFIX);
                    cache.put_with_aliases(&page_url, alias, info);
                    println!("[yt-dlp] Prefetched stream URL: {page_url}");
                }
                Err(err) => {
                    eprintln!("[yt-dlp] Prefetch failed (will retry on play): {err}");
                }
            }
            cache.end_prefetch(&page_url);
        });
    }

    fn prefetch_next_youtube_in_queue(self: &Arc<Self>) {
        let next_yt_url = {
            let guard = self.inner.lock().unwrap();
            guard
                .queue
                .front()
                .and_then(|t| t.url.strip_prefix(YOUTUBE_URL_PREFIX))
                .map(String::from)
        };
        if let Some(page_url) = next_yt_url {
            self.prefetch_youtube_url(page_url);
        }
    }

    pub async fn start_from_options(self: &Arc<Self>, opts: PlayOptions) {
        if let Some(mut direct) = opts.direct_tracks {
            if !direct.is_empty() {
                let first = direct.remove(0);
                {
                    let mut guard = self.inner.lock().unwrap();
                    guard.queue = direct.into();
                }
                self.play_track(first, true);
                return;
            }
        }
        if let Some(track_id) = opts.track_id {
            let all = get_all_tracks(&self.catalog, None).await;
            let Some(found) = all.iter().find(|t| t.id == track_id).cloned() else {
                return;
            };
            if let Some(q_ids) = opts.queue_ids {
                let map: HashMap<String, Track> =
                    all.into_iter().map(|t| (t.id.clone(), t)).collect();
                let new_queue: VecDeque<Track> =
                    q_ids.into_iter().filter_map(|id| map.get(&id).cloned()).collect();
                let mut guard = self.inner.lock().unwrap();
                guard.queue = new_queue;
            }
            self.play_track(found, true);
            return;
        }
        if opts.shuffle {
            {
                let mut guard = self.inner.lock().unwrap();
                guard.shuffle = true;
            }
            let pool = get_all_tracks(&self.catalog, opts.nasne.as_deref()).await;
            if !pool.is_empty() {
                let idx = rand::thread_rng().gen_range(0..pool.len());
                self.play_track(pool[idx].clone(), true);
            }
        }
    }

    pub async fn play_next(self: &Arc<Self>) {
        let (next_from_queue, is_shuffle) = {
            let mut guard = self.inner.lock().unwrap();
            (guard.queue.pop_front(), guard.shuffle)
        };
        if let Some(next) = next_from_queue {
            self.play_track(next, true);
            return;
        }
        if is_shuffle {
            let all = get_all_tracks(&self.catalog, None).await;
            if !all.is_empty() {
                let idx = rand::thread_rng().gen_range(0..all.len());
                self.play_track(all[idx].clone(), true);
                return;
            }
        }
        self.stop();
    }

    pub fn play_prev(self: &Arc<Self>) {
        let prev = {
            let mut guard = self.inner.lock().unwrap();
            let prev = guard.history.pop_back();
            if prev.is_some() {
                if let Some(cur) = guard.current_track.take() {
                    guard.queue.push_front(cur);
                }
            }
            prev
        };
        if let Some(track) = prev {
            self.play_track(track, false);
        }
    }

    pub fn pause(&self) {
        let mut guard = self.inner.lock().unwrap();
        if guard.state == PlayerState::Playing {
            guard.state = PlayerState::Paused;
            guard.pause_requested_at = Some(Instant::now());
        }
    }

    pub fn resume(&self) {
        let mut guard = self.inner.lock().unwrap();
        if guard.state == PlayerState::Paused {
            guard.state = PlayerState::Playing;
            guard.pause_requested_at = None;
        }
    }

    pub fn stop(&self) {
        let mut guard = self.inner.lock().unwrap();
        if let Some(abort) = guard.ffmpeg_abort.take() {
            abort.abort();
        }
        guard.generation = guard.generation.wrapping_add(1);
        guard.pcm_buf.clear();
        guard.ffmpeg_ended = false;
        guard.state = PlayerState::Stopped;
        guard.current_track = None;
        guard.elapsed_bytes = 0;
        guard.pause_requested_at = None;
        drop(guard);
        self.buf_notify.notify_waiters();
    }

    pub fn set_volume(&self, volume_pct: f64) {
        if !volume_pct.is_finite() {
            return;
        }
        let mut guard = self.inner.lock().unwrap();
        guard.volume_pct = volume_pct.clamp(0.0, 100.0);
    }

    pub fn set_shuffle(&self, shuffle: Option<bool>) {
        let mut guard = self.inner.lock().unwrap();
        guard.shuffle = shuffle.unwrap_or(!guard.shuffle);
    }

    pub fn set_queue(&self, tracks: Vec<Track>) {
        let mut guard = self.inner.lock().unwrap();
        guard.queue = tracks.into();
    }

    pub async fn add_queue(self: &Arc<Self>, track: Track) -> usize {
        self.add_tracks_to_queue(vec![track]).await
    }

    pub async fn add_tracks_to_queue(self: &Arc<Self>, tracks: Vec<Track>) -> usize {
        if tracks.is_empty() {
            return self.inner.lock().unwrap().queue.len();
        }
        let should_start = {
            let mut guard = self.inner.lock().unwrap();
            for t in tracks {
                guard.queue.push_back(t);
            }
            guard.state == PlayerState::Stopped
        };
        if should_start {
            self.play_next().await;
        } else {
            self.prefetch_next_youtube_in_queue();
        }
        let guard = self.inner.lock().unwrap();
        guard.queue.len()
    }

    pub fn clear_queue(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.queue.clear();
    }

    pub fn set_norm_mode(&self, mode: NormMode, target_lufs: Option<f64>) {
        let mut guard = self.inner.lock().unwrap();
        guard.norm_mode = mode;
        if let Some(t) = target_lufs {
            if t.is_finite() {
                guard.norm_target_lufs = t.clamp(-24.0, -10.0);
            }
        }
        println!(
            "[Audio] Normalization updated: mode={}, target={} LUFS (applies from next track)",
            guard.norm_mode.as_str(),
            guard.norm_target_lufs
        );
    }

    fn build_ffmpeg_args(
        &self,
        input: &str,
        low_latency: bool,
        is_youtube: bool,
        http_headers: &[(String, String)],
        norm_mode: NormMode,
        norm_target_lufs: f64,
    ) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        if is_youtube {
            args.extend([
                "-loglevel".to_string(),
                "error".to_string(),
                "-reconnect".to_string(),
                "1".to_string(),
                "-reconnect_streamed".to_string(),
                "1".to_string(),
                "-reconnect_delay_max".to_string(),
                "5".to_string(),
                "-threads".to_string(),
                "1".to_string(),
            ]);
            if !http_headers.is_empty() {
                let mut hdr = String::new();
                for (k, v) in http_headers {
                    hdr.push_str(k);
                    hdr.push_str(": ");
                    hdr.push_str(v);
                    hdr.push_str("\r\n");
                }
                args.push("-headers".to_string());
                args.push(hdr);
            }
        } else if low_latency {
            args.extend([
                "-loglevel".to_string(),
                "error".to_string(),
                "-probesize".to_string(),
                "262144".to_string(),
                "-analyzeduration".to_string(),
                "500000".to_string(),
                "-fflags".to_string(),
                "+nobuffer".to_string(),
                "-flags".to_string(),
                "low_delay".to_string(),
                "-threads".to_string(),
                "1".to_string(),
            ]);
        } else {
            args.extend(["-loglevel".to_string(), "error".to_string()]);
        }
        args.extend([
            "-i".to_string(),
            input.to_string(),
            "-vn".to_string(),
        ]);
        match norm_mode {
            NormMode::Off => {}
            NormMode::Loudnorm => {
                args.push("-af".to_string());
                args.push(format!("loudnorm=I={norm_target_lufs:.1}:TP=-2.0:LRA=11"));
            }
            NormMode::Dynaudnorm => {
                args.push("-af".to_string());
                args.push("dynaudnorm=f=150:g=15:p=0.95:m=3.0".to_string());
            }
        }
        args.extend([
            "-f".to_string(),
            "s16be".to_string(),
            "-ar".to_string(),
            self.cfg.sample_rate.to_string(),
            "-ac".to_string(),
            CHANNELS.to_string(),
            "pipe:1".to_string(),
        ]);
        args
    }

    fn spawn_ffmpeg_for_track(self: &Arc<Self>, track: Track, gen: u64, low_latency: bool) {
        self.spawn_ffmpeg_for_track_inner(track, gen, low_latency, true, true);
    }

    fn spawn_ffmpeg_for_track_inner(
        self: &Arc<Self>,
        track: Track,
        gen: u64,
        low_latency: bool,
        allow_norm: bool,
        allow_cache: bool,
    ) {
        let engine = Arc::clone(self);
        let yt_page_url = track.url.strip_prefix(YOUTUBE_URL_PREFIX).map(String::from);
        let is_youtube = yt_page_url.is_some();
        let ffmpeg_path = self.cfg.ffmpeg_path.clone();
        let ytdlp_path = self.cfg.ytdlp_path.clone();
        let (norm_mode, norm_target_lufs) = {
            let mut guard = self.inner.lock().unwrap();
            let mode = if allow_norm {
                guard.norm_mode
            } else {
                NormMode::Off
            };
            if guard.generation == gen {
                guard.active_track_norm_mode = mode;
            }
            (mode, guard.norm_target_lufs)
        };

        let handle = tokio::spawn(async move {
            let mut used_cache = false;
            let (input_url, headers) = if let Some(ref page_url) = yt_page_url {
                let cached = if allow_cache {
                    engine.yt_stream_cache.get(page_url)
                } else {
                    None
                };
                if let Some(info) = cached {
                    used_cache = true;
                    println!("[Perf] yt-dlp stream cache HIT");
                    (info.url, info.headers)
                } else {
                    match resolve_single_youtube_video(&ytdlp_path, page_url).await {
                        Ok((resolved_track, info)) => {
                            let alias = resolved_track.url.strip_prefix(YOUTUBE_URL_PREFIX);
                            engine
                                .yt_stream_cache
                                .put_with_aliases(page_url, alias, info.clone());
                            (info.url, info.headers)
                        }
                        Err(err) => {
                            eprintln!("[yt-dlp] {err}");
                            let mut guard = engine.inner.lock().unwrap();
                            if guard.generation == gen {
                                guard.ffmpeg_ended = true;
                            }
                            return;
                        }
                    }
                }
            } else {
                (track.url.clone(), Vec::new())
            };

            {
                let guard = engine.inner.lock().unwrap();
                if guard.generation != gen {
                    return;
                }
            }

            let args = engine.build_ffmpeg_args(
                &input_url,
                low_latency,
                is_youtube,
                &headers,
                norm_mode,
                norm_target_lufs,
            );

            let mut child = match Command::new(&ffmpeg_path)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("[ffmpeg] Failed to spawn ({}): {err}", ffmpeg_path.display());
                    let mut guard = engine.inner.lock().unwrap();
                    if guard.generation == gen {
                        guard.ffmpeg_ended = true;
                    }
                    return;
                }
            };

            if let Some(stderr) = child.stderr.take() {
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stderr).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            eprintln!("[ffmpeg] {trimmed}");
                        }
                    }
                });
            }

            let mut stdout = match child.stdout.take() {
                Some(s) => s,
                None => return,
            };

            let mut read_buf = vec![0u8; 16384];
            let mut emitted_bytes: u64 = 0;

            loop {
                // Backpressure when buffer is full (register Notified before locking to avoid lost wakeups)
                loop {
                    let notified = engine.buf_notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let (stale, full) = {
                        let guard = engine.inner.lock().unwrap();
                        (
                            guard.generation != gen,
                            guard.pcm_buf.len() >= engine.max_pcm_buffer,
                        )
                    };
                    if stale {
                        let _ = child.kill().await;
                        return;
                    }
                    if !full {
                        break;
                    }
                    notified.await;
                }

                match stdout.read(&mut read_buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        emitted_bytes += n as u64;
                        let stale = {
                            let mut guard = engine.inner.lock().unwrap();
                            if guard.generation != gen {
                                true
                            } else {
                                if !guard.first_pcm_logged {
                                    if let Some(started) = guard.play_requested_at {
                                        guard.first_pcm_logged = true;
                                        println!(
                                            "[Perf] ffmpeg first PCM: +{}ms ({}B, lowLatency={})",
                                            started.elapsed().as_millis(),
                                            n,
                                            low_latency
                                        );
                                    }
                                }
                                guard.pcm_buf.extend(&read_buf[..n]);
                                false
                            }
                        };
                        if stale {
                            let _ = child.kill().await;
                            return;
                        }
                    }
                    Err(err) => {
                        eprintln!("[ffmpeg] stdout read error: {err}");
                        break;
                    }
                }
            }

            let status = child.wait().await.ok();
            let code = status.and_then(|s| s.code()).unwrap_or(-1);

            let retry_plan = {
                let mut guard = engine.inner.lock().unwrap();
                if guard.generation != gen {
                    return;
                }
                let still_active = guard.state != PlayerState::Stopped
                    && guard
                        .current_track
                        .as_ref()
                        .map(|t| t.id == track.id)
                        .unwrap_or(false);
                if emitted_bytes == 0 && still_active {
                    if is_youtube && used_cache && allow_cache {
                        if let Some(ref page_url) = yt_page_url {
                            engine.yt_stream_cache.invalidate(page_url);
                        }
                        Some((low_latency, allow_norm, false, "cached YouTube URL expired"))
                    } else if !is_youtube && low_latency {
                        Some((false, allow_norm, allow_cache, "low-latency probe"))
                    } else if allow_norm && norm_mode != NormMode::Off {
                        Some((false, false, allow_cache, "normalization filter"))
                    } else {
                        guard.ffmpeg_ended = true;
                        None
                    }
                } else {
                    guard.ffmpeg_ended = true;
                    None
                }
            };

            if let Some((next_low, next_norm, next_cache, reason)) = retry_plan {
                eprintln!(
                    "[ffmpeg] Returned 0 bytes during {reason} (exit {code}), retrying (low_latency={next_low}, norm={next_norm}, cache={next_cache})..."
                );
                engine.spawn_ffmpeg_for_track_inner(track, gen, next_low, next_norm, next_cache);
            }
        });

        let mut guard = self.inner.lock().unwrap();
        if guard.generation == gen {
            guard.ffmpeg_abort = Some(handle.abort_handle());
        } else {
            handle.abort();
        }
    }

    fn spawn_pacer(engine: Arc<Self>) {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(engine.cfg.tick_ms));
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let chunk_bytes = engine.cfg.chunk_bytes;

            loop {
                ticker.tick().await;
                let mut trigger_next = false;
                let mut notify_reader = false;

                {
                    let mut guard = engine.inner.lock().unwrap();
                    let mut out_chunk = engine.silence_chunk.clone();
                    let mut wrote_audio = false;

                    if guard.state == PlayerState::Playing {
                        let active_norm = guard.active_track_norm_mode;
                        let intro_gain = intro_soft_start_gain(
                            guard.elapsed_bytes,
                            engine.cfg.byte_rate,
                            active_norm,
                        );
                        let target_gain = volume_pct_to_gain(guard.volume_pct) * intro_gain;
                        let start_gain = if guard.elapsed_bytes == 0 && active_norm != NormMode::Off {
                            target_gain
                        } else {
                            guard.last_applied_gain
                        };
                        if guard.pcm_buf.len() >= chunk_bytes {
                            let raw = drain_pcm(&mut guard.pcm_buf, chunk_bytes);
                            out_chunk = apply_volume_s16be(
                                &raw,
                                start_gain,
                                target_gain,
                                &mut guard.dither_rng,
                                &engine.silence_chunk,
                            );
                            guard.last_applied_gain = target_gain;
                            guard.elapsed_bytes += chunk_bytes as u64;
                            wrote_audio = true;
                        } else if guard.ffmpeg_ended {
                            if !guard.pcm_buf.is_empty() {
                                let raw = drain_pcm(&mut guard.pcm_buf, chunk_bytes);
                                out_chunk = apply_volume_s16be(
                                    &raw,
                                    start_gain,
                                    target_gain,
                                    &mut guard.dither_rng,
                                    &engine.silence_chunk,
                                );
                                guard.last_applied_gain = target_gain;
                                guard.elapsed_bytes += chunk_bytes as u64;
                                wrote_audio = true;
                            } else {
                                guard.ffmpeg_ended = false;
                                trigger_next = true;
                            }
                        }
                        if guard.pcm_buf.len() < engine.low_pcm_buffer {
                            notify_reader = true;
                        }
                    }

                    let has_clients = !guard.live_clients.is_empty();
                    if wrote_audio && !guard.first_write_logged && has_clients {
                        if let Some(started) = guard.play_requested_at {
                            guard.first_write_logged = true;
                            println!(
                                "[Perf] first PCM written to DLNA client: +{}ms",
                                started.elapsed().as_millis()
                            );
                        }
                    }
                    if guard.state == PlayerState::Paused && has_clients {
                        if let Some(paused_at) = guard.pause_requested_at.take() {
                            println!(
                                "[Perf] pause -> silence written to DLNA client: +{}ms",
                                paused_at.elapsed().as_millis()
                            );
                        }
                    }

                    let mut dead_ids = Vec::new();
                    let mut backpressure_log: Option<(String, u64)> = None;
                    for (&id, client) in guard.live_clients.iter_mut() {
                        let to_send = if engine.cfg.stream_mode != DlnaStreamMode::Chunked {
                            if client.bytes_sent >= LIVE_CONTENT_LENGTH {
                                dead_ids.push(id);
                                continue;
                            }
                            let remaining = (LIVE_CONTENT_LENGTH - client.bytes_sent) as usize;
                            if remaining < out_chunk.len() {
                                out_chunk.slice(0..remaining)
                            } else {
                                out_chunk.clone()
                            }
                        } else {
                            out_chunk.clone()
                        };

                        match client.tx.try_send(to_send.clone()) {
                            Ok(()) => {
                                client.bytes_sent += to_send.len() as u64;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                dead_ids.push(id);
                            }
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                // Client stalled; skip chunk to keep live pacing
                                client.skipped_ticks += 1;
                                backpressure_log = Some((client.ip.clone(), client.skipped_ticks));
                            }
                        }
                    }

                    if let Some((ip, skipped)) = backpressure_log {
                        let should_log = guard
                            .last_backpressure_log_at
                            .map(|t| t.elapsed() > Duration::from_secs(5))
                            .unwrap_or(true);
                        if should_log {
                            guard.last_backpressure_log_at = Some(Instant::now());
                            eprintln!(
                                "[Backpressure] skipping write to {ip} (queue_cap={} chunks, skipped={skipped})",
                                engine.client_queue_chunks
                            );
                        }
                    }

                    for id in dead_ids {
                        if let Some(c) = guard.live_clients.remove(&id) {
                            println!("[DLNA Stream] Client disconnected: {}", c.ip);
                        }
                    }
                }

                if notify_reader {
                    engine.buf_notify.notify_waiters();
                }
                if trigger_next {
                    let eng = Arc::clone(&engine);
                    tokio::spawn(async move {
                        eng.play_next().await;
                    });
                }
            }
        });
    }
}

fn drain_pcm(buf: &mut VecDeque<u8>, need: usize) -> Vec<u8> {
    let mut out = vec![0u8; need];
    let take = need.min(buf.len());
    for byte in out.iter_mut().take(take) {
        if let Some(b) = buf.pop_front() {
            *byte = b;
        }
    }
    out
}

fn apply_volume_s16be(
    buf: &[u8],
    start_gain: f64,
    end_gain: f64,
    rng: &mut DitherRng,
    silence: &Bytes,
) -> Bytes {
    // 100% (0.0 dB) steady: bit-perfect passthrough without dithering
    if start_gain >= 0.999_999 && end_gain >= 0.999_999 {
        return Bytes::copy_from_slice(buf);
    }
    // 0% (mute) steady: pure silence without dither noise floor
    if start_gain <= 0.0 && end_gain <= 0.0 {
        return silence.clone();
    }
    let mut out = vec![0u8; buf.len()];
    let frames = buf.len() / 4; // stereo s16be = 4 bytes per frame
    let ramp = (end_gain - start_gain).abs() > 1e-7 && frames > 1;
    let denom = if frames > 1 { (frames - 1) as f64 } else { 1.0 };

    for f in 0..frames {
        let gain = if ramp {
            start_gain + (end_gain - start_gain) * (f as f64 / denom)
        } else {
            end_gain
        };
        let base = f * 4;
        for ch in 0..2 {
            let i = base + ch * 2;
            let s = i16::from_be_bytes([buf[i], buf[i + 1]]) as f64;
            let dithered = s * gain + rng.next_tpdf();
            let scaled = dithered.round().clamp(-32768.0, 32767.0) as i16;
            let be = scaled.to_be_bytes();
            out[i] = be[0];
            out[i + 1] = be[1];
        }
    }
    Bytes::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_volume_pct_to_gain_log_curve() {
        assert_eq!(volume_pct_to_gain(0.0), 0.0);
        assert_eq!(volume_pct_to_gain(100.0), 1.0);
        assert_eq!(volume_pct_to_gain(f64::NAN), 0.0);
        // 50% -> -24.0 dB -> 10^(-24/20) = 0.0630957...
        let g50 = volume_pct_to_gain(50.0);
        assert!((g50 - 0.0630957).abs() < 1e-4, "g50={g50}");
        // 75% -> -12.0 dB -> 10^(-12/20) = 0.2511886...
        let g75 = volume_pct_to_gain(75.0);
        assert!((g75 - 0.2511886).abs() < 1e-4, "g75={g75}");
        assert!(volume_pct_to_gain(1.0) > 0.0);
    }

    #[test]
    fn test_apply_volume_s16be_bypass_mute_and_dither() {
        let mut rng = DitherRng::new(42);
        let silence = Bytes::from(vec![0u8; 8]);
        let mut raw = Vec::new();
        for s in [1000i16, -1000, 32767, -32768] {
            raw.extend_from_slice(&s.to_be_bytes());
        }

        // 100% bit-perfect passthrough
        let pass = apply_volume_s16be(&raw, 1.0, 1.0, &mut rng, &silence);
        assert_eq!(&pass[..], &raw[..]);

        // 0% pure silence
        let muted = apply_volume_s16be(&raw, 0.0, 0.0, &mut rng, &silence);
        assert!(muted.iter().all(|&b| b == 0));

        // Low volume with TPDF dither: constant input should produce slight +/-1 LSB variation around target
        let mut const_buf = Vec::with_capacity(2000);
        for _ in 0..1000 {
            const_buf.extend_from_slice(&1000i16.to_be_bytes());
        }
        let gain = volume_pct_to_gain(25.0); // -36 dB -> ~15.85 LSB
        let out = apply_volume_s16be(&const_buf, gain, gain, &mut rng, &silence);
        let mut min_s = i16::MAX;
        let mut max_s = i16::MIN;
        let mut sum: i64 = 0;
        for chunk in out.as_chunks::<2>().0 {
            let v = i16::from_be_bytes([chunk[0], chunk[1]]);
            min_s = min_s.min(v);
            max_s = max_s.max(v);
            sum += v as i64;
        }
        let mean = sum as f64 / 1000.0;
        let expected = 1000.0 * gain;
        assert!((mean - expected).abs() < 0.25, "mean={mean}, expected={expected}");
        assert!(max_s > min_s, "expected TPDF dither spread, got min={min_s} max={max_s}");

        // Gain ramp smoothing: 0.0 -> 1.0 should ramp smoothly across stereo frames
        let ramped = apply_volume_s16be(&const_buf, 0.0, 1.0, &mut rng, &silence);
        let first_l = i16::from_be_bytes([ramped[0], ramped[1]]);
        let last_l = i16::from_be_bytes([ramped[1996], ramped[1997]]);
        assert!(first_l.abs() <= 2, "expected ramp start near 0, got {first_l}");
        assert!((last_l - 1000).abs() <= 2, "expected ramp end near 1000, got {last_l}");
    }
}
