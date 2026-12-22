class CancelledError extends Error {
  constructor() {
    super('自動起動がキャンセルされました');
    this.name = 'CancelledError';
  }
}

class AutomationRunner {
  constructor({ remoClient, dlnaEvents, isConnected, onStartPlayback }) {
    this.remoClient = remoClient;
    this.dlnaEvents = dlnaEvents;
    this.isConnected = isConnected;
    this.onStartPlayback = onStartPlayback;

    this.state = 'idle'; // 'idle' | 'running' | 'succeeded' | 'failed' | 'cancelled'
    this.step = 'idle';
    this.message = '';
    this.error = null;
    this.startedAt = null;
    this.finishedAt = null;
    this.pendingPlay = null;
    this.runId = 0;
    this._cancelCallbacks = new Set();
  }

  getStatus() {
    return {
      state: this.state,
      step: this.step,
      message: this.message,
      error: this.error,
      startedAt: this.startedAt,
      finishedAt: this.finishedAt,
      pendingPlay: this.pendingPlay
        ? {
            trackId: this.pendingPlay.trackId || null,
            shuffle: Boolean(this.pendingPlay.shuffle),
            queueCount: Array.isArray(this.pendingPlay.queueIds) ? this.pendingPlay.queueIds.length : 0,
          }
        : null,
    };
  }

  _setStep(step, message) {
    this.step = step;
    this.message = message;
    console.log(`[Automation] [${step}] ${message}`);
  }

  _hasPlaybackPayload(opts) {
    return Boolean(opts && (opts.trackId || opts.shuffle));
  }

  _sleep(ms, runId) {
    if (ms <= 0) return Promise.resolve();
    return new Promise((resolve, reject) => {
      if (this.runId !== runId) return reject(new CancelledError());
      const timer = setTimeout(() => {
        this._cancelCallbacks.delete(onCancel);
        resolve();
      }, ms);
      const onCancel = () => {
        clearTimeout(timer);
        this._cancelCallbacks.delete(onCancel);
        reject(new CancelledError());
      };
      this._cancelCallbacks.add(onCancel);
    });
  }

  _createEventWaiter(eventName, predicate, timeoutMs, runId) {
    let cleanup = () => {};
    let settled = false;

    const promise = new Promise((resolve, reject) => {
      if (this.runId !== runId) return reject(new CancelledError());

      cleanup = () => {
        clearTimeout(timer);
        this.dlnaEvents.removeListener(eventName, onEvent);
        this._cancelCallbacks.delete(onCancel);
      };

      const onEvent = (payload) => {
        if (settled) return;
        if (!predicate || predicate(payload)) {
          settled = true;
          cleanup();
          resolve({ matched: true, payload });
        }
      };

      const onCancel = () => {
        if (settled) return;
        settled = true;
        cleanup();
        reject(new CancelledError());
      };

      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        cleanup();
        resolve({ matched: false, payload: null });
      }, timeoutMs);

      this.dlnaEvents.on(eventName, onEvent);
      this._cancelCallbacks.add(onCancel);
    });

    return {
      promise,
      abort: () => {
        if (!settled) {
          settled = true;
          cleanup();
        }
      },
    };
  }

  async _sendKeyAndWait(keyName, eventName, predicate, timeoutMs, runId) {
    const waiter = this._createEventWaiter(eventName, predicate, timeoutMs, runId);
    try {
      await this.remoClient.sendKey(keyName);
    } catch (err) {
      waiter.abort();
      waiter.promise.catch(() => {});
      throw err;
    }
    return waiter.promise;
  }

  _waitForAnyEvent(specs, timeoutMs, runId) {
    return new Promise((resolve, reject) => {
      if (this.runId !== runId) return reject(new CancelledError());
      let settled = false;
      const listeners = [];

      const cleanup = () => {
        clearTimeout(timer);
        for (const { eventName, fn } of listeners) {
          this.dlnaEvents.removeListener(eventName, fn);
        }
        this._cancelCallbacks.delete(onCancel);
      };

      for (const { eventName, predicate } of specs) {
        const fn = (payload) => {
          if (settled) return;
          if (!predicate || predicate(payload)) {
            settled = true;
            cleanup();
            resolve({ matched: true, eventName, payload });
          }
        };
        listeners.push({ eventName, fn });
        this.dlnaEvents.on(eventName, fn);
      }

      const onCancel = () => {
        if (settled) return;
        settled = true;
        cleanup();
        reject(new CancelledError());
      };

      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        cleanup();
        resolve({ matched: false, eventName: null, payload: null });
      }, timeoutMs);

      this._cancelCallbacks.add(onCancel);
    });
  }

  cancel() {
    if (this.state !== 'running') {
      return { ok: true, state: this.state };
    }
    this.runId += 1;
    for (const cb of Array.from(this._cancelCallbacks)) {
      cb();
    }
    this._cancelCallbacks.clear();
    this.state = 'cancelled';
    this.step = 'cancelled';
    this.message = 'キャンセルしました';
    this.finishedAt = Date.now();
    return { ok: true, state: this.state };
  }

  start(options = {}) {
    const skipPowerOn = Boolean(options.skipPowerOn);

    // If already running, only update pending playback target without duplicating IR sends
    if (this.state === 'running') {
      if (this._hasPlaybackPayload(options)) {
        this.pendingPlay = {
          trackId: options.trackId || null,
          queueIds: Array.isArray(options.queueIds) ? options.queueIds : null,
          shuffle: Boolean(options.shuffle),
          nasne: options.nasne || 'all',
        };
      }
      return { ok: true, alreadyRunning: true, status: this.getStatus() };
    }

    // If already connected, skip IR and start playback immediately
    if (this.isConnected()) {
      const hasTrack = this._hasPlaybackPayload(options);
      this.state = 'succeeded';
      this.step = 'start_playback';
      this.message = hasTrack
        ? 'NAS-D55HD は接続済みのため再生を開始しました'
        : 'NAS-D55HD はすでに接続済みです';
      this.error = null;
      this.startedAt = Date.now();
      this.finishedAt = Date.now();
      this.pendingPlay = null;
      if (hasTrack && this.onStartPlayback) {
        this.onStartPlayback(options);
      }
      return { ok: true, alreadyConnected: true, status: this.getStatus() };
    }

    // Validate Nature Remo configuration before starting
    if (!this.remoClient.isConfigured()) {
      const msg = 'Nature Remo の接続先（ローカル IP または Cloud トークン）が未設定です';
      this.state = 'failed';
      this.step = 'failed';
      this.message = msg;
      this.error = msg;
      this.finishedAt = Date.now();
      return { ok: false, error: msg, status: this.getStatus() };
    }
    const missing = this.remoClient.getMissingRequiredKeys(skipPowerOn);
    if (missing.length > 0) {
      const msg = `未学習の赤外線キーがあります: ${missing.join(', ')}`;
      this.state = 'failed';
      this.step = 'failed';
      this.message = msg;
      this.error = msg;
      this.finishedAt = Date.now();
      return { ok: false, error: msg, status: this.getStatus() };
    }

    this.runId += 1;
    const myRunId = this.runId;
    this.state = 'running';
    this.step = 'starting';
    this.message = '自動起動シーケンスを開始しました';
    this.error = null;
    this.startedAt = Date.now();
    this.finishedAt = null;
    this.pendingPlay = this._hasPlaybackPayload(options)
      ? {
          trackId: options.trackId || null,
          queueIds: Array.isArray(options.queueIds) ? options.queueIds : null,
          shuffle: Boolean(options.shuffle),
          nasne: options.nasne || 'all',
        }
      : null;

    // Run asynchronously so the HTTP response returns immediately
    this._execute(myRunId, skipPowerOn).catch(() => {});
    return { ok: true, started: true, status: this.getStatus() };
  }

  async _execute(runId, skipPowerOn) {
    const cfg = this.remoClient.config;
    const nj = cfg.netjuke || {};
    const bootWaitMs = nj.bootWaitMs ?? 15000;
    const minBootWaitMs = nj.minBootWaitMs ?? 3000;
    const keyIntervalMs = nj.keyIntervalMs ?? 700;
    const maxServerSearchTries = nj.maxServerSearchTries ?? 6;
    const browseTimeoutMs = nj.browseTimeoutMs ?? 3000;
    const streamTimeoutMs = nj.streamTimeoutMs ?? 10000;
    const targetIp = nj.ip || '';

    const ipMatches = (payload) => !targetIp || !payload || !payload.ip || payload.ip === targetIp;
    const isDirectBrowse = (payload, objectId) =>
      ipMatches(payload) &&
      payload &&
      payload.objectId === objectId &&
      payload.browseFlag !== 'BrowseMetadata';

    try {
      // Step 1: Power ON + boot wait
      // Only allow SSDP/description early-exit when netjuke.ip is explicitly configured
      // to avoid false triggers from other LAN devices (PCs, nasne, routers).
      if (!skipPowerOn) {
        this._setStep('power_on', 'NAS-D55HD の電源ON信号を送信しています...');
        await this.remoClient.sendKey('power');

        const settle = Math.min(minBootWaitMs, bootWaitMs);
        if (settle > 0) {
          this._setStep(
            'boot_wait',
            targetIp
              ? `NAS-D55HD (${targetIp}) の起動を待機しています... (最大${Math.round(bootWaitMs / 1000)}秒)`
              : `NAS-D55HD の起動を待機しています... (${Math.round(bootWaitMs / 1000)}秒)`
          );
          await this._sleep(settle, runId);
        }

        const remainingBoot = Math.max(0, bootWaitMs - settle);
        if (remainingBoot > 0 && !this.isConnected()) {
          const bootWatchEvents = targetIp
            ? [
                { eventName: 'dlna:description', predicate: ipMatches },
                { eventName: 'ssdp:msearch', predicate: ipMatches },
                { eventName: 'dlna:stream_connected', predicate: ipMatches },
              ]
            : [{ eventName: 'dlna:stream_connected', predicate: ipMatches }];

          const bootEv = await this._waitForAnyEvent(bootWatchEvents, remainingBoot, runId);
          if (bootEv.matched && bootEv.eventName !== 'dlna:stream_connected') {
            this._setStep('boot_wait', `NAS-D55HD のネットワーク応答を検知しました (${bootEv.eventName})`);
            await this._sleep(1000, runId);
          }
        }
      }

      if (this.isConnected()) {
        return this._finishSuccess();
      }

      // Step 2: Open DLNA menu (dedicated home_network button by default)
      // Track Browse events continuously across open_dlna_menu AND find_server
      // because Sony NAS-D55HD:
      // 1) restores the last-opened server/folder during open_dlna_menu, and
      // 2) may send Browse(0) / Browse(Live) slightly after browseTimeoutMs elapses.
      let seenRootBrowse = false;
      const onTrackBrowse = (p) => {
        if (isDirectBrowse(p, '0') || isDirectBrowse(p, 'Live')) {
          seenRootBrowse = true;
        }
      };

      const openSeq =
        cfg.sequences && Array.isArray(cfg.sequences.openDlnaMenu) && cfg.sequences.openDlnaMenu.length > 0
          ? cfg.sequences.openDlnaMenu
          : [{ key: 'home_network', delayMs: 2500 }];

      this.dlnaEvents.on('dlna:browse', onTrackBrowse);
      let foundServer = false;
      try {
        this._setStep('open_dlna_menu', '「ホームネットワーク」画面を開いています...');
        for (const item of openSeq) {
          if (this.runId !== runId) throw new CancelledError();
          await this.remoClient.sendKey(item.key);
          if (item.delayMs > 0) {
            await this._sleep(item.delayMs, runId);
          }
        }

        if (this.isConnected()) {
          return this._finishSuccess();
        }

        // Step 3: Closed-loop server search (detect ContentDirectory#BrowseDirectChildren ObjectID="0" / "Live")
        foundServer = seenRootBrowse;
        if (foundServer) {
          this._setStep('find_server', '前回表示していた Netjuke-Bridge への自動接続を検知しました');
        }
        for (let attempt = 1; !foundServer && attempt <= maxServerSearchTries; attempt++) {
          if (this.runId !== runId) throw new CancelledError();
          if (this.isConnected()) return this._finishSuccess();

          this._setStep(
            'find_server',
            `Netjuke-Bridge サーバーを探索しています... (${attempt}/${maxServerSearchTries})`
          );

          const rootRes = await this._sendKeyAndWait(
            'enter',
            'dlna:browse',
            (p) => isDirectBrowse(p, '0') || isDirectBrowse(p, 'Live'),
            browseTimeoutMs,
            runId
          );

          if (rootRes.matched || seenRootBrowse) {
            foundServer = true;
            this._setStep('find_server', 'Netjuke-Bridge へのアクセスを検知しました');
            break;
          }

          if (attempt < maxServerSearchTries) {
            if (seenRootBrowse) {
              foundServer = true;
              break;
            }
            await this.remoClient.sendKey('back');
            await this._sleep(keyIntervalMs, runId);
            if (seenRootBrowse) {
              foundServer = true;
              this._setStep('find_server', 'Netjuke-Bridge へのアクセスを検知しました');
              break;
            }
            await this.remoClient.sendKey('down');
            await this._sleep(keyIntervalMs, runId);
            if (seenRootBrowse) {
              foundServer = true;
              this._setStep('find_server', 'Netjuke-Bridge へのアクセスを検知しました');
              break;
            }
          }
        }
      } finally {
        this.dlnaEvents.removeListener('dlna:browse', onTrackBrowse);
      }

      if (!foundServer) {
        throw new Error(
          `Netjuke-Bridge サーバーを見つけられませんでした（${maxServerSearchTries}回試行）。ホームネットワーク画面が表示されているか確認してください。`
        );
      }

      // Step 4: Move cursor from "↑ ホームネットワークサーバ選択画面に戻る" to "PC Control"
      // and start "Netjuke Live Stream" directly with play (verified on Sony NAS-D55HD).
      await this._sleep(keyIntervalMs, runId);
      if (this.isConnected()) return this._finishSuccess();

      this._setStep('enter_live_folder', '「PC Control」フォルダを選択しています...');
      await this.remoClient.sendKey('down');
      await this._sleep(keyIntervalMs, runId);
      if (this.isConnected()) return this._finishSuccess();

      // Step 5: Start "Netjuke Live Stream" (wait for GET /stream/live.pcm)
      this._setStep('start_stream', '「Netjuke Live Stream」の再生を開始しています...');
      const playKey = this.remoClient.hasKey('play') ? 'play' : 'enter';
      const streamRes = await this._sendKeyAndWait(
        playKey,
        'dlna:stream_connected',
        ipMatches,
        streamTimeoutMs,
        runId
      );

      if (!streamRes.matched && !this.isConnected()) {
        throw new Error('NAS-D55HD からのストリーム接続を検知できませんでした（タイムアウト）');
      }

      return this._finishSuccess();
    } catch (err) {
      if (err instanceof CancelledError || this.runId !== runId) {
        return;
      }
      this.state = 'failed';
      this.step = 'failed';
      this.error = err.message || String(err);
      this.message = `自動起動に失敗しました: ${this.error}`;
      this.finishedAt = Date.now();
      console.error('[Automation] Failed:', this.error);
    }
  }

  _finishSuccess() {
    this._setStep('start_playback', 'NAS-D55HD と接続しました。再生を開始します...');
    const pending = this.pendingPlay;
    this.pendingPlay = null;
    if (pending && this.onStartPlayback) {
      this.onStartPlayback(pending);
    }
    this.state = 'succeeded';
    this.step = 'succeeded';
    this.message = pending ? '接続・再生開始が完了しました' : 'NAS-D55HD との接続が完了しました';
    this.error = null;
    this.finishedAt = Date.now();
  }
}

module.exports = { AutomationRunner };
