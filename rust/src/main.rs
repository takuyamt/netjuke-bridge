mod audio;
mod automation;
mod config;
mod nasne;
mod remo;
mod ssdp;
mod xml_util;
mod youtube;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;

use crate::audio::AudioEngine;
use crate::automation::{AutomationRunner, AutomationStartOptions};
use crate::config::{AppConfig, DlnaStreamMode, FRIENDLY_NAME, LIVE_CONTENT_LENGTH};
use crate::nasne::{create_catalog, get_all_tracks, get_nasne_statuses, index_all_nasnes, CatalogMap};
use crate::remo::RemoClient;
use crate::ssdp::{spawn_ssdp, DlnaEvent};
use crate::xml_util::{
    build_didl, device_desc_xml, extract_xml_tag, soap_envelope, xml_escape, CDS_SCPD_XML,
    CM_SCPD_XML,
};
use crate::youtube::{YoutubeBookmarkStore, YoutubeStreamCache};

const EMBEDDED_INDEX_HTML: &str = include_str!("../../public/index.html");

struct AppState {
    cfg: Arc<AppConfig>,
    catalog: CatalogMap,
    http_client: reqwest::Client,
    audio: Arc<AudioEngine>,
    remo: Arc<RemoClient>,
    automation: Arc<AutomationRunner>,
    yt_bookmarks: Arc<YoutubeBookmarkStore>,
    yt_stream_cache: Arc<YoutubeStreamCache>,
    dlna_tx: broadcast::Sender<DlnaEvent>,
}

struct ClientGuard {
    audio: Arc<AudioEngine>,
    client_id: u64,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.audio.unregister_client(self.client_id);
    }
}

#[tokio::main]
async fn main() {
    let cfg = Arc::new(AppConfig::from_env());
    let http_client = reqwest::Client::new();
    let catalog = create_catalog();
    let (dlna_tx, _) = broadcast::channel::<DlnaEvent>(256);
    let yt_stream_cache = YoutubeStreamCache::new();
    let audio = AudioEngine::new(
        Arc::clone(&cfg),
        Arc::clone(&catalog),
        Arc::clone(&yt_stream_cache),
    );
    let remo = RemoClient::new(cfg.remo_config_path.clone(), http_client.clone());
    let automation = AutomationRunner::new(Arc::clone(&remo), dlna_tx.clone(), Arc::clone(&audio));
    let yt_bookmarks = YoutubeBookmarkStore::new(cfg.youtube_bookmarks_path.clone());

    let state = Arc::new(AppState {
        cfg: Arc::clone(&cfg),
        catalog: Arc::clone(&catalog),
        http_client: http_client.clone(),
        audio,
        remo,
        automation,
        yt_bookmarks,
        yt_stream_cache,
        dlna_tx: dlna_tx.clone(),
    });

    let app = Router::new()
        .route("/", get(get_index))
        // REST API
        .route("/api/status", get(api_status))
        .route("/api/artists", get(api_artists))
        .route("/api/albums", get(api_albums))
        .route("/api/tracks", get(api_tracks))
        .route("/api/play", post(api_play))
        .route("/api/queue/add", post(api_queue_add))
        .route("/api/queue/clear", post(api_queue_clear))
        .route("/api/control", post(api_control))
        .route("/api/reindex", post(api_reindex))
        .route("/api/shutdown", post(api_shutdown))
        // YouTube API
        .route("/api/youtube/play", post(api_youtube_play))
        .route("/api/youtube/queue", post(api_youtube_queue))
        .route("/api/youtube/bookmarks", get(api_youtube_bookmarks_get).post(api_youtube_bookmarks_add))
        .route("/api/youtube/bookmarks/:id", delete(api_youtube_bookmarks_delete))
        // Automation & Remo API
        .route("/api/automation/status", get(api_automation_status))
        .route("/api/automation/start", post(api_automation_start))
        .route("/api/automation/cancel", post(api_automation_cancel))
        .route("/api/remo/config", get(api_remo_config_get).post(api_remo_config_post))
        .route("/api/remo/learn", post(api_remo_learn))
        .route("/api/remo/test", post(api_remo_test))
        // DLNA Endpoints
        .route("/description.xml", get(dlna_description))
        .route("/ContentDirectory.xml", get(dlna_cds_scpd))
        .route("/ConnectionManager.xml", get(dlna_cm_scpd))
        .route("/upnp/control/ContentDirectory", post(dlna_cds_control))
        .route("/upnp/control/ConnectionManager", post(dlna_cm_control))
        .route("/stream/live.pcm", get(dlna_stream_get).head(dlna_stream_head))
        .layer(middleware::from_fn(log_non_api_requests))
        .with_state(Arc::clone(&state));

    let bind_addr = SocketAddr::from(([0, 0, 0, 0], cfg.http_port));
    let listener = TcpListener::bind(bind_addr)
        .await
        .unwrap_or_else(|e| panic!("Failed to bind {bind_addr}: {e}"));

    println!(
        "Netjuke-Bridge (Rust) running at http://{}:{}/",
        cfg.local_ip, cfg.http_port
    );
    println!("Web UI: http://localhost:{}/", cfg.http_port);
    println!(
        "[Audio] MODE={}, SAMPLE_RATE={}, TICK_MS={}, CHUNK_BYTES={}, PREFILL_MS={} ({}B), NORM={} ({} LUFS), FFMPEG={}, YTDLP={} (available={})",
        cfg.stream_mode.as_str(),
        cfg.sample_rate,
        cfg.tick_ms,
        cfg.chunk_bytes,
        cfg.prefill_ms,
        cfg.prefill_bytes,
        cfg.norm_mode.as_str(),
        cfg.norm_target_lufs,
        cfg.ffmpeg_path.display(),
        cfg.ytdlp_path.display(),
        cfg.ytdlp_available
    );

    spawn_ssdp(Arc::clone(&cfg), dlna_tx);
    index_all_nasnes(&catalog, &http_client);
    spawn_youtube_bookmark_warmup(Arc::clone(&state));

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("HTTP server error");
}

fn client_ip_str(addr: SocketAddr) -> String {
    match addr.ip() {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(|v4| v4.to_string())
            .unwrap_or_else(|| v6.to_string()),
    }
}

async fn log_non_api_requests(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let is_api = path.starts_with("/api/") || path == "/";
    let resp = next.run(req).await;
    if !is_api {
        println!("[HTTP] {} {} -> {}", method, path, resp.status());
    }
    resp
}

async fn get_index() -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    for candidate in ["public/index.html", "../public/index.html"] {
        if Path::new(candidate).exists() {
            if let Ok(content) = tokio::fs::read_to_string(candidate).await {
                return (headers, Html(content));
            }
        }
    }
    (headers, Html(EMBEDDED_INDEX_HTML.to_string()))
}

async fn api_status(State(st): State<Arc<AppState>>) -> Json<Value> {
    let snap = st.audio.snapshot();
    let nasnes = get_nasne_statuses(&st.catalog).await;
    Json(json!({
        "localIp": st.cfg.local_ip.to_string(),
        "port": st.cfg.http_port,
        "friendlyName": FRIENDLY_NAME,
        "streamMode": st.cfg.stream_mode.as_str(),
        "sampleRate": st.cfg.sample_rate,
        "connectedClients": snap.connected_clients,
        "state": snap.state.as_str(),
        "buffering": snap.buffering,
        "currentTrack": snap.current_track,
        "elapsedSec": snap.elapsed_sec,
        "volume": snap.volume_pct,
        "shuffle": snap.shuffle,
        "normMode": snap.norm_mode.as_str(),
        "normTargetLufs": snap.norm_target_lufs,
        "queue": snap.queue,
        "queueCount": snap.queue_count,
        "automation": st.automation.get_status(),
        "remoReady": st.remo.is_ready(false),
        "remoConfigured": st.remo.is_configured(),
        "remoVolKeys": {
            "volUp": st.remo.has_key("vol_up"),
            "volDown": st.remo.has_key("vol_down"),
            "mute": st.remo.has_key("mute"),
        },
        "ytdlpAvailable": st.cfg.ytdlp_available,
        "lastStreamClientIp": snap.last_stream_client_ip,
        "nasnes": nasnes,
    }))
}

#[derive(Deserialize)]
struct NasneQuery {
    nasne: Option<String>,
}

async fn api_artists(
    State(st): State<Arc<AppState>>,
    Query(q): Query<NasneQuery>,
) -> Json<Value> {
    let list = get_all_tracks(&st.catalog, q.nasne.as_deref()).await;
    let mut map: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
    for t in list {
        let name = if t.artist.is_empty() {
            "(不明なアーティスト)".to_string()
        } else {
            t.artist
        };
        let album = if t.album.is_empty() {
            "(不明なアルバム)".to_string()
        } else {
            t.album
        };
        let entry = map.entry(name).or_insert_with(|| (0, HashSet::new()));
        entry.0 += 1;
        entry.1.insert(album);
    }
    let mut artists: Vec<(String, usize, usize)> = map
        .into_iter()
        .map(|(name, (tc, albums))| (name, tc, albums.len()))
        .collect();
    artists.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    let json_list: Vec<Value> = artists
        .into_iter()
        .map(|(name, track_count, album_count)| {
            json!({ "name": name, "trackCount": track_count, "albumCount": album_count })
        })
        .collect();
    Json(json!({ "artists": json_list }))
}

#[derive(Deserialize)]
struct AlbumsQuery {
    nasne: Option<String>,
    artist: Option<String>,
}

async fn api_albums(
    State(st): State<Arc<AppState>>,
    Query(q): Query<AlbumsQuery>,
) -> Json<Value> {
    let mut list = get_all_tracks(&st.catalog, q.nasne.as_deref()).await;
    if let Some(artist) = q.artist.as_deref().filter(|s| !s.is_empty()) {
        list.retain(|t| {
            let a = if t.artist.is_empty() { "(不明なアーティスト)" } else { &t.artist };
            a == artist
        });
    }
    let mut map: HashMap<String, (String, usize)> = HashMap::new();
    for t in list {
        let album = if t.album.is_empty() {
            "(不明なアルバム)".to_string()
        } else {
            t.album
        };
        let artist = if t.artist.is_empty() {
            "(不明なアーティスト)".to_string()
        } else {
            t.artist
        };
        let entry = map.entry(album).or_insert_with(|| (artist, 0));
        entry.1 += 1;
    }
    let mut albums: Vec<(String, String, usize)> = map
        .into_iter()
        .map(|(name, (artist, tc))| (name, artist, tc))
        .collect();
    albums.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    let json_list: Vec<Value> = albums
        .into_iter()
        .map(|(name, artist, track_count)| {
            json!({ "name": name, "artist": artist, "trackCount": track_count })
        })
        .collect();
    Json(json!({ "albums": json_list }))
}

#[derive(Deserialize)]
struct TracksQuery {
    nasne: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    q: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

async fn api_tracks(
    State(st): State<Arc<AppState>>,
    Query(q): Query<TracksQuery>,
) -> Json<Value> {
    let mut list = get_all_tracks(&st.catalog, q.nasne.as_deref()).await;
    if let Some(artist) = q.artist.as_deref().filter(|s| !s.is_empty()) {
        list.retain(|t| {
            let a = if t.artist.is_empty() { "(不明なアーティスト)" } else { &t.artist };
            a == artist
        });
    }
    if let Some(album) = q.album.as_deref().filter(|s| !s.is_empty()) {
        list.retain(|t| {
            let a = if t.album.is_empty() { "(不明なアルバム)" } else { &t.album };
            a == album
        });
    }
    if let Some(query) = q.q.as_deref().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
        let terms: Vec<&str> = query.split_whitespace().collect();
        list.retain(|t| {
            let hay = format!("{} {} {} {}", t.title, t.artist, t.album, t.format).to_lowercase();
            terms.iter().all(|term| hay.contains(term))
        });
    }
    let total = list.len();
    let offset = q.offset.unwrap_or(0);
    let limit = q.limit.unwrap_or(100).clamp(1, 200);
    let page: Vec<_> = list.into_iter().skip(offset).take(limit).collect();
    Json(json!({ "total": total, "offset": offset, "tracks": page }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlayBody {
    track_id: Option<String>,
    queue_ids: Option<Vec<String>>,
}

async fn api_play(
    State(st): State<Arc<AppState>>,
    Json(body): Json<PlayBody>,
) -> (StatusCode, Json<Value>) {
    let Some(track_id) = body.track_id else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Missing trackId" })));
    };
    let all = get_all_tracks(&st.catalog, None).await;
    let Some(found) = all.iter().find(|t| t.id == track_id).cloned() else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Track not found" })));
    };
    if let Some(q_ids) = body.queue_ids {
        let map: HashMap<String, _> = all.into_iter().map(|t| (t.id.clone(), t)).collect();
        let queue: Vec<_> = q_ids.into_iter().filter_map(|id| map.get(&id).cloned()).collect();
        st.audio.set_queue(queue);
    }
    st.audio.play_track(found.clone(), true);
    (StatusCode::OK, Json(json!({ "ok": true, "currentTrack": found })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueAddBody {
    track_id: Option<String>,
}

async fn api_queue_add(
    State(st): State<Arc<AppState>>,
    Json(body): Json<QueueAddBody>,
) -> (StatusCode, Json<Value>) {
    let Some(track_id) = body.track_id else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Missing trackId" })));
    };
    let all = get_all_tracks(&st.catalog, None).await;
    let Some(found) = all.into_iter().find(|t| t.id == track_id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Track not found" })));
    };
    let count = st.audio.add_queue(found).await;
    (StatusCode::OK, Json(json!({ "ok": true, "queueCount": count })))
}

async fn api_queue_clear(State(st): State<Arc<AppState>>) -> Json<Value> {
    st.audio.clear_queue();
    Json(json!({ "ok": true }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControlBody {
    action: Option<String>,
    volume: Option<f64>,
    shuffle: Option<bool>,
    nasne: Option<String>,
    mode: Option<String>,
    target_lufs: Option<f64>,
}

async fn api_control(
    State(st): State<Arc<AppState>>,
    Json(body): Json<ControlBody>,
) -> Json<Value> {
    match body.action.as_deref() {
        Some("pause") => st.audio.pause(),
        Some("resume") => st.audio.resume(),
        Some("stop") => st.audio.stop(),
        Some("next") => st.audio.play_next().await,
        Some("prev") => st.audio.play_prev(),
        Some("volume") => {
            if let Some(v) = body.volume {
                st.audio.set_volume(v);
            }
        }
        Some("shuffle") => st.audio.set_shuffle(body.shuffle),
        Some("norm_mode") => {
            if let Some(m_str) = body.mode.as_deref() {
                if let Some(mode) = crate::config::NormMode::parse_opt(m_str) {
                    st.audio.set_norm_mode(mode, body.target_lufs);
                }
            }
        }
        Some("shuffle_play") => {
            st.audio
                .start_from_options(crate::audio::PlayOptions {
                    track_id: None,
                    queue_ids: None,
                    shuffle: true,
                    nasne: body.nasne,
                    direct_tracks: None,
                })
                .await;
        }
        _ => {}
    }
    let snap = st.audio.snapshot();
    Json(json!({
        "ok": true,
        "state": snap.state.as_str(),
        "volume": snap.volume_pct,
        "shuffle": snap.shuffle,
        "normMode": snap.norm_mode.as_str(),
        "normTargetLufs": snap.norm_target_lufs,
    }))
}

async fn api_reindex(State(st): State<Arc<AppState>>) -> Json<Value> {
    index_all_nasnes(&st.catalog, &st.http_client);
    Json(json!({ "ok": true }))
}

fn is_loopback_addr(addr: SocketAddr) -> bool {
    match addr.ip() {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6
                    .to_ipv4_mapped()
                    .map(|v4| v4.is_loopback())
                    .unwrap_or(false)
        }
    }
}

async fn api_shutdown(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(st): State<Arc<AppState>>,
) -> (StatusCode, Json<Value>) {
    if !is_loopback_addr(addr) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "Forbidden: loopback only" })),
        );
    }
    let xrw = headers
        .get("x-requested-with")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if xrw.is_empty() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "Forbidden: missing X-Requested-With header" })),
        );
    }
    println!("[System] Shutdown requested from {addr}; stopping playback and exiting...");
    st.audio.stop();
    let _ = st.automation.cancel();
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        std::process::exit(0);
    });
    (StatusCode::OK, Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct YoutubePlayBody {
    url: Option<String>,
    #[serde(default)]
    auto_boot: bool,
    #[serde(default)]
    skip_power_on: bool,
}

async fn api_youtube_play(
    State(st): State<Arc<AppState>>,
    Json(body): Json<YoutubePlayBody>,
) -> (StatusCode, Json<Value>) {
    let raw_url = body.url.as_deref().unwrap_or("");
    let valid_url = match youtube::validate_youtube_url(raw_url) {
        Ok(u) => u,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": err })),
            );
        }
    };

    // Fast path 1: Single-video bookmark already has metadata -> skip first yt-dlp invocation
    let req_key = youtube::stream_cache_key(&valid_url);
    let matched_single_bm = if !youtube::is_playlist_url(&valid_url) {
        st.yt_bookmarks
            .list()
            .into_iter()
            .find(|bm| bm.item_count <= 1 && youtube::stream_cache_key(&bm.url) == req_key)
    } else {
        None
    };

    let tracks = if let Some(bm) = matched_single_bm {
        vec![youtube::track_from_bookmark(&bm)]
    } else if !youtube::is_playlist_url(&valid_url) {
        // Fast path 2: Single video URL -> resolve metadata + direct stream URL in ONE yt-dlp call
        match youtube::resolve_single_youtube_video(&st.cfg.ytdlp_path, &valid_url).await {
            Ok((track, direct_info)) => {
                let cache_url = track
                    .url
                    .strip_prefix(youtube::YOUTUBE_URL_PREFIX)
                    .unwrap_or(&valid_url);
                st.yt_stream_cache.put(cache_url, direct_info);
                vec![track]
            }
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                );
            }
        }
    } else {
        match youtube::resolve_youtube_tracks(&st.cfg.ytdlp_path, &valid_url).await {
            Ok(t) => t,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                );
            }
        }
    };

    let count = tracks.len();
    let first = tracks[0].clone();

    if body.auto_boot && !st.audio.is_connected() {
        // Prefetch first YouTube track while NAS-D55HD boots and connects (~15s)
        if let Some(page_url) = first.url.strip_prefix(youtube::YOUTUBE_URL_PREFIX) {
            st.audio.prefetch_youtube_url(page_url.to_string());
        }
        let auto_res = st.automation.start(AutomationStartOptions {
            skip_power_on: body.skip_power_on,
            direct_tracks: Some(tracks),
            ..Default::default()
        });
        let ok = auto_res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        return (
            if ok { StatusCode::OK } else { StatusCode::BAD_REQUEST },
            Json(json!({
                "ok": ok,
                "autoBoot": true,
                "count": count,
                "currentTrack": first,
                "automation": auto_res,
                "error": auto_res.get("error").cloned().unwrap_or(Value::Null),
            })),
        );
    }

    st.audio
        .start_from_options(crate::audio::PlayOptions {
            track_id: None,
            queue_ids: None,
            shuffle: false,
            nasne: None,
            direct_tracks: Some(tracks),
        })
        .await;

    (
        StatusCode::OK,
        Json(json!({ "ok": true, "count": count, "currentTrack": first })),
    )
}

#[derive(Deserialize)]
struct YoutubeQueueBody {
    url: Option<String>,
}

async fn api_youtube_queue(
    State(st): State<Arc<AppState>>,
    Json(body): Json<YoutubeQueueBody>,
) -> (StatusCode, Json<Value>) {
    let raw_url = body.url.as_deref().unwrap_or("");
    let valid_url = match youtube::validate_youtube_url(raw_url) {
        Ok(u) => u,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": err })),
            );
        }
    };

    let req_key = youtube::stream_cache_key(&valid_url);
    let matched_single_bm = if !youtube::is_playlist_url(&valid_url) {
        st.yt_bookmarks
            .list()
            .into_iter()
            .find(|bm| bm.item_count <= 1 && youtube::stream_cache_key(&bm.url) == req_key)
    } else {
        None
    };

    let tracks = if let Some(bm) = matched_single_bm {
        vec![youtube::track_from_bookmark(&bm)]
    } else if !youtube::is_playlist_url(&valid_url) {
        match youtube::resolve_single_youtube_video(&st.cfg.ytdlp_path, &valid_url).await {
            Ok((track, direct_info)) => {
                let cache_url = track
                    .url
                    .strip_prefix(youtube::YOUTUBE_URL_PREFIX)
                    .unwrap_or(&valid_url);
                st.yt_stream_cache.put(cache_url, direct_info);
                vec![track]
            }
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                );
            }
        }
    } else {
        match youtube::resolve_youtube_tracks(&st.cfg.ytdlp_path, &valid_url).await {
            Ok(t) => t,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                );
            }
        }
    };

    let added = tracks.len();
    let first = tracks[0].clone();
    let queue_count = st.audio.add_tracks_to_queue(tracks).await;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "added": added,
            "firstTrack": first,
            "queueCount": queue_count,
        })),
    )
}

async fn api_youtube_bookmarks_get(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "bookmarks": st.yt_bookmarks.list() }))
}

#[derive(Deserialize)]
struct YoutubeBookmarkAddBody {
    url: Option<String>,
    title: Option<String>,
}

async fn api_youtube_bookmarks_add(
    State(st): State<Arc<AppState>>,
    Json(body): Json<YoutubeBookmarkAddBody>,
) -> (StatusCode, Json<Value>) {
    let raw_url = body.url.as_deref().unwrap_or("");
    let valid_url = match youtube::validate_youtube_url(raw_url) {
        Ok(u) => u,
        Err(err) => return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": err }))),
    };

    let custom_title = body.title.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty());
    let tracks = match youtube::resolve_youtube_tracks(&st.cfg.ytdlp_path, &valid_url).await {
        Ok(t) => t,
        Err(err) => {
            if custom_title.is_some() {
                Vec::new()
            } else {
                return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": err })));
            }
        }
    };

    let bm = youtube::make_bookmark_from_tracks(valid_url, custom_title, &tracks);
    match st.yt_bookmarks.add(bm) {
        Ok((bookmark, bookmarks)) => {
            if bookmark.item_count <= 1 && !youtube::is_playlist_url(&bookmark.url) {
                st.audio.prefetch_youtube_url(bookmark.url.clone());
            }
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "bookmark": bookmark, "bookmarks": bookmarks })),
            )
        }
        Err(err) => (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": err }))),
    }
}

fn spawn_youtube_bookmark_warmup(st: Arc<AppState>) {
    if !st.cfg.ytdlp_available || st.cfg.disable_ssdp {
        return;
    }
    tokio::spawn(async move {
        // Wait briefly on startup so nasne indexing and initial HTTP requests aren't contested
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        const MAX_WARMUP_BOOKMARKS: usize = 10;
        let interval_mins: u64 = std::env::var("YT_WARMUP_INTERVAL_MINS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(180); // Default: 3 hours (0 = startup once only)
        let refresh_threshold_secs: u64 = if interval_mins > 30 {
            (interval_mins - 30) * 60
        } else {
            interval_mins.saturating_mul(60)
        };

        loop {
            let targets: Vec<String> = st
                .yt_bookmarks
                .list()
                .into_iter()
                .filter(|bm| bm.item_count <= 1 && !youtube::is_playlist_url(&bm.url))
                .take(MAX_WARMUP_BOOKMARKS)
                .map(|bm| bm.url)
                .collect();

            let mut warmed = 0usize;
            for url in targets {
                if refresh_threshold_secs > 0
                    && st
                        .yt_stream_cache
                        .is_fresh_within(&url, std::time::Duration::from_secs(refresh_threshold_secs))
                {
                    continue;
                }
                if !st.yt_stream_cache.try_begin_refresh(&url) {
                    continue;
                }
                match youtube::resolve_direct_audio_stream(&st.cfg.ytdlp_path, &url).await {
                    Ok(info) => {
                        st.yt_stream_cache.put(&url, info);
                        warmed += 1;
                    }
                    Err(err) => {
                        eprintln!("[yt-dlp] Warmup failed for {url}: {err}");
                    }
                }
                st.yt_stream_cache.end_prefetch(&url);
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            if warmed > 0 {
                println!("[yt-dlp] Warmed up {warmed} YouTube bookmark stream URL(s)");
            }
            if interval_mins == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(interval_mins * 60)).await;
        }
    });
}

async fn api_youtube_bookmarks_delete(
    State(st): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> (StatusCode, Json<Value>) {
    match st.yt_bookmarks.remove(&id) {
        Ok(bookmarks) => (StatusCode::OK, Json(json!({ "ok": true, "bookmarks": bookmarks }))),
        Err(err) => (StatusCode::NOT_FOUND, Json(json!({ "ok": false, "error": err }))),
    }
}

async fn api_automation_status(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mut v = serde_json::to_value(st.automation.get_status()).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("connected".to_string(), json!(st.audio.is_connected()));
        obj.insert("remo".to_string(), json!(st.remo.get_public_config()));
    }
    Json(v)
}

async fn api_automation_start(
    State(st): State<Arc<AppState>>,
    body: Option<Json<AutomationStartOptions>>,
) -> (StatusCode, Json<Value>) {
    let opts = body.map(|Json(b)| b).unwrap_or_default();
    let res = st.automation.start(opts);
    let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    (if ok { StatusCode::OK } else { StatusCode::BAD_REQUEST }, Json(res))
}

async fn api_automation_cancel(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(st.automation.cancel())
}

async fn api_remo_config_get(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mut v = serde_json::to_value(st.remo.get_public_config()).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("lastStreamClientIp".to_string(), json!(st.audio.last_stream_client_ip()));
    }
    Json(v)
}

async fn api_remo_config_post(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    match st.remo.update_config(&body) {
        Ok(updated) => {
            let mut v = serde_json::to_value(updated).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("lastStreamClientIp".to_string(), json!(st.audio.last_stream_client_ip()));
            }
            (StatusCode::OK, Json(json!({ "ok": true, "config": v })))
        }
        Err(err) => (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": err }))),
    }
}

#[derive(Deserialize)]
struct LearnBody {
    key: Option<String>,
    #[serde(default)]
    force: bool,
}

async fn api_remo_learn(
    State(st): State<Arc<AppState>>,
    Json(body): Json<LearnBody>,
) -> (StatusCode, Json<Value>) {
    let key = body.key.as_deref().unwrap_or("");
    match st.remo.learn_key(key, body.force).await {
        Ok(learned) => {
            let mut v = serde_json::to_value(st.remo.get_public_config()).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("lastStreamClientIp".to_string(), json!(st.audio.last_stream_client_ip()));
            }
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "learned": learned, "config": v })),
            )
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err.message, "duplicateOf": err.duplicate_of })),
        ),
    }
}

#[derive(Deserialize)]
struct TestKeyBody {
    key: Option<String>,
}

async fn api_remo_test(
    State(st): State<Arc<AppState>>,
    Json(body): Json<TestKeyBody>,
) -> (StatusCode, Json<Value>) {
    let key = body.key.as_deref().unwrap_or("");
    match st.remo.send_key(key).await {
        Ok(sent) => (StatusCode::OK, Json(sent)),
        Err(err) => (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": err }))),
    }
}

// ---- DLNA Endpoints ----

fn xml_response(xml: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, r#"text/xml; charset="utf-8""#)],
        xml,
    )
        .into_response()
}

async fn dlna_description(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    let ip = client_ip_str(addr);
    println!("[DLNA] GET /description.xml from {ip}");
    let _ = st.dlna_tx.send(DlnaEvent::Description { ip });
    xml_response(device_desc_xml())
}

async fn dlna_cds_scpd() -> Response {
    xml_response(CDS_SCPD_XML.to_string())
}

async fn dlna_cm_scpd() -> Response {
    xml_response(CM_SCPD_XML.to_string())
}

async fn dlna_cds_control(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let soap_action = headers
        .get("soapaction")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if soap_action.contains("Browse") {
        let object_id = extract_xml_tag(&body, "ObjectID")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0".to_string());
        let browse_flag = extract_xml_tag(&body, "BrowseFlag")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "BrowseDirectChildren".to_string());
        let ip = client_ip_str(addr);
        println!("[DLNA] Browse from {ip}: ObjectID={object_id}, BrowseFlag={browse_flag}");
        let _ = st.dlna_tx.send(DlnaEvent::Browse {
            ip,
            object_id: object_id.clone(),
            browse_flag: browse_flag.clone(),
        });
        let (didl, count, total) = build_didl(&st.cfg, &object_id, &browse_flag);
        let resp = soap_envelope(
            "urn:schemas-upnp-org:service:ContentDirectory:1",
            "Browse",
            &format!(
                "<Result>{}</Result><NumberReturned>{count}</NumberReturned><TotalMatches>{total}</TotalMatches><UpdateID>1</UpdateID>",
                xml_escape(&didl)
            ),
        );
        return xml_response(resp);
    }
    if soap_action.contains("GetSystemUpdateID") {
        return xml_response(soap_envelope(
            "urn:schemas-upnp-org:service:ContentDirectory:1",
            "GetSystemUpdateID",
            "<Id>1</Id>",
        ));
    }
    if soap_action.contains("GetSearchCapabilities") {
        return xml_response(soap_envelope(
            "urn:schemas-upnp-org:service:ContentDirectory:1",
            "GetSearchCapabilities",
            "<SearchCaps></SearchCaps>",
        ));
    }
    if soap_action.contains("GetSortCapabilities") {
        return xml_response(soap_envelope(
            "urn:schemas-upnp-org:service:ContentDirectory:1",
            "GetSortCapabilities",
            "<SortCaps></SortCaps>",
        ));
    }
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

async fn dlna_cm_control(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let soap_action = headers
        .get("soapaction")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if soap_action.contains("GetProtocolInfo") {
        let inner = format!(
            "<Source>http-get:*:{}:DLNA.ORG_PN=LPCM</Source><Sink></Sink>",
            st.cfg.audio_mime()
        );
        return xml_response(soap_envelope(
            "urn:schemas-upnp-org:service:ConnectionManager:1",
            "GetProtocolInfo",
            &inner,
        ));
    }
    xml_response(soap_envelope(
        "urn:schemas-upnp-org:service:ConnectionManager:1",
        "GetCurrentConnectionIDs",
        "<ConnectionIDs>0</ConnectionIDs>",
    ))
}

fn build_stream_headers(cfg: &AppConfig) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&cfg.audio_mime()).unwrap(),
    );
    headers.insert(
        header::ACCEPT_RANGES,
        HeaderValue::from_static(if cfg.stream_mode == DlnaStreamMode::Default {
            "bytes"
        } else {
            "none"
        }),
    );
    headers.insert(
        "transferMode.dlna.org",
        HeaderValue::from_static("Streaming"),
    );
    headers.insert(
        "contentFeatures.dlna.org",
        HeaderValue::from_static(cfg.dlna_content_features()),
    );
    if cfg.stream_mode != DlnaStreamMode::Chunked {
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&LIVE_CONTENT_LENGTH.to_string()).unwrap(),
        );
    }
    headers
}

async fn dlna_stream_head(State(st): State<Arc<AppState>>) -> Response {
    let headers = build_stream_headers(&st.cfg);
    if st.cfg.stream_mode == DlnaStreamMode::Chunked {
        let empty_stream = futures_util::stream::empty::<Result<bytes::Bytes, std::io::Error>>();
        return (StatusCode::OK, headers, Body::from_stream(empty_stream)).into_response();
    }
    (StatusCode::OK, headers).into_response()
}

async fn dlna_stream_get(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    let ip = client_ip_str(addr);
    println!("[DLNA Stream] Client connected: {ip}");
    let (client_id, rx) = st.audio.register_client(ip.clone());
    let _ = st.dlna_tx.send(DlnaEvent::StreamConnected { ip });

    let guard = ClientGuard {
        audio: Arc::clone(&st.audio),
        client_id,
    };

    let stream = ReceiverStream::new(rx).map(move |chunk| {
        let _keep = &guard;
        Ok::<_, std::io::Error>(chunk)
    });

    let headers = build_stream_headers(&st.cfg);
    (StatusCode::OK, headers, Body::from_stream(stream)).into_response()
}
