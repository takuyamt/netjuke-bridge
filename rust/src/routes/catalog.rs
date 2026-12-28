use std::sync::Arc;

use axum::extract::{Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::nasne::{aggregate_albums, aggregate_artists, index_all_nasnes, query_tracks};
use crate::routes::AppState;

#[derive(Deserialize)]
pub struct ArtistsQuery {
    nasne: Option<String>,
    format: Option<String>,
    q: Option<String>,
}

pub async fn api_artists(
    State(st): State<Arc<AppState>>,
    Query(q): Query<ArtistsQuery>,
) -> Json<Value> {
    let artists = aggregate_artists(
        &st.catalog,
        q.nasne.as_deref(),
        q.format.as_deref(),
        q.q.as_deref(),
    )
    .await;
    Json(json!({ "artists": artists }))
}

#[derive(Deserialize)]
pub struct AlbumsQuery {
    nasne: Option<String>,
    artist: Option<String>,
    format: Option<String>,
    q: Option<String>,
}

pub async fn api_albums(
    State(st): State<Arc<AppState>>,
    Query(q): Query<AlbumsQuery>,
) -> Json<Value> {
    let albums = aggregate_albums(
        &st.catalog,
        q.nasne.as_deref(),
        q.artist.as_deref(),
        q.format.as_deref(),
        q.q.as_deref(),
    )
    .await;
    Json(json!({ "albums": albums }))
}

#[derive(Deserialize)]
pub struct TracksQuery {
    nasne: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    format: Option<String>,
    q: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

pub async fn api_tracks(
    State(st): State<Arc<AppState>>,
    Query(q): Query<TracksQuery>,
) -> Json<Value> {
    let offset = q.offset.unwrap_or(0);
    let limit = q.limit.unwrap_or(100).clamp(1, 200);
    let (total, page) = query_tracks(
        &st.catalog,
        q.nasne.as_deref(),
        q.artist.as_deref(),
        q.album.as_deref(),
        q.format.as_deref(),
        q.q.as_deref(),
        offset,
        limit,
    )
    .await;
    Json(json!({ "total": total, "offset": offset, "tracks": page }))
}

pub async fn api_reindex(State(st): State<Arc<AppState>>) -> Json<Value> {
    index_all_nasnes(&st.catalog, &st.http_client);
    Json(json!({ "ok": true }))
}
