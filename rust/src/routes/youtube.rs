use std::sync::Arc;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::audio::PlayOptions;
use crate::automation::AutomationStartOptions;
use crate::nasne::Track;
use crate::routes::{json_error, AppState};
use crate::youtube;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YoutubePlayBody {
    url: Option<String>,
    text: Option<String>,
    #[serde(default)]
    auto_boot: bool,
    #[serde(default)]
    skip_power_on: bool,
}

async fn resolve_youtube_input_tracks(
    st: &AppState,
    raw_url: &str,
) -> Result<Vec<Track>, (StatusCode, Json<Value>)> {
    let valid_url = youtube::validate_youtube_url(raw_url)
        .map_err(|err| json_error(StatusCode::BAD_REQUEST, err))?;

    // Fast path 1: Single-video bookmark already has metadata -> skip first yt-dlp invocation
    let is_playlist = youtube::is_playlist_url(&valid_url);
    if !is_playlist {
        let req_key = youtube::stream_cache_key(&valid_url);
        if let Some(bm) = st
            .yt_bookmarks
            .list()
            .into_iter()
            .find(|bm| bm.item_count <= 1 && youtube::stream_cache_key(&bm.url) == req_key)
        {
            return Ok(vec![youtube::track_from_bookmark(&bm)]);
        }

        // Fast path 2: Single video URL -> resolve metadata + direct stream URL in ONE yt-dlp call
        let (track, direct_info) =
            youtube::resolve_single_youtube_video(&st.cfg.ytdlp_path, &valid_url)
                .await
                .map_err(|err| json_error(StatusCode::BAD_REQUEST, err))?;
        let alias = track.url.strip_prefix(youtube::YOUTUBE_URL_PREFIX);
        st.yt_stream_cache
            .put_with_aliases(&valid_url, alias, direct_info);
        return Ok(vec![track]);
    }

    youtube::resolve_youtube_tracks(&st.cfg.ytdlp_path, &valid_url)
        .await
        .map_err(|err| json_error(StatusCode::BAD_REQUEST, err))
}

pub async fn api_youtube_play(
    State(st): State<Arc<AppState>>,
    Json(body): Json<YoutubePlayBody>,
) -> (StatusCode, Json<Value>) {
    let raw_url = body
        .url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(body.text.as_deref())
        .unwrap_or("");
    let tracks = match resolve_youtube_input_tracks(&st, raw_url).await {
        Ok(t) => t,
        Err(resp) => return resp,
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
            if ok {
                StatusCode::OK
            } else {
                StatusCode::BAD_REQUEST
            },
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
        .start_from_options(PlayOptions {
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
pub struct YoutubeQueueBody {
    url: Option<String>,
    text: Option<String>,
}

pub async fn api_youtube_queue(
    State(st): State<Arc<AppState>>,
    Json(body): Json<YoutubeQueueBody>,
) -> (StatusCode, Json<Value>) {
    let raw_url = body
        .url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(body.text.as_deref())
        .unwrap_or("");
    let tracks = match resolve_youtube_input_tracks(&st, raw_url).await {
        Ok(t) => t,
        Err(resp) => return resp,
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

#[derive(Deserialize)]
pub struct YoutubeSearchQuery {
    q: Option<String>,
    limit: Option<usize>,
}

pub async fn api_youtube_search(
    State(st): State<Arc<AppState>>,
    Query(q): Query<YoutubeSearchQuery>,
) -> (StatusCode, Json<Value>) {
    let query = q.q.as_deref().unwrap_or("").trim();
    let limit = q.limit.unwrap_or(10);
    match youtube::search_youtube_tracks(&st.cfg.ytdlp_path, query, limit).await {
        Ok(results) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "query": query, "results": results })),
        ),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err),
    }
}

pub async fn api_youtube_bookmarks_get(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "bookmarks": st.yt_bookmarks.list() }))
}

#[derive(Deserialize)]
pub struct YoutubeBookmarkAddBody {
    url: Option<String>,
    title: Option<String>,
}

pub async fn api_youtube_bookmarks_add(
    State(st): State<Arc<AppState>>,
    Json(body): Json<YoutubeBookmarkAddBody>,
) -> (StatusCode, Json<Value>) {
    let raw_url = body.url.as_deref().unwrap_or("");
    let valid_url = match youtube::validate_youtube_url(raw_url) {
        Ok(u) => u,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };

    let custom_title = body
        .title
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let tracks = match youtube::resolve_youtube_tracks(&st.cfg.ytdlp_path, &valid_url).await {
        Ok(t) => t,
        Err(err) => {
            if custom_title.is_some() {
                Vec::new()
            } else {
                return json_error(StatusCode::BAD_REQUEST, err);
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
        Err(err) => json_error(StatusCode::BAD_REQUEST, err),
    }
}

pub async fn api_youtube_bookmarks_delete(
    State(st): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> (StatusCode, Json<Value>) {
    match st.yt_bookmarks.remove(&id) {
        Ok(bookmarks) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "bookmarks": bookmarks })),
        ),
        Err(err) => json_error(StatusCode::NOT_FOUND, err),
    }
}

#[derive(Deserialize)]
pub struct YoutubeBookmarkMoveBody {
    from: Option<usize>,
    to: Option<usize>,
}

pub async fn api_youtube_bookmarks_move(
    State(st): State<Arc<AppState>>,
    Json(body): Json<YoutubeBookmarkMoveBody>,
) -> (StatusCode, Json<Value>) {
    let (Some(from), Some(to)) = (body.from, body.to) else {
        return json_error(StatusCode::BAD_REQUEST, "Missing from/to");
    };
    match st.yt_bookmarks.move_item(from, to) {
        Ok(bookmarks) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "bookmarks": bookmarks })),
        ),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err),
    }
}

pub fn spawn_youtube_bookmark_warmup(st: Arc<AppState>) {
    if !st.cfg.ytdlp_available || st.cfg.disable_ssdp {
        return;
    }
    tokio::spawn(async move {
        // Wait briefly on startup so nasne indexing and initial HTTP requests aren't contested
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        const MAX_WARMUP_BOOKMARKS: usize = 10;
        let interval_mins = st.cfg.yt_warmup_interval_mins;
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
                match youtube::resolve_single_youtube_video(&st.cfg.ytdlp_path, &url).await {
                    Ok((track, info)) => {
                        let alias = track.url.strip_prefix(youtube::YOUTUBE_URL_PREFIX);
                        st.yt_stream_cache.put_with_aliases(&url, alias, info);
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
