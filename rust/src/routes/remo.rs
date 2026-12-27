use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::automation::AutomationStartOptions;
use crate::remo::PublicRemoConfig;
use crate::routes::{json_error, AppState};

fn remo_config_with_ip(st: &AppState, cfg: PublicRemoConfig) -> Value {
    let mut v = serde_json::to_value(cfg).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "lastStreamClientIp".to_string(),
            json!(st.audio.last_stream_client_ip()),
        );
    }
    v
}

pub async fn api_automation_status(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mut v = serde_json::to_value(st.automation.get_status()).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("connected".to_string(), json!(st.audio.is_connected()));
        obj.insert("remo".to_string(), json!(st.remo.get_public_config()));
    }
    Json(v)
}

pub async fn api_automation_start(
    State(st): State<Arc<AppState>>,
    body: Option<Json<AutomationStartOptions>>,
) -> (StatusCode, Json<Value>) {
    let opts = body.map(|Json(b)| b).unwrap_or_default();
    let res = st.automation.start(opts);
    let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    (
        if ok {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        },
        Json(res),
    )
}

pub async fn api_automation_cancel(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(st.automation.cancel())
}

pub async fn api_remo_config_get(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(remo_config_with_ip(&st, st.remo.get_public_config()))
}

pub async fn api_remo_config_post(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    match st.remo.update_config(&body) {
        Ok(updated) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "config": remo_config_with_ip(&st, updated) })),
        ),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err),
    }
}

#[derive(Deserialize)]
pub struct LearnBody {
    key: Option<String>,
    #[serde(default)]
    force: bool,
}

pub async fn api_remo_learn(
    State(st): State<Arc<AppState>>,
    Json(body): Json<LearnBody>,
) -> (StatusCode, Json<Value>) {
    let key = body.key.as_deref().unwrap_or("");
    match st.remo.learn_key(key, body.force).await {
        Ok(learned) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "learned": learned,
                "config": remo_config_with_ip(&st, st.remo.get_public_config()),
            })),
        ),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err.message, "duplicateOf": err.duplicate_of })),
        ),
    }
}

#[derive(Deserialize)]
pub struct TestKeyBody {
    key: Option<String>,
}

pub async fn api_remo_test(
    State(st): State<Arc<AppState>>,
    Json(body): Json<TestKeyBody>,
) -> (StatusCode, Json<Value>) {
    let key = body.key.as_deref().unwrap_or("");
    match st.remo.send_key(key).await {
        Ok(sent) => (StatusCode::OK, Json(sent)),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err),
    }
}
