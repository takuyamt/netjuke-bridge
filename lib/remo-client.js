const fs = require('fs');
const http = require('http');
const https = require('https');
const path = require('path');

const DEFAULT_CONFIG = {
  mode: 'local', // 'local' | 'cloud'
  local: {
    ip: '',
  },
  cloud: {
    tokenEnv: 'NATURE_REMO_TOKEN',
    signalIds: {
      power: '',
      home_network: '',
      up: '',
      down: '',
      enter: '',
      back: '',
      play: '',
    },
  },
  signals: {},
  netjuke: {
    ip: '',
    bootWaitMs: 15000,
    minBootWaitMs: 3000,
    keyIntervalMs: 700,
    maxServerSearchTries: 10,
    browseTimeoutMs: 5000,
    streamTimeoutMs: 10000,
  },
  sequences: {
    openDlnaMenu: [{ key: 'home_network', delayMs: 2500 }],
  },
};

const BASE_REQUIRED_KEYS = ['down', 'enter', 'back'];

function deepMerge(base, override) {
  if (!override || typeof override !== 'object' || Array.isArray(override)) {
    return override !== undefined ? override : base;
  }
  const out = { ...base };
  for (const k of Object.keys(override)) {
    if (
      override[k] &&
      typeof override[k] === 'object' &&
      !Array.isArray(override[k]) &&
      base &&
      base[k] &&
      typeof base[k] === 'object' &&
      !Array.isArray(base[k])
    ) {
      out[k] = deepMerge(base[k], override[k]);
    } else {
      out[k] = override[k];
    }
  }
  return out;
}

function normalizeAndValidateIpv4(raw) {
  const cleaned = String(raw || '')
    .trim()
    .replace(/^https?:\/\//i, '')
    .replace(/\/.*$/, '')
    .replace(/:\d+$/, '');
  if (!cleaned) return '';
  const parts = cleaned.split('.');
  if (parts.length !== 4 || !parts.every((p) => /^\d{1,3}$/.test(p) && Number(p) >= 0 && Number(p) <= 255)) {
    throw new Error('NAS-D55HD の IP アドレスは IPv4 形式（例: 192.168.11.80）で指定してください');
  }
  return cleaned;
}

function signalsEqual(a, b) {
  if (!a || !b || !Array.isArray(a.data) || !Array.isArray(b.data)) return false;
  if ((a.freq || 38) !== (b.freq || 38)) return false;
  if (a.data.length !== b.data.length) return false;
  for (let i = 0; i < a.data.length; i++) {
    if (a.data[i] !== b.data[i]) return false;
  }
  return true;
}

function httpRequestJson({ protocol, hostname, port, path: reqPath, method, headers, body, timeoutMs = 8000 }) {
  return new Promise((resolve, reject) => {
    const mod = protocol === 'https:' ? https : http;
    const payload = body !== undefined && body !== null
      ? (typeof body === 'string' ? Buffer.from(body, 'utf8') : Buffer.from(JSON.stringify(body), 'utf8'))
      : null;

    const reqHeaders = { ...(headers || {}) };
    if (payload) {
      if (!reqHeaders['Content-Type']) reqHeaders['Content-Type'] = 'application/json';
      reqHeaders['Content-Length'] = payload.length;
    }

    const req = mod.request(
      {
        hostname,
        port,
        path: reqPath,
        method: method || 'GET',
        headers: reqHeaders,
        timeout: timeoutMs,
      },
      (res) => {
        const chunks = [];
        res.on('data', (c) => chunks.push(c));
        res.on('end', () => {
          const text = Buffer.concat(chunks).toString('utf8');
          let json = null;
          if (text) {
            try {
              json = JSON.parse(text);
            } catch {
              json = null;
            }
          }
          resolve({
            status: res.statusCode || 0,
            headers: res.headers,
            text,
            json,
          });
        });
      }
    );

    req.on('error', reject);
    req.on('timeout', () => {
      req.destroy();
      reject(new Error(`Request timeout (${timeoutMs}ms)`));
    });

    if (payload) req.write(payload);
    req.end();
  });
}

class RemoClient {
  constructor(configPath = path.join(__dirname, '..', 'remo-config.json')) {
    this.configPath = configPath;
    this.config = this.loadConfig();
    this.rateLimit = {
      remaining: null,
      resetAt: null,
    };
  }

  loadConfig() {
    try {
      if (fs.existsSync(this.configPath)) {
        const raw = fs.readFileSync(this.configPath, 'utf8');
        const parsed = JSON.parse(raw);
        return deepMerge(DEFAULT_CONFIG, parsed);
      }
    } catch (err) {
      console.error('[Remo] Failed to load config:', err.message);
    }
    return deepMerge(DEFAULT_CONFIG, {});
  }

  saveConfig() {
    const content = JSON.stringify(this.config, null, 2) + '\n';
    const tmpPath = `${this.configPath}.tmp`;
    fs.writeFileSync(tmpPath, content, 'utf8');
    try {
      fs.renameSync(tmpPath, this.configPath);
    } catch (err) {
      if (err && (err.code === 'EPERM' || err.code === 'EBUSY')) {
        // Windows antivirus/indexer lock fallback
        fs.writeFileSync(this.configPath, content, 'utf8');
        try {
          fs.unlinkSync(tmpPath);
        } catch {}
      } else {
        throw err;
      }
    }
  }

  updateConfig(partial) {
    if (!partial || typeof partial !== 'object') {
      throw new Error('Invalid config payload');
    }
    const allowed = {};
    if (partial.mode === 'local' || partial.mode === 'cloud') {
      allowed.mode = partial.mode;
    }
    if (partial.local && typeof partial.local === 'object') {
      allowed.local = {};
      if (typeof partial.local.ip === 'string') {
        const trimmed = partial.local.ip.trim();
        if (trimmed) {
          this._validateLocalHostPort(trimmed);
        }
        allowed.local.ip = trimmed;
      }
    }
    if (partial.cloud && typeof partial.cloud === 'object') {
      allowed.cloud = {};
      if (typeof partial.cloud.tokenEnv === 'string' && partial.cloud.tokenEnv.trim()) {
        allowed.cloud.tokenEnv = partial.cloud.tokenEnv.trim();
      }
      if (partial.cloud.signalIds && typeof partial.cloud.signalIds === 'object') {
        allowed.cloud.signalIds = {};
        for (const [k, v] of Object.entries(partial.cloud.signalIds)) {
          if (typeof v === 'string') allowed.cloud.signalIds[k] = v.trim();
        }
      }
    }
    if (partial.netjuke && typeof partial.netjuke === 'object') {
      allowed.netjuke = {};
      if (typeof partial.netjuke.ip === 'string') {
        allowed.netjuke.ip = normalizeAndValidateIpv4(partial.netjuke.ip);
      }
      const numFields = [
        'bootWaitMs',
        'minBootWaitMs',
        'keyIntervalMs',
        'maxServerSearchTries',
        'browseTimeoutMs',
        'streamTimeoutMs',
      ];
      for (const f of numFields) {
        if (typeof partial.netjuke[f] === 'number' && Number.isFinite(partial.netjuke[f]) && partial.netjuke[f] >= 0) {
          allowed.netjuke[f] = Math.round(partial.netjuke[f]);
        }
      }
    }
    if (partial.sequences && typeof partial.sequences === 'object' && Array.isArray(partial.sequences.openDlnaMenu)) {
      allowed.sequences = {
        openDlnaMenu: partial.sequences.openDlnaMenu
          .filter((s) => s && typeof s.key === 'string' && s.key.trim())
          .map((s) => ({
            key: s.key.trim(),
            delayMs: typeof s.delayMs === 'number' && s.delayMs >= 0 ? Math.round(s.delayMs) : 1000,
          })),
      };
    }

    this.config = deepMerge(this.config, allowed);
    this.saveConfig();
    return this.getPublicConfig();
  }

  getCloudToken() {
    const envName = (this.config.cloud && this.config.cloud.tokenEnv) || 'NATURE_REMO_TOKEN';
    return process.env[envName] || '';
  }

  hasKey(keyName) {
    if (this.config.mode === 'cloud') {
      return Boolean(this.config.cloud && this.config.cloud.signalIds && this.config.cloud.signalIds[keyName]);
    }
    const sig = this.config.signals && this.config.signals[keyName];
    return Boolean(sig && Array.isArray(sig.data) && sig.data.length > 0);
  }

  getRequiredKeys(skipPowerOn = false) {
    const seq =
      this.config.sequences && Array.isArray(this.config.sequences.openDlnaMenu) && this.config.sequences.openDlnaMenu.length > 0
        ? this.config.sequences.openDlnaMenu.map((s) => s.key)
        : ['home_network'];
    const keys = new Set([...(skipPowerOn ? [] : ['power']), ...seq, ...BASE_REQUIRED_KEYS]);
    return Array.from(keys);
  }

  getMissingRequiredKeys(skipPowerOn = false) {
    return this.getRequiredKeys(skipPowerOn).filter((k) => !this.hasKey(k));
  }

  isConfigured() {
    if (this.config.mode === 'cloud') {
      return Boolean(this.getCloudToken());
    }
    return Boolean(this.config.local && this.config.local.ip);
  }

  isReady(skipPowerOn = false) {
    return this.isConfigured() && this.getMissingRequiredKeys(skipPowerOn).length === 0;
  }

  getPublicConfig() {
    const learnedKeys = Object.keys(this.config.signals || {}).filter((k) => {
      const s = this.config.signals[k];
      return s && Array.isArray(s.data) && s.data.length > 0;
    });
    return {
      mode: this.config.mode,
      local: {
        ip: (this.config.local && this.config.local.ip) || '',
      },
      cloud: {
        tokenEnv: (this.config.cloud && this.config.cloud.tokenEnv) || 'NATURE_REMO_TOKEN',
        tokenConfigured: Boolean(this.getCloudToken()),
        signalIds: (this.config.cloud && this.config.cloud.signalIds) || {},
      },
      learnedKeys,
      missingRequiredKeys: this.getMissingRequiredKeys(false),
      configured: this.isConfigured(),
      ready: this.isReady(false),
      netjuke: this.config.netjuke,
      sequences: this.config.sequences,
      rateLimit: this.rateLimit,
    };
  }

  _validateLocalHostPort(raw) {
    const cleaned = String(raw || '').trim().replace(/^https?:\/\//i, '').replace(/\/.*$/, '');
    const parts = cleaned.split(':');
    const host = parts[0] || '';
    const portStr = parts[1];
    if (!host || !/^[a-zA-Z0-9.-]+$/.test(host)) {
      throw new Error('Nature Remo のローカル IP / ホスト名が不正です');
    }
    let port = 80;
    if (portStr !== undefined) {
      port = parseInt(portStr, 10);
      if (!Number.isInteger(port) || port < 1 || port > 65535) {
        throw new Error('Nature Remo のポート番号が不正です');
      }
    }
    return { hostname: host, port };
  }

  parseLocalHostPort() {
    const raw = (this.config.local && this.config.local.ip) || '';
    if (!raw) throw new Error('Nature Remo のローカル IP が未設定です');
    return this._validateLocalHostPort(raw);
  }

  async learnKey(keyName, { force = false } = {}) {
    if (!keyName || typeof keyName !== 'string' || !/^[a-z0-9_]+$/i.test(keyName)) {
      throw new Error('キー名は英数字とアンダースコアのみ指定できます');
    }
    const { hostname, port } = this.parseLocalHostPort();
    const res = await httpRequestJson({
      protocol: 'http:',
      hostname,
      port,
      path: '/messages',
      method: 'GET',
      headers: {
        'X-Requested-With': 'local',
        Accept: 'application/json',
      },
      timeoutMs: 8000,
    });

    if (res.status === 404) {
      throw new Error('受信済みの赤外線信号がありません。先にリモコンを Nature Remo 2 に向けて押してから取り込んでください。');
    }
    if (res.status < 200 || res.status >= 300) {
      throw new Error(`Nature Remo Local API GET /messages 失敗 (HTTP ${res.status})`);
    }
    const sig = res.json;
    if (!sig || !Array.isArray(sig.data) || sig.data.length === 0) {
      throw new Error('受信済みの赤外線信号が見つかりません。先に Nature Remo に向けてリモコンボタンを押してください。');
    }

    const candidate = {
      format: sig.format || 'us',
      freq: sig.freq || 38,
      data: sig.data,
    };

    // Detect stale signal (identical to another already-learned key)
    let duplicateOf = null;
    for (const [existingKey, existingSig] of Object.entries(this.config.signals || {})) {
      if (existingKey === keyName) continue;
      if (signalsEqual(existingSig, candidate)) {
        duplicateOf = existingKey;
        break;
      }
    }
    if (duplicateOf && !force) {
      const err = new Error(
        `直前に学習した「${duplicateOf}」と同じ信号です。リモコンの赤外線が Nature Remo に届いていない可能性があります。もう一度リモコンを押してから取り込んでください。`
      );
      err.duplicateOf = duplicateOf;
      throw err;
    }

    this.config.signals[keyName] = candidate;
    this.saveConfig();

    return {
      key: keyName,
      format: candidate.format,
      freq: candidate.freq,
      length: candidate.data.length,
      warning: duplicateOf ? `「${duplicateOf}」と同一の信号として上書き保存しました` : null,
    };
  }

  async sendKey(keyName) {
    if (this.config.mode === 'cloud') {
      return this.sendKeyCloud(keyName);
    }
    return this.sendKeyLocal(keyName);
  }

  async sendKeyLocal(keyName) {
    const sig = this.config.signals && this.config.signals[keyName];
    if (!sig || !Array.isArray(sig.data) || sig.data.length === 0) {
      throw new Error(`キー "${keyName}" の赤外線信号が学習されていません`);
    }
    const { hostname, port } = this.parseLocalHostPort();
    const res = await httpRequestJson({
      protocol: 'http:',
      hostname,
      port,
      path: '/messages',
      method: 'POST',
      headers: {
        'X-Requested-With': 'local',
        'Content-Type': 'application/json',
      },
      body: sig,
      timeoutMs: 8000,
    });
    if (res.status < 200 || res.status >= 300) {
      throw new Error(`Nature Remo Local API 送信失敗 (${keyName}, HTTP ${res.status})`);
    }
    return { ok: true, mode: 'local', key: keyName };
  }

  async sendKeyCloud(keyName) {
    const token = this.getCloudToken();
    if (!token) {
      throw new Error('Cloud API トークン（環境変数）が未設定です');
    }
    const signalId = this.config.cloud && this.config.cloud.signalIds && this.config.cloud.signalIds[keyName];
    if (!signalId) {
      throw new Error(`キー "${keyName}" の Cloud Signal ID が未設定です`);
    }
    const res = await httpRequestJson({
      protocol: 'https:',
      hostname: 'api.nature.global',
      port: 443,
      path: `/1/signals/${encodeURIComponent(signalId)}/send`,
      method: 'POST',
      headers: {
        Authorization: `Bearer ${token}`,
        Accept: 'application/json',
      },
      timeoutMs: 10000,
    });

    if (res.headers['x-rate-limit-remaining'] !== undefined) {
      this.rateLimit.remaining = parseInt(res.headers['x-rate-limit-remaining'], 10);
    }
    if (res.headers['x-rate-limit-reset'] !== undefined) {
      this.rateLimit.resetAt = parseInt(res.headers['x-rate-limit-reset'], 10) * 1000;
    }

    if (res.status === 429) {
      throw new Error('Nature Remo Cloud API のレート制限（30 req / 5 min）に達しました');
    }
    if (res.status < 200 || res.status >= 300) {
      throw new Error(`Nature Remo Cloud API 送信失敗 (${keyName}, HTTP ${res.status})`);
    }
    return { ok: true, mode: 'cloud', key: keyName };
  }
}

module.exports = { RemoClient, DEFAULT_CONFIG, BASE_REQUIRED_KEYS, normalizeAndValidateIpv4 };
