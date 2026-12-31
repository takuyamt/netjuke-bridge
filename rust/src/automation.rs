use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use crate::audio::{AudioEngine, PlayOptions};
use crate::config::lock_or_recover;
use crate::nasne::Track;
use crate::remo::{NetjukeConfig, RemoClient, SequenceStep};
use crate::ssdp::DlnaEvent;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationStartOptions {
    #[serde(default)]
    pub skip_power_on: bool,
    pub track_id: Option<String>,
    pub queue_ids: Option<Vec<String>>,
    #[serde(default)]
    pub shuffle: bool,
    pub nasne: Option<String>,
    #[serde(default)]
    pub direct_tracks: Option<Vec<Track>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPlayStatus {
    pub track_id: Option<String>,
    pub shuffle: bool,
    pub queue_count: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationStatus {
    pub state: String,
    pub step: String,
    pub message: String,
    pub error: Option<String>,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub pending_play: Option<PendingPlayStatus>,
    #[serde(default)]
    pub trace: Vec<String>,
}

struct RunnerInner {
    state: String,
    step: String,
    message: String,
    error: Option<String>,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    pending_play: Option<PlayOptions>,
    trace: Vec<String>,
    run_id: u64,
    cancel_tx: Option<watch::Sender<bool>>,
}

pub struct AutomationRunner {
    remo: Arc<RemoClient>,
    dlna_tx: broadcast::Sender<DlnaEvent>,
    audio: Arc<AudioEngine>,
    inner: Mutex<RunnerInner>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn has_playback_payload(opts: &AutomationStartOptions) -> bool {
    opts.track_id.is_some()
        || opts.shuffle
        || opts.direct_tracks.as_ref().map(|v| !v.is_empty()).unwrap_or(false)
}

impl AutomationRunner {
    pub fn new(
        remo: Arc<RemoClient>,
        dlna_tx: broadcast::Sender<DlnaEvent>,
        audio: Arc<AudioEngine>,
    ) -> Arc<Self> {
        Arc::new(Self {
            remo,
            dlna_tx,
            audio,
            inner: Mutex::new(RunnerInner {
                state: "idle".to_string(),
                step: "idle".to_string(),
                message: String::new(),
                error: None,
                started_at: None,
                finished_at: None,
                pending_play: None,
                trace: Vec::new(),
                run_id: 0,
                cancel_tx: None,
            }),
        })
    }

    pub fn get_status(&self) -> AutomationStatus {
        let g = lock_or_recover(&self.inner);
        Self::status_from(&g)
    }

    fn status_from(g: &RunnerInner) -> AutomationStatus {
        AutomationStatus {
            state: g.state.clone(),
            step: g.step.clone(),
            message: g.message.clone(),
            error: g.error.clone(),
            started_at: g.started_at,
            finished_at: g.finished_at,
            pending_play: g.pending_play.as_ref().map(|p| PendingPlayStatus {
                track_id: p.track_id.clone().or_else(|| {
                    p.direct_tracks
                        .as_ref()
                        .and_then(|v| v.first())
                        .map(|t| t.id.clone())
                }),
                shuffle: p.shuffle,
                queue_count: p
                    .direct_tracks
                    .as_ref()
                    .map(|v| v.len().saturating_sub(1))
                    .unwrap_or_else(|| p.queue_ids.as_ref().map(|v| v.len()).unwrap_or(0)),
            }),
            trace: g.trace.clone(),
        }
    }

    fn push_trace(&self, run_id: u64, msg: String) {
        let mut g = lock_or_recover(&self.inner);
        if g.run_id != run_id || g.trace.len() >= 80 {
            return;
        }
        let elapsed = g
            .started_at
            .map(|s| now_ms().saturating_sub(s))
            .unwrap_or(0);
        g.trace.push(format!("+{elapsed}ms {msg}"));
    }

    fn set_step(&self, run_id: u64, step: &str, message: String) {
        {
            let mut g = lock_or_recover(&self.inner);
            if g.run_id != run_id {
                return;
            }
            g.step = step.to_string();
            g.message = message.clone();
            if g.trace.len() < 80 {
                let elapsed = g
                    .started_at
                    .map(|s| now_ms().saturating_sub(s))
                    .unwrap_or(0);
                g.trace.push(format!("+{elapsed}ms [{step}] {message}"));
            }
        }
        println!("[Automation] [{step}] {message}");
    }

    async fn send_key_checked(
        &self,
        key: &str,
        cancel_rx: &watch::Receiver<bool>,
    ) -> Result<(), ExecErr> {
        if *cancel_rx.borrow() {
            return Err(ExecErr::Cancelled);
        }
        {
            let mut g = lock_or_recover(&self.inner);
            if g.trace.len() < 80 {
                let elapsed = g
                    .started_at
                    .map(|s| now_ms().saturating_sub(s))
                    .unwrap_or(0);
                g.trace.push(format!("+{elapsed}ms send_key: {key}"));
            }
        }
        self.remo.send_key(key).await.map_err(ExecErr::Failed)?;
        if *cancel_rx.borrow() {
            return Err(ExecErr::Cancelled);
        }
        Ok(())
    }

    pub fn cancel(&self) -> serde_json::Value {
        let mut g = lock_or_recover(&self.inner);
        if g.state != "running" {
            return serde_json::json!({ "ok": true, "state": g.state });
        }
        g.run_id += 1;
        if let Some(tx) = g.cancel_tx.take() {
            let _ = tx.send(true);
        }
        g.state = "cancelled".to_string();
        g.step = "cancelled".to_string();
        g.message = "キャンセルしました".to_string();
        g.finished_at = Some(now_ms());
        serde_json::json!({ "ok": true, "state": g.state })
    }

    pub fn start(self: &Arc<Self>, options: AutomationStartOptions) -> serde_json::Value {
        let skip_power_on = options.skip_power_on;
        let has_track = has_playback_payload(&options);
        let play_opts = if has_track {
            Some(PlayOptions {
                track_id: options.track_id.clone(),
                queue_ids: options.queue_ids.clone(),
                shuffle: options.shuffle,
                nasne: options.nasne.clone(),
                direct_tracks: options.direct_tracks.clone(),
            })
        } else {
            None
        };

        // Already running -> replace pending playback only
        {
            let mut g = lock_or_recover(&self.inner);
            if g.state == "running" {
                if let Some(po) = play_opts {
                    g.pending_play = Some(po);
                }
                return serde_json::json!({
                    "ok": true,
                    "alreadyRunning": true,
                    "status": Self::status_from(&g)
                });
            }
        }

        // Already connected -> skip IR and play immediately
        if self.audio.is_connected() {
            let status = {
                let mut g = lock_or_recover(&self.inner);
                g.state = "succeeded".to_string();
                g.step = "start_playback".to_string();
                g.message = if has_track {
                    "NAS-D55HD は接続済みのため再生を開始しました".to_string()
                } else {
                    "NAS-D55HD はすでに接続済みです".to_string()
                };
                g.error = None;
                let now = now_ms();
                g.started_at = Some(now);
                g.finished_at = Some(now);
                g.pending_play = None;
                Self::status_from(&g)
            };
            if let Some(po) = play_opts {
                let audio = Arc::clone(&self.audio);
                tokio::spawn(async move {
                    audio.start_from_options(po).await;
                });
            }
            return serde_json::json!({
                "ok": true,
                "alreadyConnected": true,
                "status": status
            });
        }

        // Validate Remo configuration
        if !self.remo.is_configured() {
            let msg = "Nature Remo の接続先（ローカル IP または Cloud トークン）が未設定です".to_string();
            let mut g = lock_or_recover(&self.inner);
            g.state = "failed".to_string();
            g.step = "failed".to_string();
            g.message = msg.clone();
            g.error = Some(msg.clone());
            g.finished_at = Some(now_ms());
            return serde_json::json!({ "ok": false, "error": msg, "status": Self::status_from(&g) });
        }
        let missing = self.remo.get_missing_required_keys(skip_power_on);
        if !missing.is_empty() {
            let msg = format!("未学習の赤外線キーがあります: {}", missing.join(", "));
            let mut g = lock_or_recover(&self.inner);
            g.state = "failed".to_string();
            g.step = "failed".to_string();
            g.message = msg.clone();
            g.error = Some(msg.clone());
            g.finished_at = Some(now_ms());
            return serde_json::json!({ "ok": false, "error": msg, "status": Self::status_from(&g) });
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (run_id, status) = {
            let mut g = lock_or_recover(&self.inner);
            g.run_id += 1;
            g.state = "running".to_string();
            g.step = "starting".to_string();
            g.message = "自動起動シーケンスを開始しました".to_string();
            g.error = None;
            g.started_at = Some(now_ms());
            g.finished_at = None;
            g.pending_play = play_opts;
            g.trace.clear();
            g.cancel_tx = Some(cancel_tx);
            (g.run_id, Self::status_from(&g))
        };

        let runner = Arc::clone(self);
        tokio::spawn(async move {
            runner.execute(run_id, skip_power_on, cancel_rx).await;
        });

        serde_json::json!({ "ok": true, "started": true, "status": status })
    }

    async fn sleep_cancellable(ms: u64, cancel_rx: &mut watch::Receiver<bool>) -> Result<(), ()> {
        if ms == 0 {
            return Ok(());
        }
        if *cancel_rx.borrow() {
            return Err(());
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
            _ = cancel_rx.changed() => Err(()),
        }
    }

    async fn wait_event<F>(
        rx: &mut broadcast::Receiver<DlnaEvent>,
        timeout_ms: u64,
        cancel_rx: &mut watch::Receiver<bool>,
        mut predicate: F,
    ) -> Result<Option<DlnaEvent>, ()>
    where
        F: FnMut(&DlnaEvent) -> bool,
    {
        if *cancel_rx.borrow() {
            return Err(());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => return Ok(None),
                _ = cancel_rx.changed() => return Err(()),
                res = rx.recv() => {
                    match res {
                        Ok(ev) if predicate(&ev) => return Ok(Some(ev)),
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return Ok(None),
                    }
                }
            }
        }
    }

    async fn execute(self: Arc<Self>, run_id: u64, skip_power_on: bool, mut cancel_rx: watch::Receiver<bool>) {
        // Record DLNA events into `status.trace` for diagnosing real-device boot sequences.
        let mut ev_rx = self.dlna_tx.subscribe();
        let trace_runner = Arc::clone(&self);
        let mut trace_cancel = cancel_rx.clone();
        let trace_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = trace_cancel.changed() => break,
                    res = ev_rx.recv() => match res {
                        Ok(ev) => trace_runner.push_trace(run_id, format!("dlna: {ev:?}")),
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            trace_runner.push_trace(run_id, format!("dlna: lagged {n}"));
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        });
        let res = self.execute_inner(run_id, skip_power_on, &mut cancel_rx).await;
        trace_task.abort();
        match res {
            Ok(()) => {}
            Err(ExecErr::Cancelled) => {}
            Err(ExecErr::Failed(err_msg)) => {
                let mut g = lock_or_recover(&self.inner);
                if g.run_id != run_id {
                    return;
                }
                g.state = "failed".to_string();
                g.step = "failed".to_string();
                g.error = Some(err_msg.clone());
                g.message = format!("自動起動に失敗しました: {err_msg}");
                g.finished_at = Some(now_ms());
                g.cancel_tx = None;
                eprintln!("[Automation] Failed: {err_msg}");
            }
        }
    }

    async fn execute_inner(
        &self,
        run_id: u64,
        skip_power_on: bool,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), ExecErr> {
        let cfg = self.remo.get_config_snapshot();
        let nj = cfg.netjuke;

        // Subscribe before power_on so Browse(0)/Browse(Live) arriving during boot wait are not missed.
        let mut track_rx = self.dlna_tx.subscribe();
        let mut server_ready = false;

        if !skip_power_on {
            match self
                .step_power_on(run_id, &nj, &mut track_rx, cancel_rx)
                .await?
            {
                StepOutcome::Connected => return Ok(()),
                StepOutcome::ServerReady => server_ready = true,
                StepOutcome::Continue => {}
            }
        }
        if self.audio.is_connected() {
            self.finish_success(run_id).await;
            return Ok(());
        }

        if !server_ready {
            let open_seq: Vec<SequenceStep> = if cfg.sequences.open_dlna_menu.is_empty() {
                vec![SequenceStep {
                    key: "home_network".to_string(),
                    delay_ms: 2500,
                }]
            } else {
                cfg.sequences.open_dlna_menu
            };

            let found_server = match self
                .step_open_dlna_menu(run_id, &nj.ip, &open_seq, &mut track_rx, cancel_rx)
                .await?
            {
                MenuOpenOutcome::Connected => return Ok(()),
                MenuOpenOutcome::Ready { found_server } => found_server,
            };

            if matches!(
                self.step_find_server(run_id, &nj, found_server, &mut track_rx, cancel_rx)
                    .await?,
                StepOutcome::Connected
            ) {
                return Ok(());
            }
        }

        self.step_enter_and_start_stream(run_id, &nj, server_ready, cancel_rx)
            .await
    }

    async fn finish_power_on_server_ready(
        &self,
        run_id: u64,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<StepOutcome, ExecErr> {
        self.set_step(
            run_id,
            "boot_wait",
            "前回表示していた Netjuke-Bridge への自動接続を検知しました (dlna:browse)".to_string(),
        );
        // Allow NAS-D55HD a short moment to finish rendering the folder screen before sending `down`.
        Self::sleep_cancellable(1000, cancel_rx)
            .await
            .map_err(|_| ExecErr::Cancelled)?;
        if self.audio.is_connected() {
            self.finish_success(run_id).await;
            return Ok(StepOutcome::Connected);
        }
        Ok(StepOutcome::ServerReady)
    }

    async fn step_power_on(
        &self,
        run_id: u64,
        nj: &NetjukeConfig,
        track_rx: &mut broadcast::Receiver<DlnaEvent>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<StepOutcome, ExecErr> {
        let target_ip = nj.ip.as_str();
        self.set_step(
            run_id,
            "power_on",
            "NAS-D55HD の電源ON信号を送信しています...".to_string(),
        );
        // Wake Nature Remo Local API with a non-destructive GET before sending toggle `power`.
        self.remo.warmup_local().await;
        if *cancel_rx.borrow() {
            return Err(ExecErr::Cancelled);
        }
        self.send_key_checked("power", cancel_rx).await?;

        let settle = nj.min_boot_wait_ms.min(nj.boot_wait_ms);
        if settle > 0 {
            let sec = (nj.boot_wait_ms as f64 / 1000.0).round() as u64;
            let msg = if !target_ip.is_empty() {
                format!("NAS-D55HD ({target_ip}) の起動を待機しています... (最大{sec}秒)")
            } else {
                format!("NAS-D55HD の起動を待機しています... ({sec}秒)")
            };
            self.set_step(run_id, "boot_wait", msg);
            Self::sleep_cancellable(settle, cancel_rx)
                .await
                .map_err(|_| ExecErr::Cancelled)?;
        }

        if self.audio.is_connected() {
            self.finish_success(run_id).await;
            return Ok(StepOutcome::Connected);
        }

        // Check events that already arrived during min_boot_wait_ms before entering wait_event.
        let sig = drain_dlna_signals(track_rx, target_ip);
        if sig.seen_browse {
            return self.finish_power_on_server_ready(run_id, cancel_rx).await;
        }

        let remaining = nj.boot_wait_ms.saturating_sub(settle);
        if remaining > 0 && !self.audio.is_connected() {
            // If Description/CDS already arrived from target_ip during settle, wait briefly for a
            // follow-up Browse(0) instead of waiting the full remaining boot_wait_ms.
            let already_discovered = !target_ip.is_empty() && (sig.seen_desc || sig.seen_cds);
            let wait_ms = if already_discovered {
                remaining.min(4000)
            } else {
                remaining
            };
            let ev = Self::wait_event(track_rx, wait_ms, cancel_rx, |ev| {
                if is_server_browse(target_ip, ev) {
                    return true;
                }
                match ev {
                    DlnaEvent::StreamConnected { ip } => ip_matches(target_ip, ip),
                    DlnaEvent::Description { ip } | DlnaEvent::SsdpMSearch { ip }
                        if !already_discovered =>
                    {
                        !target_ip.is_empty() && ip_matches(target_ip, ip)
                    }
                    _ => false,
                }
            })
            .await
            .map_err(|_| ExecErr::Cancelled)?;

            if let Some(matched) = ev {
                if is_server_browse(target_ip, &matched) {
                    return self.finish_power_on_server_ready(run_id, cancel_rx).await;
                }
                if !matches!(matched, DlnaEvent::StreamConnected { .. }) {
                    let ev_name = match matched {
                        DlnaEvent::Description { .. } => "dlna:description",
                        DlnaEvent::SsdpMSearch { .. } => "ssdp:msearch",
                        _ => "dlna",
                    };
                    self.set_step(
                        run_id,
                        "boot_wait",
                        format!("NAS-D55HD のネットワーク応答を検知しました ({ev_name})"),
                    );
                    // Wait actively for Browse(0)/Browse(Live) (auto-selected last server)
                    // instead of a short blind sleep that can miss it and exit the folder.
                    let post_ev = Self::wait_event(
                        track_rx,
                        remaining.min(4000),
                        cancel_rx,
                        |ev| {
                            is_server_browse(target_ip, ev)
                                || matches!(ev, DlnaEvent::StreamConnected { ip } if ip_matches(target_ip, ip))
                        },
                    )
                    .await
                    .map_err(|_| ExecErr::Cancelled)?;
                    if self.audio.is_connected() {
                        self.finish_success(run_id).await;
                        return Ok(StepOutcome::Connected);
                    }
                    if post_ev.as_ref().is_some_and(|e| is_server_browse(target_ip, e))
                        || drain_dlna_signals(track_rx, target_ip).seen_browse
                    {
                        return self.finish_power_on_server_ready(run_id, cancel_rx).await;
                    }
                }
            } else if drain_dlna_signals(track_rx, target_ip).seen_browse {
                return self.finish_power_on_server_ready(run_id, cancel_rx).await;
            }
        }

        if self.audio.is_connected() {
            self.finish_success(run_id).await;
            return Ok(StepOutcome::Connected);
        }
        Ok(StepOutcome::Continue)
    }

    async fn step_open_dlna_menu(
        &self,
        run_id: u64,
        target_ip: &str,
        open_seq: &[SequenceStep],
        track_rx: &mut broadcast::Receiver<DlnaEvent>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<MenuOpenOutcome, ExecErr> {
        self.set_step(
            run_id,
            "open_dlna_menu",
            "「ホームネットワーク」画面を開いています...".to_string(),
        );
        for item in open_seq {
            self.send_key_checked(&item.key, cancel_rx).await?;
            if item.delay_ms > 0 {
                Self::sleep_cancellable(item.delay_ms, cancel_rx)
                    .await
                    .map_err(|_| ExecErr::Cancelled)?;
            }
        }

        if self.audio.is_connected() {
            self.finish_success(run_id).await;
            return Ok(MenuOpenOutcome::Connected);
        }

        // Wait until NAS-D55HD completes UPnP discovery up to /ContentDirectory.xml (or Browse)
        // so Netjuke-Bridge is actually registered at the bottom of the server list before `up` is sent.
        let sig = drain_dlna_signals(track_rx, target_ip);
        let mut found_server = sig.seen_browse;
        let mut seen_desc = sig.seen_desc;
        let mut seen_cds = sig.seen_cds;

        if !found_server && !seen_cds {
            self.set_step(
                run_id,
                "open_dlna_menu",
                "サーバー一覧の読み込み完了を待機しています...".to_string(),
            );
            let mut list_rx = self.dlna_tx.subscribe();
            let ev = Self::wait_event(&mut list_rx, 8000, cancel_rx, |ev| {
                is_direct_browse(target_ip, ev, "0")
                    || is_direct_browse(target_ip, ev, "Live")
                    || matches!(ev, DlnaEvent::ContentDirectoryScpd { ip } if ip_matches(target_ip, ip))
                    || matches!(ev, DlnaEvent::StreamConnected { ip } if ip_matches(target_ip, ip))
            })
            .await
            .map_err(|_| ExecErr::Cancelled)?;

            if self.audio.is_connected() {
                self.finish_success(run_id).await;
                return Ok(MenuOpenOutcome::Connected);
            }

            let sig2 = drain_dlna_signals(track_rx, target_ip);
            if sig2.seen_browse
                || matches!(
                    ev.as_ref(),
                    Some(e) if is_direct_browse(target_ip, e, "0") || is_direct_browse(target_ip, e, "Live")
                )
            {
                found_server = true;
            }
            if sig2.seen_cds || matches!(ev.as_ref(), Some(DlnaEvent::ContentDirectoryScpd { .. })) {
                seen_cds = true;
            }
            if sig2.seen_desc {
                seen_desc = true;
            }
        }

        // Give NAS-D55HD a short moment to finish rendering the server list after discovery
        if !found_server && (seen_cds || seen_desc) {
            let render_wait_ms = if seen_cds { 1200 } else { 1500 };
            Self::sleep_cancellable(render_wait_ms, cancel_rx)
                .await
                .map_err(|_| ExecErr::Cancelled)?;
            if drain_dlna_signals(track_rx, target_ip).seen_browse {
                found_server = true;
            }
        }

        if found_server {
            self.set_step(
                run_id,
                "find_server",
                "前回表示していた Netjuke-Bridge への自動接続を検知しました".to_string(),
            );
        }

        Ok(MenuOpenOutcome::Ready { found_server })
    }

    async fn step_find_server(
        &self,
        run_id: u64,
        nj: &NetjukeConfig,
        mut found_server: bool,
        track_rx: &mut broadcast::Receiver<DlnaEvent>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<StepOutcome, ExecErr> {
        let target_ip = nj.ip.as_str();
        let reverse_search = nj.server_search_direction != "down";
        let move_key = if reverse_search { "up" } else { "down" };
        let dir_label = if reverse_search { "逆順" } else { "通常" };

        // In reverse mode, press `up` once from the top item to wrap around to the bottom
        if !found_server && reverse_search {
            if *cancel_rx.borrow() {
                return Err(ExecErr::Cancelled);
            }
            if self.audio.is_connected() {
                self.finish_success(run_id).await;
                return Ok(StepOutcome::Connected);
            }
            self.set_step(
                run_id,
                "find_server",
                "サーバー一覧の末尾へ移動しています（逆順探索）...".to_string(),
            );
            self.send_key_checked("up", cancel_rx).await?;
            Self::sleep_cancellable(nj.key_interval_ms, cancel_rx)
                .await
                .map_err(|_| ExecErr::Cancelled)?;
            if drain_dlna_signals(track_rx, target_ip).seen_browse {
                found_server = true;
                self.set_step(
                    run_id,
                    "find_server",
                    "Netjuke-Bridge へのアクセスを検知しました".to_string(),
                );
            }
        }

        for attempt in 1..=nj.max_server_search_tries {
            if found_server {
                break;
            }
            if *cancel_rx.borrow() {
                return Err(ExecErr::Cancelled);
            }
            if self.audio.is_connected() {
                self.finish_success(run_id).await;
                return Ok(StepOutcome::Connected);
            }

            self.set_step(
                run_id,
                "find_server",
                format!(
                    "Netjuke-Bridge サーバーを探索しています... ({dir_label} {attempt}/{})",
                    nj.max_server_search_tries
                ),
            );

            let mut wait_rx = self.dlna_tx.subscribe();
            self.send_key_checked("enter", cancel_rx).await?;
            let matched = Self::wait_event(&mut wait_rx, nj.browse_timeout_ms, cancel_rx, |ev| {
                is_direct_browse(target_ip, ev, "0") || is_direct_browse(target_ip, ev, "Live")
            })
            .await
            .map_err(|_| ExecErr::Cancelled)?;

            if matched.is_some() || drain_dlna_signals(track_rx, target_ip).seen_browse {
                found_server = true;
                self.set_step(
                    run_id,
                    "find_server",
                    "Netjuke-Bridge へのアクセスを検知しました".to_string(),
                );
                break;
            }

            if attempt < nj.max_server_search_tries {
                // If attempt 1 failed in reverse mode, NAS-D55HD may have auto-entered the previous
                // server (e.g. `nasne`), so `up` -> `enter` landed inside its subfolder (e.g. フォト).
                // Pressing `back` twice escapes subfolder -> `nasne` root -> server list, then `up`
                // wraps to `Netjuke-Bridge` at the bottom.
                let recovery_keys: &[&str] = if reverse_search && attempt == 1 {
                    self.set_step(
                        run_id,
                        "find_server",
                        "前回サーバー（nasne等）の階層から抜けてサーバー一覧へ戻っています...".to_string(),
                    );
                    &["back", "back", move_key]
                } else {
                    &["back", move_key]
                };
                for &key in recovery_keys {
                    self.send_key_checked(key, cancel_rx).await?;
                    Self::sleep_cancellable(nj.key_interval_ms, cancel_rx)
                        .await
                        .map_err(|_| ExecErr::Cancelled)?;
                    if drain_dlna_signals(track_rx, target_ip).seen_browse {
                        found_server = true;
                        self.set_step(
                            run_id,
                            "find_server",
                            "Netjuke-Bridge へのアクセスを検知しました".to_string(),
                        );
                        break;
                    }
                }
            }
        }

        if !found_server {
            return Err(ExecErr::Failed(format!(
                "Netjuke-Bridge サーバーを見つけられませんでした（{}回試行）。ホームネットワーク画面が表示されているか確認してください。",
                nj.max_server_search_tries
            )));
        }

        Ok(StepOutcome::Continue)
    }

    async fn step_enter_and_start_stream(
        &self,
        run_id: u64,
        nj: &NetjukeConfig,
        skipped_home_network: bool,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), ExecErr> {
        let target_ip = nj.ip.as_str();
        // Step 4: Move cursor from "↑ ホームネットワークサーバ選択画面に戻る" to "PC Control"
        Self::sleep_cancellable(nj.key_interval_ms, cancel_rx)
            .await
            .map_err(|_| ExecErr::Cancelled)?;
        if self.audio.is_connected() {
            self.finish_success(run_id).await;
            return Ok(());
        }

        self.set_step(
            run_id,
            "enter_live_folder",
            "「PC Control」フォルダを選択しています...".to_string(),
        );
        self.send_key_checked("down", cancel_rx).await?;
        Self::sleep_cancellable(nj.key_interval_ms, cancel_rx)
            .await
            .map_err(|_| ExecErr::Cancelled)?;
        if self.audio.is_connected() {
            self.finish_success(run_id).await;
            return Ok(());
        }

        // Step 5: Start "Netjuke Live Stream" (wait for GET /stream/live.pcm)
        self.set_step(
            run_id,
            "start_stream",
            "「Netjuke Live Stream」の再生を開始しています...".to_string(),
        );
        let play_key = if self.remo.has_key("play") {
            "play"
        } else {
            "enter"
        };
        let mut stream_rx = self.dlna_tx.subscribe();
        self.send_key_checked(play_key, cancel_rx).await?;
        let stream_ev = Self::wait_event(&mut stream_rx, nj.stream_timeout_ms, cancel_rx, |ev| {
            matches!(ev, DlnaEvent::StreamConnected { ip } if ip_matches(target_ip, ip))
        })
        .await
        .map_err(|_| ExecErr::Cancelled)?;

        if stream_ev.is_none() && !self.audio.is_connected() {
            eprintln!(
                "[Automation] Stream connect timeout (skipped_home_network={skipped_home_network})"
            );
            let msg = if skipped_home_network {
                "NAS-D55HD からのストリーム接続を検知できませんでした（前回サーバー自動選択として home_network をスキップ後にタイムアウト）"
            } else {
                "NAS-D55HD からのストリーム接続を検知できませんでした（タイムアウト）"
            };
            return Err(ExecErr::Failed(msg.to_string()));
        }

        self.finish_success(run_id).await;
        Ok(())
    }

    async fn finish_success(&self, run_id: u64) {
        self.set_step(
            run_id,
            "start_playback",
            "NAS-D55HD と接続しました。再生を開始します...".to_string(),
        );
        let pending = {
            let mut g = lock_or_recover(&self.inner);
            if g.run_id != run_id {
                return;
            }
            g.pending_play.take()
        };
        let had_pending = pending.is_some();
        if let Some(po) = pending {
            self.audio.start_from_options(po).await;
        }
        let mut g = lock_or_recover(&self.inner);
        if g.run_id != run_id {
            return;
        }
        g.state = "succeeded".to_string();
        g.step = "succeeded".to_string();
        g.message = if had_pending {
            "接続・再生開始が完了しました".to_string()
        } else {
            "NAS-D55HD との接続が完了しました".to_string()
        };
        g.error = None;
        g.finished_at = Some(now_ms());
        g.cancel_tx = None;
    }
}

fn ip_matches(target_ip: &str, ip: &str) -> bool {
    target_ip.is_empty() || ip.is_empty() || ip == target_ip
}

fn is_direct_browse(target_ip: &str, ev: &DlnaEvent, obj_id: &str) -> bool {
    match ev {
        DlnaEvent::Browse {
            ip,
            object_id,
            browse_flag,
        } => ip_matches(target_ip, ip) && object_id == obj_id && browse_flag != "BrowseMetadata",
        _ => false,
    }
}

fn is_server_browse(target_ip: &str, ev: &DlnaEvent) -> bool {
    is_direct_browse(target_ip, ev, "0") || is_direct_browse(target_ip, ev, "Live")
}

struct DlnaSignals {
    seen_browse: bool,
    seen_desc: bool,
    seen_cds: bool,
}

fn drain_dlna_signals(rx: &mut broadcast::Receiver<DlnaEvent>, target_ip: &str) -> DlnaSignals {
    let mut sig = DlnaSignals {
        seen_browse: false,
        seen_desc: false,
        seen_cds: false,
    };
    loop {
        match rx.try_recv() {
            Ok(ev) => {
                if is_server_browse(target_ip, &ev) {
                    sig.seen_browse = true;
                } else if matches!(&ev, DlnaEvent::ContentDirectoryScpd { ip } if ip_matches(target_ip, ip))
                {
                    sig.seen_cds = true;
                } else if matches!(&ev, DlnaEvent::Description { ip } if ip_matches(target_ip, ip))
                {
                    sig.seen_desc = true;
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(_) => break,
        }
    }
    sig
}

enum StepOutcome {
    Continue,
    Connected,
    ServerReady,
}

enum MenuOpenOutcome {
    Connected,
    Ready { found_server: bool },
}

enum ExecErr {
    Cancelled,
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_drain_dlna_signals_detects_browse_during_boot_wait() {
        let (tx, mut rx) = broadcast::channel::<DlnaEvent>(16);
        let _ = tx.send(DlnaEvent::Description {
            ip: "192.168.11.20".to_string(),
        });
        let _ = tx.send(DlnaEvent::ContentDirectoryScpd {
            ip: "192.168.11.20".to_string(),
        });
        let _ = tx.send(DlnaEvent::Browse {
            ip: "192.168.11.20".to_string(),
            object_id: "0".to_string(),
            browse_flag: "BrowseDirectChildren".to_string(),
        });

        let sig = drain_dlna_signals(&mut rx, "192.168.11.20");
        assert!(sig.seen_desc);
        assert!(sig.seen_cds);
        assert!(sig.seen_browse);
    }

    #[test]
    fn test_is_server_browse_filters_ip_and_flag() {
        let direct_0 = DlnaEvent::Browse {
            ip: "192.168.11.20".to_string(),
            object_id: "0".to_string(),
            browse_flag: "BrowseDirectChildren".to_string(),
        };
        let metadata_0 = DlnaEvent::Browse {
            ip: "192.168.11.20".to_string(),
            object_id: "0".to_string(),
            browse_flag: "BrowseMetadata".to_string(),
        };
        let other_ip = DlnaEvent::Browse {
            ip: "192.168.11.99".to_string(),
            object_id: "Live".to_string(),
            browse_flag: "BrowseDirectChildren".to_string(),
        };

        assert!(is_server_browse("192.168.11.20", &direct_0));
        assert!(!is_server_browse("192.168.11.20", &metadata_0));
        assert!(!is_server_browse("192.168.11.20", &other_ip));
    }
}
