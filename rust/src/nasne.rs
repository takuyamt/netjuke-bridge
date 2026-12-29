use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::config::NASNES;
use crate::xml_util::{extract_attr, extract_xml_tag, xml_escape, xml_unescape};

pub const UNKNOWN_ARTIST: &str = "(不明なアーティスト)";
pub const UNKNOWN_ALBUM: &str = "(不明なアルバム)";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub id: String,
    pub nasne_ip: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_number: Option<u32>,
    pub duration: String,
    pub format: String,
    pub url: String,
}

impl Track {
    pub fn artist_display(&self) -> &str {
        if self.artist.is_empty() {
            UNKNOWN_ARTIST
        } else {
            &self.artist
        }
    }

    pub fn album_display(&self) -> &str {
        if self.album.is_empty() {
            UNKNOWN_ALBUM
        } else {
            &self.album
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistSummary {
    pub name: String,
    pub track_count: usize,
    pub album_count: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumSummary {
    pub name: String,
    pub artist: String,
    pub track_count: usize,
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

fn collect_track_refs<'a>(
    guard: &'a HashMap<String, NasneEntry>,
    nasne_ip: Option<&str>,
) -> Vec<&'a Track> {
    if let Some(ip) = nasne_ip {
        if ip != "all" {
            return guard
                .get(ip)
                .map(|e| e.tracks.iter().collect())
                .unwrap_or_default();
        }
    }
    let mut all = Vec::new();
    for &(ip, _) in NASNES {
        if let Some(entry) = guard.get(ip) {
            all.extend(entry.tracks.iter());
        }
    }
    all
}

pub async fn get_all_tracks(catalog: &CatalogMap, nasne_ip: Option<&str>) -> Vec<Track> {
    let guard = catalog.read().await;
    collect_track_refs(&guard, nasne_ip)
        .into_iter()
        .cloned()
        .collect()
}

struct TrackFilter<'a> {
    artist: Option<&'a str>,
    album: Option<&'a str>,
    format: Option<String>,
    terms: Vec<String>,
}

impl<'a> TrackFilter<'a> {
    fn new(
        artist: Option<&'a str>,
        album: Option<&'a str>,
        format: Option<&str>,
        query: Option<&str>,
    ) -> Self {
        let terms = query
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .map(|q| q.split_whitespace().map(String::from).collect())
            .unwrap_or_default();
        Self {
            artist: artist.filter(|s| !s.is_empty()),
            album: album.filter(|s| !s.is_empty()),
            format: format
                .map(|s| s.trim().to_ascii_uppercase())
                .filter(|s| !s.is_empty()),
            terms,
        }
    }

    fn matches(&self, t: &Track) -> bool {
        if let Some(target_artist) = self.artist {
            if t.artist_display() != target_artist {
                return false;
            }
        }
        if let Some(target_album) = self.album {
            if t.album_display() != target_album {
                return false;
            }
        }
        if let Some(target_fmt) = self.format.as_deref() {
            if !t.format.eq_ignore_ascii_case(target_fmt) {
                return false;
            }
        }
        if !self.terms.is_empty() {
            let hay = format!("{} {} {} {}", t.title, t.artist, t.album, t.format).to_lowercase();
            if !self.terms.iter().all(|term| hay.contains(term.as_str())) {
                return false;
            }
        }
        true
    }
}

pub async fn aggregate_artists(
    catalog: &CatalogMap,
    nasne_ip: Option<&str>,
    format_filter: Option<&str>,
    query: Option<&str>,
) -> Vec<ArtistSummary> {
    let guard = catalog.read().await;
    let filter = TrackFilter::new(None, None, format_filter, query);
    let mut map: HashMap<&str, (usize, HashSet<&str>)> = HashMap::new();
    for t in collect_track_refs(&guard, nasne_ip) {
        if !filter.matches(t) {
            continue;
        }
        let entry = map
            .entry(t.artist_display())
            .or_insert_with(|| (0, HashSet::new()));
        entry.0 += 1;
        entry.1.insert(t.album_display());
    }
    let mut artists: Vec<ArtistSummary> = map
        .into_iter()
        .map(|(name, (track_count, albums))| ArtistSummary {
            name: name.to_string(),
            track_count,
            album_count: albums.len(),
        })
        .collect();
    artists.sort_by_cached_key(|a| (a.name == UNKNOWN_ARTIST, a.name.to_lowercase()));
    artists
}

pub async fn aggregate_albums(
    catalog: &CatalogMap,
    nasne_ip: Option<&str>,
    artist_filter: Option<&str>,
    format_filter: Option<&str>,
    query: Option<&str>,
) -> Vec<AlbumSummary> {
    let guard = catalog.read().await;
    let filter = TrackFilter::new(artist_filter, None, format_filter, query);
    let mut map: HashMap<&str, (&str, usize)> = HashMap::new();
    for t in collect_track_refs(&guard, nasne_ip) {
        if !filter.matches(t) {
            continue;
        }
        let entry = map
            .entry(t.album_display())
            .or_insert_with(|| (t.artist_display(), 0));
        entry.1 += 1;
    }
    let mut albums: Vec<AlbumSummary> = map
        .into_iter()
        .map(|(name, (artist, track_count))| AlbumSummary {
            name: name.to_string(),
            artist: artist.to_string(),
            track_count,
        })
        .collect();
    albums.sort_by_cached_key(|a| a.name.to_lowercase());
    albums
}

#[allow(clippy::too_many_arguments)]
pub async fn query_tracks(
    catalog: &CatalogMap,
    nasne_ip: Option<&str>,
    artist_filter: Option<&str>,
    album_filter: Option<&str>,
    format_filter: Option<&str>,
    query: Option<&str>,
    offset: usize,
    limit: usize,
) -> (usize, Vec<Track>) {
    let guard = catalog.read().await;
    let filter = TrackFilter::new(artist_filter, album_filter, format_filter, query);
    let sort_by_track_num = filter.album.is_some();

    if sort_by_track_num {
        let mut matched: Vec<&Track> = collect_track_refs(&guard, nasne_ip)
            .into_iter()
            .filter(|t| filter.matches(t))
            .collect();
        matched.sort_by_cached_key(|t| {
            (
                t.track_number.is_none(),
                t.track_number.unwrap_or(u32::MAX),
                t.title.to_lowercase(),
            )
        });
        let total = matched.len();
        let page = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .cloned()
            .collect();
        return (total, page);
    }

    let mut total = 0usize;
    let mut page = Vec::with_capacity(limit.min(200));

    for t in collect_track_refs(&guard, nasne_ip) {
        if !filter.matches(t) {
            continue;
        }
        if total >= offset && page.len() < limit {
            page.push(t.clone());
        }
        total += 1;
    }
    (total, page)
}

pub async fn find_track_by_id(catalog: &CatalogMap, track_id: &str) -> Option<Track> {
    let guard = catalog.read().await;
    collect_track_refs(&guard, None)
        .into_iter()
        .find(|t| t.id == track_id)
        .cloned()
}

pub async fn find_tracks_by_ids(
    catalog: &CatalogMap,
    track_id: &str,
    queue_ids: Option<&[String]>,
) -> Option<(Track, Option<Vec<Track>>)> {
    let guard = catalog.read().await;
    let refs = collect_track_refs(&guard, None);
    let found = refs.iter().find(|t| t.id == track_id).copied()?.clone();
    let queue = queue_ids.map(|ids| {
        if ids.is_empty() {
            return Vec::new();
        }
        let map: HashMap<&str, &Track> = refs.into_iter().map(|t| (t.id.as_str(), t)).collect();
        ids.iter()
            .filter_map(|id| map.get(id.as_str()).copied().cloned())
            .collect()
    });
    Some((found, queue))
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
        let track_number = extract_xml_tag(inner, "upnp:originalTrackNumber")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&n| n > 0);

        items.push(Track {
            id: format!("{nasne_ip}:{raw_id}"),
            nasne_ip: nasne_ip.to_string(),
            title,
            artist,
            album,
            track_number,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track(id: &str, title: &str, artist: &str, album: &str, format: &str) -> Track {
        Track {
            id: id.to_string(),
            nasne_ip: NASNES[0].0.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            track_number: None,
            duration: "03:00".to_string(),
            format: format.to_string(),
            url: format!("http://example/{id}"),
        }
    }

    #[tokio::test]
    async fn test_faceted_artist_and_album_aggregation() {
        let catalog = create_catalog();
        {
            let mut guard = catalog.write().await;
            let entry = guard.get_mut(NASNES[0].0).unwrap();
            entry.tracks = vec![
                sample_track("1", "Night Drive", "Artist A", "Album Alpha", "FLAC"),
                sample_track("2", "Morning Sun", "Artist A", "Album Beta", "MP3"),
                sample_track("3", "Night Sky", "Artist B", "Album Gamma", "FLAC"),
            ];
        }

        // Search query "night" narrows artists & albums to matching tracks
        let artists = aggregate_artists(&catalog, None, None, Some("night")).await;
        assert_eq!(artists.len(), 2);
        assert_eq!(artists[0].name, "Artist A");
        assert_eq!(artists[0].track_count, 1);
        assert_eq!(artists[1].name, "Artist B");
        assert_eq!(artists[1].track_count, 1);

        // Format filter "MP3" narrows to Artist A / Album Beta only
        let mp3_artists = aggregate_artists(&catalog, None, Some("MP3"), None).await;
        assert_eq!(mp3_artists.len(), 1);
        assert_eq!(mp3_artists[0].name, "Artist A");

        // Album aggregation with query + artist filter
        let albums = aggregate_albums(&catalog, None, Some("Artist A"), Some("FLAC"), Some("night")).await;
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].name, "Album Alpha");
        assert_eq!(albums[0].track_count, 1);
    }

    #[tokio::test]
    async fn test_query_tracks_sorts_by_track_number_when_album_filtered() {
        let catalog = create_catalog();
        {
            let mut guard = catalog.write().await;
            let entry = guard.get_mut(NASNES[0].0).unwrap();
            let mut t10 = sample_track("10", "Track Ten", "Artist A", "Album One", "FLAC");
            t10.track_number = Some(10);
            let mut t2 = sample_track("2", "Track Two", "Artist A", "Album One", "FLAC");
            t2.track_number = Some(2);
            let mut t1 = sample_track("1", "Track One", "Artist A", "Album One", "FLAC");
            t1.track_number = Some(1);
            let t_none = sample_track("x", "Bonus Track", "Artist A", "Album One", "FLAC");
            entry.tracks = vec![t10, t_none, t2, t1];
        }

        let (total, tracks) = query_tracks(
            &catalog,
            None,
            Some("Artist A"),
            Some("Album One"),
            None,
            None,
            0,
            10,
        )
        .await;
        assert_eq!(total, 4);
        assert_eq!(
            tracks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            vec!["Track One", "Track Two", "Track Ten", "Bonus Track"]
        );
    }
}
