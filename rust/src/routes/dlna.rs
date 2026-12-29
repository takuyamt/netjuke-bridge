use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;

use crate::audio::AudioEngine;
use crate::config::{AppConfig, DlnaStreamMode, LIVE_CONTENT_LENGTH};
use crate::routes::{client_ip_str, AppState};
use crate::ssdp::DlnaEvent;
use crate::xml_util::{
    build_didl, device_desc_xml, extract_xml_tag, soap_envelope, xml_escape, CDS_SCPD_XML,
    CM_SCPD_XML,
};

struct ClientGuard {
    audio: Arc<AudioEngine>,
    client_id: u64,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.audio.unregister_client(self.client_id);
    }
}

fn xml_response(xml: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, r#"text/xml; charset="utf-8""#)],
        xml,
    )
        .into_response()
}

pub async fn dlna_description(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    let ip = client_ip_str(addr);
    println!("[DLNA] GET /description.xml from {ip}");
    let _ = st.dlna_tx.send(DlnaEvent::Description { ip });
    xml_response(device_desc_xml())
}

pub async fn dlna_cds_scpd(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    let ip = client_ip_str(addr);
    let _ = st.dlna_tx.send(DlnaEvent::ContentDirectoryScpd { ip });
    xml_response(CDS_SCPD_XML.to_string())
}

pub async fn dlna_cm_scpd() -> Response {
    xml_response(CM_SCPD_XML.to_string())
}

pub async fn dlna_cds_control(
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

pub async fn dlna_cm_control(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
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

pub async fn dlna_stream_head(State(st): State<Arc<AppState>>) -> Response {
    let headers = build_stream_headers(&st.cfg);
    if st.cfg.stream_mode == DlnaStreamMode::Chunked {
        let empty_stream = futures_util::stream::empty::<Result<bytes::Bytes, std::io::Error>>();
        return (StatusCode::OK, headers, Body::from_stream(empty_stream)).into_response();
    }
    (StatusCode::OK, headers).into_response()
}

pub async fn dlna_stream_get(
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
