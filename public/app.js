/* ---- Theme ---- */
function applyTheme(theme) {
  const t = theme === 'dark' ? 'dark' : 'light';
  document.documentElement.setAttribute('data-theme', t);
  document.getElementById('themeLightBtn')?.classList.toggle('on', t === 'light');
  document.getElementById('themeDarkBtn')?.classList.toggle('on', t === 'dark');
}

function setTheme(theme) {
  const t = theme === 'dark' ? 'dark' : 'light';
  localStorage.setItem('netjuke_ui_theme', t);
  applyTheme(t);
}
applyTheme(localStorage.getItem('netjuke_ui_theme') || 'light');

/* ---- State ---- */
let currentStatus = null;
let currentOffset = 0;
const pageSize = 100;
let lastTotal = 0;
let currentTracks = [];
let searchTimer = null;
let selectedNasne = 'all';
let selectedFormat = '';
let lastIndexedTotal = 0;
let activeTab = 'library';
let lastMainTab = 'library';
let activeQueueView = 'next';
let lastQueueRenderKey = '';
let lastHistoryRenderKey = '';
let activeYtView = 'bm';

let statusSeq = 0;
const PAUSE_SETTLE_MS = 3000;
let pauseSettleUntil = 0;
let pauseSettleTimer = null;
const LOAD_SETTLE_MS = 1800;
let loadSettleUntil = 0;
let loadSettleTimer = null;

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

/* ---- Helpers ---- */
function fmtSec(s) {
  const sec = Math.max(0, Math.floor(Number(s) || 0));
  const m = Math.floor(sec / 60);
  const r = sec % 60;
  return `${String(m).padStart(2, '0')}:${String(r).padStart(2, '0')}`;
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
  return String(s || '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}

function srcBadge(track) {
  return track && track.format === 'YOUTUBE'
    ? '<span class="src-badge">YT</span>'
    : '<span class="src-badge nasne">nasne</span>';
}

let toastTimer = null;
function showToast(msg) {
  const el = document.getElementById('toast');
  if (!el) return;
  el.textContent = msg;
  el.classList.add('on');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.remove('on'), 1600);
}

async function api(path, method = 'GET', body = null) {
  const opts = { method, headers: {} };
  if (body !== null) {
    opts.headers['Content-Type'] = 'application/json';
    opts.body = JSON.stringify(body);
  }
  const r = await fetch(path, opts);
  const text = await r.text();
  if (!text) return r.ok ? { ok: true } : { ok: false, error: `HTTP ${r.status}` };
  try {
    return JSON.parse(text);
  } catch {
    return { ok: false, error: `HTTP ${r.status}: 不正なレスポンス` };
  }
}

/* ---- Navigation / Popovers / Sheets ---- */
function switchTab(tab) {
  if (tab === 'settings' && activeTab === 'settings') {
    tab = lastMainTab || 'library';
  }
  activeTab = tab;
  if (tab !== 'settings') {
    lastMainTab = tab;
  }
  document.querySelectorAll('.tab').forEach(b => b.classList.toggle('on', b.dataset.t === tab));
  document.querySelectorAll('.panel').forEach(p => p.classList.toggle('on', p.id === `panel-${tab}`));
  document.getElementById('setBtn')?.classList.toggle('on', tab === 'settings');
  closePops();
  if (tab === 'youtube') {
    loadYoutubeBookmarks();
  }
  if (tab !== 'settings') {
    localStorage.setItem('netjuke_active_tab', tab);
  }
}

function initTab() {
  const saved = localStorage.getItem('netjuke_active_tab');
  switchTab(saved === 'youtube' || saved === 'queue' ? saved : 'library');
}

function closePops() {
  document.querySelectorAll('.pop').forEach(p => p.classList.remove('on'));
}

function togglePop(id) {
  const el = document.getElementById(id);
  if (!el) return;
  const was = el.classList.contains('on');
  closePops();
  if (!was) el.classList.add('on');
}

document.addEventListener('click', e => {
  if (!e.target.closest('.pop') && !e.target.closest('.tp')) closePops();
});

function openConnSheet() {
  document.getElementById('connSheet')?.classList.add('on');
}

function closeConnSheet() {
  document.getElementById('connSheet')?.classList.remove('on');
}

/* ---- Now Playing ---- */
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
  document.getElementById('npElapsed').textContent = '--:--';
  document.getElementById('npDuration').textContent = '--:--';
  const prog = document.getElementById('npProgress');
  if (prog) prog.style.width = '0%';
}

function renderNowPlaying(state, track, elapsedSec = 0, buffering = false) {
  const pill = document.getElementById('npStatePill');
  const prog = document.getElementById('npProgress');
  const elapsedEl = document.getElementById('npElapsed');
  const durEl = document.getElementById('npDuration');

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
    elapsedEl.textContent = '--:--';
    durEl.textContent = '--:--';
    prog.style.width = '0%';
  } else if (track) {
    document.getElementById('npTitle').textContent = track.title;
    if (showLoading) {
      const loadingMsg = track.format === 'YOUTUBE' ? 'YouTube 音声を読み込み中...' : '音声を読み込み中...';
      setNowPlayingLoadingMessage(npSub, loadingMsg);
      elapsedEl.textContent = '--:--';
      durEl.textContent = track.duration || '--:--';
    } else {
      delete npSub.dataset.loadingMsg;
      const metaParts = [track.artist || 'Unknown Artist'];
      if (track.album) metaParts.push(track.album);
      npSub.textContent = metaParts.join(' — ');
      elapsedEl.textContent = fmtSec(elapsedSec);
      durEl.textContent = track.duration || '--:--';
    }
    const totalSec = parseDurSec(track.duration);
    const pct = totalSec > 0 ? Math.min(100, Math.max(0, (elapsedSec / totalSec) * 100)) : 0;
    prog.style.width = `${pct}%`;
  } else {
    document.getElementById('npTitle').textContent = '停止中';
    delete npSub.dataset.loadingMsg;
    npSub.textContent = 'リストから曲を選んで再生してください';
    elapsedEl.textContent = '00:00';
    durEl.textContent = '--:--';
    prog.style.width = '0%';
  }

  const pp = document.getElementById('playPauseBtn');
  pp.textContent = state === 'playing' ? '⏸' : '▶';

  const curId = track ? track.id : null;
  document.querySelectorAll('#trackList .item').forEach((row, idx) => {
    const t = currentTracks[idx];
    const isCur = Boolean(t && curId && t.id === curId);
    row.classList.toggle('cur', isCur);
  });
}

/* ---- Status polling ---- */
async function pollStatus() {
  const mySeq = ++statusSeq;
  try {
    const s = await api('/api/status');
    if (mySeq !== statusSeq) return;
    currentStatus = s;

    const connected = s.connectedClients && s.connectedClients.length > 0;
    const badge = document.getElementById('connBadge');
    const connTxt = document.getElementById('connTxt');
    badge.classList.toggle('connected', connected);
    connTxt.textContent = connected ? '接続中' : '未接続';
    document.getElementById('connSheetOn').style.display = connected ? '' : 'none';
    document.getElementById('connSheetOff').style.display = connected ? 'none' : '';
    document.getElementById('connSheetState').textContent = connected
      ? `接続中 · ${s.connectedClients.map(c => c.ip).join(', ')}`
      : '未接続 · 本体の電源状態に合わせて選択';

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

    document.getElementById('shuffleStateLabel').textContent = s.shuffle ? 'ON' : 'OFF';
    const repEl = document.getElementById('repeatStateLabel');
    if (repEl) repEl.textContent = fmtRepeatLabel(s.repeatMode);
    const volSlider = document.getElementById('volSlider');
    if (volSlider && document.activeElement !== volSlider) {
      volSlider.value = s.volume;
      document.getElementById('volVal').textContent = fmtVolLabel(s.volume);
    }
    const normSel = document.getElementById('normModeSelect');
    if (normSel && s.normMode && document.activeElement !== normSel) {
      normSel.value = s.normMode;
    }
    if (normSel && typeof s.normTargetLufs === 'number') {
      const opt = normSel.querySelector('option[value="loudnorm"]');
      if (opt) opt.textContent = `標準 (${s.normTargetLufs}LUFS)`;
    }
    updateHwVolumeButtons(s.remoVolKeys);
    const remoSum = document.getElementById('remoSummary');
    if (remoSum) {
      remoSum.textContent = s.remoReady ? '学習済み・利用可能' : (s.remoConfigured ? '一部未学習' : '未設定');
    }
    const apBootSel = document.getElementById('airplayAutoBootMode');
    if (apBootSel && s.airplayAutoBoot && document.activeElement !== apBootSel) {
      apBootSel.value = s.airplayAutoBoot;
    }
    const apOffSel = document.getElementById('airplayAutoOffDelay');
    if (apOffSel && typeof s.airplayAutoOffDelaySec === 'number' && document.activeElement !== apOffSel) {
      apOffSel.value = String(s.airplayAutoOffDelaySec);
    }

    renderQueue(s.queue || [], s.queueCount || 0);
    renderHistory(s.history || []);

    const idxParts = (s.nasnes || []).map(n => `${n.name}: ${n.indexed}/${n.total || '?'}${n.indexing ? '…' : ''}`);
    const idxEl = document.getElementById('indexStatus');
    if (idxEl) idxEl.textContent = idxParts.join(' | ');

    const totalIndexed = (s.nasnes || []).reduce((sum, n) => sum + n.indexed, 0);
    const anyIndexing = (s.nasnes || []).some(n => n.indexing);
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

/* ---- Library ---- */
function toggleLibDetail() {
  const panel = document.getElementById('libDetailPanel');
  const open = panel.style.display === 'none';
  panel.style.display = open ? 'flex' : 'none';
  document.getElementById('detailToggleBtn')?.classList.toggle('on', open);
}

let catalogSeq = 0;

async function selectNasne(ip) {
  selectedNasne = ip;
  document.querySelectorAll('#nasneChips .fchip').forEach(b => {
    b.classList.toggle('on', b.dataset.nasne === ip);
  });
  document.getElementById('artistSelect').value = '';
  document.getElementById('albumSelect').value = '';
  await refreshLibraryFiltersAndTracks();
}

async function selectFormat(fmt) {
  selectedFormat = fmt;
  document.querySelectorAll('#formatChips .fchip').forEach(b => {
    b.classList.toggle('on', b.dataset.fmt === fmt);
  });
  await refreshLibraryFiltersAndTracks();
}

async function loadArtists(seq = null) {
  const sel = document.getElementById('artistSelect');
  const prev = sel.value;
  const q = document.getElementById('searchInput').value;
  const data = await api(
    `/api/artists?nasne=${encodeURIComponent(selectedNasne)}&format=${encodeURIComponent(selectedFormat)}&q=${encodeURIComponent(q)}`,
  );
  if (seq !== null && seq !== catalogSeq) return false;
  const list = Array.isArray(data.artists) ? data.artists : [];
  sel.innerHTML = `<option value="">👤 アーティスト (${list.length})</option>` +
    list.map(a => `<option value="${esc(a.name)}">${esc(a.name)} (${a.trackCount})</option>`).join('');
  if (prev && list.some(a => a.name === prev)) sel.value = prev;
  return true;
}

async function loadAlbums(seq = null) {
  const artist = document.getElementById('artistSelect').value;
  const sel = document.getElementById('albumSelect');
  const prev = sel.value;
  const q = document.getElementById('searchInput').value;
  const data = await api(
    `/api/albums?nasne=${encodeURIComponent(selectedNasne)}&artist=${encodeURIComponent(artist)}&format=${encodeURIComponent(selectedFormat)}&q=${encodeURIComponent(q)}`,
  );
  if (seq !== null && seq !== catalogSeq) return false;
  const list = Array.isArray(data.albums) ? data.albums : [];
  sel.innerHTML = `<option value="">💿 アルバム (${list.length})</option>` +
    list.map(a => `<option value="${esc(a.name)}">${esc(a.name)} (${a.trackCount})</option>`).join('');
  if (prev && list.some(a => a.name === prev)) sel.value = prev;
  return true;
}

async function refreshLibraryFiltersAndTracks() {
  const mySeq = ++catalogSeq;
  if (!(await loadArtists(mySeq))) return;
  if (!(await loadAlbums(mySeq))) return;
  await loadTracks(0, mySeq);
}

async function onArtistChange() {
  const mySeq = ++catalogSeq;
  document.getElementById('albumSelect').value = '';
  if (!(await loadAlbums(mySeq))) return;
  await loadTracks(0, mySeq);
}

async function onAlbumChange() {
  const mySeq = ++catalogSeq;
  await loadTracks(0, mySeq);
}

async function clearFilters() {
  selectedNasne = 'all';
  selectedFormat = '';
  document.querySelectorAll('#nasneChips .fchip').forEach(b => b.classList.toggle('on', b.dataset.nasne === 'all'));
  document.querySelectorAll('#formatChips .fchip').forEach(b => b.classList.toggle('on', b.dataset.fmt === ''));
  document.getElementById('artistSelect').value = '';
  document.getElementById('albumSelect').value = '';
  document.getElementById('searchInput').value = '';
  await refreshLibraryFiltersAndTracks();
}

async function loadTracks(offset = 0, seq = null) {
  currentOffset = offset;
  const artist = document.getElementById('artistSelect').value;
  const album = document.getElementById('albumSelect').value;
  const q = document.getElementById('searchInput').value;
  const url = `/api/tracks?nasne=${encodeURIComponent(selectedNasne)}&artist=${encodeURIComponent(artist)}&album=${encodeURIComponent(album)}&format=${encodeURIComponent(selectedFormat)}&q=${encodeURIComponent(q)}&offset=${offset}&limit=${pageSize}`;
  const data = await api(url);
  if (seq !== null && seq !== catalogSeq) return;
  lastTotal = data.total || 0;
  currentTracks = Array.isArray(data.tracks) ? data.tracks : [];
  document.getElementById('resultCount').textContent = `${lastTotal.toLocaleString()} 曲`;
  const curId = currentStatus?.currentTrack?.id;
  const listEl = document.getElementById('trackList');
  listEl.innerHTML = currentTracks.map((t, idx) => {
    const isCur = t.id === curId;
    const fmtClass = isLosslessFormat(t.format) ? 'fmt lossless' : 'fmt';
    const trackNo = album && t.trackNumber ? `<span class="p-time" style="margin-right:4px;">${t.trackNumber}.</span>` : '';
    return `
      <div class="item ${isCur ? 'cur' : ''}" onclick="playFromList(${idx})">
        <div class="item-meta">
          <div class="item-title">${trackNo}${esc(t.title)}</div>
          <div class="item-sub">
            <span style="overflow:hidden;text-overflow:ellipsis;">${esc(t.artist)}${t.album ? ' — ' + esc(t.album) : ''}</span>
            <span class="${fmtClass}">${esc(t.format)}</span>
            <span class="p-time">${esc(t.duration)}</span>
          </div>
        </div>
        <div class="item-acts">
          <button title="再生" onclick="event.stopPropagation(); playFromList(${idx})">▶</button>
          <button title="キューに追加" onclick="event.stopPropagation(); addQueue('${esc(t.id)}')">＋</button>
        </div>
      </div>
    `;
  }).join('') || '<div class="empty-msg">曲が見つかりません</div>';

  const page = Math.floor(offset / pageSize) + 1;
  const totalPages = Math.max(1, Math.ceil(lastTotal / pageSize));
  document.getElementById('pageInfo').textContent = `${page} / ${totalPages}`;
  document.getElementById('prevPageBtn').disabled = offset <= 0;
  document.getElementById('nextPageBtn').disabled = offset + pageSize >= lastTotal;
}

function debouncedSearch() {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(() => refreshLibraryFiltersAndTracks(), 200);
}

function changePage(dir) {
  const next = currentOffset + dir * pageSize;
  if (next >= 0 && next < lastTotal) {
    const mySeq = ++catalogSeq;
    loadTracks(next, mySeq);
  }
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
  showToast('▶ 表示中を連続再生');
}

async function playFromList(idx) {
  const t = currentTracks[idx];
  if (!t) return;
  const nextIds = currentTracks.slice(idx + 1, idx + 31).map(x => x.id);
  await requestPlayTracks(t, nextIds);
}

async function reindex() {
  await api('/api/reindex', 'POST');
  showToast('🔄 nasne ライブラリを再読込しています');
  pollStatus();
}

/* ---- Queue & History ---- */
function switchQueueView(view) {
  activeQueueView = view;
  document.getElementById('qSegNext')?.classList.toggle('on', view === 'next');
  document.getElementById('qSegHist')?.classList.toggle('on', view === 'hist');
  document.getElementById('queueNextPanel').style.display = view === 'next' ? '' : 'none';
  document.getElementById('queueHistPanel').style.display = view === 'hist' ? '' : 'none';
}

function renderQueue(queue, totalCount) {
  document.getElementById('queueTabCount').textContent = String(totalCount);
  document.getElementById('qNextCount').textContent = String(totalCount);
  const el = document.getElementById('queueList');
  if (!el) return;
  const key = queue.map(t => `${t.id || t.url || ''}:${t.title || ''}`).join('|');
  if (key === lastQueueRenderKey && el.childElementCount > 0) return;
  lastQueueRenderKey = key;
  if (!queue.length) {
    el.innerHTML = '<div class="empty-msg">キューは空です</div>';
    return;
  }
  el.innerHTML = queue.map((t, i) => `
    <div class="item">
      <div class="item-meta">
        <div class="item-title">${i + 1}. ${esc(t.title)}</div>
        <div class="item-sub">${srcBadge(t)}<span>${esc(t.artist || '')}</span></div>
      </div>
      <div class="item-acts">
        ${i > 0 ? `<button title="先頭へ移動" onclick="moveQueueItem(${i}, 0)">⤒</button>` : ''}
        <button class="danger" title="削除" onclick="removeQueueItem(${i})">✕</button>
      </div>
    </div>
  `).join('');
}

function renderHistory(history) {
  const el = document.getElementById('histList');
  if (!el) return;
  const key = history.map(t => `${t.id || t.url || ''}:${t.title || ''}`).join('|');
  if (key === lastHistoryRenderKey && el.childElementCount > 0) return;
  lastHistoryRenderKey = key;
  if (!history.length) {
    el.innerHTML = '<div class="empty-msg">再生履歴はまだありません</div>';
    return;
  }
  el.innerHTML = history.map((t, i) => {
    const isYt = t.format === 'YOUTUBE' && typeof t.url === 'string' && t.url.startsWith('yt:');
    return `
      <div class="item" onclick="replayHistory(${i})">
        <div class="item-meta">
          <div class="item-title">${esc(t.title)}</div>
          <div class="item-sub">${srcBadge(t)}<span>${esc(t.artist || '')}</span></div>
        </div>
        <div class="item-acts">
          <button title="もう一度再生" onclick="event.stopPropagation(); replayHistory(${i})">▶</button>
          ${!isYt ? `<button title="キューに追加" onclick="event.stopPropagation(); addQueue('${esc(t.id)}')">＋</button>` : ''}
        </div>
      </div>
    `;
  }).join('');
}

async function addQueue(trackId) {
  await api('/api/queue/add', 'POST', { trackId });
  showToast('＋ キューに追加');
  pollStatus();
}

async function removeQueueItem(index) {
  await api('/api/queue/remove', 'POST', { index });
  pollStatus();
}

async function moveQueueItem(from, to) {
  await api('/api/queue/move', 'POST', { from, to });
  pollStatus();
}

async function clearQueue() {
  await api('/api/queue/clear', 'POST');
  showToast('キューをクリアしました');
  pollStatus();
}

async function clearHistory() {
  await api('/api/history/clear', 'POST');
  showToast('履歴をクリアしました');
  pollStatus();
}

async function replayHistory(idx) {
  const history = (currentStatus && currentStatus.history) || [];
  const t = history[idx];
  if (!t) return;
  if (t.format === 'YOUTUBE' && typeof t.url === 'string' && t.url.startsWith('yt:')) {
    await playYoutube(t.url.slice(3), -1, t.title || 'YouTube');
  } else {
    await requestPlayTracks(t, []);
  }
}

/* ---- Player controls ---- */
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
      document.getElementById('shuffleStateLabel').textContent = currentStatus.shuffle ? 'ON' : 'OFF';
      showToast(`🔀 シャッフル ${currentStatus.shuffle ? 'ON' : 'OFF'}`);
    } else if (action === 'repeat') {
      const next = nextRepeatMode(currentStatus.repeatMode);
      currentStatus.repeatMode = next;
      const repEl = document.getElementById('repeatStateLabel');
      if (repEl) repEl.textContent = fmtRepeatLabel(next);
      showToast(`🔁 リピート ${fmtRepeatLabel(next)}`);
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
  } else if (activeTab !== 'youtube' && currentTracks.length > 0) {
    await playFromList(0);
  }
}

async function shufflePlay() {
  const bootMode = getAutoBootAction();
  statusSeq += 1;
  if (bootMode) {
    try {
      await api('/api/automation/start', 'POST', { shuffle: true, nasne: selectedNasne, skipPowerOn: bootMode === 'dlna_only' });
    } finally {
      pollStatus();
    }
    return;
  }
  try {
    await api('/api/control', 'POST', { action: 'shuffle_play', nasne: selectedNasne });
    showToast('🎲 おまかせ再生を開始');
  } finally {
    pollStatus();
  }
}

async function setNormMode(mode) {
  statusSeq += 1;
  if (currentStatus) currentStatus.normMode = mode;
  try {
    await api('/api/control', 'POST', { action: 'norm_mode', mode });
    showToast('音量揃え設定を更新（次の曲から反映）');
  } finally {
    pollStatus();
  }
}

function fmtRepeatLabel(mode) {
  if (mode === 'all') return '全曲';
  if (mode === 'one') return '1曲';
  return 'OFF';
}

function nextRepeatMode(mode) {
  if (mode === 'off' || !mode) return 'all';
  if (mode === 'all') return 'one';
  return 'off';
}

function fmtVolLabel(v) {
  const pct = Math.max(0, Math.min(100, Math.round(Number(v) || 0)));
  if (pct <= 0) return '0% (MUTE)';
  if (pct >= 100) return '100% (0.0dB)';
  const db = -48.0 * (1 - pct / 100);
  return `${pct}% (${db.toFixed(1)}dB)`;
}

let volTimer = null;
function setVol(v) {
  document.getElementById('volVal').textContent = fmtVolLabel(v);
  clearTimeout(volTimer);
  volTimer = setTimeout(() => api('/api/control', 'POST', { action: 'volume', volume: Number(v) }), 60);
}

/* ---- Hardware Volume (IR via Nature Remo) ---- */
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
        showNoticeBanner(`本体音量送信に失敗 (${key}): ${(res && res.error) || '不明なエラー'}`, 'error');
      }
    }
  } catch (e) {
    hwVolQueue.length = 0;
    showNoticeBanner(`本体音量送信エラー: ${e.message || e}`, 'error');
  } finally {
    hwVolSending = false;
  }
}

/* ---- YouTube ---- */
function looksLikeYoutubeUrl(text) {
  return /https?:\/\/([^\s/]*\.)?(youtube\.com|youtu\.be)\b/i.test(String(text || ''));
}

function onYoutubeInputChange() {
  const val = (document.getElementById('ytUrlInput')?.value || '').trim();
  const isUrl = looksLikeYoutubeUrl(val);
  document.getElementById('ytUrlActions').style.display = isUrl ? 'flex' : 'none';
  const btn = document.getElementById('ytSearchBtn');
  if (btn) btn.textContent = isUrl ? '▶' : '🔍';
}

function onYoutubeInputSubmit() {
  const val = (document.getElementById('ytUrlInput')?.value || '').trim();
  if (!val) return;
  if (looksLikeYoutubeUrl(val)) playYoutube();
  else searchYoutube();
}

let ytEditMode = false;

function toggleYtEditMode() {
  ytEditMode = !ytEditMode;
  const btn = document.getElementById('ytEditToggleBtn');
  if (btn) {
    btn.textContent = ytEditMode ? '完了' : '編集';
    btn.classList.toggle('on', ytEditMode);
  }
  renderYoutubeBookmarks(youtubeBookmarks);
}

function switchYtView(view) {
  activeYtView = view;
  document.getElementById('ytSubBmBtn')?.classList.toggle('on', view === 'bm');
  document.getElementById('ytSubResBtn')?.classList.toggle('on', view === 'res');
  document.getElementById('ytBookmarkList').style.display = view === 'bm' ? '' : 'none';
  document.getElementById('ytSearchList').style.display = view === 'res' ? '' : 'none';
  const editBtn = document.getElementById('ytEditToggleBtn');
  if (editBtn) editBtn.style.display = view === 'bm' ? '' : 'none';
  if (view !== 'bm' && ytEditMode) {
    ytEditMode = false;
    if (editBtn) {
      editBtn.textContent = '編集';
      editBtn.classList.remove('on');
    }
  }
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
  renderYoutubeSearchResults(youtubeSearchResults);
}

function updateSaveCurrentYtButton(track) {
  const btn = document.getElementById('ytSaveCurrentBtn');
  if (!btn) return;
  const isYt = Boolean(track && track.format === 'YOUTUBE' && typeof track.url === 'string' && track.url.startsWith('yt:'));
  btn.style.display = isYt ? 'flex' : 'none';
}

function renderYoutubeBookmarks(list) {
  youtubeBookmarks = Array.isArray(list) ? list : [];
  const count = String(youtubeBookmarks.length);
  document.getElementById('ytBmCount').textContent = count;
  document.getElementById('ytSubBmCount').textContent = count;
  const listEl = document.getElementById('ytBookmarkList');
  if (!listEl) return;
  if (youtubeBookmarks.length === 0) {
    if (ytEditMode) {
      ytEditMode = false;
      const editBtn = document.getElementById('ytEditToggleBtn');
      if (editBtn) {
        editBtn.textContent = '編集';
        editBtn.classList.remove('on');
      }
    }
    listEl.innerHTML = '<div class="empty-msg">ブックマークはまだありません。URL を入力して「★ 保存」で登録できます。</div>';
    return;
  }
  listEl.innerHTML = youtubeBookmarks.map((bm, idx) => {
    const isApiLoading = ytBusy && ytLoadingIdx === idx;
    const isSettling = ytSettlingIdx === idx;
    const isRowLoading = isApiLoading || isSettling;
    const isDimmed = ytBusy && ytLoadingIdx !== idx && !(ytLoadingAction === 'play' && ytLoadingIdx >= 0);
    const cls = isRowLoading ? 'item loading' : (isDimmed ? 'item busy-dim' : 'item');
    if (ytEditMode) {
      return `
        <div class="${cls}" style="cursor:default;" title="${esc(bm.url)}">
          <div class="item-acts">
            <button class="danger" title="削除" onclick="deleteYoutubeBookmark(${idx})" ${ytBusy ? 'disabled' : ''}>✕</button>
          </div>
          <div class="item-meta">
            <div class="item-title clamp2">${esc(bm.title)}</div>
            <div class="item-sub">
              <span class="fmt">${bm.itemCount > 1 ? 'PLAYLIST' : 'YT'}</span>
              <span style="overflow:hidden;text-overflow:ellipsis;">${esc(bm.artist || 'YouTube')}</span>
              ${bm.duration ? `<span class="p-time">${esc(bm.duration)}</span>` : ''}
            </div>
          </div>
          <div class="item-acts">
            <button title="上へ移動" onclick="moveYoutubeBookmark(${idx}, ${idx - 1})" ${ytBusy || idx === 0 ? 'disabled' : ''}>↑</button>
            <button title="下へ移動" onclick="moveYoutubeBookmark(${idx}, ${idx + 1})" ${ytBusy || idx === youtubeBookmarks.length - 1 ? 'disabled' : ''}>↓</button>
          </div>
        </div>
      `;
    }
    const playLabel = (isApiLoading && ytLoadingAction === 'play') || isSettling ? '<span class="spinner"></span>' : '▶';
    return `
      <div class="${cls}" onclick="playYoutubeUrl(${idx})" title="${esc(bm.url)}">
        <div class="item-meta">
          <div class="item-title clamp2">${esc(bm.title)}</div>
          <div class="item-sub">
            <span class="fmt">${bm.itemCount > 1 ? 'PLAYLIST' : 'YT'}</span>
            <span style="overflow:hidden;text-overflow:ellipsis;">${esc(bm.artist || 'YouTube')}</span>
            ${bm.duration ? `<span class="p-time">${esc(bm.duration)}</span>` : ''}
          </div>
        </div>
        <div class="item-acts">
          <button class="primary" title="再生" onclick="event.stopPropagation(); playYoutubeUrl(${idx})" ${ytBusy ? 'disabled' : ''}>${playLabel}</button>
          <button title="キュー" onclick="event.stopPropagation(); queueYoutubeUrl(${idx})" ${ytBusy ? 'disabled' : ''}>＋</button>
        </div>
      </div>
    `;
  }).join('');
}

function renderYoutubeSearchResults(list) {
  youtubeSearchResults = Array.isArray(list) ? list : [];
  document.getElementById('ytSubResCount').textContent = String(youtubeSearchResults.length);
  const listEl = document.getElementById('ytSearchList');
  if (!listEl) return;
  if (youtubeSearchResults.length === 0) {
    listEl.innerHTML = '<div class="empty-msg">上の入力欄からキーワードを入力して検索してください</div>';
    return;
  }
  listEl.innerHTML = youtubeSearchResults.map((t, idx) => {
    const pageUrl = getSearchResultPageUrl(idx);
    return `
      <div class="item" onclick="playYoutubeSearchResult(${idx})" title="${esc(pageUrl)}">
        <div class="item-meta">
          <div class="item-title clamp2">${esc(t.title)}</div>
          <div class="item-sub">
            <span class="fmt">YT</span>
            <span style="overflow:hidden;text-overflow:ellipsis;">${esc(t.artist || 'YouTube')}</span>
            ${t.duration ? `<span class="p-time">${esc(t.duration)}</span>` : ''}
          </div>
        </div>
        <div class="item-acts">
          <button class="primary" title="再生" onclick="event.stopPropagation(); playYoutubeSearchResult(${idx})" ${ytBusy ? 'disabled' : ''}>▶</button>
          <button title="キュー" onclick="event.stopPropagation(); queueYoutubeSearchResult(${idx})" ${ytBusy ? 'disabled' : ''}>＋</button>
          <button title="保存" onclick="event.stopPropagation(); bookmarkYoutubeSearchResult(${idx})" ${ytBusy ? 'disabled' : ''}>★</button>
        </div>
      </div>
    `;
  }).join('');
}

async function loadYoutubeBookmarks() {
  try {
    const data = await api('/api/youtube/bookmarks');
    if (data && Array.isArray(data.bookmarks)) renderYoutubeBookmarks(data.bookmarks);
  } catch {}
}

async function searchYoutube() {
  if (ytBusy) return;
  const q = (document.getElementById('ytUrlInput')?.value || '').trim();
  if (!q) {
    ytUserMessageSet = true;
    setYtStatus('検索キーワードを入力してください', 'error');
    return;
  }
  ytUserMessageSet = true;
  setYtBusy(true);
  switchYtView('res');
  setYtStatus(`「${q}」を検索中...`, '');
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
      setYtStatus(`${res.autoBoot ? '自動起動を開始: ' : '再生開始: '}${title}${extra}`, 'ok');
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
      if (overrideUrl === null && input) {
        input.value = '';
        onYoutubeInputChange();
      }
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
  setYtStatus('キューに追加しています...', '');
  try {
    const res = await api('/api/youtube/queue', 'POST', { url });
    if (res.ok) {
      const title = res.firstTrack ? res.firstTrack.title : 'YouTube';
      setYtStatus(res.added > 1 ? `キューに ${res.added} 曲追加（先頭: ${title}）` : `キューに追加: ${title}`, 'ok');
      if (overrideUrl === null && input) {
        input.value = '';
        onYoutubeInputChange();
      }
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
      setYtStatus(`保存しました: ${res.bookmark.title}`, 'ok');
      showToast('★ ブックマークに保存');
      if (overrideUrl === null && urlInput) {
        urlInput.value = '';
        onYoutubeInputChange();
      }
      if (overrideTitle === null && titleInput) titleInput.value = '';
    } else {
      setYtStatus(res.error || '保存に失敗しました', 'error');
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
  await addYoutubeBookmark(t.url.slice(3), t.title || '');
}

async function deleteYoutubeBookmark(idx) {
  if (ytBusy) return;
  const bm = youtubeBookmarks[idx];
  if (!bm) return;
  if (!confirm(`「${bm.title}」をブックマークから削除しますか？`)) return;
  ytUserMessageSet = true;
  setYtBusy(true);
  try {
    const res = await api(`/api/youtube/bookmarks/${encodeURIComponent(bm.id)}`, 'DELETE');
    if (res.ok) {
      renderYoutubeBookmarks(res.bookmarks);
      setYtStatus('ブックマークを削除しました', '');
      showToast('ブックマークを削除しました');
    } else {
      setYtStatus(res.error || '削除に失敗しました', 'error');
    }
  } catch (e) {
    setYtStatus(`通信エラー: ${e.message || e}`, 'error');
  } finally {
    setYtBusy(false);
  }
}

async function moveYoutubeBookmark(from, to) {
  if (ytBusy || from === to || to < 0 || to >= youtubeBookmarks.length) return;
  ytUserMessageSet = true;
  setYtBusy(true);
  try {
    const res = await api('/api/youtube/bookmarks/move', 'POST', { from, to });
    if (res.ok) {
      renderYoutubeBookmarks(res.bookmarks);
    } else {
      setYtStatus(res.error || '並び替えに失敗しました', 'error');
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

/* ---- Auto-boot / Banners / Power OFF ---- */
function getAutoBootAction() {
  const sel = document.getElementById('autoBootMode');
  const connected = currentStatus && currentStatus.connectedClients && currentStatus.connectedClients.length > 0;
  if (!sel || connected || sel.value === 'off') return null;
  return sel.value;
}

function saveAutoBootPref() {
  const sel = document.getElementById('autoBootMode');
  if (sel) localStorage.setItem('netjuke_auto_boot_mode', sel.value);
}

async function saveAirplayAutoBootPref() {
  const sel = document.getElementById('airplayAutoBootMode');
  if (!sel) return;
  const mode = sel.value;
  statusSeq += 1;
  const res = await api('/api/remo/config', 'POST', { netjuke: { airplayAutoBoot: mode } });
  if (res && res.ok) {
    showToast('AirPlay 接続時の自動起動設定を保存しました');
  } else {
    showNoticeBanner(`設定保存に失敗: ${(res && res.error) || '不明なエラー'}`, 'error');
  }
  pollStatus();
}

async function saveAirplayAutoOffPref() {
  const sel = document.getElementById('airplayAutoOffDelay');
  if (!sel) return;
  const sec = Number(sel.value) || 0;
  statusSeq += 1;
  const res = await api('/api/remo/config', 'POST', { netjuke: { airplayAutoOffDelaySec: sec } });
  if (res && res.ok) {
    showToast(sec > 0 ? `AirPlay 切断 ${sec}秒後に電源OFF` : 'AirPlay 切断時の自動電源OFFを無効化しました');
  } else {
    showNoticeBanner(`設定保存に失敗: ${(res && res.error) || '不明なエラー'}`, 'error');
  }
  pollStatus();
}

function initAutoBootPref() {
  const sel = document.getElementById('autoBootMode');
  const saved = localStorage.getItem('netjuke_auto_boot_mode');
  if (sel && (saved === 'off' || saved === 'dlna_only' || saved === 'power_and_dlna')) {
    sel.value = saved;
  }
}

const DISMISSED_AUTO_STORAGE_KEY = 'netjuke_dismissed_auto_key';
let dismissedAutoKey = (() => {
  try {
    return localStorage.getItem(DISMISSED_AUTO_STORAGE_KEY);
  } catch {
    return null;
  }
})();
function dismissAutoBanner() {
  if (currentStatus && currentStatus.automation) {
    const a = currentStatus.automation;
    dismissedAutoKey = `${a.state}:${a.finishedAt || ''}`;
    try {
      localStorage.setItem(DISMISSED_AUTO_STORAGE_KEY, dismissedAutoKey);
    } catch {}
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
  if (!res.ok && res.error) updateAutoBanner({ state: 'failed', message: res.error });
  pollStatus();
}

async function cancelAutomation() {
  await api('/api/automation/cancel', 'POST');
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
  if (durationMs > 0) noticeBannerTimer = setTimeout(dismissNoticeBanner, durationMs);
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
    if (res && res.ok) showNoticeBanner('NAS-D55HD へ電源OFF信号を送信しました', 'success');
    else showNoticeBanner(`電源OFF送信に失敗: ${(res && res.error) || '不明なエラー'}`, 'error');
  } catch (e) {
    showNoticeBanner(`電源OFF送信に失敗: ${e.message}`, 'error');
  } finally {
    if (btn) btn.disabled = false;
    pollStatus();
  }
}

/* ---- Nature Remo Modal ---- */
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

function applySuggestedIp() {
  if (suggestedNetjukeIp) document.getElementById('netjukeIp').value = suggestedNetjukeIp;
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
  document.getElementById('remoKeyGrid').innerHTML = REMO_KEY_LABELS.map(item => {
    const isRequired = item.key === 'up' ? searchDir !== 'down' : item.required;
    const label = item.key === 'up' ? (isRequired ? '上キー (up)' : '上キー (up・任意)') : item.label;
    const isOk = isCloud ? Boolean(cloudIds[item.key]) : learned.has(item.key);
    const statusLabel = isOk ? (isCloud ? 'ID設定済' : '学習済') : (isRequired ? '未設定(必須)' : '未設定');
    return `
      <div class="key-row">
        <span class="key-name">${esc(label)}</span>
        <span class="key-badge ${isOk ? 'ok' : ''}">${statusLabel}</span>
        ${isCloud ? '' : `<button class="btn sm" onclick="learnRemoKey('${item.key}')">信号を取込</button>`}
        <button class="btn sm" onclick="testRemoKey('${item.key}')" ${isOk ? '' : 'disabled'}>テスト送信</button>
      </div>
    `;
  }).join('');
}

function onRemoModeChange() {
  renderRemoKeyGrid(lastRemoConfig, document.getElementById('remoMode').value);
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
  const openSeq = cfg.sequences && Array.isArray(cfg.sequences.openDlnaMenu) && cfg.sequences.openDlnaMenu.length > 0
    ? cfg.sequences.openDlnaMenu
    : [{ key: 'home_network', delayMs: 2500 }];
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
    msg.innerHTML = `${esc(res.error)} <button class="btn sm" style="margin-left:6px;" onclick="learnRemoKey('${esc(key)}', true)">このまま強制上書き</button>`;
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

/* ---- Init ---- */
initAutoBootPref();
initTab();
renderYoutubeSearchResults([]);
const shortcutEpEl = document.getElementById('ytShortcutEndpoint');
if (shortcutEpEl) shortcutEpEl.textContent = `${location.origin}/api/youtube/play`;
loadYoutubeBookmarks();
pollStatus();
setInterval(pollStatus, 1500);
