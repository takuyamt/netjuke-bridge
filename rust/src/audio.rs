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

use crate::config::{
    lock_or_recover, AppConfig, DlnaStreamMode, NormMode, CHANNELS, FRAME_BYTES,
    LIVE_CONTENT_LENGTH,
};
use crate::dsp::{
    apply_volume_s16be, drain_pcm, intro_soft_start_gain, volume_pct_to_gain, DitherRng,
};
use crate::nasne::{find_tracks_by_ids, get_all_tracks, CatalogMap, Track};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatMode {
    Off,
    All,
    One,
}

impl RepeatMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RepeatMode::Off => "off",
            RepeatMode::All => "all",
            RepeatMode::One => "one",
        }
    }

    pub fn parse_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(RepeatMode::Off),
            "all" => Some(RepeatMode::All),
            "one" => Some(RepeatMode::One),
            _ => None,
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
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

struct PlayerInner {
    state: PlayerState,
    current_track: Option<Track>,
    queue: VecDeque<Track>,
    history: VecDeque<Track>,
    volume_pct: f64,
    last_applied_gain: f64,
    dither_rng: DitherRng,
    shuffle: bool,
    repeat_mode: RepeatMode,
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
    pub repeat_mode: RepeatMode,
    pub norm_mode: NormMode,
    pub norm_target_lufs: f64,
    pub queue: Vec<Track>,
    pub queue_count: usize,
    pub history: Vec<Track>,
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
                repeat_mode: RepeatMode::Off,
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
        let guard = lock_or_recover(&self.inner);
        !guard.live_clients.is_empty()
    }

    pub fn last_stream_client_ip(&self) -> String {
        let guard = lock_or_recover(&self.inner);
        guard.last_stream_client_ip.clone()
    }

    pub fn snapshot(&self) -> PlayerSnapshot {
        let guard = lock_or_recover(&self.inner);
        PlayerSnapshot {
            state: guard.state,
            buffering: guard.state == PlayerState::Playing && !guard.first_pcm_logged,
            current_track: guard.current_track.clone(),
            elapsed_sec: guard.elapsed_bytes / (self.cfg.byte_rate as u64),
            volume_pct: guard.volume_pct.round() as u32,
            shuffle: guard.shuffle,
            repeat_mode: guard.repeat_mode,
            norm_mode: guard.norm_mode,
            norm_target_lufs: guard.norm_target_lufs,
            queue: guard.queue.iter().take(50).cloned().collect(),
            queue_count: guard.queue.len(),
            history: guard.history.iter().rev().take(50).cloned().collect(),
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

        let mut guard = lock_or_recover(&self.inner);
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
        let mut guard = lock_or_recover(&self.inner);
        if let Some(c) = guard.live_clients.remove(&id) {
            println!("[DLNA Stream] Client disconnected: {}", c.ip);
        }
    }

    pub fn play_track(self: &Arc<Self>, track: Track, push_history: bool) {
        if track.url.is_empty() {
            return;
        }
        let gen = {
            let mut guard = lock_or_recover(&self.inner);
            if push_history {
                if let Some(prev) = guard.current_track.take() {
                    if !prev.url.starts_with("live:") {
                        guard.history.push_back(prev);
                        while guard.history.len() > 50 {
                            guard.history.pop_front();
                        }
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

    /// Start a generic live PCM input source (e.g. AirPlay, Bluetooth/WASAPI).
    /// Returns the `generation` token; callers pass it to `push_live_pcm`, `flush_live_pcm`,
    /// `update_live_track_meta`, and `stop_live_source`.
    pub fn start_live_source(&self, track: Track) -> u64 {
        let gen = {
            let mut guard = lock_or_recover(&self.inner);
            if let Some(prev) = guard.current_track.take() {
                if !prev.url.starts_with("live:") {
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
            // Live PCM sources are already mastered/volume-controlled by sender; disable intro attenuation.
            guard.active_track_norm_mode = NormMode::Off;
            guard.elapsed_bytes = 0;
            guard.play_requested_at = Some(Instant::now());
            guard.first_pcm_logged = false;
            guard.first_write_logged = false;
            guard.pause_requested_at = None;
            guard.generation
        };
        self.buf_notify.notify_waiters();
        println!(
            "[Player] Live source started: {} ({})",
            track.title, track.format
        );
        gen
    }

    /// Push big-endian 16-bit stereo PCM (`s16be`, 4-byte aligned frames) from an active live source.
    /// Returns `false` if this source has been superseded or stopped.
    pub fn push_live_pcm(&self, gen: u64, pcm_s16be: &[u8]) -> bool {
        let aligned_len = (pcm_s16be.len() / FRAME_BYTES) * FRAME_BYTES;
        if aligned_len == 0 {
            return true;
        }
        let mut guard = lock_or_recover(&self.inner);
        if guard.generation != gen || guard.state == PlayerState::Stopped {
            return false;
        }
        if !guard.first_pcm_logged {
            guard.first_pcm_logged = true;
            if let Some(started) = guard.play_requested_at {
                println!(
                    "[Perf] Live source first PCM: +{}ms ({}B)",
                    started.elapsed().as_millis(),
                    aligned_len
                );
            }
        }
        // Keep live buffer bounded (~0.6s) to absorb clock drift without growing latency
        let live_cap = ((self.cfg.byte_rate * 3) / 5 / FRAME_BYTES) * FRAME_BYTES;
        guard.pcm_buf.extend(&pcm_s16be[..aligned_len]);
        if guard.pcm_buf.len() > live_cap {
            let excess = ((guard.pcm_buf.len() - live_cap) / FRAME_BYTES) * FRAME_BYTES;
            guard.pcm_buf.drain(..excess);
        }
        true
    }

    /// Clear buffered PCM for an active live source (e.g. AirPlay FLUSH on pause/skip).
    pub fn flush_live_pcm(&self, gen: u64) {
        let mut guard = lock_or_recover(&self.inner);
        if guard.generation == gen {
            guard.pcm_buf.clear();
        }
    }

    /// Update Now Playing metadata (title / artist / album) for an active live source.
    pub fn update_live_track_meta(
        &self,
        gen: u64,
        title: Option<String>,
        artist: Option<String>,
        album: Option<String>,
    ) {
        let mut guard = lock_or_recover(&self.inner);
        if guard.generation != gen {
            return;
        }
        if let Some(ref mut t) = guard.current_track {
            if let Some(v) = title.filter(|s| !s.trim().is_empty()) {
                t.title = v;
            }
            if let Some(v) = artist.filter(|s| !s.trim().is_empty()) {
                t.artist = v;
            }
            if let Some(v) = album.filter(|s| !s.trim().is_empty()) {
                t.album = v;
            }
        }
    }

    /// Stop an active live source if it is still the current generation.
    /// Returns `true` if this call actually stopped the active source.
    pub fn stop_live_source(&self, gen: u64) -> bool {
        let mut guard = lock_or_recover(&self.inner);
        if guard.generation != gen {
            return false;
        }
        guard.generation = guard.generation.wrapping_add(1);
        guard.pcm_buf.clear();
        guard.ffmpeg_ended = false;
        guard.state = PlayerState::Stopped;
        guard.current_track = None;
        guard.elapsed_bytes = 0;
        guard.first_pcm_logged = false;
        guard.first_write_logged = false;
        println!("[Player] Live source stopped");
        true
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
            let guard = lock_or_recover(&self.inner);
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
                    let mut guard = lock_or_recover(&self.inner);
                    guard.queue = direct.into();
                }
                self.play_track(first, true);
                return;
            }
        }
        if let Some(track_id) = opts.track_id {
            let Some((found, maybe_queue)) =
                find_tracks_by_ids(&self.catalog, &track_id, opts.queue_ids.as_deref()).await
            else {
                return;
            };
            if let Some(new_queue) = maybe_queue {
                let mut guard = lock_or_recover(&self.inner);
                guard.queue = new_queue.into();
            }
            self.play_track(found, true);
            return;
        }
        if opts.shuffle {
            {
                let mut guard = lock_or_recover(&self.inner);
                guard.shuffle = true;
            }
            let pool = get_all_tracks(&self.catalog, opts.nasne.as_deref()).await;
            if !pool.is_empty() {
                let idx = rand::thread_rng().gen_range(0..pool.len());
                self.play_track(pool[idx].clone(), true);
            }
        }
    }

    pub async fn play_next(self: &Arc<Self>, auto_advance: bool) {
        let (repeat_one_track, next_from_queue, is_shuffle) = {
            let mut guard = lock_or_recover(&self.inner);
            if auto_advance && guard.repeat_mode == RepeatMode::One {
                (guard.current_track.clone(), None, false)
            } else {
                if guard.repeat_mode == RepeatMode::All {
                    if let Some(cur) = guard.current_track.clone() {
                        guard.queue.push_back(cur);
                    }
                }
                (None, guard.queue.pop_front(), guard.shuffle)
            }
        };
        if let Some(cur) = repeat_one_track {
            self.play_track(cur, false);
            return;
        }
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
            let mut guard = lock_or_recover(&self.inner);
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
        let mut guard = lock_or_recover(&self.inner);
        if guard.state == PlayerState::Playing {
            guard.state = PlayerState::Paused;
            guard.pause_requested_at = Some(Instant::now());
        }
    }

    pub fn resume(&self) {
        let mut guard = lock_or_recover(&self.inner);
        if guard.state == PlayerState::Paused {
            guard.state = PlayerState::Playing;
            guard.pause_requested_at = None;
        }
    }

    pub fn stop(&self) {
        let mut guard = lock_or_recover(&self.inner);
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
        let mut guard = lock_or_recover(&self.inner);
        guard.volume_pct = volume_pct.clamp(0.0, 100.0);
    }

    pub fn set_shuffle(&self, shuffle: Option<bool>) {
        let mut guard = lock_or_recover(&self.inner);
        guard.shuffle = shuffle.unwrap_or(!guard.shuffle);
    }

    pub fn set_repeat_mode(&self, mode: Option<RepeatMode>) {
        let mut guard = lock_or_recover(&self.inner);
        guard.repeat_mode = mode.unwrap_or_else(|| guard.repeat_mode.cycle());
    }

    pub fn set_queue(&self, tracks: Vec<Track>) {
        let mut guard = lock_or_recover(&self.inner);
        guard.queue = tracks.into();
    }

    pub async fn add_queue(self: &Arc<Self>, track: Track) -> usize {
        self.add_tracks_to_queue(vec![track]).await
    }

    pub async fn add_tracks_to_queue(self: &Arc<Self>, tracks: Vec<Track>) -> usize {
        if tracks.is_empty() {
            return lock_or_recover(&self.inner).queue.len();
        }
        let should_start = {
            let mut guard = lock_or_recover(&self.inner);
            for t in tracks {
                guard.queue.push_back(t);
            }
            guard.state == PlayerState::Stopped
        };
        if should_start {
            self.play_next(false).await;
        } else {
            self.prefetch_next_youtube_in_queue();
        }
        let guard = lock_or_recover(&self.inner);
        guard.queue.len()
    }

    pub fn clear_queue(&self) {
        let mut guard = lock_or_recover(&self.inner);
        guard.queue.clear();
    }

    pub fn remove_queue_at(&self, index: usize) -> usize {
        let mut guard = lock_or_recover(&self.inner);
        if index < guard.queue.len() {
            guard.queue.remove(index);
        }
        guard.queue.len()
    }

    pub fn move_queue_item(&self, from: usize, to: usize) -> usize {
        let mut guard = lock_or_recover(&self.inner);
        let len = guard.queue.len();
        if from < len && to < len && from != to {
            if let Some(item) = guard.queue.remove(from) {
                guard.queue.insert(to, item);
            }
        }
        guard.queue.len()
    }

    pub fn clear_history(&self) {
        let mut guard = lock_or_recover(&self.inner);
        guard.history.clear();
    }

    pub fn set_norm_mode(&self, mode: NormMode, target_lufs: Option<f64>) {
        let mut guard = lock_or_recover(&self.inner);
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

    async fn resolve_ffmpeg_input(
        &self,
        track: &Track,
        yt_page_url: Option<&str>,
        allow_cache: bool,
    ) -> Result<(String, Vec<(String, String)>, bool), String> {
        let Some(page_url) = yt_page_url else {
            return Ok((track.url.clone(), Vec::new(), false));
        };
        if allow_cache {
            if let Some(info) = self.yt_stream_cache.get(page_url) {
                println!("[Perf] yt-dlp stream cache HIT");
                return Ok((info.url, info.headers, true));
            }
        }
        let (resolved_track, info) =
            resolve_single_youtube_video(&self.cfg.ytdlp_path, page_url).await?;
        let alias = resolved_track.url.strip_prefix(YOUTUBE_URL_PREFIX);
        self.yt_stream_cache
            .put_with_aliases(page_url, alias, info.clone());
        Ok((info.url, info.headers, false))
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
        let (norm_mode, norm_target_lufs) = {
            let mut guard = lock_or_recover(&self.inner);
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
            let (input_url, headers, used_cache) = match engine
                .resolve_ffmpeg_input(&track, yt_page_url.as_deref(), allow_cache)
                .await
            {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("[yt-dlp] {err}");
                    let mut guard = lock_or_recover(&engine.inner);
                    if guard.generation == gen {
                        guard.ffmpeg_ended = true;
                    }
                    return;
                }
            };

            {
                let guard = lock_or_recover(&engine.inner);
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
                    let mut guard = lock_or_recover(&engine.inner);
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
                        let guard = lock_or_recover(&engine.inner);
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
                            let mut guard = lock_or_recover(&engine.inner);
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
                let mut guard = lock_or_recover(&engine.inner);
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

        let mut guard = lock_or_recover(&self.inner);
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
                    let mut guard = lock_or_recover(&engine.inner);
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
                        eng.play_next(true).await;
                    });
                }
            }
        });
    }
}
