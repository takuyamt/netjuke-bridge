mod airplay;
mod audio;
mod automation;
mod config;
mod dsp;
mod nasne;
mod remo;
mod routes;
mod ssdp;
mod xml_util;
mod youtube;

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::broadcast;

use crate::airplay::{spawn_airplay, AirPlayHandle};
use crate::audio::AudioEngine;
use crate::automation::AutomationRunner;
use crate::config::AppConfig;
use crate::nasne::{create_catalog, index_all_nasnes};
use crate::remo::RemoClient;
use crate::routes::{build_router, youtube::spawn_youtube_bookmark_warmup, AppState};
use crate::ssdp::{spawn_ssdp, DlnaEvent};
use crate::youtube::{YoutubeBookmarkStore, YoutubeStreamCache};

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
    let airplay_handle = Arc::new(AirPlayHandle::new());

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
        airplay: Arc::clone(&airplay_handle),
    });

    let app = build_router(Arc::clone(&state));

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
    spawn_airplay(
        Arc::clone(&cfg),
        Arc::clone(&state.audio),
        Arc::clone(&state.remo),
        Arc::clone(&state.automation),
        airplay_handle,
    );
    index_all_nasnes(&catalog, &http_client);
    spawn_youtube_bookmark_warmup(Arc::clone(&state));

    let airplay_for_shutdown = Arc::clone(&state.airplay);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
        println!("[System] Ctrl+C received; shutting down...");
    })
    .await
    .expect("HTTP server error");
    let _ = tokio::task::spawn_blocking(move || airplay_for_shutdown.shutdown()).await;
}
