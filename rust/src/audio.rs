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
use crate::youtube::{resolve_direct_audio_stream, YOUTUBE_URL_PREFIX};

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
    tx: mpsc::Sender<Bytes>,
}

struct PlayerInner {
    state: PlayerState,
    current_track: Option<Track>,
    queue: VecDeque<Track>,
    history: VecDeque<Track>,
    volume: f64,
    shuffle: bool,
    norm_mode: NormMode,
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
}

pub struct PlayerSnapshot {
    pub state: PlayerState,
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
    inner: Mutex<PlayerInner>,
    buf_notify: Arc<Notify>,
    next_client_id: AtomicU64,
    silence_chunk: Bytes,
    max_pcm_buffer: usize,
    low_pcm_buffer: usize,
}

impl AudioEngine {
    pub fn new(cfg: Arc<AppConfig>, catalog: CatalogMap) -> Arc<Self> {
        let silence_chunk = Bytes::from(vec![0u8; cfg.chunk_bytes]);
        let max_pcm_buffer = cfg.byte_rate * 2;
        let low_pcm_buffer = cfg.byte_rate / 2;
        let init_norm_mode = cfg.norm_mode;
        let init_norm_target = cfg.norm_target_lufs;

        let engine = Arc::new(Self {
            cfg,
            catalog,
            inner: Mutex::new(PlayerInner {
                state: PlayerState::Stopped,
                current_track: None,
                queue: VecDeque::new(),
                history: VecDeque::new(),
                volume: 0.85,
                shuffle: false,
                norm_mode: init_norm_mode,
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
            }),
            buf_notify: Arc::new(Notify::new()),
            next_client_id: AtomicU64::new(1),
            silence_chunk,
            max_pcm_buffer,
            low_pcm_buffer,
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
            current_track: guard.current_track.clone(),
            elapsed_sec: guard.elapsed_bytes / (self.cfg.byte_rate as u64),
            volume_pct: (guard.volume * 100.0).round() as u32,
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
        let (tx, rx) = mpsc::channel::<Bytes>(64);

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
        let mut guard = self.inner.lock().unwrap();
        guard.volume = (volume_pct / 100.0).clamp(0.0, 1.0);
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
                args.push(format!("loudnorm=I={norm_target_lufs:.1}:TP=-1.5:LRA=11"));
            }
            NormMode::Dynaudnorm => {
                args.push("-af".to_string());
                args.push("dynaudnorm=f=150:g=15:p=0.95".to_string());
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
        self.spawn_ffmpeg_for_track_inner(track, gen, low_latency, true);
    }

    fn spawn_ffmpeg_for_track_inner(
        self: &Arc<Self>,
        track: Track,
        gen: u64,
        low_latency: bool,
        allow_norm: bool,
    ) {
        let engine = Arc::clone(self);
        let yt_page_url = track.url.strip_prefix(YOUTUBE_URL_PREFIX).map(String::from);
        let is_youtube = yt_page_url.is_some();
        let ffmpeg_path = self.cfg.ffmpeg_path.clone();
        let ytdlp_path = self.cfg.ytdlp_path.clone();
        let (norm_mode, norm_target_lufs) = {
            let guard = self.inner.lock().unwrap();
            let mode = if allow_norm {
                guard.norm_mode
            } else {
                NormMode::Off
            };
            (mode, guard.norm_target_lufs)
        };

        let handle = tokio::spawn(async move {
            let (input_url, headers) = if let Some(ref page_url) = yt_page_url {
                match resolve_direct_audio_stream(&ytdlp_path, page_url).await {
                    Ok(info) => (info.url, info.headers),
                    Err(err) => {
                        eprintln!("[yt-dlp] {err}");
                        let mut guard = engine.inner.lock().unwrap();
                        if guard.generation == gen {
                            guard.ffmpeg_ended = true;
                        }
                        return;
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
                    if !is_youtube && low_latency {
                        Some((false, allow_norm, "low-latency probe"))
                    } else if allow_norm && norm_mode != NormMode::Off {
                        Some((false, false, "normalization filter"))
                    } else {
                        guard.ffmpeg_ended = true;
                        None
                    }
                } else {
                    guard.ffmpeg_ended = true;
                    None
                }
            };

            if let Some((next_low, next_norm, reason)) = retry_plan {
                eprintln!(
                    "[ffmpeg] Returned 0 bytes during {reason} (exit {code}), retrying (low_latency={next_low}, norm={next_norm})..."
                );
                engine.spawn_ffmpeg_for_track_inner(track, gen, next_low, next_norm);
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
                        if guard.pcm_buf.len() >= chunk_bytes {
                            let raw = drain_pcm(&mut guard.pcm_buf, chunk_bytes);
                            out_chunk = apply_volume_s16be(&raw, guard.volume, &engine.silence_chunk);
                            guard.elapsed_bytes += chunk_bytes as u64;
                            wrote_audio = true;
                        } else if guard.ffmpeg_ended {
                            if !guard.pcm_buf.is_empty() {
                                let raw = drain_pcm(&mut guard.pcm_buf, chunk_bytes);
                                out_chunk =
                                    apply_volume_s16be(&raw, guard.volume, &engine.silence_chunk);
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
                                // Client stalled; drop chunk to keep live pacing
                            }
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

fn apply_volume_s16be(buf: &[u8], vol: f64, silence: &Bytes) -> Bytes {
    if vol >= 0.999 {
        return Bytes::copy_from_slice(buf);
    }
    if vol <= 0.001 {
        return silence.clone();
    }
    let mut out = vec![0u8; buf.len()];
    let mut i = 0;
    while i + 1 < buf.len() {
        let s = i16::from_be_bytes([buf[i], buf[i + 1]]) as f64;
        let scaled = (s * vol).round().clamp(-32768.0, 32767.0) as i16;
        let be = scaled.to_be_bytes();
        out[i] = be[0];
        out[i + 1] = be[1];
        i += 2;
    }
    Bytes::from(out)
}
