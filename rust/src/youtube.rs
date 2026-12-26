use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;

use crate::nasne::Track;

pub const YOUTUBE_URL_PREFIX: &str = "yt:";
const MAX_PLAYLIST_ITEMS: usize = 50;
const RESOLVE_TIMEOUT_SECS: u64 = 25;
const STREAM_CACHE_TTL_SECS: u64 = 3600; // 1 hour (YouTube signed URLs typically last ~6h)
const STREAM_CACHE_MAX_ENTRIES: usize = 100;

pub fn extract_youtube_video_id(raw_url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" {
        let seg = parsed.path_segments()?.next()?.trim();
        if !seg.is_empty() {
            return Some(seg.to_string());
        }
        return None;
    }
    if host == "youtube.com" || host.ends_with(".youtube.com") {
        for (k, v) in parsed.query_pairs() {
            if k == "v" && !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
        let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        if segs.len() >= 2 && matches!(segs[0], "shorts" | "live" | "embed") {
            return Some(segs[1].to_string());
        }
    }
    None
}

pub fn is_playlist_url(raw_url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw_url.trim()) else {
        return false;
    };
    if parsed.path().contains("/playlist") {
        return true;
    }
    parsed.query_pairs().any(|(k, v)| k == "list" && !v.trim().is_empty())
}

pub fn stream_cache_key(page_url: &str) -> String {
    if let Some(id) = extract_youtube_video_id(page_url) {
        format!("vid:{id}")
    } else {
        page_url.trim().to_string()
    }
}

pub fn track_from_bookmark(bm: &YoutubeBookmark) -> Track {
    let vid = extract_youtube_video_id(&bm.url).unwrap_or_else(|| bm.id.clone());
    Track {
        id: format!("yt:{vid}"),
        nasne_ip: "YouTube".to_string(),
        title: bm.title.clone(),
        artist: if bm.artist.is_empty() {
            "YouTube".to_string()
        } else {
            bm.artist.clone()
        },
        album: "YouTube".to_string(),
        duration: bm.duration.clone(),
        format: "YOUTUBE".to_string(),
        url: format!("{YOUTUBE_URL_PREFIX}{}", bm.url),
    }
}

struct CachedStream {
    info: DirectStreamInfo,
    fetched_at: Instant,
}

pub struct YoutubeStreamCache {
    ttl: Duration,
    entries: Mutex<HashMap<String, CachedStream>>,
    in_flight: Mutex<HashSet<String>>,
}

impl YoutubeStreamCache {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            ttl: Duration::from_secs(STREAM_CACHE_TTL_SECS),
            entries: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashSet::new()),
        })
    }

    pub fn get(&self, page_url: &str) -> Option<DirectStreamInfo> {
        let key = stream_cache_key(page_url);
        let mut guard = self.entries.lock().unwrap();
        if let Some(entry) = guard.get(&key) {
            if entry.fetched_at.elapsed() < self.ttl {
                return Some(entry.info.clone());
            }
            guard.remove(&key);
        }
        None
    }

    pub fn put(&self, page_url: &str, info: DirectStreamInfo) {
        let key = stream_cache_key(page_url);
        let mut guard = self.entries.lock().unwrap();
        if guard.len() >= STREAM_CACHE_MAX_ENTRIES && !guard.contains_key(&key) {
            // Evict expired first, otherwise evict oldest
            let ttl = self.ttl;
            guard.retain(|_, v| v.fetched_at.elapsed() < ttl);
            if guard.len() >= STREAM_CACHE_MAX_ENTRIES {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.fetched_at)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
        }
        guard.insert(
            key,
            CachedStream {
                info,
                fetched_at: Instant::now(),
            },
        );
    }

    pub fn invalidate(&self, page_url: &str) {
        let key = stream_cache_key(page_url);
        self.entries.lock().unwrap().remove(&key);
    }

    pub fn try_begin_prefetch(&self, page_url: &str) -> bool {
        if self.get(page_url).is_some() {
            return false;
        }
        let key = stream_cache_key(page_url);
        self.in_flight.lock().unwrap().insert(key)
    }

    pub fn end_prefetch(&self, page_url: &str) {
        let key = stream_cache_key(page_url);
        self.in_flight.lock().unwrap().remove(&key);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YoutubeBookmark {
    pub id: String,
    pub url: String,
    pub title: String,
    pub artist: String,
    pub duration: String,
    #[serde(default = "default_item_count")]
    pub item_count: usize,
    pub created_at: u64,
}

fn default_item_count() -> usize {
    1
}

pub struct YoutubeBookmarkStore {
    path: PathBuf,
    items: Mutex<Vec<YoutubeBookmark>>,
}

impl YoutubeBookmarkStore {
    pub fn new(path: PathBuf) -> Arc<Self> {
        let items = match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<Vec<YoutubeBookmark>>(&raw).unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        Arc::new(Self {
            path,
            items: Mutex::new(items),
        })
    }

    pub fn list(&self) -> Vec<YoutubeBookmark> {
        self.items.lock().unwrap().clone()
    }

    pub fn add(&self, bm: YoutubeBookmark) -> Result<(YoutubeBookmark, Vec<YoutubeBookmark>), String> {
        let mut guard = self.items.lock().unwrap();
        if guard.iter().any(|x| x.url == bm.url) {
            return Err("この URL はすでにブックマークに登録されています".to_string());
        }
        let mut next = guard.clone();
        next.insert(0, bm.clone());
        self.save_to_disk(&next)?;
        *guard = next.clone();
        Ok((bm, next))
    }

    pub fn remove(&self, id: &str) -> Result<Vec<YoutubeBookmark>, String> {
        let mut guard = self.items.lock().unwrap();
        let before = guard.len();
        let next: Vec<YoutubeBookmark> = guard.iter().filter(|x| x.id != id).cloned().collect();
        if next.len() == before {
            return Err("ブックマークが見つかりません".to_string());
        }
        self.save_to_disk(&next)?;
        *guard = next.clone();
        Ok(next)
    }

    fn save_to_disk(&self, list: &[YoutubeBookmark]) -> Result<(), String> {
        let mut content = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
        content.push('\n');
        let tmp_path = PathBuf::from(format!("{}.tmp", self.path.display()));
        fs::write(&tmp_path, &content).map_err(|e| e.to_string())?;
        if let Err(err) = fs::rename(&tmp_path, &self.path) {
            if err.kind() == std::io::ErrorKind::PermissionDenied
                || err.raw_os_error() == Some(5)
                || err.raw_os_error() == Some(32)
            {
                fs::write(&self.path, &content).map_err(|e| e.to_string())?;
                let _ = fs::remove_file(&tmp_path);
            } else {
                return Err(err.to_string());
            }
        }
        Ok(())
    }
}

pub fn make_bookmark_from_tracks(
    valid_url: String,
    custom_title: Option<&str>,
    tracks: &[Track],
) -> YoutubeBookmark {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let first = tracks.first();
    let item_count = tracks.len().max(1);

    let default_title = if item_count > 1 {
        first
            .map(|t| t.album.as_str())
            .filter(|a| !a.is_empty() && *a != "YouTube")
            .or_else(|| first.map(|t| t.title.as_str()))
            .unwrap_or("YouTube Playlist")
            .to_string()
    } else {
        first
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "YouTube Audio".to_string())
    };

    let title = custom_title
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or(default_title);

    let artist = first
        .map(|t| t.artist.clone())
        .unwrap_or_else(|| "YouTube".to_string());
    let duration = if item_count > 1 {
        format!("{item_count}曲")
    } else {
        first.map(|t| t.duration.clone()).unwrap_or_default()
    };

    YoutubeBookmark {
        id: format!("bm_{now}"),
        url: valid_url,
        title,
        artist,
        duration,
        item_count,
        created_at: now,
    }
}

pub fn validate_youtube_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("YouTube の URL を入力してください".to_string());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "URL の形式が正しくありません（https://www.youtube.com/... 等を指定してください）".to_string())?;

    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("http または https の URL のみ指定できます".to_string());
    }

    let host = parsed
        .host_str()
        .map(|h| h.to_ascii_lowercase())
        .unwrap_or_default();

    let allowed = host == "youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com");

    if !allowed {
        return Err("YouTube（youtube.com / youtu.be / music.youtube.com）の URL のみ対応しています".to_string());
    }

    Ok(parsed.to_string())
}

pub fn format_duration_sec(sec: Option<f64>) -> String {
    let Some(v) = sec else {
        return String::new();
    };
    if !v.is_finite() || v <= 0.0 {
        return String::new();
    }
    let total = v.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn parse_ytdlp_json_lines(stdout: &str, fallback_url: &str) -> Vec<Track> {
    let mut tracks = Vec::new();
    for (idx, line) in stdout.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let video_id = v
            .get("id")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("item_{idx}"));

        let page_url = v
            .get("webpage_url")
            .and_then(|x| x.as_str())
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            .map(String::from)
            .or_else(|| {
                v.get("url")
                    .and_then(|x| x.as_str())
                    .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                    .map(String::from)
            })
            .or_else(|| {
                if !video_id.starts_with("item_") {
                    Some(format!("https://www.youtube.com/watch?v={video_id}"))
                } else {
                    Some(fallback_url.to_string())
                }
            })
            .unwrap_or_else(|| fallback_url.to_string());

        let title = v
            .get("title")
            .and_then(|x| x.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("YouTube Audio")
            .to_string();

        let artist = v
            .get("uploader")
            .or_else(|| v.get("channel"))
            .or_else(|| v.get("artist"))
            .and_then(|x| x.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("YouTube")
            .to_string();

        let album = v
            .get("playlist_title")
            .and_then(|x| x.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("YouTube")
            .to_string();

        let is_live = v
            .get("is_live")
            .and_then(|x| x.as_bool())
            .unwrap_or(false)
            || v.get("live_status")
                .and_then(|x| x.as_str())
                .map(|s| s == "is_live")
                .unwrap_or(false);

        let duration = if is_live {
            "LIVE".to_string()
        } else {
            format_duration_sec(v.get("duration").and_then(|x| x.as_f64()))
        };

        tracks.push(Track {
            id: format!("yt:{video_id}"),
            nasne_ip: "YouTube".to_string(),
            title,
            artist,
            album,
            duration,
            format: "YOUTUBE".to_string(),
            url: format!("{YOUTUBE_URL_PREFIX}{page_url}"),
        });

        if tracks.len() >= MAX_PLAYLIST_ITEMS {
            break;
        }
    }
    tracks
}

pub async fn resolve_youtube_tracks(ytdlp_path: &Path, raw_url: &str) -> Result<Vec<Track>, String> {
    let valid_url = validate_youtube_url(raw_url)?;

    let mut cmd = Command::new(ytdlp_path);
    cmd.args([
        "--flat-playlist",
        "--dump-json",
        "--no-warnings",
        "--playlist-end",
        &MAX_PLAYLIST_ITEMS.to_string(),
        "--",
        &valid_url,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "yt-dlp が見つかりません。`winget install yt-dlp.yt-dlp` でインストールするか、yt-dlp.exe をプロジェクト直下に配置してください。".to_string()
        } else {
            format!("yt-dlp の起動に失敗しました: {e}")
        }
    })?;

    let output = tokio::time::timeout(
        Duration::from_secs(RESOLVE_TIMEOUT_SECS),
        child.wait_with_output(),
    )
    .await
    .map_err(|_| format!("YouTube 情報の取得がタイムアウトしました（{RESOLVE_TIMEOUT_SECS}秒）"))?
    .map_err(|e| format!("yt-dlp の実行中にエラーが発生しました: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("不明なエラー")
            .trim();
        return Err(format!("YouTube の解析に失敗しました: {detail}"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let tracks = parse_ytdlp_json_lines(&stdout, &valid_url);
    if tracks.is_empty() {
        return Err("再生可能な YouTube 動画が見つかりませんでした".to_string());
    }

    Ok(tracks)
}

#[derive(Debug, Clone)]
pub struct DirectStreamInfo {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

pub async fn resolve_direct_audio_stream(
    ytdlp_path: &Path,
    page_url: &str,
) -> Result<DirectStreamInfo, String> {
    let valid_url = validate_youtube_url(page_url)?;

    let mut cmd = Command::new(ytdlp_path);
    cmd.args([
        "-f",
        "bestaudio[ext=webm]/bestaudio",
        "--dump-single-json",
        "--no-playlist",
        "--no-warnings",
        "--",
        &valid_url,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let child = cmd
        .spawn()
        .map_err(|e| format!("yt-dlp の起動に失敗しました: {e}"))?;

    let output = tokio::time::timeout(
        Duration::from_secs(RESOLVE_TIMEOUT_SECS),
        child.wait_with_output(),
    )
    .await
    .map_err(|_| format!("YouTube ストリーム URL 取得がタイムアウトしました（{RESOLVE_TIMEOUT_SECS}秒）"))?
    .map_err(|e| format!("yt-dlp の実行中にエラーが発生しました: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("不明なエラー")
            .trim();
        return Err(format!("YouTube ストリーム URL の取得に失敗しました: {detail}"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let v: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("yt-dlp JSON パース失敗: {e}"))?;

    let stream_url = v
        .get("url")
        .and_then(|x| x.as_str())
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .ok_or_else(|| "YouTube の音声ストリーム URL を取得できませんでした".to_string())?
        .to_string();

    let mut headers = Vec::new();
    if let Some(obj) = v.get("http_headers").and_then(|x| x.as_object()) {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                if !k.contains('\r') && !k.contains('\n') && !s.contains('\r') && !s.contains('\n') {
                    headers.push((k.clone(), s.to_string()));
                }
            }
        }
    }

    Ok(DirectStreamInfo {
        url: stream_url,
        headers,
    })
}

/// Resolve both Track metadata and direct audio stream URL in a single yt-dlp invocation
/// (used for direct single-video URL playback to avoid running yt-dlp twice).
pub async fn resolve_single_youtube_video(
    ytdlp_path: &Path,
    raw_url: &str,
) -> Result<(Track, DirectStreamInfo), String> {
    let valid_url = validate_youtube_url(raw_url)?;

    let mut cmd = Command::new(ytdlp_path);
    cmd.args([
        "-f",
        "bestaudio[ext=webm]/bestaudio",
        "--dump-single-json",
        "--no-playlist",
        "--no-warnings",
        "--",
        &valid_url,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "yt-dlp が見つかりません。`winget install yt-dlp.yt-dlp` でインストールするか、yt-dlp.exe をプロジェクト直下に配置してください。".to_string()
        } else {
            format!("yt-dlp の起動に失敗しました: {e}")
        }
    })?;

    let output = tokio::time::timeout(
        Duration::from_secs(RESOLVE_TIMEOUT_SECS),
        child.wait_with_output(),
    )
    .await
    .map_err(|_| format!("YouTube 情報の取得がタイムアウトしました（{RESOLVE_TIMEOUT_SECS}秒）"))?
    .map_err(|e| format!("yt-dlp の実行中にエラーが発生しました: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("不明なエラー")
            .trim();
        return Err(format!("YouTube の解析に失敗しました: {detail}"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    let v: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("yt-dlp JSON パース失敗: {e}"))?;

    let tracks = parse_ytdlp_json_lines(trimmed, &valid_url);
    let track = tracks
        .into_iter()
        .next()
        .ok_or_else(|| "再生可能な YouTube 動画が見つかりませんでした".to_string())?;

    let stream_url = v
        .get("url")
        .and_then(|x| x.as_str())
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .ok_or_else(|| "YouTube の音声ストリーム URL を取得できませんでした".to_string())?
        .to_string();

    let mut headers = Vec::new();
    if let Some(obj) = v.get("http_headers").and_then(|x| x.as_object()) {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                if !k.contains('\r') && !k.contains('\n') && !s.contains('\r') && !s.contains('\n') {
                    headers.push((k.clone(), s.to_string()));
                }
            }
        }
    }

    Ok((
        track,
        DirectStreamInfo {
            url: stream_url,
            headers,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_youtube_url() {
        assert!(validate_youtube_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ").is_ok());
        assert!(validate_youtube_url("https://youtu.be/dQw4w9WgXcQ").is_ok());
        assert!(validate_youtube_url("https://music.youtube.com/watch?v=abc123").is_ok());
        assert!(validate_youtube_url("https://m.youtube.com/playlist?list=PL123").is_ok());

        assert!(validate_youtube_url("").is_err());
        assert!(validate_youtube_url("file:///etc/passwd").is_err());
        assert!(validate_youtube_url("--exec=calc").is_err());
        assert!(validate_youtube_url("https://evil-youtube.com/watch?v=1").is_err());
        assert!(validate_youtube_url("https://example.com/foo").is_err());
    }

    #[test]
    fn test_parse_ytdlp_json_lines() {
        let sample = r#"{"id":"abc123","title":"Test Song","uploader":"Test Artist","duration":215.4,"webpage_url":"https://www.youtube.com/watch?v=abc123"}
{"id":"live01","title":"24/7 Radio","channel":"Lofi","is_live":true}"#;
        let tracks = parse_ytdlp_json_lines(sample, "https://www.youtube.com/watch?v=abc123");
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "yt:abc123");
        assert_eq!(tracks[0].title, "Test Song");
        assert_eq!(tracks[0].artist, "Test Artist");
        assert_eq!(tracks[0].duration, "03:35");
        assert_eq!(tracks[0].format, "YOUTUBE");
        assert_eq!(tracks[0].url, "yt:https://www.youtube.com/watch?v=abc123");

        assert_eq!(tracks[1].id, "yt:live01");
        assert_eq!(tracks[1].duration, "LIVE");
        assert_eq!(tracks[1].url, "yt:https://www.youtube.com/watch?v=live01");
    }

    #[test]
    fn test_cache_key_and_playlist_detection() {
        assert_eq!(
            stream_cache_key("https://youtu.be/_XG_efZnTm8?si=Bxyi2y-o1BHbkoDv"),
            "vid:_XG_efZnTm8"
        );
        assert_eq!(
            stream_cache_key("https://www.youtube.com/watch?v=_XG_efZnTm8&t=10"),
            "vid:_XG_efZnTm8"
        );
        assert!(!is_playlist_url("https://www.youtube.com/watch?v=_XG_efZnTm8"));
        assert!(!is_playlist_url("https://youtu.be/_XG_efZnTm8?si=abc"));
        assert!(is_playlist_url("https://www.youtube.com/watch?v=_XG_efZnTm8&list=PL123"));
        assert!(is_playlist_url("https://www.youtube.com/playlist?list=PL123"));
    }

    #[test]
    fn test_stream_cache_put_get_invalidate() {
        let cache = YoutubeStreamCache::new();
        let info = DirectStreamInfo {
            url: "https://example.googlevideo.com/audio".to_string(),
            headers: vec![("User-Agent".to_string(), "test".to_string())],
        };
        cache.put("https://youtu.be/abc12345678?si=xyz", info.clone());
        let hit = cache.get("https://www.youtube.com/watch?v=abc12345678");
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().url, info.url);

        cache.invalidate("https://youtu.be/abc12345678");
        assert!(cache.get("https://www.youtube.com/watch?v=abc12345678").is_none());
    }
}
