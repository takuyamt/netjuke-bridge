use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::audio::{PlayOptions, RepeatMode};
use crate::config::{NormMode, FRIENDLY_NAME};
use crate::nasne::{find_track_by_id, find_tracks_by_ids, get_nasne_statuses};
use crate::routes::{json_error, AppState};

pub async fn api_status(State(st): State<Arc<AppState>>) -> Json<Value> {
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
        "repeatMode": snap.repeat_mode.as_str(),
        "normMode": snap.norm_mode.as_str(),
        "normTargetLufs": snap.norm_target_lufs,
        "queue": snap.queue,
        "queueCount": snap.queue_count,
        "history": snap.history,
        "automation": st.automation.get_status(),
        "remoReady": st.remo.is_ready(false),
        "remoConfigured": st.remo.is_configured(),
        "airplayAutoBoot": st.remo.get_airplay_auto_boot(),
        "airplayAutoOffDelaySec": st.remo.get_airplay_auto_off_delay_sec(),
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
#[serde(rename_all = "camelCase")]
pub struct PlayBody {
    track_id: Option<String>,
    queue_ids: Option<Vec<String>>,
}

pub async fn api_play(
    State(st): State<Arc<AppState>>,
    Json(body): Json<PlayBody>,
) -> (StatusCode, Json<Value>) {
    let Some(track_id) = body.track_id else {
        return json_error(StatusCode::BAD_REQUEST, "Missing trackId");
    };
    let Some((found, maybe_queue)) =
        find_tracks_by_ids(&st.catalog, &track_id, body.queue_ids.as_deref()).await
    else {
        return json_error(StatusCode::NOT_FOUND, "Track not found");
    };
    if let Some(queue) = maybe_queue {
        st.audio.set_queue(queue);
    }
    st.audio.play_track(found.clone(), true);
    (StatusCode::OK, Json(json!({ "ok": true, "currentTrack": found })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueAddBody {
    track_id: Option<String>,
}

pub async fn api_queue_add(
    State(st): State<Arc<AppState>>,
    Json(body): Json<QueueAddBody>,
) -> (StatusCode, Json<Value>) {
    let Some(track_id) = body.track_id else {
        return json_error(StatusCode::BAD_REQUEST, "Missing trackId");
    };
    let Some(found) = find_track_by_id(&st.catalog, &track_id).await else {
        return json_error(StatusCode::NOT_FOUND, "Track not found");
    };
    let count = st.audio.add_queue(found).await;
    (StatusCode::OK, Json(json!({ "ok": true, "queueCount": count })))
}

pub async fn api_queue_clear(State(st): State<Arc<AppState>>) -> Json<Value> {
    st.audio.clear_queue();
    Json(json!({ "ok": true }))
}

#[derive(Deserialize)]
pub struct QueueRemoveBody {
    index: Option<usize>,
}

pub async fn api_queue_remove(
    State(st): State<Arc<AppState>>,
    Json(body): Json<QueueRemoveBody>,
) -> (StatusCode, Json<Value>) {
    let Some(index) = body.index else {
        return json_error(StatusCode::BAD_REQUEST, "Missing index");
    };
    let count = st.audio.remove_queue_at(index);
    (StatusCode::OK, Json(json!({ "ok": true, "queueCount": count })))
}

#[derive(Deserialize)]
pub struct QueueMoveBody {
    from: Option<usize>,
    to: Option<usize>,
}

pub async fn api_queue_move(
    State(st): State<Arc<AppState>>,
    Json(body): Json<QueueMoveBody>,
) -> (StatusCode, Json<Value>) {
    let (Some(from), Some(to)) = (body.from, body.to) else {
        return json_error(StatusCode::BAD_REQUEST, "Missing from/to");
    };
    let count = st.audio.move_queue_item(from, to);
    (StatusCode::OK, Json(json!({ "ok": true, "queueCount": count })))
}

pub async fn api_history_clear(State(st): State<Arc<AppState>>) -> Json<Value> {
    st.audio.clear_history();
    Json(json!({ "ok": true }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlBody {
    action: Option<String>,
    volume: Option<f64>,
    shuffle: Option<bool>,
    nasne: Option<String>,
    mode: Option<String>,
    target_lufs: Option<f64>,
}

pub async fn api_control(
    State(st): State<Arc<AppState>>,
    Json(body): Json<ControlBody>,
) -> Json<Value> {
    match body.action.as_deref() {
        Some("pause") => st.audio.pause(),
        Some("resume") => st.audio.resume(),
        Some("stop") => st.audio.stop(),
        Some("next") => st.audio.play_next(false).await,
        Some("prev") => st.audio.play_prev(),
        Some("volume") => {
            if let Some(v) = body.volume {
                st.audio.set_volume(v);
            }
        }
        Some("shuffle") => st.audio.set_shuffle(body.shuffle),
        Some("repeat") => {
            let mode = body.mode.as_deref().and_then(RepeatMode::parse_opt);
            st.audio.set_repeat_mode(mode);
        }
        Some("norm_mode") => {
            if let Some(m_str) = body.mode.as_deref() {
                if let Some(mode) = NormMode::parse_opt(m_str) {
                    st.audio.set_norm_mode(mode, body.target_lufs);
                }
            }
        }
        Some("shuffle_play") => {
            st.audio
                .start_from_options(PlayOptions {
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
        "repeatMode": snap.repeat_mode.as_str(),
        "normMode": snap.norm_mode.as_str(),
        "normTargetLufs": snap.norm_target_lufs,
    }))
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

pub async fn api_shutdown(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(st): State<Arc<AppState>>,
) -> (StatusCode, Json<Value>) {
    if !is_loopback_addr(addr) {
        return json_error(StatusCode::FORBIDDEN, "Forbidden: loopback only");
    }
    let xrw = headers
        .get("x-requested-with")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if xrw.is_empty() {
        return json_error(
            StatusCode::FORBIDDEN,
            "Forbidden: missing X-Requested-With header",
        );
    }
    println!("[System] Shutdown requested from {addr}; stopping playback and exiting...");
    st.audio.stop();
    let _ = st.automation.cancel();
    let st_c = Arc::clone(&st);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let _ = tokio::task::spawn_blocking(move || st_c.airplay.shutdown()).await;
        std::process::exit(0);
    });
    (StatusCode::OK, Json(json!({ "ok": true })))
}
