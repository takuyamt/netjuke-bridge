pub mod catalog;
pub mod dlna;
pub mod player;
pub mod remo;
pub mod youtube;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::airplay::AirPlayHandle;
use crate::audio::AudioEngine;
use crate::automation::AutomationRunner;
use crate::config::AppConfig;
use crate::nasne::CatalogMap;
use crate::remo::RemoClient;
use crate::ssdp::DlnaEvent;
use crate::youtube::{YoutubeBookmarkStore, YoutubeStreamCache};

const EMBEDDED_INDEX_HTML: &str = include_str!("../../../public/index.html");
const EMBEDDED_STYLE_CSS: &str = include_str!("../../../public/style.css");
const EMBEDDED_APP_JS: &str = include_str!("../../../public/app.js");

pub struct AppState {
    pub cfg: Arc<AppConfig>,
    pub catalog: CatalogMap,
    pub http_client: reqwest::Client,
    pub audio: Arc<AudioEngine>,
    pub remo: Arc<RemoClient>,
    pub automation: Arc<AutomationRunner>,
    pub yt_bookmarks: Arc<YoutubeBookmarkStore>,
    pub yt_stream_cache: Arc<YoutubeStreamCache>,
    pub dlna_tx: broadcast::Sender<DlnaEvent>,
    pub airplay: Arc<AirPlayHandle>,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        // Static Web UI
        .route("/", get(get_index))
        .route("/style.css", get(get_style_css))
        .route("/app.js", get(get_app_js))
        // Catalog & Player REST API
        .route("/api/status", get(player::api_status))
        .route("/api/artists", get(catalog::api_artists))
        .route("/api/albums", get(catalog::api_albums))
        .route("/api/tracks", get(catalog::api_tracks))
        .route("/api/play", post(player::api_play))
        .route("/api/queue/add", post(player::api_queue_add))
        .route("/api/queue/remove", post(player::api_queue_remove))
        .route("/api/queue/move", post(player::api_queue_move))
        .route("/api/queue/clear", post(player::api_queue_clear))
        .route("/api/history/clear", post(player::api_history_clear))
        .route("/api/control", post(player::api_control))
        .route("/api/reindex", post(catalog::api_reindex))
        .route("/api/shutdown", post(player::api_shutdown))
        // YouTube API
        .route("/api/youtube/search", get(youtube::api_youtube_search))
        .route("/api/youtube/play", post(youtube::api_youtube_play))
        .route("/api/youtube/queue", post(youtube::api_youtube_queue))
        .route(
            "/api/youtube/bookmarks",
            get(youtube::api_youtube_bookmarks_get).post(youtube::api_youtube_bookmarks_add),
        )
        .route(
            "/api/youtube/bookmarks/move",
            post(youtube::api_youtube_bookmarks_move),
        )
        .route(
            "/api/youtube/bookmarks/:id",
            delete(youtube::api_youtube_bookmarks_delete),
        )
        // Automation & Remo API
        .route("/api/automation/status", get(remo::api_automation_status))
        .route("/api/automation/start", post(remo::api_automation_start))
        .route("/api/automation/cancel", post(remo::api_automation_cancel))
        .route(
            "/api/remo/config",
            get(remo::api_remo_config_get).post(remo::api_remo_config_post),
        )
        .route("/api/remo/learn", post(remo::api_remo_learn))
        .route("/api/remo/test", post(remo::api_remo_test))
        // DLNA Endpoints
        .route("/description.xml", get(dlna::dlna_description))
        .route("/ContentDirectory.xml", get(dlna::dlna_cds_scpd))
        .route("/ConnectionManager.xml", get(dlna::dlna_cm_scpd))
        .route("/upnp/control/ContentDirectory", post(dlna::dlna_cds_control))
        .route("/upnp/control/ConnectionManager", post(dlna::dlna_cm_control))
        .route(
            "/stream/live.pcm",
            get(dlna::dlna_stream_get).head(dlna::dlna_stream_head),
        )
        .layer(middleware::from_fn(log_non_api_requests))
        .with_state(state)
}

pub fn json_error(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "ok": false, "error": msg.into() })))
}

pub fn client_ip_str(addr: SocketAddr) -> String {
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
    let is_quiet = path.starts_with("/api/")
        || path == "/"
        || path == "/style.css"
        || path == "/app.js";
    let resp = next.run(req).await;
    if !is_quiet {
        println!("[HTTP] {} {} -> {}", method, path, resp.status());
    }
    resp
}

async fn serve_static_asset(
    file_name: &str,
    content_type: &'static str,
    embedded: &'static str,
) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));

    let local = format!("public/{file_name}");
    let parent = format!("../public/{file_name}");
    for candidate in [local.as_str(), parent.as_str()] {
        if Path::new(candidate).exists() {
            if let Ok(content) = tokio::fs::read_to_string(candidate).await {
                return (headers, content).into_response();
            }
        }
    }
    (headers, embedded).into_response()
}

async fn get_index() -> Response {
    serve_static_asset(
        "index.html",
        "text/html; charset=utf-8",
        EMBEDDED_INDEX_HTML,
    )
    .await
}

async fn get_style_css() -> Response {
    serve_static_asset(
        "style.css",
        "text/css; charset=utf-8",
        EMBEDDED_STYLE_CSS,
    )
    .await
}

async fn get_app_js() -> Response {
    serve_static_asset(
        "app.js",
        "application/javascript; charset=utf-8",
        EMBEDDED_APP_JS,
    )
    .await
}
