use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{atomic_write_json, lock_or_recover};

const BASE_REQUIRED_KEYS: &[&str] = &["down", "enter", "back"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalRemoConfig {
    #[serde(default)]
    pub ip: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudRemoConfig {
    #[serde(default = "default_token_env")]
    pub token_env: String,
    #[serde(default = "default_signal_ids")]
    pub signal_ids: HashMap<String, String>,
}

fn default_token_env() -> String {
    "NATURE_REMO_TOKEN".to_string()
}

fn default_signal_ids() -> HashMap<String, String> {
    let mut m = HashMap::new();
    for k in [
        "power",
        "home_network",
        "up",
        "down",
        "enter",
        "back",
        "play",
        "vol_up",
        "vol_down",
        "mute",
    ] {
        m.insert(k.to_string(), String::new());
    }
    m
}

impl Default for CloudRemoConfig {
    fn default() -> Self {
        Self {
            token_env: default_token_env(),
            signal_ids: default_signal_ids(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrSignal {
    #[serde(default = "default_us")]
    pub format: String,
    #[serde(default = "default_freq")]
    pub freq: u32,
    #[serde(default)]
    pub data: Vec<i64>,
}

fn default_us() -> String {
    "us".to_string()
}

fn default_freq() -> u32 {
    38
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetjukeConfig {
    #[serde(default)]
    pub ip: String,
    #[serde(default = "default_boot_wait")]
    pub boot_wait_ms: u64,
    #[serde(default = "default_min_boot_wait")]
    pub min_boot_wait_ms: u64,
    #[serde(default = "default_key_interval")]
    pub key_interval_ms: u64,
    #[serde(default = "default_max_search")]
    pub max_server_search_tries: usize,
    #[serde(default = "default_browse_timeout")]
    pub browse_timeout_ms: u64,
    #[serde(default = "default_stream_timeout")]
    pub stream_timeout_ms: u64,
    #[serde(default = "default_search_direction")]
    pub server_search_direction: String,
    #[serde(default = "default_airplay_auto_boot")]
    pub airplay_auto_boot: String,
    #[serde(default)]
    pub airplay_auto_off_delay_sec: u64,
}

fn default_boot_wait() -> u64 { 15000 }
fn default_min_boot_wait() -> u64 { 3000 }
fn default_key_interval() -> u64 { 700 }
fn default_max_search() -> usize { 10 }
fn default_browse_timeout() -> u64 { 5000 }
fn default_stream_timeout() -> u64 { 10000 }
fn default_search_direction() -> String { "up".to_string() }
fn default_airplay_auto_boot() -> String {
    let val = std::env::var("AIRPLAY_AUTO_BOOT")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match val.as_str() {
        "dlna_only" | "power_and_dlna" => val,
        _ => "off".to_string(),
    }
}

impl Default for NetjukeConfig {
    fn default() -> Self {
        Self {
            ip: String::new(),
            boot_wait_ms: default_boot_wait(),
            min_boot_wait_ms: default_min_boot_wait(),
            key_interval_ms: default_key_interval(),
            max_server_search_tries: default_max_search(),
            browse_timeout_ms: default_browse_timeout(),
            stream_timeout_ms: default_stream_timeout(),
            server_search_direction: default_search_direction(),
            airplay_auto_boot: default_airplay_auto_boot(),
            airplay_auto_off_delay_sec: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceStep {
    pub key: String,
    #[serde(default = "default_step_delay")]
    pub delay_ms: u64,
}

fn default_step_delay() -> u64 {
    1000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SequencesConfig {
    #[serde(default = "default_open_dlna_menu")]
    pub open_dlna_menu: Vec<SequenceStep>,
}

fn default_open_dlna_menu() -> Vec<SequenceStep> {
    vec![SequenceStep {
        key: "home_network".to_string(),
        delay_ms: 2500,
    }]
}

impl Default for SequencesConfig {
    fn default() -> Self {
        Self {
            open_dlna_menu: default_open_dlna_menu(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoConfig {
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub local: LocalRemoConfig,
    #[serde(default)]
    pub cloud: CloudRemoConfig,
    #[serde(default)]
    pub signals: HashMap<String, IrSignal>,
    #[serde(default)]
    pub netjuke: NetjukeConfig,
    #[serde(default)]
    pub sequences: SequencesConfig,
}

fn default_mode() -> String {
    "local".to_string()
}

impl Default for RemoConfig {
    fn default() -> Self {
        Self {
            mode: default_mode(),
            local: LocalRemoConfig::default(),
            cloud: CloudRemoConfig::default(),
            signals: HashMap::new(),
            netjuke: NetjukeConfig::default(),
            sequences: SequencesConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitInfo {
    pub remaining: Option<i64>,
    pub reset_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicCloudConfig {
    pub token_env: String,
    pub token_configured: bool,
    pub signal_ids: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicRemoConfig {
    pub mode: String,
    pub local: LocalRemoConfig,
    pub cloud: PublicCloudConfig,
    pub learned_keys: Vec<String>,
    pub missing_required_keys: Vec<String>,
    pub configured: bool,
    pub ready: bool,
    pub netjuke: NetjukeConfig,
    pub sequences: SequencesConfig,
    pub rate_limit: RateLimitInfo,
}

#[derive(Debug, Clone, Serialize)]
pub struct LearnResult {
    pub key: String,
    pub format: String,
    pub freq: u32,
    pub length: usize,
    pub warning: Option<String>,
}

#[derive(Debug)]
pub struct LearnError {
    pub message: String,
    pub duplicate_of: Option<String>,
}

pub struct RemoClient {
    config_path: PathBuf,
    http: reqwest::Client,
    local_http: reqwest::Client,
    config: Mutex<RemoConfig>,
    rate_limit: Mutex<RateLimitInfo>,
}

impl RemoClient {
    pub fn new(config_path: PathBuf, http: reqwest::Client) -> Arc<Self> {
        let cfg = Self::load_from_disk(&config_path);
        // Disable idle connection pooling and set a dedicated connect timeout for the
        // Local API (ESP32 Wi-Fi device) so connect timeouts fail fast instead of hitting
        // the request-wide timeout with `is_connect=false`.
        let local_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .pool_max_idle_per_host(0)
            .build()
            .unwrap_or_else(|_| http.clone());
        Arc::new(Self {
            config_path,
            http,
            local_http,
            config: Mutex::new(cfg),
            rate_limit: Mutex::new(RateLimitInfo::default()),
        })
    }

    fn load_from_disk(path: &PathBuf) -> RemoConfig {
        match fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str::<RemoConfig>(&raw) {
                Ok(cfg) => cfg,
                Err(err) => {
                    eprintln!("[Remo] Failed to parse config: {err}");
                    RemoConfig::default()
                }
            },
            Err(_) => RemoConfig::default(),
        }
    }

    fn save_to_disk(&self, cfg: &RemoConfig) -> Result<(), String> {
        atomic_write_json(&self.config_path, cfg)
    }

    pub fn get_config_snapshot(&self) -> RemoConfig {
        lock_or_recover(&self.config).clone()
    }

    pub fn get_airplay_auto_boot(&self) -> String {
        let guard = lock_or_recover(&self.config);
        match guard.netjuke.airplay_auto_boot.as_str() {
            "dlna_only" | "power_and_dlna" => guard.netjuke.airplay_auto_boot.clone(),
            _ => "off".to_string(),
        }
    }

    pub fn get_airplay_auto_off_delay_sec(&self) -> u64 {
        let guard = lock_or_recover(&self.config);
        guard.netjuke.airplay_auto_off_delay_sec.min(600)
    }

    pub fn get_cloud_token(&self, cfg: &RemoConfig) -> String {
        let env_name = if cfg.cloud.token_env.is_empty() {
            "NATURE_REMO_TOKEN"
        } else {
            cfg.cloud.token_env.as_str()
        };
        std::env::var(env_name).unwrap_or_default()
    }

    pub fn has_key(&self, key_name: &str) -> bool {
        let cfg = lock_or_recover(&self.config);
        Self::has_key_in(&cfg, key_name)
    }

    fn has_key_in(cfg: &RemoConfig, key_name: &str) -> bool {
        if cfg.mode == "cloud" {
            return cfg
                .cloud
                .signal_ids
                .get(key_name)
                .map(|s| !s.is_empty())
                .unwrap_or(false);
        }
        cfg.signals
            .get(key_name)
            .map(|s| !s.data.is_empty())
            .unwrap_or(false)
    }

    fn required_keys_in(cfg: &RemoConfig, skip_power_on: bool) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        if !skip_power_on && seen.insert("power".to_string()) {
            out.push("power".to_string());
        }
        if cfg.sequences.open_dlna_menu.is_empty() {
            if seen.insert("home_network".to_string()) {
                out.push("home_network".to_string());
            }
        } else {
            for s in &cfg.sequences.open_dlna_menu {
                if seen.insert(s.key.clone()) {
                    out.push(s.key.clone());
                }
            }
        }
        for &k in BASE_REQUIRED_KEYS {
            if seen.insert(k.to_string()) {
                out.push(k.to_string());
            }
        }
        if cfg.netjuke.server_search_direction != "down" && seen.insert("up".to_string()) {
            out.push("up".to_string());
        }
        out
    }

    pub fn get_missing_required_keys(&self, skip_power_on: bool) -> Vec<String> {
        let cfg = lock_or_recover(&self.config);
        Self::required_keys_in(&cfg, skip_power_on)
            .into_iter()
            .filter(|k| !Self::has_key_in(&cfg, k))
            .collect()
    }

    pub fn is_configured(&self) -> bool {
        let cfg = lock_or_recover(&self.config);
        self.is_configured_in(&cfg)
    }

    fn is_configured_in(&self, cfg: &RemoConfig) -> bool {
        if cfg.mode == "cloud" {
            return !self.get_cloud_token(cfg).is_empty();
        }
        !cfg.local.ip.is_empty()
    }

    pub fn is_ready(&self, skip_power_on: bool) -> bool {
        let cfg = lock_or_recover(&self.config);
        self.is_configured_in(&cfg)
            && Self::required_keys_in(&cfg, skip_power_on)
                .iter()
                .all(|k| Self::has_key_in(&cfg, k))
    }

    pub fn get_public_config(&self) -> PublicRemoConfig {
        let cfg = lock_or_recover(&self.config).clone();
        let rate_limit = lock_or_recover(&self.rate_limit).clone();
        let learned_keys: Vec<String> = cfg
            .signals
            .iter()
            .filter(|(_, s)| !s.data.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        let missing_required_keys: Vec<String> = Self::required_keys_in(&cfg, false)
            .into_iter()
            .filter(|k| !Self::has_key_in(&cfg, k))
            .collect();
        let configured = self.is_configured_in(&cfg);
        let ready = configured && missing_required_keys.is_empty();
        let token_configured = !self.get_cloud_token(&cfg).is_empty();

        PublicRemoConfig {
            mode: cfg.mode,
            local: cfg.local,
            cloud: PublicCloudConfig {
                token_env: cfg.cloud.token_env,
                token_configured,
                signal_ids: cfg.cloud.signal_ids,
            },
            learned_keys,
            missing_required_keys,
            configured,
            ready,
            netjuke: cfg.netjuke,
            sequences: cfg.sequences,
            rate_limit,
        }
    }

    pub fn update_config(&self, partial: &Value) -> Result<PublicRemoConfig, String> {
        let obj = partial
            .as_object()
            .ok_or_else(|| "Invalid config payload".to_string())?;

        let mut guard = lock_or_recover(&self.config);
        let mut cfg = guard.clone();

        if let Some(mode) = obj.get("mode").and_then(|v| v.as_str()) {
            if mode == "local" || mode == "cloud" {
                cfg.mode = mode.to_string();
            }
        }
        if let Some(local) = obj.get("local").and_then(|v| v.as_object()) {
            if let Some(ip) = local.get("ip").and_then(|v| v.as_str()) {
                let trimmed = ip.trim();
                if !trimmed.is_empty() {
                    validate_local_host_port(trimmed)?;
                }
                cfg.local.ip = trimmed.to_string();
            }
        }
        if let Some(cloud) = obj.get("cloud").and_then(|v| v.as_object()) {
            if let Some(env_name) = cloud.get("tokenEnv").and_then(|v| v.as_str()) {
                let t = env_name.trim();
                if !t.is_empty() {
                    cfg.cloud.token_env = t.to_string();
                }
            }
            if let Some(sids) = cloud.get("signalIds").and_then(|v| v.as_object()) {
                for (k, v) in sids {
                    if let Some(s) = v.as_str() {
                        cfg.cloud.signal_ids.insert(k.clone(), s.trim().to_string());
                    }
                }
            }
        }
        if let Some(nj) = obj.get("netjuke").and_then(|v| v.as_object()) {
            if let Some(ip) = nj.get("ip").and_then(|v| v.as_str()) {
                cfg.netjuke.ip = normalize_and_validate_ipv4(ip)?;
            }
            if let Some(n) = nj.get("bootWaitMs").and_then(|v| v.as_f64()).filter(|n| n.is_finite() && *n >= 0.0) {
                cfg.netjuke.boot_wait_ms = n.round() as u64;
            }
            if let Some(n) = nj.get("minBootWaitMs").and_then(|v| v.as_f64()).filter(|n| n.is_finite() && *n >= 0.0) {
                cfg.netjuke.min_boot_wait_ms = n.round() as u64;
            }
            if let Some(n) = nj.get("keyIntervalMs").and_then(|v| v.as_f64()).filter(|n| n.is_finite() && *n >= 0.0) {
                cfg.netjuke.key_interval_ms = n.round() as u64;
            }
            if let Some(n) = nj.get("maxServerSearchTries").and_then(|v| v.as_f64()).filter(|n| n.is_finite() && *n >= 0.0) {
                cfg.netjuke.max_server_search_tries = n.round() as usize;
            }
            if let Some(n) = nj.get("browseTimeoutMs").and_then(|v| v.as_f64()).filter(|n| n.is_finite() && *n >= 0.0) {
                cfg.netjuke.browse_timeout_ms = n.round() as u64;
            }
            if let Some(n) = nj.get("streamTimeoutMs").and_then(|v| v.as_f64()).filter(|n| n.is_finite() && *n >= 0.0) {
                cfg.netjuke.stream_timeout_ms = n.round() as u64;
            }
            if let Some(dir) = nj.get("serverSearchDirection").and_then(|v| v.as_str()) {
                let d = dir.trim().to_ascii_lowercase();
                if d == "up" || d == "down" {
                    cfg.netjuke.server_search_direction = d;
                }
            }
            if let Some(mode) = nj.get("airplayAutoBoot").and_then(|v| v.as_str()) {
                let m = mode.trim().to_ascii_lowercase();
                if m == "off" || m == "dlna_only" || m == "power_and_dlna" {
                    cfg.netjuke.airplay_auto_boot = m;
                }
            }
            if let Some(sec) = nj
                .get("airplayAutoOffDelaySec")
                .and_then(|v| v.as_f64())
                .filter(|n| n.is_finite() && *n >= 0.0)
            {
                cfg.netjuke.airplay_auto_off_delay_sec = (sec.round() as u64).min(600);
            }
        }
        if let Some(seq) = obj.get("sequences").and_then(|v| v.as_object()) {
            if let Some(arr) = seq.get("openDlnaMenu").and_then(|v| v.as_array()) {
                let mut steps = Vec::new();
                for item in arr {
                    if let Some(key) = item.get("key").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        let delay_ms = item
                            .get("delayMs")
                            .and_then(|v| v.as_f64())
                            .filter(|n| n.is_finite() && *n >= 0.0)
                            .map(|n| n.round() as u64)
                            .unwrap_or(1000);
                        steps.push(SequenceStep {
                            key: key.to_string(),
                            delay_ms,
                        });
                    }
                }
                cfg.sequences.open_dlna_menu = steps;
            }
        }

        self.save_to_disk(&cfg)?;
        *guard = cfg;
        drop(guard);
        Ok(self.get_public_config())
    }

    pub async fn learn_key(&self, key_name: &str, force: bool) -> Result<LearnResult, LearnError> {
        if key_name.is_empty() || !key_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(LearnError {
                message: "キー名は英数字とアンダースコアのみ指定できます".to_string(),
                duplicate_of: None,
            });
        }
        let local_ip = {
            let cfg = lock_or_recover(&self.config);
            cfg.local.ip.clone()
        };
        if local_ip.is_empty() {
            return Err(LearnError {
                message: "Nature Remo のローカル IP が未設定です".to_string(),
                duplicate_of: None,
            });
        }
        let (host, port) = validate_local_host_port(&local_ip).map_err(|m| LearnError {
            message: m,
            duplicate_of: None,
        })?;

        let url = format!("http://{host}:{port}/messages");
        let res = self
            .http
            .get(url)
            .header("X-Requested-With", "local")
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(8))
            .send()
            .await
            .map_err(|e| LearnError {
                message: e.to_string(),
                duplicate_of: None,
            })?;

        let status = res.status().as_u16();
        if status == 404 {
            return Err(LearnError {
                message: "受信済みの赤外線信号がありません。先にリモコンを Nature Remo 2 に向けて押してから取り込んでください。".to_string(),
                duplicate_of: None,
            });
        }
        if !(200..300).contains(&status) {
            return Err(LearnError {
                message: format!("Nature Remo Local API GET /messages 失敗 (HTTP {status})"),
                duplicate_of: None,
            });
        }

        let sig: IrSignal = res.json().await.map_err(|_| LearnError {
            message: "受信済みの赤外線信号が見つかりません。先に Nature Remo に向けてリモコンボタンを押してください。".to_string(),
            duplicate_of: None,
        })?;

        if sig.data.is_empty() {
            return Err(LearnError {
                message: "受信済みの赤外線信号が見つかりません。先に Nature Remo に向けてリモコンボタンを押してください。".to_string(),
                duplicate_of: None,
            });
        }

        let candidate = IrSignal {
            format: if sig.format.is_empty() { "us".to_string() } else { sig.format },
            freq: if sig.freq == 0 { 38 } else { sig.freq },
            data: sig.data,
        };

        let mut guard = lock_or_recover(&self.config);
        let mut cfg = guard.clone();
        let mut duplicate_of = None;
        for (existing_key, existing_sig) in &cfg.signals {
            if existing_key == key_name {
                continue;
            }
            if signals_equal(existing_sig, &candidate) {
                duplicate_of = Some(existing_key.clone());
                break;
            }
        }

        if let Some(ref dup) = duplicate_of {
            if !force {
                return Err(LearnError {
                    message: format!("直前に学習した「{dup}」と同じ信号です。リモコンの赤外線が Nature Remo に届いていない可能性があります。もう一度リモコンを押してから取り込んでください。"),
                    duplicate_of: Some(dup.clone()),
                });
            }
        }

        let len = candidate.data.len();
        let fmt = candidate.format.clone();
        let freq = candidate.freq;
        cfg.signals.insert(key_name.to_string(), candidate);
        self.save_to_disk(&cfg).map_err(|m| LearnError {
            message: m,
            duplicate_of: None,
        })?;
        *guard = cfg;
        drop(guard);

        Ok(LearnResult {
            key: key_name.to_string(),
            format: fmt,
            freq,
            length: len,
            warning: duplicate_of.map(|d| format!("「{d}」と同一の信号として上書き保存しました")),
        })
    }

    /// Non-destructive warm-up for Nature Remo Local API (ESP32 Wi-Fi power-save / stalled first HTTP).
    /// Any HTTP response (including 404 when no IR signal is buffered) means the device is awake.
    pub async fn warmup_local(&self) {
        let (mode, local_ip) = {
            let cfg = lock_or_recover(&self.config);
            (cfg.mode.clone(), cfg.local.ip.clone())
        };
        if mode == "cloud" || local_ip.is_empty() {
            return;
        }
        let Ok((host, port)) = validate_local_host_port(&local_ip) else {
            return;
        };
        let url = format!("http://{host}:{port}/messages");
        const WARMUP_ATTEMPTS: usize = 2;
        const WARMUP_TIMEOUT: Duration = Duration::from_secs(2);
        const WARMUP_RETRY_DELAY: Duration = Duration::from_millis(300);

        for attempt in 1..=WARMUP_ATTEMPTS {
            let started = std::time::Instant::now();
            match self
                .local_http
                .get(&url)
                .header("X-Requested-With", "local")
                .header("Connection", "close")
                .timeout(WARMUP_TIMEOUT)
                .send()
                .await
            {
                Ok(res) => {
                    println!(
                        "[Remo] Local API warmup OK (HTTP {}, {}ms, attempt {attempt}/{WARMUP_ATTEMPTS})",
                        res.status().as_u16(),
                        started.elapsed().as_millis()
                    );
                    return;
                }
                Err(e) => {
                    eprintln!(
                        "[Remo] Local API warmup failed (attempt {attempt}/{WARMUP_ATTEMPTS}, {}ms): {e} (is_connect={}, is_timeout={})",
                        started.elapsed().as_millis(),
                        e.is_connect(),
                        e.is_timeout()
                    );
                    if attempt < WARMUP_ATTEMPTS {
                        tokio::time::sleep(WARMUP_RETRY_DELAY).await;
                    }
                }
            }
        }
    }

    pub async fn send_key(&self, key_name: &str) -> Result<Value, String> {
        let cfg = lock_or_recover(&self.config).clone();
        if cfg.mode == "cloud" {
            self.send_key_cloud(&cfg, key_name).await
        } else {
            self.send_key_local(&cfg, key_name).await
        }
    }

    async fn send_key_local(&self, cfg: &RemoConfig, key_name: &str) -> Result<Value, String> {
        let sig = cfg
            .signals
            .get(key_name)
            .filter(|s| !s.data.is_empty())
            .ok_or_else(|| format!("キー \"{key_name}\" の赤外線信号が学習されていません"))?;
        if cfg.local.ip.is_empty() {
            return Err("Nature Remo のローカル IP が未設定です".to_string());
        }
        let (host, port) = validate_local_host_port(&cfg.local.ip)?;
        let url = format!("http://{host}:{port}/messages");

        const MAX_RETRIES: usize = 2;
        const RETRY_DELAY: Duration = Duration::from_millis(300);
        const REQ_TIMEOUT: Duration = Duration::from_secs(8);

        let mut last_err = String::new();
        let mut response = None;
        for attempt in 0..=MAX_RETRIES {
            match self
                .local_http
                .post(&url)
                .header("X-Requested-With", "local")
                .header("Connection", "close")
                .json(sig)
                .timeout(REQ_TIMEOUT)
                .send()
                .await
            {
                Ok(res) => {
                    response = Some(res);
                    break;
                }
                Err(e) => {
                    let is_connect = e.is_connect();
                    let is_timeout = e.is_timeout();
                    last_err = format!("{e} (is_connect={is_connect}, is_timeout={is_timeout})");
                    // Only retry on connect failure so toggle keys like `power` are never sent twice.
                    if is_connect && attempt < MAX_RETRIES {
                        eprintln!(
                            "[Remo] Local API connect failed ({key_name}, attempt {}/{}): {last_err}; retrying in {}ms",
                            attempt + 1,
                            MAX_RETRIES + 1,
                            RETRY_DELAY.as_millis()
                        );
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    return Err(last_err);
                }
            }
        }

        let res = response.ok_or(last_err)?;
        let status = res.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(format!(
                "Nature Remo Local API 送信失敗 ({key_name}, HTTP {status})"
            ));
        }
        Ok(serde_json::json!({ "ok": true, "mode": "local", "key": key_name }))
    }

    async fn send_key_cloud(&self, cfg: &RemoConfig, key_name: &str) -> Result<Value, String> {
        let token = self.get_cloud_token(cfg);
        if token.is_empty() {
            return Err("Cloud API トークン（環境変数）が未設定です".to_string());
        }
        let signal_id = cfg
            .cloud
            .signal_ids
            .get(key_name)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("キー \"{key_name}\" の Cloud Signal ID が未設定です"))?;

        let url = format!("https://api.nature.global/1/signals/{signal_id}/send");
        let res = self
            .http
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| e.to_string())?;

        {
            let mut rl = lock_or_recover(&self.rate_limit);
            if let Some(v) = res
                .headers()
                .get("x-rate-limit-remaining")
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.parse::<i64>().ok())
            {
                rl.remaining = Some(v);
            }
            if let Some(v) = res
                .headers()
                .get("x-rate-limit-reset")
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.parse::<i64>().ok())
            {
                rl.reset_at = Some(v * 1000);
            }
        }

        let status = res.status().as_u16();
        if status == 429 {
            return Err(
                "Nature Remo Cloud API のレート制限（30 req / 5 min）に達しました".to_string(),
            );
        }
        if !(200..300).contains(&status) {
            return Err(format!(
                "Nature Remo Cloud API 送信失敗 ({key_name}, HTTP {status})"
            ));
        }
        Ok(serde_json::json!({ "ok": true, "mode": "cloud", "key": key_name }))
    }
}

fn signals_equal(a: &IrSignal, b: &IrSignal) -> bool {
    let fa = if a.freq == 0 { 38 } else { a.freq };
    let fb = if b.freq == 0 { 38 } else { b.freq };
    fa == fb && a.data == b.data
}

pub fn normalize_and_validate_ipv4(raw: &str) -> Result<String, String> {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("http://").or_else(|| s.strip_prefix("https://")) {
        s = rest;
    }
    if let Some(idx) = s.find('/') {
        s = &s[..idx];
    }
    if let Some(idx) = s.rfind(':') {
        if s[idx + 1..].chars().all(|c| c.is_ascii_digit()) {
            s = &s[..idx];
        }
    }
    if s.is_empty() {
        return Ok(String::new());
    }
    s.parse::<Ipv4Addr>()
        .map(|ip| ip.to_string())
        .map_err(|_| {
            "NAS-D55HD の IP アドレスは IPv4 形式（例: 192.168.11.80）で指定してください"
                .to_string()
        })
}

fn validate_local_host_port(raw: &str) -> Result<(String, u16), String> {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("http://").or_else(|| s.strip_prefix("https://")) {
        s = rest;
    }
    if let Some(idx) = s.find('/') {
        s = &s[..idx];
    }
    let mut parts = s.split(':');
    let host = parts.next().unwrap_or("");
    let port_str = parts.next();
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return Err("Nature Remo のローカル IP / ホスト名が不正です".to_string());
    }
    let port = if let Some(ps) = port_str {
        let p = ps
            .parse::<u16>()
            .map_err(|_| "Nature Remo のポート番号が不正です".to_string())?;
        if p == 0 {
            return Err("Nature Remo のポート番号が不正です".to_string());
        }
        p
    } else {
        80
    };
    Ok((host.to_string(), port))
}
