function applyTheme(theme) {
  document.documentElement.setAttribute('data-theme', theme);
  const btn = document.getElementById('themeBtn');
  if (btn) btn.textContent = theme === 'dark' ? '☀️ ライト' : '🌙 ダーク';
}

function toggleTheme() {
  const cur = document.documentElement.getAttribute('data-theme') || 'light';
  const next = cur === 'dark' ? 'light' : 'dark';
  localStorage.setItem('netjuke_ui_theme', next);
  applyTheme(next);
}
applyTheme(localStorage.getItem('netjuke_ui_theme') || 'light');

let currentStatus = null;
let currentOffset = 0;
const pageSize = 100;
let lastTotal = 0;
let currentTracks = [];
let searchTimer = null;

function fmtSec(s) {
  const sec = Math.max(0, Math.floor(Number(s) || 0));
  const m = Math.floor(sec / 60);
  const r = sec % 60;
  return `${String(m).padStart(2,'0')}:${String(r).padStart(2,'0')}`;
}

function parseDurSec(durStr) {
  if (!durStr || typeof durStr !== 'string') return 0;
  const parts = durStr.split(':').map(Number);
  if (parts.some(isNaN)) return 0;
  if (parts.length === 2) return parts[0] * 60 + parts[1];
  if (parts.length === 3) return parts[0] * 3600 + parts[1] * 60 + parts[2];
  return 0;
}

function isLosslessFormat(fmt) {
  const f = String(fmt || '').toUpperCase();
  return f === 'FLAC' || f === 'WAV' || f === 'ALAC' || f === 'LPCM' || f === 'PCM';
}

function esc(s) {
  return String(s || '').replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/"/g,'&quot;');
}

async function api(path, method='GET', body=null) {
  const opts = { method, headers: {} };
  if (body) {
    opts.headers['Content-Type'] = 'application/json';
    opts.body = JSON.stringify(body);
  }
  const r = await fetch(path, opts);
  const text = await r.text();
  if (!text) {
    return r.ok ? { ok: true } : { ok: false, error: `HTTP ${r.status}` };
  }
  try {
    return JSON.parse(text);
  } catch {
    return { ok: false, error: `HTTP ${r.status}: 不正なレスポンス` };
  }
}

let statusSeq = 0;

// Device-side buffer (1-3s) keeps playing after pause; show PAUSING… meanwhile
const PAUSE_SETTLE_MS = 3000;
let pauseSettleUntil = 0;
let pauseSettleTimer = null;

// Keep LOADING… visible while server buffers first PCM or right after YouTube play
const LOAD_SETTLE_MS = 1800;
let loadSettleUntil = 0;
let loadSettleTimer = null;

function renderNowPlaying(state, track, elapsedSec = 0, buffering = false) {
  const pill = document.getElementById('npStatePill');
  const prog = document.getElementById('npProgress');

  pill.classList.remove('playing', 'paused', 'loading');
  if (state !== 'paused') {
    pauseSettleUntil = 0;
    clearTimeout(pauseSettleTimer);
  }
  if (state !== 'playing') {
    loadSettleUntil = 0;
    clearTimeout(loadSettleTimer);
  }
  const autoRunning = Boolean(currentStatus && currentStatus.automation && currentStatus.automation.state === 'running');
  if (ytAutoBootPending && !autoRunning) {
    ytAutoBootPending = false;
    ytAutoBootTitle = '';
  }
  const showAutoBootLoading = ytAutoBootPending && autoRunning && state !== 'playing';
  const showLoading = showAutoBootLoading || (state === 'playing' && (buffering || Date.now() < loadSettleUntil));
  if (showAutoBootLoading) {
    pill.textContent = 'BOOTING…';
    pill.classList.add('loading');
  } else if (showLoading) {
    pill.textContent = 'LOADING…';
    pill.classList.add('loading');
    if (!buffering && Date.now() < loadSettleUntil) {
      clearTimeout(loadSettleTimer);
      loadSettleTimer = setTimeout(() => {
        if (currentStatus && currentStatus.state === 'playing') {
          renderNowPlaying('playing', currentStatus.currentTrack, currentStatus.elapsedSec || 0, Boolean(currentStatus.buffering));
        }
      }, Math.max(20, loadSettleUntil - Date.now() + 20));
    }
  } else if (state === 'playing') {
    pill.textContent = 'PLAYING';
    pill.classList.add('playing');
    loadSettleUntil = 0;
    clearTimeout(loadSettleTimer);
  } else if (state === 'paused') {
    if (Date.now() < pauseSettleUntil) {
      pill.textContent = 'PAUSING…';
      pill.classList.add('loading');
      clearTimeout(pauseSettleTimer);
      pauseSettleTimer = setTimeout(() => {
        if (currentStatus && currentStatus.state === 'paused') {
          renderNowPlaying('paused', currentStatus.currentTrack, currentStatus.elapsedSec || 0);
        }
      }, pauseSettleUntil - Date.now() + 20);
    } else {
      pill.textContent = 'PAUSED';
      pill.classList.add('paused');
    }
  } else {
    pill.textContent = 'STOPPED';
  }
  if (!showLoading && ytSettlingIdx >= 0) {
    ytSettlingIdx = -1;
    renderYoutubeBookmarks(youtubeBookmarks);
  }

  const npSub = document.getElementById('npSub');
  if (showAutoBootLoading) {
    document.getElementById('npTitle').textContent = ytAutoBootTitle || 'YouTube';
    const bootMsg = (currentStatus && currentStatus.automation && currentStatus.automation.message) || 'NAS-D55HD を起動しています...';
    setNowPlayingLoadingMessage(npSub, bootMsg);
    document.getElementById('npTime').textContent = '--:--';
    prog.style.width = '0%';
  } else if (track) {
    document.getElementById('npTitle').textContent = track.title;
    if (showLoading) {
      const loadingMsg = track.format === 'YOUTUBE' ? 'YouTube 音声を読み込み中...' : '音声を読み込み中...';
      setNowPlayingLoadingMessage(npSub, loadingMsg);
    } else {
      delete npSub.dataset.loadingMsg;
      npSub.textContent = `${track.artist || 'Unknown Artist'} — ${track.album || ''} [${track.format}] (${track.nasneIp})`;
    }
    document.getElementById('npTime').textContent = showLoading ? '--:--' : `${fmtSec(elapsedSec)} / ${track.duration || '--:--'}`;
    const totalSec = parseDurSec(track.duration);
    const pct = totalSec > 0 ? Math.min(100, Math.max(0, (elapsedSec / totalSec) * 100)) : 0;
    prog.style.width = `${pct}%`;
  } else {
    document.getElementById('npTitle').textContent = '停止中';
    delete npSub.dataset.loadingMsg;
    npSub.textContent = '下のリストから曲を選んで再生してください';
    document.getElementById('npTime').textContent = '00:00';
    prog.style.width = '0%';
  }

  const pp = document.getElementById('playPauseBtn');
  pp.textContent = state === 'playing' ? '⏸ 一時停止' : '▶ 再生';

  const curId = track ? track.id : null;
  document.querySelectorAll('#trackList .track-row').forEach((row, idx) => {
    const t = currentTracks[idx];
    const isCur = Boolean(t && curId && t.id === curId);
    row.classList.toggle('playing', isCur);
    const idxEl = row.querySelector('.tr-idx');
    if (idxEl) idxEl.textContent = isCur ? '♪' : String(currentOffset + idx + 1);
  });
}

async function pollStatus() {
  const mySeq = ++statusSeq;
  try {
    const s = await api('/api/status');
    if (mySeq !== statusSeq) return;
    currentStatus = s;

    const badge = document.getElementById('connBadge');
    const hint = document.getElementById('connectHint');
    if (s.connectedClients.length > 0) {
      badge.textContent = `NAS-D55HD 接続中 (${s.connectedClients.map(c => c.ip).join(', ')})`;
      badge.classList.add('connected');
      hint.style.display = 'none';
    } else {
      badge.textContent = 'NAS-D55HD 未接続';
      badge.classList.remove('connected');
      hint.style.display = 'block';
    }

    updateAutoBanner(s.automation);
    if (!ytLoadingPlayTitle) {
      renderNowPlaying(s.state, s.currentTrack, s.elapsedSec, Boolean(s.buffering));
    }
    if (s.currentTrack) {
      if (s.currentTrack.format === 'YOUTUBE' && typeof s.currentTrack.url === 'string' && s.currentTrack.url.startsWith('yt:')) {
        const pageUrl = s.currentTrack.url.slice(3);
        const bmIdx = youtubeBookmarks.findIndex(b => b.url === pageUrl);
        lastPlayedYoutube = { url: pageUrl, title: s.currentTrack.title || 'YouTube', bmIdx };
      } else {
        lastPlayedYoutube = null;
      }
    }
    updateSaveCurrentYtButton(s.currentTrack);
    if (s.ytdlpAvailable === false && !ytUserMessageSet) {
      setYtStatus('※ yt-dlp が見つかりません（winget install yt-dlp.yt-dlp または yt-dlp.exe を配置してください）', '');
    }

    document.getElementById('shuffleBtn').classList.toggle('active', s.shuffle);
    if (document.activeElement !== document.getElementById('volSlider')) {
      document.getElementById('volSlider').value = s.volume;
      document.getElementById('volVal').textContent = fmtVolLabel(s.volume);
    }
    const normSel = document.getElementById('normModeSelect');
    if (normSel && s.normMode && document.activeElement !== normSel) {
      normSel.value = s.normMode;
    }
    if (normSel && typeof s.normTargetLufs === 'number') {
      const opt = normSel.querySelector('option[value="loudnorm"]');
      if (opt) opt.textContent = `標準 (loudnorm ${s.normTargetLufs}LUFS)`;
    }
    updateHwVolumeButtons(s.remoVolKeys);

    const qPreview = s.queue.slice(0, 3).map(t => t.title).join(' → ');
    document.getElementById('queueInfo').textContent = `キュー: ${s.queueCount} 曲${qPreview ? ' (' + qPreview + ')' : ''}`;

    const idxParts = s.nasnes.map(n => `${n.name}: ${n.indexed}/${n.total || '?'}${n.indexing ? ' (読込中...)' : ''}`);
    document.getElementById('indexStatus').textContent = idxParts.join(' | ');

    const totalIndexed = s.nasnes.reduce((sum, n) => sum + n.indexed, 0);
    const anyIndexing = s.nasnes.some(n => n.indexing);
    const activeEl = document.activeElement;
    const isSelectingFilter = activeEl === document.getElementById('artistSelect') || activeEl === document.getElementById('albumSelect');

    if (!isSelectingFilter && totalIndexed > 0) {
      const shouldInitialLoad = lastIndexedTotal === 0;
      const shouldFinalLoad = !anyIndexing && totalIndexed !== lastIndexedTotal;
      if (shouldInitialLoad || shouldFinalLoad) {
        lastIndexedTotal = totalIndexed;
        loadArtists().then(() => loadAlbums()).then(() => {
          if (currentTracks.length === 0) loadTracks(0);
        });
      }
    }
  } catch {}
}

let lastIndexedTotal = 0;

async function loadArtists() {
  const nasne = document.getElementById('nasneSelect').value;
  const sel = document.getElementById('artistSelect');
  const prev = sel.value;
  const data = await api(`/api/artists?nasne=${encodeURIComponent(nasne)}`);
  sel.innerHTML = `<option value="">👤 すべてのアーティスト (${data.artists.length})</option>` +
    data.artists.map(a => `<option value="${esc(a.name)}">${esc(a.name)} (${a.albumCount}アルバム / ${a.trackCount}曲)</option>`).join('');
  if (prev && data.artists.some(a => a.name === prev)) sel.value = prev;
}

async function loadAlbums() {
  const nasne = document.getElementById('nasneSelect').value;
  const artist = document.getElementById('artistSelect').value;
  const sel = document.getElementById('albumSelect');
  const prev = sel.value;
  const data = await api(`/api/albums?nasne=${encodeURIComponent(nasne)}&artist=${encodeURIComponent(artist)}`);
  sel.innerHTML = `<option value="">💿 すべてのアルバム (${data.albums.length})</option>` +
    data.albums.map(a => `<option value="${esc(a.name)}">${esc(a.name)} (${a.trackCount}曲)</option>`).join('');
  if (prev && data.albums.some(a => a.name === prev)) sel.value = prev;
}

async function onNasneChange() {
  document.getElementById('artistSelect').value = '';
  document.getElementById('albumSelect').value = '';
  await loadArtists();
  await loadAlbums();
  await loadTracks(0);
}

async function onArtistChange() {
  document.getElementById('albumSelect').value = '';
  await loadAlbums();
  await loadTracks(0);
}

async function onAlbumChange() {
  await loadTracks(0);
}

async function clearFilters() {
  document.getElementById('artistSelect').value = '';
  document.getElementById('albumSelect').value = '';
  document.getElementById('searchInput').value = '';
  await loadAlbums();
  await loadTracks(0);
}

async function requestPlayTracks(firstTrack, queueIds) {
  const bootMode = getAutoBootAction();
  if (bootMode) {
    statusSeq += 1;
    try {
      await api('/api/automation/start', 'POST', {
        trackId: firstTrack.id,
        queueIds,
        skipPowerOn: bootMode === 'dlna_only',
      });
    } finally {
      pollStatus();
    }
    return;
  }
  statusSeq += 1;
  if (currentStatus) {
    currentStatus.state = 'playing';
    currentStatus.currentTrack = firstTrack;
    currentStatus.elapsedSec = 0;
  }
  renderNowPlaying('playing', firstTrack, 0);
  try {
    await api('/api/play', 'POST', { trackId: firstTrack.id, queueIds });
  } finally {
    pollStatus();
  }
}

async function playAllVisible() {
  if (currentTracks.length === 0) return;
  const first = currentTracks[0];
  const restIds = currentTracks.slice(1).map(x => x.id);
  await requestPlayTracks(first, restIds);
}

async function loadTracks(offset = 0) {
  currentOffset = offset;
  const nasne = document.getElementById('nasneSelect').value;
  const artist = document.getElementById('artistSelect').value;
  const album = document.getElementById('albumSelect').value;
  const q = document.getElementById('searchInput').value;
  const data = await api(`/api/tracks?nasne=${encodeURIComponent(nasne)}&artist=${encodeURIComponent(artist)}&album=${encodeURIComponent(album)}&q=${encodeURIComponent(q)}&offset=${offset}&limit=${pageSize}`);
  lastTotal = data.total;
  currentTracks = data.tracks;
  document.getElementById('resultCount').textContent = `${data.total.toLocaleString()} 件ヒット`;
  const curId = currentStatus?.currentTrack?.id;
  const listEl = document.getElementById('trackList');
  listEl.innerHTML = data.tracks.map((t, idx) => {
    const isCur = t.id === curId;
    const fmtClass = isLosslessFormat(t.format) ? 'fmt lossless' : 'fmt';
    return `
      <div class="track-row ${isCur ? 'playing' : ''}" onclick="playFromList(${idx})">
        <span class="tr-idx">${isCur ? '♪' : offset + idx + 1}</span>
        <div class="tr-main">
          <div class="tr-name">${esc(t.title)}</div>
          <div class="tr-sub">${esc(t.artist)} ${t.album ? '— ' + esc(t.album) : ''}</div>
        </div>
        <span class="${fmtClass}">${esc(t.format)}</span>
        <span class="dur">${esc(t.duration)}</span>
        <button class="btn-sm" onclick="event.stopPropagation(); addQueue('${esc(t.id)}')">+キュー</button>
      </div>
    `;
  }).join('') || '<div style="padding:24px;text-align:center;color:var(--muted);">曲が見つかりません</div>';

  const page = Math.floor(offset / pageSize) + 1;
  const totalPages = Math.max(1, Math.ceil(lastTotal / pageSize));
  document.getElementById('pageInfo').textContent = `${page} / ${totalPages}`;
  document.getElementById('prevPageBtn').disabled = offset <= 0;
  document.getElementById('nextPageBtn').disabled = offset + pageSize >= lastTotal;
}

function debouncedSearch() {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(() => loadTracks(0), 200);
}

function changePage(dir) {
  const next = currentOffset + dir * pageSize;
  if (next >= 0 && next < lastTotal) loadTracks(next);
}

async function playFromList(idx) {
  const t = currentTracks[idx];
  if (!t) return;
  const nextIds = currentTracks.slice(idx + 1, idx + 31).map(x => x.id);
  await requestPlayTracks(t, nextIds);
}

async function addQueue(trackId) {
  await api('/api/queue/add', 'POST', { trackId });
  pollStatus();
}

async function clearQueue() {
  await api('/api/queue/clear', 'POST');
  pollStatus();
}

async function ctrl(action) {
  statusSeq += 1;
  if (action === 'pause') pauseSettleUntil = Date.now() + PAUSE_SETTLE_MS;
  if (currentStatus) {
    if (action === 'pause' && currentStatus.state === 'playing') {
      currentStatus.state = 'paused';
      renderNowPlaying('paused', currentStatus.currentTrack, currentStatus.elapsedSec || 0);
    } else if (action === 'resume' && currentStatus.state === 'paused') {
      currentStatus.state = 'playing';
      renderNowPlaying('playing', currentStatus.currentTrack, currentStatus.elapsedSec || 0);
    } else if (action === 'stop') {
      currentStatus.state = 'stopped';
      currentStatus.currentTrack = null;
      currentStatus.elapsedSec = 0;
      renderNowPlaying('stopped', null, 0);
    } else if (action === 'shuffle') {
      currentStatus.shuffle = !currentStatus.shuffle;
      document.getElementById('shuffleBtn').classList.toggle('active', currentStatus.shuffle);
    }
  }
  try {
    await api('/api/control', 'POST', { action });
  } finally {
    pollStatus();
  }
}

async function togglePlayPause() {
  if (!currentStatus) return;
  if (currentStatus.state === 'playing') await ctrl('pause');
  else if (currentStatus.state === 'paused') await ctrl('resume');
  else if (lastPlayedYoutube) {
    await playYoutube(lastPlayedYoutube.url, lastPlayedYoutube.bmIdx, lastPlayedYoutube.title);
  } else if (localStorage.getItem('netjuke_source_tab') !== 'youtube' && currentTracks.length > 0) {
    await playFromList(0);
  }
}

async function shufflePlay() {
  const nasne = document.getElementById('nasneSelect').value;
  const bootMode = getAutoBootAction();
  statusSeq += 1;
  if (bootMode) {
    try {
      await api('/api/automation/start', 'POST', { shuffle: true, nasne, skipPowerOn: bootMode === 'dlna_only' });
    } finally {
      pollStatus();
    }
    return;
  }
  try {
    await api('/api/control', 'POST', { action: 'shuffle_play', nasne });
  } finally {
    pollStatus();
  }
}

async function setNormMode(mode) {
  statusSeq += 1;
  if (currentStatus) currentStatus.normMode = mode;
  try {
    await api('/api/control', 'POST', { action: 'norm_mode', mode });
  } finally {
    pollStatus();
  }
}

function fmtVolLabel(v) {
  const pct = Math.max(0, Math.min(100, Math.round(Number(v) || 0)));
  if (pct <= 0) return '0% (MUTE)';
  if (pct >= 100) return '100% (0.0dB)';
  const db = -48.0 * (1 - pct / 100);
  return `${pct}% (${db.toFixed(1)}dB)`;
}

const HW_VOL_MIN_INTERVAL_MS = 180;
const hwVolQueue = [];
let hwVolSending = false;
let hwVolLastSentAt = 0;

function updateHwVolumeButtons(volKeys) {
  const k = volKeys || {};
  const downBtn = document.getElementById('hwVolDownBtn');
  const upBtn = document.getElementById('hwVolUpBtn');
  const muteBtn = document.getElementById('hwMuteBtn');
  if (downBtn) downBtn.disabled = !k.volDown;
  if (upBtn) upBtn.disabled = !k.volUp;
  if (muteBtn) muteBtn.disabled = !k.mute;
}

function sendHwVolume(key) {
  const btnId = key === 'vol_up' ? 'hwVolUpBtn' : (key === 'vol_down' ? 'hwVolDownBtn' : 'hwMuteBtn');
  const btn = document.getElementById(btnId);
  if (btn) {
    btn.classList.add('active');
    setTimeout(() => btn.classList.remove('active'), 160);
  }
  hwVolQueue.push(key);
  drainHwVolumeQueue();
}

async function drainHwVolumeQueue() {
  if (hwVolSending) return;
  hwVolSending = true;
  try {
    while (hwVolQueue.length > 0) {
      const elapsed = Date.now() - hwVolLastSentAt;
      if (elapsed < HW_VOL_MIN_INTERVAL_MS) {
        await new Promise(r => setTimeout(r, HW_VOL_MIN_INTERVAL_MS - elapsed));
      }
      const key = hwVolQueue.shift();
      hwVolLastSentAt = Date.now();
      const res = await api('/api/remo/test', 'POST', { key });
      if (!res || !res.ok) {
        showNoticeBanner(
          `本体音量送信に失敗しました (${key}): ${(res && res.error) || '不明なエラー'}`,
          'error',
        );
      }
    }
  } catch (e) {
    hwVolQueue.length = 0;
    showNoticeBanner(`本体音量送信エラー: ${e.message || e}`, 'error');
  } finally {
    hwVolSending = false;
  }
}

let volTimer = null;
function setVol(v) {
  document.getElementById('volVal').textContent = fmtVolLabel(v);
  clearTimeout(volTimer);
  volTimer = setTimeout(() => api('/api/control', 'POST', { action: 'volume', volume: Number(v) }), 60);
}

async function reindex() {
  await api('/api/reindex', 'POST');
  pollStatus();
}

let ytUserMessageSet = false;
let ytBusy = false;
let ytLoadingIdx = -1;
let ytSettlingIdx = -1;
let ytAutoBootPending = false;
let ytAutoBootTitle = '';
let lastPlayedYoutube = null;
let ytLoadingAction = '';
let ytLoadingPlayTitle = '';
let youtubeBookmarks = [];
let youtubeSearchResults = [];

function switchSourceTab(tab) {
  const isYt = tab === 'youtube';
  document.getElementById('tabBtnNasne')?.classList.toggle('active', !isYt);
  document.getElementById('tabBtnYoutube')?.classList.toggle('active', isYt);
  document.getElementById('tabPanelNasne')?.classList.toggle('active', !isYt);
  document.getElementById('tabPanelYoutube')?.classList.toggle('active', isYt);
  localStorage.setItem('netjuke_source_tab', isYt ? 'youtube' : 'nasne');
  if (isYt) loadYoutubeBookmarks();
}

function initSourceTab() {
  const saved = localStorage.getItem('netjuke_source_tab');
  switchSourceTab(saved === 'youtube' ? 'youtube' : 'nasne');
}

function setYtStatus(text, kind = '') {
  const el = document.getElementById('ytStatus');
  if (!el) return;
  el.textContent = text;
  el.className = kind ? `yt-status ${kind}` : 'yt-status';
}

function setYtBusy(busy) {
  ytBusy = busy;
  ['ytSearchBtn', 'ytPlayBtn', 'ytQueueBtn', 'ytBookmarkBtn', 'ytSaveCurrentBtn'].forEach(id => {
    const el = document.getElementById(id);
    if (el) el.disabled = busy;
  });
  if (!busy) {
    ytLoadingIdx = -1;
    ytLoadingAction = '';
    ytLoadingPlayTitle = '';
  }
  renderYoutubeBookmarks(youtubeBookmarks);
  if (youtubeSearchResults.length > 0) {
    renderYoutubeSearchResults(youtubeSearchResults);
  }
}

function setNowPlayingLoadingMessage(npSub, msg) {
  if (!npSub || npSub.dataset.loadingMsg === msg) return;
  npSub.dataset.loadingMsg = msg;
  npSub.innerHTML = `<span class="spinner"></span>${esc(msg)}`;
}

function showNowPlayingLoading(title) {
  const pill = document.getElementById('npStatePill');
  pill.classList.remove('playing', 'paused');
  pill.classList.add('loading');
  pill.textContent = 'LOADING…';
  document.getElementById('npTitle').textContent = title;
  setNowPlayingLoadingMessage(document.getElementById('npSub'), 'YouTube 音声を読み込み中...');
  document.getElementById('npTime').textContent = '--:--';
  const prog = document.getElementById('npProgress');
  if (prog) prog.style.width = '0%';
}

function updateSaveCurrentYtButton(track) {
  const btn = document.getElementById('ytSaveCurrentBtn');
  if (!btn) return;
  const isYt = Boolean(track && track.format === 'YOUTUBE' && typeof track.url === 'string' && track.url.startsWith('yt:'));
  btn.style.display = isYt ? 'inline-block' : 'none';
}

function renderYoutubeBookmarks(list) {
  youtubeBookmarks = Array.isArray(list) ? list : [];
  const countEl = document.getElementById('ytBmCount');
  if (countEl) countEl.textContent = String(youtubeBookmarks.length);

  const listEl = document.getElementById('ytBookmarkList');
  if (!listEl) return;
  if (youtubeBookmarks.length === 0) {
    listEl.innerHTML = '<div style="padding:24px;text-align:center;color:var(--muted);">ブックマークはまだありません。上の URL 欄から「★ 保存」で登録できます。</div>';
    return;
  }
  listEl.innerHTML = youtubeBookmarks.map((bm, idx) => {
    const isApiLoading = ytBusy && ytLoadingIdx === idx;
    const isSettling = ytSettlingIdx === idx;
    const isRowLoading = isApiLoading || isSettling;
    const isDimmed = ytBusy && ytLoadingIdx !== idx && !(ytLoadingAction === 'play' && ytLoadingIdx >= 0);
    const rowCls = isRowLoading ? 'bm-row loading' : (isDimmed ? 'bm-row busy-dim' : 'bm-row');
    const playLabel = (isApiLoading && ytLoadingAction === 'play') || isSettling
      ? '<span class="spinner"></span>読込中...'
      : '▶ 再生';
    const queueLabel = isApiLoading && ytLoadingAction === 'queue'
      ? '<span class="spinner"></span>追加中...'
      : '+キュー';
    return `
      <div class="${rowCls}" onclick="playYoutubeUrl(${idx})" title="${esc(bm.url)}">
        <div class="bm-title">${esc(bm.title)}</div>
        <div class="bm-footer">
          <div class="bm-meta">
            <span class="fmt">${bm.itemCount > 1 ? 'PLAYLIST' : 'YOUTUBE'}</span>
            <span class="bm-artist">${esc(bm.artist || 'YouTube')}</span>
            ${bm.duration ? `<span class="dur">${esc(bm.duration)}</span>` : ''}
          </div>
          <div class="bm-actions">
            <button class="btn-sm primary" onclick="event.stopPropagation(); playYoutubeUrl(${idx})" ${ytBusy ? 'disabled' : ''}>${playLabel}</button>
            <button class="btn-sm" onclick="event.stopPropagation(); queueYoutubeUrl(${idx})" ${ytBusy ? 'disabled' : ''}>${queueLabel}</button>
            <button class="btn-sm btn-danger-sm" onclick="event.stopPropagation(); deleteYoutubeBookmark('${esc(bm.id)}')" ${ytBusy ? 'disabled' : ''}>削除</button>
          </div>
        </div>
      </div>
    `;
  }).join('');
}

async function loadYoutubeBookmarks() {
  try {
    const data = await api('/api/youtube/bookmarks');
    if (data && Array.isArray(data.bookmarks)) {
      renderYoutubeBookmarks(data.bookmarks);
    }
  } catch {}
}

async function playYoutube(overrideUrl = null, bmIdx = -1, displayTitle = '') {
  if (ytBusy) return;
  const input = document.getElementById('ytUrlInput');
  const url = (overrideUrl !== null ? overrideUrl : (input ? input.value : '')).trim();
  if (!url) {
    ytUserMessageSet = true;
    setYtStatus('YouTube の URL を入力してください', 'error');
    return;
  }
  const bootMode = getAutoBootAction();
  ytUserMessageSet = true;
  ytSettlingIdx = -1;
  ytLoadingIdx = bmIdx;
  ytLoadingAction = 'play';
  ytLoadingPlayTitle = displayTitle || 'YouTube';
  statusSeq += 1;
  setYtBusy(true);
  showNowPlayingLoading(ytLoadingPlayTitle);
  setYtStatus('YouTube 情報を解析しています...', '');
  try {
    const res = await api('/api/youtube/play', 'POST', {
      url,
      autoBoot: Boolean(bootMode),
      skipPowerOn: bootMode === 'dlna_only',
    });
    if (res.ok) {
      const title = res.currentTrack ? res.currentTrack.title : 'YouTube';
      lastPlayedYoutube = { url, title, bmIdx };
      const extra = res.count > 1 ? `（他 ${res.count - 1} 曲をキューへ追加）` : '';
      const prefix = res.autoBoot ? '自動起動を開始: ' : '再生開始: ';
      setYtStatus(`${prefix}${title}${extra}`, 'ok');
      if (res.autoBoot) {
        ytAutoBootPending = true;
        ytAutoBootTitle = title;
        if (bmIdx >= 0) ytSettlingIdx = bmIdx;
      } else {
        ytAutoBootPending = false;
        ytAutoBootTitle = '';
        loadSettleUntil = Date.now() + LOAD_SETTLE_MS;
        if (bmIdx >= 0) ytSettlingIdx = bmIdx;
      }
      if (overrideUrl === null && input) input.value = '';
    } else {
      setYtStatus(res.error || 'YouTube 再生に失敗しました', 'error');
    }
  } catch (e) {
    setYtStatus(`通信エラー: ${e.message || e}`, 'error');
  } finally {
    setYtBusy(false);
    pollStatus();
  }
}

async function queueYoutube(overrideUrl = null, bmIdx = -1) {
  if (ytBusy) return;
  const input = document.getElementById('ytUrlInput');
  const url = (overrideUrl !== null ? overrideUrl : (input ? input.value : '')).trim();
  if (!url) {
    ytUserMessageSet = true;
    setYtStatus('YouTube の URL を入力してください', 'error');
    return;
  }
  ytUserMessageSet = true;
  ytLoadingIdx = bmIdx;
  ytLoadingAction = 'queue';
  setYtBusy(true);
  setYtStatus('YouTube 情報を解析してキューに追加しています...', '');
  try {
    const res = await api('/api/youtube/queue', 'POST', { url });
    if (res.ok) {
      const title = res.firstTrack ? res.firstTrack.title : 'YouTube';
      const msg = res.added > 1
        ? `キューに ${res.added} 曲追加しました（先頭: ${title}）`
        : `キューに追加しました: ${title}`;
      setYtStatus(msg, 'ok');
      if (overrideUrl === null && input) input.value = '';
    } else {
      setYtStatus(res.error || 'キュー追加に失敗しました', 'error');
    }
  } catch (e) {
    setYtStatus(`通信エラー: ${e.message || e}`, 'error');
  } finally {
    setYtBusy(false);
    pollStatus();
  }
}

async function addYoutubeBookmark(overrideUrl = null, overrideTitle = null) {
  if (ytBusy) return;
  const urlInput = document.getElementById('ytUrlInput');
  const titleInput = document.getElementById('ytTitleInput');
  const url = (overrideUrl !== null ? overrideUrl : (urlInput ? urlInput.value : '')).trim();
  const title = (overrideTitle !== null ? overrideTitle : (titleInput ? titleInput.value : '')).trim();
  if (!url) {
    ytUserMessageSet = true;
    setYtStatus('ブックマークする YouTube の URL を入力してください', 'error');
    return;
  }
  ytUserMessageSet = true;
  setYtBusy(true);
  setYtStatus('ブックマークを保存しています...', '');
  try {
    const res = await api('/api/youtube/bookmarks', 'POST', { url, title });
    if (res.ok) {
      renderYoutubeBookmarks(res.bookmarks);
      setYtStatus(`ブックマークに保存しました: ${res.bookmark.title}`, 'ok');
      if (overrideUrl === null && urlInput) urlInput.value = '';
      if (overrideTitle === null && titleInput) titleInput.value = '';
    } else {
      setYtStatus(res.error || 'ブックマーク保存に失敗しました', 'error');
    }
  } catch (e) {
    setYtStatus(`通信エラー: ${e.message || e}`, 'error');
  } finally {
    setYtBusy(false);
  }
}

async function bookmarkCurrentYoutube() {
  const t = currentStatus && currentStatus.currentTrack;
  if (!t || typeof t.url !== 'string' || !t.url.startsWith('yt:')) return;
  const pageUrl = t.url.slice(3);
  await addYoutubeBookmark(pageUrl, t.title || '');
}

async function deleteYoutubeBookmark(id) {
  if (ytBusy) return;
  ytUserMessageSet = true;
  setYtBusy(true);
  try {
    const res = await api(`/api/youtube/bookmarks/${encodeURIComponent(id)}`, 'DELETE');
    if (res.ok) {
      renderYoutubeBookmarks(res.bookmarks);
      setYtStatus('ブックマークを削除しました', '');
    } else {
      setYtStatus(res.error || '削除に失敗しました', 'error');
    }
  } catch (e) {
    setYtStatus(`通信エラー: ${e.message || e}`, 'error');
  } finally {
    setYtBusy(false);
  }
}

function looksLikeYoutubeUrl(text) {
  return /https?:\/\/([^\s/]*\.)?(youtube\.com|youtu\.be)\b/i.test(String(text || ''));
}

function onYoutubeInputSubmit() {
  const input = document.getElementById('ytUrlInput');
  const val = (input ? input.value : '').trim();
  if (!val) return;
  if (looksLikeYoutubeUrl(val)) {
    playYoutube();
  } else {
    searchYoutube();
  }
}

function renderYoutubeSearchResults(list) {
  youtubeSearchResults = Array.isArray(list) ? list : [];
  const sec = document.getElementById('ytSearchSection');
  const header = document.getElementById('ytSearchHeader');
  const listEl = document.getElementById('ytSearchList');
  if (!sec || !listEl) return;
  if (youtubeSearchResults.length === 0) {
    sec.style.display = 'none';
    listEl.innerHTML = '';
    return;
  }
  sec.style.display = 'block';
  if (header) header.textContent = `🔍 検索結果 (${youtubeSearchResults.length} 件)`;
  listEl.innerHTML = youtubeSearchResults.map((t, idx) => {
    const pageUrl = typeof t.url === 'string' && t.url.startsWith('yt:') ? t.url.slice(3) : (t.url || '');
    return `
      <div class="bm-row" onclick="playYoutubeSearchResult(${idx})" title="${esc(pageUrl)}">
        <div class="bm-title">${esc(t.title)}</div>
        <div class="bm-footer">
          <div class="bm-meta">
            <span class="fmt">YOUTUBE</span>
            <span class="bm-artist">${esc(t.artist || 'YouTube')}</span>
            ${t.duration ? `<span class="dur">${esc(t.duration)}</span>` : ''}
          </div>
          <div class="bm-actions">
            <button class="btn-sm primary" onclick="event.stopPropagation(); playYoutubeSearchResult(${idx})" ${ytBusy ? 'disabled' : ''}>▶ 再生</button>
            <button class="btn-sm" onclick="event.stopPropagation(); queueYoutubeSearchResult(${idx})" ${ytBusy ? 'disabled' : ''}>+キュー</button>
            <button class="btn-sm" onclick="event.stopPropagation(); bookmarkYoutubeSearchResult(${idx})" ${ytBusy ? 'disabled' : ''}>★ 保存</button>
          </div>
        </div>
      </div>
    `;
  }).join('');
}

function clearYoutubeSearch() {
  renderYoutubeSearchResults([]);
}

async function searchYoutube() {
  if (ytBusy) return;
  const input = document.getElementById('ytUrlInput');
  const q = (input ? input.value : '').trim();
  if (!q) {
    ytUserMessageSet = true;
    setYtStatus('検索キーワードを入力してください', 'error');
    return;
  }
  if (looksLikeYoutubeUrl(q)) {
    await playYoutube();
    return;
  }
  ytUserMessageSet = true;
  setYtBusy(true);
  setYtStatus(`「${q}」を YouTube で検索しています...`, '');
  try {
    const res = await api(`/api/youtube/search?q=${encodeURIComponent(q)}&limit=10`);
    if (res && res.ok && Array.isArray(res.results)) {
      renderYoutubeSearchResults(res.results);
      setYtStatus(`「${q}」の検索結果: ${res.results.length} 件`, 'ok');
    } else {
      renderYoutubeSearchResults([]);
      setYtStatus((res && res.error) || 'YouTube 検索に失敗しました', 'error');
    }
  } catch (e) {
    setYtStatus(`通信エラー: ${e.message || e}`, 'error');
  } finally {
    setYtBusy(false);
  }
}

function getSearchResultPageUrl(idx) {
  const t = youtubeSearchResults[idx];
  if (!t || typeof t.url !== 'string') return '';
  return t.url.startsWith('yt:') ? t.url.slice(3) : t.url;
}

function playYoutubeSearchResult(idx) {
  const t = youtubeSearchResults[idx];
  const url = getSearchResultPageUrl(idx);
  if (t && url) playYoutube(url, -1, t.title || 'YouTube');
}

function queueYoutubeSearchResult(idx) {
  const url = getSearchResultPageUrl(idx);
  if (url) queueYoutube(url, -1);
}

function bookmarkYoutubeSearchResult(idx) {
  const t = youtubeSearchResults[idx];
  const url = getSearchResultPageUrl(idx);
  if (t && url) addYoutubeBookmark(url, t.title || '');
}

function playYoutubeUrl(idx) {
  const bm = youtubeBookmarks[idx];
  if (bm) playYoutube(bm.url, idx, bm.title || 'YouTube');
}

function queueYoutubeUrl(idx) {
  const bm = youtubeBookmarks[idx];
  if (bm) queueYoutube(bm.url, idx);
}

const REMO_KEY_LABELS = [
  { key: 'power', label: '電源 (power)', required: true },
  { key: 'home_network', label: 'ホームネットワーク (home_network)', required: true },
  { key: 'down', label: '下キー (down)', required: true },
  { key: 'enter', label: '決定 (enter)', required: true },
  { key: 'back', label: '戻る (back)', required: true },
  { key: 'play', label: '再生 (play・任意)', required: false },
  { key: 'up', label: '上キー (up・任意)', required: false },
  { key: 'vol_up', label: '本体音量＋ (vol_up・任意)', required: false },
  { key: 'vol_down', label: '本体音量− (vol_down・任意)', required: false },
  { key: 'mute', label: '本体ミュート (mute・任意)', required: false },
];

let suggestedNetjukeIp = '';
let lastOpenDlnaMenu = [{ key: 'home_network', delayMs: 2500 }];
let lastRemoConfig = null;

function getAutoBootAction() {
  const sel = document.getElementById('autoBootMode');
  const connected = currentStatus && currentStatus.connectedClients && currentStatus.connectedClients.length > 0;
  if (!sel || connected || sel.value === 'off') return null;
  return sel.value;
}

function saveAutoBootPref() {
  const sel = document.getElementById('autoBootMode');
  localStorage.setItem('netjuke_auto_boot_mode', sel.value);
}

function initAutoBootPref() {
  const sel = document.getElementById('autoBootMode');
  const saved = localStorage.getItem('netjuke_auto_boot_mode');
  if (sel && (saved === 'off' || saved === 'dlna_only' || saved === 'power_and_dlna')) {
    sel.value = saved;
  }
}

function applySuggestedIp() {
  if (suggestedNetjukeIp) {
    document.getElementById('netjukeIp').value = suggestedNetjukeIp;
  }
}

let dismissedAutoKey = null;

function dismissAutoBanner() {
  if (currentStatus && currentStatus.automation) {
    const a = currentStatus.automation;
    dismissedAutoKey = `${a.state}:${a.finishedAt || ''}`;
  }
  document.getElementById('autoBanner').style.display = 'none';
}

function updateAutoBanner(auto) {
  const banner = document.getElementById('autoBanner');
  const text = document.getElementById('autoBannerText');
  const cancelBtn = document.getElementById('autoCancelBtn');
  const dismissBtn = document.getElementById('autoDismissBtn');
  const powerBtn = document.getElementById('autoPowerBtn');
  const dlnaBtn = document.getElementById('autoDlnaBtn');

  const isRunning = Boolean(auto && auto.state === 'running');
  if (powerBtn) powerBtn.disabled = isRunning;
  if (dlnaBtn) dlnaBtn.disabled = isRunning;

  if (!auto || auto.state === 'idle') {
    banner.style.display = 'none';
    return;
  }
  const key = `${auto.state}:${auto.finishedAt || ''}`;
  if (!isRunning && dismissedAutoKey === key) {
    banner.style.display = 'none';
    return;
  }
  banner.style.display = 'flex';
  banner.classList.remove('error', 'success');
  if (auto.state === 'failed') banner.classList.add('error');
  if (auto.state === 'succeeded') banner.classList.add('success');
  text.textContent = auto.message || auto.state;
  cancelBtn.style.display = isRunning ? 'inline-block' : 'none';
  dismissBtn.style.display = isRunning ? 'none' : 'inline-block';
}

async function startAutomation(skipPowerOn) {
  const res = await api('/api/automation/start', 'POST', { skipPowerOn });
  if (!res.ok && res.error) {
    updateAutoBanner({ state: 'failed', message: res.error });
  }
  pollStatus();
}

let noticeBannerTimer = null;

function dismissNoticeBanner() {
  clearTimeout(noticeBannerTimer);
  noticeBannerTimer = null;
  const banner = document.getElementById('noticeBanner');
  if (banner) banner.style.display = 'none';
}

function showNoticeBanner(message, kind = 'error', durationMs = 4000) {
  const banner = document.getElementById('noticeBanner');
  const text = document.getElementById('noticeBannerText');
  if (!banner || !text) return;
  clearTimeout(noticeBannerTimer);
  banner.classList.remove('error', 'success');
  if (kind === 'error') banner.classList.add('error');
  if (kind === 'success') banner.classList.add('success');
  text.textContent = message;
  banner.style.display = 'flex';
  if (durationMs > 0) {
    noticeBannerTimer = setTimeout(dismissNoticeBanner, durationMs);
  }
}

async function powerOffNetjuke() {
  const connected = Boolean(currentStatus && currentStatus.connectedClients && currentStatus.connectedClients.length > 0);
  const msg = connected
    ? '再生を停止し、NAS-D55HD の電源を OFF にしますか？'
    : 'NAS-D55HD は現在未接続です。電源ボタン（トグル式）を送信すると、すでに OFF の場合は電源が ON になります。送信しますか？';
  if (!confirm(msg)) return;

  const btn = document.getElementById('powerOffBtn');
  if (btn) btn.disabled = true;
  statusSeq += 1;
  try {
    if (currentStatus && currentStatus.automation && currentStatus.automation.state === 'running') {
      await api('/api/automation/cancel', 'POST');
    }
    if (currentStatus) {
      currentStatus.state = 'stopped';
      currentStatus.currentTrack = null;
      currentStatus.elapsedSec = 0;
      renderNowPlaying('stopped', null, 0);
    }
    await api('/api/control', 'POST', { action: 'stop' });
    const res = await api('/api/remo/test', 'POST', { key: 'power' });
    if (res && res.ok) {
      showNoticeBanner('NAS-D55HD へ電源OFF信号を送信しました', 'success');
    } else {
      showNoticeBanner(`電源OFF送信に失敗しました: ${(res && res.error) || '不明なエラー'}`, 'error');
    }
  } catch (e) {
    showNoticeBanner(`電源OFF送信に失敗しました: ${e.message}`, 'error');
  } finally {
    if (btn) btn.disabled = false;
    pollStatus();
  }
}

async function cancelAutomation() {
  await api('/api/automation/cancel', 'POST');
  pollStatus();
}

async function openRemoModal() {
  document.getElementById('remoModal').classList.add('open');
  document.getElementById('remoModalMsg').textContent = '';
  const cfg = await api('/api/remo/config');
  renderRemoConfig(cfg);
}

function closeRemoModal() {
  document.getElementById('remoModal').classList.remove('open');
}

function renderRemoKeyGrid(cfg, modeOverride) {
  const mode = modeOverride || (cfg && cfg.mode) || 'local';
  const isCloud = mode === 'cloud';
  const guide = document.getElementById('remoModeGuide');
  if (guide) {
    guide.innerHTML = isCloud
      ? '<b>Cloud API モード</b>: 各キーの <code>cloud.signalIds</code> は <code>remo-config.json</code> に設定し、トークンは環境変数 <code>NATURE_REMO_TOKEN</code> で指定してください。'
      : '<b>リモコン信号の学習（Local API）</b>: NAS-D55HD のリモコンを Nature Remo 2 に向けて押した直後に「信号を取込」をクリックしてください。';
  }
  const learned = new Set((cfg && cfg.learnedKeys) || []);
  const cloudIds = (cfg && cfg.cloud && cfg.cloud.signalIds) || {};
  const dirEl = document.getElementById('serverSearchDir');
  const searchDir = (dirEl && dirEl.value) || (cfg && cfg.netjuke && cfg.netjuke.serverSearchDirection) || 'up';
  const grid = document.getElementById('remoKeyGrid');
  grid.innerHTML = REMO_KEY_LABELS.map(item => {
    const isRequired = item.key === 'up' ? searchDir !== 'down' : item.required;
    const label = item.key === 'up' ? (isRequired ? '上キー (up)' : '上キー (up・任意)') : item.label;
    const isOk = isCloud ? Boolean(cloudIds[item.key]) : learned.has(item.key);
    const statusLabel = isOk ? (isCloud ? 'ID設定済' : '学習済') : (isRequired ? '未設定(必須)' : '未設定');
    return `
      <div class="key-row">
        <span class="key-name">${esc(label)}</span>
        <span class="key-badge ${isOk ? 'ok' : ''}">${statusLabel}</span>
        ${isCloud ? '' : `<button class="btn-sm" onclick="learnRemoKey('${item.key}')">信号を取込</button>`}
        <button class="btn-sm" onclick="testRemoKey('${item.key}')" ${isOk ? '' : 'disabled'}>テスト送信</button>
      </div>
    `;
  }).join('');
}

function onRemoModeChange() {
  const mode = document.getElementById('remoMode').value;
  renderRemoKeyGrid(lastRemoConfig, mode);
}

function renderRemoConfig(cfg) {
  lastRemoConfig = cfg;
  document.getElementById('remoMode').value = cfg.mode || 'local';
  document.getElementById('remoLocalIp').value = (cfg.local && cfg.local.ip) || '';
  document.getElementById('netjukeIp').value = (cfg.netjuke && cfg.netjuke.ip) || '';
  document.getElementById('bootWaitSec').value = Math.round(((cfg.netjuke && cfg.netjuke.bootWaitMs) || 15000) / 1000);
  document.getElementById('keyIntervalMs').value = (cfg.netjuke && cfg.netjuke.keyIntervalMs) || 700;
  const dirEl = document.getElementById('serverSearchDir');
  if (dirEl) dirEl.value = (cfg.netjuke && cfg.netjuke.serverSearchDirection) || 'up';
  const openSeq = cfg.sequences && Array.isArray(cfg.sequences.openDlnaMenu) && cfg.sequences.openDlnaMenu.length > 0 ? cfg.sequences.openDlnaMenu : [{ key: 'home_network', delayMs: 2500 }];
  lastOpenDlnaMenu = openSeq;
  document.getElementById('homeWaitMs').value = openSeq[openSeq.length - 1].delayMs || 2500;

  suggestedNetjukeIp = cfg.lastStreamClientIp || (currentStatus && currentStatus.lastStreamClientIp) || '';
  const sugBtn = document.getElementById('suggestIpBtn');
  if (sugBtn) {
    if (suggestedNetjukeIp && suggestedNetjukeIp !== ((cfg.netjuke && cfg.netjuke.ip) || '')) {
      sugBtn.style.display = 'inline-block';
      sugBtn.textContent = `接続実績IPをセット (${suggestedNetjukeIp})`;
    } else {
      sugBtn.style.display = 'none';
    }
  }

  renderRemoKeyGrid(cfg, cfg.mode);
}

async function saveRemoConfig() {
  const msg = document.getElementById('remoModalMsg');
  msg.textContent = '保存中...';
  const bootWaitSec = Math.max(1, Math.min(120, Number(document.getElementById('bootWaitSec').value) || 15));
  const keyIntervalMs = Math.max(100, Math.min(5000, Number(document.getElementById('keyIntervalMs').value) || 700));
  const homeWaitMs = Math.max(500, Math.min(15000, Number(document.getElementById('homeWaitMs').value) || 2500));
  const payload = {
    mode: document.getElementById('remoMode').value,
    local: { ip: document.getElementById('remoLocalIp').value.trim() },
    netjuke: {
      ip: document.getElementById('netjukeIp').value.trim(),
      bootWaitMs: bootWaitSec * 1000,
      keyIntervalMs,
      serverSearchDirection: (document.getElementById('serverSearchDir') && document.getElementById('serverSearchDir').value) || 'up',
    },
    sequences: {
      openDlnaMenu: lastOpenDlnaMenu.map((s, idx) => idx === lastOpenDlnaMenu.length - 1 ? { ...s, delayMs: homeWaitMs } : s),
    },
  };
  const res = await api('/api/remo/config', 'POST', payload);
  if (res.ok) {
    renderRemoConfig(res.config);
    msg.textContent = '設定を保存しました。';
  } else {
    msg.textContent = `エラー: ${res.error || '保存失敗'}`;
  }
}

async function learnRemoKey(key, force = false) {
  const msg = document.getElementById('remoModalMsg');
  msg.textContent = `「${key}」の信号を取り込んでいます...`;
  const res = await api('/api/remo/learn', 'POST', { key, force });
  if (res.ok) {
    renderRemoConfig(res.config);
    const suffix = res.learned.warning ? `（${res.learned.warning}）` : '';
    msg.textContent = `「${key}」を学習しました（${res.learned.length}パルス）${suffix}`;
  } else if (res.duplicateOf) {
    msg.innerHTML = `${esc(res.error)} <button class="btn-sm" style="margin-left:6px;" onclick="learnRemoKey('${esc(key)}', true)">このまま強制上書き</button>`;
  } else {
    msg.textContent = `取込失敗: ${res.error}`;
  }
}

async function testRemoKey(key) {
  const msg = document.getElementById('remoModalMsg');
  msg.textContent = `「${key}」を送信中...`;
  const res = await api('/api/remo/test', 'POST', { key });
  msg.textContent = res.ok ? `「${key}」を送信しました。` : `送信失敗: ${res.error}`;
}

initAutoBootPref();
initSourceTab();
const shortcutEpEl = document.getElementById('ytShortcutEndpoint');
if (shortcutEpEl) shortcutEpEl.textContent = `${location.origin}/api/youtube/play`;
loadYoutubeBookmarks();
pollStatus();
setInterval(pollStatus, 1500);
