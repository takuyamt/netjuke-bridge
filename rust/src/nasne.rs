use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::config::NASNES;
use crate::xml_util::{extract_attr, extract_xml_tag, xml_escape, xml_unescape};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub id: String,
    pub nasne_ip: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: String,
    pub format: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct NasneEntry {
    pub ip: String,
    pub name: String,
    pub tracks: Vec<Track>,
    pub total_matches: usize,
    pub indexing: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NasneStatus {
    pub ip: String,
    pub name: String,
    pub indexed: usize,
    pub total: usize,
    pub indexing: bool,
    pub error: Option<String>,
}

pub type CatalogMap = Arc<RwLock<HashMap<String, NasneEntry>>>;

pub fn create_catalog() -> CatalogMap {
    let mut map = HashMap::new();
    for &(ip, name) in NASNES {
        map.insert(
            ip.to_string(),
            NasneEntry {
                ip: ip.to_string(),
                name: name.to_string(),
                tracks: Vec::new(),
                total_matches: 0,
                indexing: false,
                error: None,
            },
        );
    }
    Arc::new(RwLock::new(map))
}

pub async fn get_all_tracks(catalog: &CatalogMap, nasne_ip: Option<&str>) -> Vec<Track> {
    let guard = catalog.read().await;
    if let Some(ip) = nasne_ip {
        if ip != "all" {
            return guard
                .get(ip)
                .map(|e| e.tracks.clone())
                .unwrap_or_default();
        }
    }
    let mut all = Vec::new();
    for &(ip, _) in NASNES {
        if let Some(entry) = guard.get(ip) {
            all.extend(entry.tracks.iter().cloned());
        }
    }
    all
}

pub async fn get_nasne_statuses(catalog: &CatalogMap) -> Vec<NasneStatus> {
    let guard = catalog.read().await;
    NASNES
        .iter()
        .filter_map(|&(ip, _)| {
            guard.get(ip).map(|e| NasneStatus {
                ip: e.ip.clone(),
                name: e.name.clone(),
                indexed: e.tracks.len(),
                total: e.total_matches,
                indexing: e.indexing,
                error: e.error.clone(),
            })
        })
        .collect()
}

async fn soap_browse_nasne(
    client: &reqwest::Client,
    ip: &str,
    object_id: &str,
    start_index: usize,
    count: usize,
) -> Result<(String, usize, usize), String> {
    let soap = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ObjectID>{}</ObjectID><BrowseFlag>BrowseDirectChildren</BrowseFlag><Filter>*</Filter><StartingIndex>{start_index}</StartingIndex><RequestedCount>{count}</RequestedCount><SortCriteria></SortCriteria></u:Browse></s:Body></s:Envelope>"#,
        xml_escape(object_id)
    );

    let url = format!("http://{ip}:58888/MediaServer_ContentDirectory/control");
    let res = client
        .post(url)
        .header("Content-Type", r#"text/xml; charset="utf-8""#)
        .header(
            "SOAPACTION",
            r#""urn:schemas-upnp-org:service:ContentDirectory:1#Browse""#,
        )
        .body(soap)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| e.to_string())?;

    let text = res.text().await.map_err(|e| e.to_string())?;
    let raw_result = extract_xml_tag(&text, "Result")
        .ok_or_else(|| "No Result in SOAP response".to_string())?;
    let didl = xml_unescape(&raw_result);
    let total = extract_xml_tag(&text, "TotalMatches")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let returned = extract_xml_tag(&text, "NumberReturned")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0);

    Ok((didl, total, returned))
}

fn parse_didl_items(didl: &str, nasne_ip: &str) -> Vec<Track> {
    let mut items = Vec::new();
    let lower = didl.to_ascii_lowercase();
    let mut pos = 0;

    while let Some(rel) = lower[pos..].find("<item") {
        let start = pos + rel;
        let after = start + 5;
        let boundary = lower.as_bytes().get(after).copied();
        if !matches!(boundary, Some(b' ') | Some(b'>') | Some(b'\t') | Some(b'\r') | Some(b'\n')) {
            pos = after;
            continue;
        }
        let Some(gt_rel) = lower[after..].find('>') else {
            break;
        };
        let attrs = &didl[after..after + gt_rel];
        let inner_start = after + gt_rel + 1;
        let Some(end_rel) = lower[inner_start..].find("</item>") else {
            break;
        };
        let inner = &didl[inner_start..inner_start + end_rel];
        pos = inner_start + end_rel + 7;

        // Parse <res ...>url</res>
        let inner_lower = inner.to_ascii_lowercase();
        let Some(res_pos) = inner_lower.find("<res") else {
            continue;
        };
        let res_after = res_pos + 4;
        let Some(res_gt_rel) = inner_lower[res_after..].find('>') else {
            continue;
        };
        let res_attrs = &inner[res_after..res_after + res_gt_rel];
        let res_val_start = res_after + res_gt_rel + 1;
        let Some(res_end_rel) = inner_lower[res_val_start..].find("</res>") else {
            continue;
        };
        let url = xml_unescape(inner[res_val_start..res_val_start + res_end_rel].trim());

        let duration = extract_attr(res_attrs, "duration").unwrap_or_default();
        let proto = extract_attr(res_attrs, "protocolInfo").unwrap_or_default();
        let p_low = proto.to_ascii_lowercase();
        let format = if p_low.contains("mpeg") {
            "MP3"
        } else if p_low.contains("flac") {
            "FLAC"
        } else if p_low.contains("mp4") || p_low.contains("aac") {
            "AAC"
        } else if p_low.contains("wav") || p_low.contains("l16") {
            "PCM"
        } else {
            "AUDIO"
        };

        let raw_id = extract_attr(attrs, "id").unwrap_or_else(|| items.len().to_string());
        let title = extract_xml_tag(inner, "dc:title")
            .map(|s| xml_unescape(s.trim()))
            .unwrap_or_else(|| "Unknown".to_string());
        let artist = extract_xml_tag(inner, "upnp:artist")
            .map(|s| xml_unescape(s.trim()))
            .unwrap_or_default();
        let album = extract_xml_tag(inner, "upnp:album")
            .map(|s| xml_unescape(s.trim()))
            .unwrap_or_default();

        items.push(Track {
            id: format!("{nasne_ip}:{raw_id}"),
            nasne_ip: nasne_ip.to_string(),
            title,
            artist,
            album,
            duration,
            format: format.to_string(),
            url,
        });
    }

    items
}

pub async fn index_nasne(catalog: CatalogMap, client: reqwest::Client, ip: String) {
    {
        let mut guard = catalog.write().await;
        let Some(entry) = guard.get_mut(&ip) else {
            return;
        };
        if entry.indexing {
            return;
        }
        entry.indexing = true;
        entry.error = None;
        entry.tracks.clear();
        entry.total_matches = 0;
    }

    let page_size = 200;
    let mut start = 0;
    loop {
        match soap_browse_nasne(&client, &ip, "0/music/all", start, page_size).await {
            Ok((didl, total, returned)) => {
                let parsed = parse_didl_items(&didl, &ip);
                {
                    let mut guard = catalog.write().await;
                    if let Some(entry) = guard.get_mut(&ip) {
                        entry.total_matches = total;
                        entry.tracks.extend(parsed);
                    }
                }
                start += returned;
                if returned == 0 || start >= total {
                    let count = catalog
                        .read()
                        .await
                        .get(&ip)
                        .map(|e| e.tracks.len())
                        .unwrap_or(0);
                    println!("[nasne {ip}] Indexed {count} tracks.");
                    break;
                }
            }
            Err(err) => {
                eprintln!("[nasne {ip}] Index error: {err}");
                let mut guard = catalog.write().await;
                if let Some(entry) = guard.get_mut(&ip) {
                    entry.error = Some(err);
                }
                break;
            }
        }
    }

    let mut guard = catalog.write().await;
    if let Some(entry) = guard.get_mut(&ip) {
        entry.indexing = false;
    }
}

pub fn index_all_nasnes(catalog: &CatalogMap, client: &reqwest::Client) {
    for &(ip, _) in NASNES {
        let cat = Arc::clone(catalog);
        let cli = client.clone();
        let ip_owned = ip.to_string();
        tokio::spawn(async move {
            index_nasne(cat, cli, ip_owned).await;
        });
    }
}
