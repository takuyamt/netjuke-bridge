const http = require('http');
const dgram = require('dgram');
const os = require('os');
const fs = require('fs');
const path = require('path');
const { spawn } = require('child_process');
const { EventEmitter } = require('events');
const ffmpegPath = require('ffmpeg-static');
const { RemoClient } = require('./lib/remo-client');
const { AutomationRunner } = require('./lib/automation');

// ---- Configuration ----
const HTTP_PORT = 49200;
const UDN = 'uuid:a1b2c3d4-5555-4444-8888-001122334466';
const FRIENDLY_NAME = 'Netjuke-Bridge';
const NASNES = [
  { ip: '192.168.11.4', name: 'nasne-1 (.4)' },
  { ip: '192.168.11.5', name: 'nasne-2 (.5)' },
];

function resolveSampleRate() {
  const raw = parseInt(process.env.SAMPLE_RATE || '44100', 10);
  if (raw === 44100 || raw === 48000) return raw;
  console.warn(`[Audio] Unsupported SAMPLE_RATE=${raw}, falling back to 44100`);
  return 44100;
}

function resolveDlnaStreamMode() {
  const raw = String(process.env.DLNA_STREAM_MODE || 'default').trim().toLowerCase();
  if (raw === 'default' || raw === 'live_flags' || raw === 'chunked') return raw;
  console.warn(`[Audio] Unsupported DLNA_STREAM_MODE=${raw}, falling back to default`);
  return 'default';
}

const SAMPLE_RATE = resolveSampleRate();
const DLNA_STREAM_MODE = resolveDlnaStreamMode();
const CHANNELS = 2;
const BYTES_PER_SAMPLE = 2;
const FRAME_BYTES = CHANNELS * BYTES_PER_SAMPLE; // 4 bytes per stereo s16be frame
const BYTE_RATE = SAMPLE_RATE * FRAME_BYTES; // 176400 B/s (44.1kHz) or 192000 B/s (48kHz)

function resolveTickMs() {
  const raw = parseInt(process.env.TICK_MS || '20', 10);
  if (Number.isInteger(raw) && raw >= 10 && raw <= 200) {
    const bytes = (BYTE_RATE * raw) / 1000;
    if (Number.isInteger(bytes) && bytes % FRAME_BYTES === 0) {
      return raw;
    }
    console.warn(`[Audio] Invalid TICK_MS=${raw} (chunk ${bytes}B not 4B-aligned), falling back to 20ms`);
  }
  return 20;
}

function resolvePrefillMs() {
  const raw = parseInt(process.env.PREFILL_MS || '150', 10);
  if (Number.isInteger(raw) && raw >= 0 && raw <= 1000) return raw;
  return 150;
}

function formatDurationMs(totalSec) {
  const h = Math.floor(totalSec / 3600);
  const m = Math.floor((totalSec % 3600) / 60);
  const s = Math.floor(totalSec % 60);
  return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}.000`;
}

const TICK_MS = resolveTickMs();
const CHUNK_BYTES = (BYTE_RATE * TICK_MS) / 1000;
const PREFILL_MS = resolvePrefillMs();
const PREFILL_BYTES = Math.floor(((BYTE_RATE * PREFILL_MS) / 1000) / FRAME_BYTES) * FRAME_BYTES;
const LIVE_CONTENT_LENGTH = 2147480000; // ~2GB continuous LPCM
const LIVE_DURATION_STR = formatDurationMs(LIVE_CONTENT_LENGTH / BYTE_RATE);
const AUDIO_MIME = `audio/L16;rate=${SAMPLE_RATE};channels=${CHANNELS}`;
const DLNA_CONTENT_FEATURES =
  DLNA_STREAM_MODE === 'default'
    ? 'DLNA.ORG_PN=LPCM;DLNA.ORG_OP=01;DLNA.ORG_CI=0'
    : 'DLNA.ORG_PN=LPCM;DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000';
const DLNA_PROTOCOL_INFO = `http-get:*:${AUDIO_MIME}:${DLNA_CONTENT_FEATURES}`;

function detectLocalIp() {
  const ifaces = os.networkInterfaces();
  for (const name of Object.keys(ifaces)) {
    for (const info of ifaces[name]) {
      if (info.family === 'IPv4' && !info.internal && info.address.startsWith('192.168.11.')) {
        return info.address;
      }
    }
  }
  return '192.168.11.53';
}

const LOCAL_IP = detectLocalIp();
const LOCATION = `http://${LOCAL_IP}:${HTTP_PORT}/description.xml`;

// ---- XML Helpers ----
function xmlEscape(str) {
  return String(str || '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

function xmlUnescape(str) {
  return String(str || '')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&apos;/g, "'")
    .replace(/&amp;/g, '&');
}

// ---- nasne Catalog Indexer ----
const catalog = {};
for (const n of NASNES) {
  catalog[n.ip] = {
    ip: n.ip,
    name: n.name,
    tracks: [],
    totalMatches: 0,
    indexing: false,
    error: null,
  };
}

function soapBrowseNasne(ip, objectId, startIndex, count) {
  return new Promise((resolve, reject) => {
    const soap =
      `<?xml version="1.0" encoding="utf-8"?>` +
      `<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">` +
      `<s:Body><u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1">` +
      `<ObjectID>${xmlEscape(objectId)}</ObjectID>` +
      `<BrowseFlag>BrowseDirectChildren</BrowseFlag>` +
      `<Filter>*</Filter>` +
      `<StartingIndex>${startIndex}</StartingIndex>` +
      `<RequestedCount>${count}</RequestedCount>` +
      `<SortCriteria></SortCriteria>` +
      `</u:Browse></s:Body></s:Envelope>`;

    const bodyBuf = Buffer.from(soap, 'utf8');
    const req = http.request(
      {
        hostname: ip,
        port: 58888,
        path: '/MediaServer_ContentDirectory/control',
        method: 'POST',
        headers: {
          'Content-Type': 'text/xml; charset="utf-8"',
          SOAPACTION: '"urn:schemas-upnp-org:service:ContentDirectory:1#Browse"',
          'Content-Length': bodyBuf.length,
        },
        timeout: 10000,
      },
      (res) => {
        const chunks = [];
        res.on('data', (c) => chunks.push(c));
        res.on('end', () => {
          const text = Buffer.concat(chunks).toString('utf8');
          const resMatch = text.match(/<Result[^>]*>([\s\S]*?)<\/Result>/i);
          const totMatch = text.match(/<TotalMatches[^>]*>(\d+)<\/TotalMatches>/i);
          const retMatch = text.match(/<NumberReturned[^>]*>(\d+)<\/NumberReturned>/i);
          if (!resMatch) return reject(new Error('No Result in SOAP response'));
          const didl = xmlUnescape(resMatch[1]);
          const total = totMatch ? parseInt(totMatch[1], 10) : 0;
          const returned = retMatch ? parseInt(retMatch[1], 10) : 0;
          resolve({ didl, total, returned });
        });
      }
    );
    req.on('error', reject);
    req.on('timeout', () => {
      req.destroy();
      reject(new Error('Timeout'));
    });
    req.write(bodyBuf);
    req.end();
  });
}

function parseDidlItems(didl, nasneIp) {
  const items = [];
  const itemRe = /<item\b([^>]*)>([\s\S]*?)<\/item>/gi;
  let m;
  while ((m = itemRe.exec(didl)) !== null) {
    const attrs = m[1];
    const inner = m[2];
    const idM = attrs.match(/\bid="([^"]+)"/i);
    const titleM = inner.match(/<dc:title(?:\s[^>]*)?>([\s\S]*?)<\/dc:title>/i);
    const artistM = inner.match(/<upnp:artist(?:\s[^>]*)?>([\s\S]*?)<\/upnp:artist>/i);
    const albumM = inner.match(/<upnp:album(?:\s[^>]*)?>([\s\S]*?)<\/upnp:album>/i);
    const resM = inner.match(/<res(?:\s([^>]*))?>([\s\S]*?)<\/res>/i);
    if (!resM) continue;
    const resAttrs = resM[1] || '';
    const url = xmlUnescape(resM[2].trim());
    const durM = resAttrs.match(/\bduration="([^"]+)"/i);
    const protoM = resAttrs.match(/\bprotocolInfo="([^"]+)"/i);
    let format = 'AUDIO';
    if (protoM) {
      const p = protoM[1].toLowerCase();
      if (p.includes('mpeg')) format = 'MP3';
      else if (p.includes('flac')) format = 'FLAC';
      else if (p.includes('mp4') || p.includes('aac')) format = 'AAC';
      else if (p.includes('wav') || p.includes('l16')) format = 'PCM';
    }
    items.push({
      id: `${nasneIp}:${idM ? idM[1] : items.length}`,
      nasneIp,
      title: titleM ? xmlUnescape(titleM[1].trim()) : 'Unknown',
      artist: artistM ? xmlUnescape(artistM[1].trim()) : '',
      album: albumM ? xmlUnescape(albumM[1].trim()) : '',
      duration: durM ? durM[1] : '',
      format,
      url,
    });
  }
  return items;
}

async function indexNasne(ip) {
  const entry = catalog[ip];
  if (!entry || entry.indexing) return;
  entry.indexing = true;
  entry.error = null;
  entry.tracks = [];
  entry.totalMatches = 0;

  const pageSize = 200;
  let start = 0;
  try {
    while (true) {
      const { didl, total, returned } = await soapBrowseNasne(ip, '0/music/all', start, pageSize);
      entry.totalMatches = total;
      const parsed = parseDidlItems(didl, ip);
      entry.tracks.push(...parsed);
      start += returned;
      if (returned === 0 || start >= total) break;
    }
    console.log(`[nasne ${ip}] Indexed ${entry.tracks.length} tracks.`);
  } catch (err) {
    entry.error = err.message;
    console.error(`[nasne ${ip}] Index error:`, err.message);
  } finally {
    entry.indexing = false;
  }
}

async function indexAllNasnes() {
  for (const n of NASNES) {
    indexNasne(n.ip);
  }
}

// ---- Audio Streaming Engine (ffmpeg -> paced LPCM -> DLNA clients) ----
const liveClients = new Set();
let lastStreamClientIp = '';
const dlnaEvents = new EventEmitter();
const remoClient = new RemoClient(path.join(__dirname, 'remo-config.json'));

function startPlaybackFromOptions(opts) {
  if (!opts) return;
  if (opts.trackId) {
    const found = getAllTracks().find((t) => t.id === opts.trackId);
    if (!found) return;
    if (Array.isArray(opts.queueIds)) {
      const map = new Map(getAllTracks().map((t) => [t.id, t]));
      player.queue = opts.queueIds.map((id) => map.get(id)).filter(Boolean);
    }
    playTrack(found, true);
    return;
  }
  if (opts.shuffle) {
    player.shuffle = true;
    const pool = getAllTracks(opts.nasne && opts.nasne !== 'all' ? opts.nasne : null);
    if (pool.length > 0) {
      const rand = pool[Math.floor(Math.random() * pool.length)];
      playTrack(rand, true);
    }
  }
}

const automation = new AutomationRunner({
  remoClient,
  dlnaEvents,
  isConnected: () => liveClients.size > 0,
  onStartPlayback: startPlaybackFromOptions,
});
const SILENCE_CHUNK = Buffer.alloc(CHUNK_BYTES, 0);

const player = {
  state: 'stopped', // 'playing' | 'paused' | 'stopped'
  currentTrack: null,
  queue: [],
  history: [],
  volume: 0.85,
  shuffle: false,
  elapsedBytes: 0,
  ffmpegProc: null,
  ffmpegEnded: false,
  pcmChunks: [],
  pcmBufferedBytes: 0,
  pcmPaused: false,
  playRequestedAt: 0,
  firstPcmLogged: false,
  firstWriteLogged: false,
  pauseRequestedAt: 0,
};

const MAX_PCM_BUFFER = BYTE_RATE * 2; // 2 seconds max buffer
const LOW_PCM_BUFFER = BYTE_RATE * 0.5;

function stopFfmpeg() {
  if (player.ffmpegProc) {
    try {
      player.ffmpegProc.kill('SIGKILL');
    } catch {}
    player.ffmpegProc = null;
  }
  player.pcmChunks = [];
  player.pcmBufferedBytes = 0;
  player.pcmPaused = false;
  player.ffmpegEnded = false;
}

function buildFfmpegArgs(url, lowLatency) {
  const prefix = lowLatency
    ? [
        '-loglevel', 'error',
        '-probesize', '262144',
        '-analyzeduration', '500000',
        '-fflags', '+nobuffer',
        '-flags', 'low_delay',
        '-threads', '1',
      ]
    : ['-loglevel', 'error'];
  return [
    ...prefix,
    '-i', url,
    '-vn',
    '-f', 's16be',
    '-ar', String(SAMPLE_RATE),
    '-ac', String(CHANNELS),
    'pipe:1',
  ];
}

function spawnFfmpegForTrack(track, lowLatency) {
  const proc = spawn(ffmpegPath, buildFfmpegArgs(track.url, lowLatency), {
    stdio: ['ignore', 'pipe', 'pipe'],
  });

  player.ffmpegProc = proc;
  let emittedBytes = 0;

  proc.stdout.on('data', (chunk) => {
    if (player.ffmpegProc !== proc) return;
    if (!player.firstPcmLogged && player.playRequestedAt > 0) {
      player.firstPcmLogged = true;
      console.log(`[Perf] ffmpeg first PCM: +${Date.now() - player.playRequestedAt}ms (${chunk.length}B, lowLatency=${lowLatency})`);
    }
    emittedBytes += chunk.length;
    player.pcmChunks.push(chunk);
    player.pcmBufferedBytes += chunk.length;
    if (player.pcmBufferedBytes >= MAX_PCM_BUFFER && !player.pcmPaused) {
      player.pcmPaused = true;
      proc.stdout.pause();
    }
  });

  proc.stderr.on('data', (d) => {
    const msg = d.toString().trim();
    if (msg) console.error(`[ffmpeg] ${msg}`);
  });

  proc.on('close', (code) => {
    if (player.ffmpegProc !== proc) return;
    if (lowLatency && emittedBytes === 0 && player.currentTrack === track && player.state !== 'stopped') {
      console.warn(`[ffmpeg] Low-latency probe returned 0 bytes (exit ${code}), retrying with default options...`);
      spawnFfmpegForTrack(track, false);
      return;
    }
    player.ffmpegEnded = true;
    player.ffmpegProc = null;
  });
}

function playTrack(track, pushHistory = true) {
  if (!track || !track.url) return;
  if (pushHistory && player.currentTrack) {
    player.history.push(player.currentTrack);
    if (player.history.length > 50) player.history.shift();
  }
  stopFfmpeg();
  player.currentTrack = track;
  player.state = 'playing';
  player.elapsedBytes = 0;
  player.ffmpegEnded = false;
  player.playRequestedAt = Date.now();
  player.firstPcmLogged = false;
  player.firstWriteLogged = false;
  player.pauseRequestedAt = 0;

  console.log(`[Player] Playing: ${track.title} / ${track.artist} (${track.format}) -> ${track.url}`);
  spawnFfmpegForTrack(track, true);
}

function playNext() {
  if (player.queue.length > 0) {
    const next = player.queue.shift();
    playTrack(next, true);
    return;
  }
  if (player.shuffle) {
    const all = getAllTracks();
    if (all.length > 0) {
      const rand = all[Math.floor(Math.random() * all.length)];
      playTrack(rand, true);
      return;
    }
  }
  stopFfmpeg();
  player.state = 'stopped';
  player.currentTrack = null;
  player.elapsedBytes = 0;
}

function playPrev() {
  if (player.history.length > 0) {
    const prev = player.history.pop();
    if (player.currentTrack) player.queue.unshift(player.currentTrack);
    playTrack(prev, false);
  }
}

function getAllTracks(nasneIp) {
  if (nasneIp && catalog[nasneIp]) return catalog[nasneIp].tracks;
  let all = [];
  for (const n of NASNES) {
    all = all.concat(catalog[n.ip].tracks);
  }
  return all;
}

function readPcmBytes(need) {
  const out = Buffer.alloc(need, 0);
  let filled = 0;
  while (filled < need && player.pcmChunks.length > 0) {
    const head = player.pcmChunks[0];
    const take = Math.min(need - filled, head.length);
    head.copy(out, filled, 0, take);
    filled += take;
    player.pcmBufferedBytes -= take;
    if (take === head.length) {
      player.pcmChunks.shift();
    } else {
      player.pcmChunks[0] = head.subarray(take);
    }
  }
  if (player.pcmPaused && player.pcmBufferedBytes < LOW_PCM_BUFFER && player.ffmpegProc) {
    player.pcmPaused = false;
    player.ffmpegProc.stdout.resume();
  }
  return { buf: out, filled };
}

function applyVolumeS16BE(buf, vol) {
  if (vol >= 0.999) return buf;
  if (vol <= 0.001) return SILENCE_CHUNK;
  const out = Buffer.allocUnsafe(buf.length);
  for (let i = 0; i < buf.length; i += 2) {
    const s = buf.readInt16BE(i);
    const scaled = Math.max(-32768, Math.min(32767, Math.round(s * vol)));
    out.writeInt16BE(scaled, i);
  }
  return out;
}

// Max unsent bytes per client before writes are skipped (~0.2s of audio, independent of TICK_MS)
const MAX_CLIENT_WRITABLE = Math.ceil((BYTE_RATE * 0.2) / CHUNK_BYTES) * CHUNK_BYTES;
let lastBackpressureLogAt = 0;

// Drift-corrected 50ms audio pacer
let nextTickAt = Date.now() + TICK_MS;
function audioTick() {
  const now = Date.now();
  let outChunk = SILENCE_CHUNK;

  let wroteAudio = false;
  if (player.state === 'playing') {
    if (player.pcmBufferedBytes >= CHUNK_BYTES) {
      const { buf } = readPcmBytes(CHUNK_BYTES);
      outChunk = applyVolumeS16BE(buf, player.volume);
      player.elapsedBytes += CHUNK_BYTES;
      wroteAudio = true;
    } else if (player.ffmpegEnded) {
      if (player.pcmBufferedBytes > 0) {
        const { buf } = readPcmBytes(CHUNK_BYTES);
        outChunk = applyVolumeS16BE(buf, player.volume);
        player.elapsedBytes += CHUNK_BYTES;
        wroteAudio = true;
      } else {
        playNext();
      }
    }
  }

  if (wroteAudio && !player.firstWriteLogged && player.playRequestedAt > 0 && liveClients.size > 0) {
    player.firstWriteLogged = true;
    console.log(`[Perf] first PCM written to DLNA client: +${Date.now() - player.playRequestedAt}ms`);
  }
  if (player.state === 'paused' && player.pauseRequestedAt > 0 && liveClients.size > 0) {
    console.log(`[Perf] pause -> silence written to DLNA client: +${Date.now() - player.pauseRequestedAt}ms`);
    player.pauseRequestedAt = 0;
  }

  for (const client of liveClients) {
    if (client.res.writableEnded || client.res.destroyed) {
      liveClients.delete(client);
      continue;
    }
    let toSend = outChunk;
    if (DLNA_STREAM_MODE !== 'chunked') {
      const remaining = LIVE_CONTENT_LENGTH - client.bytesSent;
      if (remaining <= 0) {
        client.res.end();
        liveClients.delete(client);
        continue;
      }
      if (remaining < outChunk.length) toSend = outChunk.subarray(0, remaining);
    }
    // Backpressure: skip writes while the client's unsent buffer is over the limit
    if (client.res.writableLength > MAX_CLIENT_WRITABLE) {
      client.skippedTicks = (client.skippedTicks || 0) + 1;
      if (now - lastBackpressureLogAt > 5000) {
        lastBackpressureLogAt = now;
        console.warn(`[Backpressure] skipping write to ${client.ip} (writableLength=${client.res.writableLength}B, skipped=${client.skippedTicks})`);
      }
      continue;
    }
    client.res.write(toSend);
    client.bytesSent += toSend.length;
  }

  nextTickAt += TICK_MS;
  const delay = Math.max(1, nextTickAt - Date.now());
  if (now - nextTickAt > 500) {
    nextTickAt = now + TICK_MS;
  }
  setTimeout(audioTick, delay);
}
setTimeout(audioTick, TICK_MS);

// ---- DLNA XML Definitions ----
const DEVICE_DESC_XML = `<?xml version="1.0" encoding="utf-8"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <device>
    <deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType>
    <friendlyName>${FRIENDLY_NAME}</friendlyName>
    <manufacturer>Antigravity</manufacturer>
    <modelDescription>DLNA LPCM Audio Bridge for Sony NETJUKE</modelDescription>
    <modelName>Netjuke-Bridge</modelName>
    <UDN>${UDN}</UDN>
    <dlna:X_DLNADOC xmlns:dlna="urn:schemas-dlna-org:device-1-0">DMS-1.00</dlna:X_DLNADOC>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType>
        <serviceId>urn:upnp-org:serviceId:ContentDirectory</serviceId>
        <SCPDURL>/ContentDirectory.xml</SCPDURL>
        <controlURL>/upnp/control/ContentDirectory</controlURL>
        <eventSubURL>/upnp/event/ContentDirectory</eventSubURL>
      </service>
      <service>
        <serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType>
        <serviceId>urn:upnp-org:serviceId:ConnectionManager</serviceId>
        <SCPDURL>/ConnectionManager.xml</SCPDURL>
        <controlURL>/upnp/control/ConnectionManager</controlURL>
        <eventSubURL>/upnp/event/ConnectionManager</eventSubURL>
      </service>
    </serviceList>
  </device>
</root>`;

const CDS_SCPD_XML = `<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <actionList>
    <action>
      <name>Browse</name>
      <argumentList>
        <argument><name>ObjectID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_ObjectID</relatedStateVariable></argument>
        <argument><name>BrowseFlag</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_BrowseFlag</relatedStateVariable></argument>
        <argument><name>Filter</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Filter</relatedStateVariable></argument>
        <argument><name>StartingIndex</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Index</relatedStateVariable></argument>
        <argument><name>RequestedCount</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Count</relatedStateVariable></argument>
        <argument><name>SortCriteria</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_SortCriteria</relatedStateVariable></argument>
        <argument><name>Result</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Result</relatedStateVariable></argument>
        <argument><name>NumberReturned</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Count</relatedStateVariable></argument>
        <argument><name>TotalMatches</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Count</relatedStateVariable></argument>
        <argument><name>UpdateID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_UpdateID</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action><name>GetSearchCapabilities</name><argumentList><argument><name>SearchCaps</name><direction>out</direction><relatedStateVariable>SearchCapabilities</relatedStateVariable></argument></argumentList></action>
    <action><name>GetSortCapabilities</name><argumentList><argument><name>SortCaps</name><direction>out</direction><relatedStateVariable>SortCapabilities</relatedStateVariable></argument></argumentList></action>
    <action><name>GetSystemUpdateID</name><argumentList><argument><name>Id</name><direction>out</direction><relatedStateVariable>SystemUpdateID</relatedStateVariable></argument></argumentList></action>
  </actionList>
  <serviceStateTable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_ObjectID</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_Result</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_BrowseFlag</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_Filter</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_SortCriteria</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_Index</name><dataType>ui4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_Count</name><dataType>ui4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_UpdateID</name><dataType>ui4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>SearchCapabilities</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>SortCapabilities</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="yes"><name>SystemUpdateID</name><dataType>ui4</dataType></stateVariable>
  </serviceStateTable>
</scpd>`;

const CM_SCPD_XML = `<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <actionList>
    <action>
      <name>GetProtocolInfo</name>
      <argumentList>
        <argument><name>Source</name><direction>out</direction><relatedStateVariable>SourceProtocolInfo</relatedStateVariable></argument>
        <argument><name>Sink</name><direction>out</direction><relatedStateVariable>SinkProtocolInfo</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetCurrentConnectionIDs</name>
      <argumentList>
        <argument><name>ConnectionIDs</name><direction>out</direction><relatedStateVariable>CurrentConnectionIDs</relatedStateVariable></argument>
      </argumentList>
    </action>
  </actionList>
  <serviceStateTable>
    <stateVariable sendEvents="yes"><name>SourceProtocolInfo</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="yes"><name>SinkProtocolInfo</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="yes"><name>CurrentConnectionIDs</name><dataType>string</dataType></stateVariable>
  </serviceStateTable>
</scpd>`;

function buildDidl(objectId, browseFlag) {
  const header = `<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/">`;
  const footer = `</DIDL-Lite>`;

  if (browseFlag === 'BrowseMetadata') {
    if (objectId === '0') {
      return { didl: `${header}<container id="0" parentID="-1" restricted="1" childCount="1"><dc:title>Root</dc:title><upnp:class>object.container</upnp:class></container>${footer}`, count: 1, total: 1 };
    }
    if (objectId === 'Live') {
      return { didl: `${header}<container id="Live" parentID="0" restricted="1" childCount="1"><dc:title>PC Control</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>${footer}`, count: 1, total: 1 };
    }
  }

  if (objectId === '0') {
    const items = `<container id="Live" parentID="0" restricted="1" childCount="1"><dc:title>PC Control</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>`;
    return { didl: header + items + footer, count: 1, total: 1 };
  }

  if (objectId === 'Live') {
    const url = `http://${LOCAL_IP}:${HTTP_PORT}/stream/live.pcm`;
    const sizeAttrs =
      DLNA_STREAM_MODE === 'chunked'
        ? ''
        : ` size="${LIVE_CONTENT_LENGTH}" duration="${LIVE_DURATION_STR}"`;
    const item =
      `<item id="live-stream" parentID="Live" restricted="1">` +
      `<dc:title>Netjuke Live Stream</dc:title>` +
      `<upnp:artist>PC Web Control</upnp:artist>` +
      `<upnp:album>Netjuke-Bridge</upnp:album>` +
      `<upnp:class>object.item.audioItem.musicTrack</upnp:class>` +
      `<res protocolInfo="${DLNA_PROTOCOL_INFO}"${sizeAttrs} sampleFrequency="${SAMPLE_RATE}" nrAudioChannels="${CHANNELS}" bitsPerSample="16">${url}</res>` +
      `</item>`;
    return { didl: header + item + footer, count: 1, total: 1 };
  }

  return { didl: header + footer, count: 0, total: 0 };
}

function soapEnvelope(service, action, innerXml) {
  return `<?xml version="1.0" encoding="utf-8"?>` +
    `<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">` +
    `<s:Body><u:${action}Response xmlns:u="${service}">${innerXml}</u:${action}Response></s:Body>` +
    `</s:Envelope>`;
}

function readJsonBody(req) {
  return new Promise((resolve, reject) => {
    let body = '';
    req.on('data', (c) => (body += c));
    req.on('end', () => {
      try {
        resolve(body ? JSON.parse(body) : {});
      } catch (e) {
        reject(e);
      }
    });
  });
}

function sendJson(res, status, obj) {
  const data = Buffer.from(JSON.stringify(obj), 'utf8');
  res.writeHead(status, {
    'Content-Type': 'application/json; charset=utf-8',
    'Content-Length': data.length,
  });
  res.end(data);
}

// ---- HTTP Server (DLNA + Web UI + REST API) ----
const indexHtmlPath = path.join(__dirname, 'public', 'index.html');

const server = http.createServer(async (req, res) => {
  const parsedUrl = new URL(req.url, `http://${req.headers.host || LOCAL_IP}`);
  const pathname = parsedUrl.pathname;

  // Web UI
  if (pathname === '/' && req.method === 'GET') {
    try {
      const html = fs.readFileSync(indexHtmlPath);
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      return res.end(html);
    } catch {
      res.writeHead(500);
      return res.end('UI not found');
    }
  }

  // REST API
  if (pathname === '/api/status' && req.method === 'GET') {
    return sendJson(res, 200, {
      localIp: LOCAL_IP,
      port: HTTP_PORT,
      friendlyName: FRIENDLY_NAME,
      streamMode: DLNA_STREAM_MODE,
      sampleRate: SAMPLE_RATE,
      connectedClients: Array.from(liveClients).map((c) => ({ ip: c.ip, bytesSent: c.bytesSent })),
      state: player.state,
      currentTrack: player.currentTrack,
      elapsedSec: Math.floor(player.elapsedBytes / BYTE_RATE),
      volume: Math.round(player.volume * 100),
      shuffle: player.shuffle,
      queue: player.queue.slice(0, 50),
      queueCount: player.queue.length,
      automation: automation.getStatus(),
      remoReady: remoClient.isReady(false),
      remoConfigured: remoClient.isConfigured(),
      lastStreamClientIp,
      nasnes: NASNES.map((n) => ({
        ip: n.ip,
        name: n.name,
        indexed: catalog[n.ip].tracks.length,
        total: catalog[n.ip].totalMatches,
        indexing: catalog[n.ip].indexing,
        error: catalog[n.ip].error,
      })),
    });
  }

  if (pathname === '/api/artists' && req.method === 'GET') {
    const nasneIp = parsedUrl.searchParams.get('nasne') || 'all';
    const list = nasneIp === 'all' ? getAllTracks() : getAllTracks(nasneIp);
    const map = new Map();
    for (const t of list) {
      const name = t.artist || '(不明なアーティスト)';
      let entry = map.get(name);
      if (!entry) {
        entry = { name, trackCount: 0, albums: new Set() };
        map.set(name, entry);
      }
      entry.trackCount++;
      entry.albums.add(t.album || '(不明なアルバム)');
    }
    const artists = Array.from(map.values())
      .map((e) => ({ name: e.name, trackCount: e.trackCount, albumCount: e.albums.size }))
      .sort((a, b) => a.name.localeCompare(b.name, 'ja'));
    return sendJson(res, 200, { artists });
  }

  if (pathname === '/api/albums' && req.method === 'GET') {
    const nasneIp = parsedUrl.searchParams.get('nasne') || 'all';
    const artist = parsedUrl.searchParams.get('artist') || '';
    let list = nasneIp === 'all' ? getAllTracks() : getAllTracks(nasneIp);
    if (artist) {
      list = list.filter((t) => (t.artist || '(不明なアーティスト)') === artist);
    }
    const map = new Map();
    for (const t of list) {
      const name = t.album || '(不明なアルバム)';
      let entry = map.get(name);
      if (!entry) {
        entry = { name, artist: t.artist || '(不明なアーティスト)', trackCount: 0 };
        map.set(name, entry);
      }
      entry.trackCount++;
    }
    const albums = Array.from(map.values()).sort((a, b) => a.name.localeCompare(b.name, 'ja'));
    return sendJson(res, 200, { albums });
  }

  if (pathname === '/api/tracks' && req.method === 'GET') {
    const nasneIp = parsedUrl.searchParams.get('nasne') || 'all';
    const artist = parsedUrl.searchParams.get('artist') || '';
    const album = parsedUrl.searchParams.get('album') || '';
    const q = (parsedUrl.searchParams.get('q') || '').trim().toLowerCase();
    const offset = Math.max(0, parseInt(parsedUrl.searchParams.get('offset') || '0', 10));
    const limit = Math.min(200, Math.max(1, parseInt(parsedUrl.searchParams.get('limit') || '100', 10)));

    let list = nasneIp === 'all' ? getAllTracks() : getAllTracks(nasneIp);
    if (artist) {
      list = list.filter((t) => (t.artist || '(不明なアーティスト)') === artist);
    }
    if (album) {
      list = list.filter((t) => (t.album || '(不明なアルバム)') === album);
    }
    if (q) {
      const terms = q.split(/\s+/).filter(Boolean);
      list = list.filter((t) => {
        const hay = `${t.title} ${t.artist} ${t.album} ${t.format}`.toLowerCase();
        return terms.every((term) => hay.includes(term));
      });
    }
    return sendJson(res, 200, {
      total: list.length,
      offset,
      tracks: list.slice(offset, offset + limit),
    });
  }

  if (pathname === '/api/play' && req.method === 'POST') {
    try {
      const body = await readJsonBody(req);
      if (body.trackId) {
        const found = getAllTracks().find((t) => t.id === body.trackId);
        if (!found) return sendJson(res, 404, { error: 'Track not found' });
        if (Array.isArray(body.queueIds)) {
          const map = new Map(getAllTracks().map((t) => [t.id, t]));
          player.queue = body.queueIds.map((id) => map.get(id)).filter(Boolean);
        }
        playTrack(found, true);
        return sendJson(res, 200, { ok: true, currentTrack: found });
      }
      return sendJson(res, 400, { error: 'Missing trackId' });
    } catch (e) {
      return sendJson(res, 400, { error: e.message });
    }
  }

  if (pathname === '/api/queue/add' && req.method === 'POST') {
    try {
      const body = await readJsonBody(req);
      const found = getAllTracks().find((t) => t.id === body.trackId);
      if (!found) return sendJson(res, 404, { error: 'Track not found' });
      player.queue.push(found);
      if (player.state === 'stopped') playNext();
      return sendJson(res, 200, { ok: true, queueCount: player.queue.length });
    } catch (e) {
      return sendJson(res, 400, { error: e.message });
    }
  }

  if (pathname === '/api/queue/clear' && req.method === 'POST') {
    player.queue = [];
    return sendJson(res, 200, { ok: true });
  }

  if (pathname === '/api/control' && req.method === 'POST') {
    try {
      const body = await readJsonBody(req);
      const action = body.action;
      if (action === 'pause' && player.state === 'playing') {
        player.state = 'paused';
        player.pauseRequestedAt = Date.now();
      } else if (action === 'resume' && player.state === 'paused') {
        player.state = 'playing';
      } else if (action === 'stop') {
        stopFfmpeg();
        player.state = 'stopped';
        player.currentTrack = null;
        player.elapsedBytes = 0;
      } else if (action === 'next') {
        playNext();
      } else if (action === 'prev') {
        playPrev();
      } else if (action === 'volume' && typeof body.volume === 'number') {
        player.volume = Math.max(0, Math.min(1, body.volume / 100));
      } else if (action === 'shuffle') {
        player.shuffle = typeof body.shuffle === 'boolean' ? body.shuffle : !player.shuffle;
      } else if (action === 'shuffle_play') {
        player.shuffle = true;
        const pool = getAllTracks(body.nasne && body.nasne !== 'all' ? body.nasne : null);
        if (pool.length > 0) {
          const rand = pool[Math.floor(Math.random() * pool.length)];
          playTrack(rand, true);
        }
      }
      return sendJson(res, 200, { ok: true, state: player.state, volume: Math.round(player.volume * 100), shuffle: player.shuffle });
    } catch (e) {
      return sendJson(res, 400, { error: e.message });
    }
  }

  if (pathname === '/api/reindex' && req.method === 'POST') {
    indexAllNasnes();
    return sendJson(res, 200, { ok: true });
  }

  // Nature Remo & Automation API
  if (pathname === '/api/automation/status' && req.method === 'GET') {
    return sendJson(res, 200, {
      ...automation.getStatus(),
      connected: liveClients.size > 0,
      remo: remoClient.getPublicConfig(),
    });
  }

  if (pathname === '/api/automation/start' && req.method === 'POST') {
    try {
      const body = await readJsonBody(req);
      const result = automation.start(body || {});
      return sendJson(res, result.ok ? 200 : 400, result);
    } catch (e) {
      return sendJson(res, 400, { ok: false, error: e.message });
    }
  }

  if (pathname === '/api/automation/cancel' && req.method === 'POST') {
    return sendJson(res, 200, automation.cancel());
  }

  if (pathname === '/api/remo/config' && req.method === 'GET') {
    return sendJson(res, 200, { ...remoClient.getPublicConfig(), lastStreamClientIp });
  }

  if (pathname === '/api/remo/config' && req.method === 'POST') {
    try {
      const body = await readJsonBody(req);
      const updated = remoClient.updateConfig(body);
      return sendJson(res, 200, { ok: true, config: { ...updated, lastStreamClientIp } });
    } catch (e) {
      return sendJson(res, 400, { ok: false, error: e.message });
    }
  }

  if (pathname === '/api/remo/learn' && req.method === 'POST') {
    try {
      const body = await readJsonBody(req);
      const learned = await remoClient.learnKey(body && body.key, { force: Boolean(body && body.force) });
      return sendJson(res, 200, { ok: true, learned, config: { ...remoClient.getPublicConfig(), lastStreamClientIp } });
    } catch (e) {
      return sendJson(res, 400, { ok: false, error: e.message, duplicateOf: e.duplicateOf || null });
    }
  }

  if (pathname === '/api/remo/test' && req.method === 'POST') {
    try {
      const body = await readJsonBody(req);
      const sent = await remoClient.sendKey(body && body.key);
      return sendJson(res, 200, sent);
    } catch (e) {
      return sendJson(res, 400, { ok: false, error: e.message });
    }
  }

  // DLNA Endpoints
  if (pathname === '/description.xml') {
    const reqIp = (req.socket.remoteAddress || '').replace(/^::ffff:/, '');
    console.log(`[DLNA] GET /description.xml from ${reqIp}`);
    dlnaEvents.emit('dlna:description', { ip: reqIp });
    res.writeHead(200, { 'Content-Type': 'text/xml; charset="utf-8"' });
    return res.end(DEVICE_DESC_XML);
  }
  if (pathname === '/ContentDirectory.xml') {
    res.writeHead(200, { 'Content-Type': 'text/xml; charset="utf-8"' });
    return res.end(CDS_SCPD_XML);
  }
  if (pathname === '/ConnectionManager.xml') {
    res.writeHead(200, { 'Content-Type': 'text/xml; charset="utf-8"' });
    return res.end(CM_SCPD_XML);
  }

  if (pathname === '/upnp/control/ContentDirectory' && req.method === 'POST') {
    let body = '';
    req.on('data', (c) => (body += c));
    req.on('end', () => {
      const soapAction = req.headers.soapaction || '';
      if (soapAction.includes('Browse')) {
        const objM = body.match(/<ObjectID[^>]*>([\s\S]*?)<\/ObjectID>/i);
        const flagM = body.match(/<BrowseFlag[^>]*>([\s\S]*?)<\/BrowseFlag>/i);
        const objectId = objM ? objM[1].trim() : '0';
        const browseFlag = flagM ? flagM[1].trim() : 'BrowseDirectChildren';
        const reqIp = (req.socket.remoteAddress || '').replace(/^::ffff:/, '');
        console.log(`[DLNA] Browse from ${reqIp}: ObjectID=${objectId}, BrowseFlag=${browseFlag}`);
        dlnaEvents.emit('dlna:browse', { ip: reqIp, objectId, browseFlag });
        const { didl, count, total } = buildDidl(objectId, browseFlag);
        const resp = soapEnvelope(
          'urn:schemas-upnp-org:service:ContentDirectory:1',
          'Browse',
          `<Result>${xmlEscape(didl)}</Result><NumberReturned>${count}</NumberReturned><TotalMatches>${total}</TotalMatches><UpdateID>1</UpdateID>`
        );
        res.writeHead(200, { 'Content-Type': 'text/xml; charset="utf-8"' });
        return res.end(resp);
      }
      if (soapAction.includes('GetSystemUpdateID')) {
        res.writeHead(200, { 'Content-Type': 'text/xml; charset="utf-8"' });
        return res.end(soapEnvelope('urn:schemas-upnp-org:service:ContentDirectory:1', 'GetSystemUpdateID', `<Id>1</Id>`));
      }
      if (soapAction.includes('GetSearchCapabilities')) {
        res.writeHead(200, { 'Content-Type': 'text/xml; charset="utf-8"' });
        return res.end(soapEnvelope('urn:schemas-upnp-org:service:ContentDirectory:1', 'GetSearchCapabilities', `<SearchCaps></SearchCaps>`));
      }
      if (soapAction.includes('GetSortCapabilities')) {
        res.writeHead(200, { 'Content-Type': 'text/xml; charset="utf-8"' });
        return res.end(soapEnvelope('urn:schemas-upnp-org:service:ContentDirectory:1', 'GetSortCapabilities', `<SortCaps></SortCaps>`));
      }
      res.writeHead(500);
      res.end();
    });
    return;
  }

  if (pathname === '/upnp/control/ConnectionManager' && req.method === 'POST') {
    const soapAction = req.headers.soapaction || '';
    res.writeHead(200, { 'Content-Type': 'text/xml; charset="utf-8"' });
    if (soapAction.includes('GetProtocolInfo')) {
      return res.end(soapEnvelope('urn:schemas-upnp-org:service:ConnectionManager:1', 'GetProtocolInfo', `<Source>http-get:*:${AUDIO_MIME}:DLNA.ORG_PN=LPCM</Source><Sink></Sink>`));
    }
    return res.end(soapEnvelope('urn:schemas-upnp-org:service:ConnectionManager:1', 'GetCurrentConnectionIDs', `<ConnectionIDs>0</ConnectionIDs>`));
  }

  // Live LPCM Stream for NAS-D55HD
  if (pathname === '/stream/live.pcm') {
    const commonHeaders = {
      'Content-Type': AUDIO_MIME,
      'Accept-Ranges': DLNA_STREAM_MODE === 'default' ? 'bytes' : 'none',
      'transferMode.dlna.org': 'Streaming',
      'contentFeatures.dlna.org': DLNA_CONTENT_FEATURES,
    };
    if (DLNA_STREAM_MODE !== 'chunked') {
      commonHeaders['Content-Length'] = LIVE_CONTENT_LENGTH;
    }
    if (req.method === 'HEAD') {
      res.writeHead(200, commonHeaders);
      return res.end();
    }
    const clientIp = (req.socket.remoteAddress || '').replace(/^::ffff:/, '');
    console.log(`[DLNA Stream] Client connected: ${clientIp}`);
    if (req.socket && typeof req.socket.setNoDelay === 'function') {
      req.socket.setNoDelay(true);
    }
    res.writeHead(200, commonHeaders);

    // Pre-fill silence so NAS-D55HD starts playback immediately
    let prefillLen = 0;
    if (PREFILL_BYTES > 0) {
      const prefill = Buffer.alloc(PREFILL_BYTES, 0);
      res.write(prefill);
      prefillLen = prefill.length;
    }

    const client = { ip: clientIp, res, bytesSent: prefillLen };
    liveClients.add(client);
    if (clientIp) lastStreamClientIp = clientIp;
    dlnaEvents.emit('dlna:stream_connected', { ip: clientIp });

    req.on('close', () => {
      liveClients.delete(client);
      console.log(`[DLNA Stream] Client disconnected: ${clientIp}`);
    });
    return;
  }

  res.writeHead(404);
  res.end('Not Found');
});

server.listen(HTTP_PORT, '0.0.0.0', () => {
  console.log(`Netjuke-Bridge running at http://${LOCAL_IP}:${HTTP_PORT}/`);
  console.log(`Web UI: http://localhost:${HTTP_PORT}/`);
  console.log(`[Audio] MODE=${DLNA_STREAM_MODE}, SAMPLE_RATE=${SAMPLE_RATE}, TICK_MS=${TICK_MS}, CHUNK_BYTES=${CHUNK_BYTES}, PREFILL_MS=${PREFILL_MS} (${PREFILL_BYTES}B)`);
  indexAllNasnes();
});

// ---- SSDP Responder & Announcer ----
const SSDP_ADDR = '239.255.255.250';
const SSDP_PORT = 1900;
const NTS_TARGETS = [
  { nt: 'upnp:rootdevice', usn: `${UDN}::upnp:rootdevice` },
  { nt: UDN, usn: UDN },
  { nt: 'urn:schemas-upnp-org:device:MediaServer:1', usn: `${UDN}::urn:schemas-upnp-org:device:MediaServer:1` },
  { nt: 'urn:schemas-upnp-org:service:ContentDirectory:1', usn: `${UDN}::urn:schemas-upnp-org:service:ContentDirectory:1` },
  { nt: 'urn:schemas-upnp-org:service:ConnectionManager:1', usn: `${UDN}::urn:schemas-upnp-org:service:ConnectionManager:1` },
];

const ssdp = dgram.createSocket({ type: 'udp4', reuseAddr: true });

function sendAlive() {
  for (const t of NTS_TARGETS) {
    const msg =
      `NOTIFY * HTTP/1.1\r\n` +
      `HOST: ${SSDP_ADDR}:${SSDP_PORT}\r\n` +
      `CACHE-CONTROL: max-age=1800\r\n` +
      `LOCATION: ${LOCATION}\r\n` +
      `NT: ${t.nt}\r\n` +
      `NTS: ssdp:alive\r\n` +
      `SERVER: Windows/10 UPnP/1.0 NasneBridge/1.0\r\n` +
      `USN: ${t.usn}\r\n` +
      `X-AV-Server-Info: av=5.0; hn=""; cn="Sony Corporation"; mn="NasneBridge"; mv="1.0";\r\n\r\n`;
    const buf = Buffer.from(msg);
    ssdp.send(buf, 0, buf.length, SSDP_PORT, SSDP_ADDR);
  }
}

ssdp.on('message', (msg, rinfo) => {
  const text = msg.toString('ascii');
  if (!text.startsWith('M-SEARCH')) return;
  const stMatch = text.match(/^ST:\s*(.+)$/im);
  const st = stMatch ? stMatch[1].trim() : '';
  dlnaEvents.emit('ssdp:msearch', { ip: rinfo.address, st });
  const matching =
    st === 'ssdp:all'
      ? NTS_TARGETS
      : NTS_TARGETS.filter((t) => t.nt.toLowerCase() === st.toLowerCase());

  for (const t of matching) {
    const resp =
      `HTTP/1.1 200 OK\r\n` +
      `CACHE-CONTROL: max-age=1800\r\n` +
      `DATE: ${new Date().toUTCString()}\r\n` +
      `EXT:\r\n` +
      `LOCATION: ${LOCATION}\r\n` +
      `SERVER: Windows/10 UPnP/1.0 NasneBridge/1.0\r\n` +
      `ST: ${t.nt}\r\n` +
      `USN: ${t.usn}\r\n` +
      `X-AV-Server-Info: av=5.0; hn=""; cn="Sony Corporation"; mn="NasneBridge"; mv="1.0";\r\n\r\n`;
    const buf = Buffer.from(resp);
    ssdp.send(buf, 0, buf.length, rinfo.port, rinfo.address);
  }
});

ssdp.bind(SSDP_PORT, () => {
  try {
    ssdp.addMembership(SSDP_ADDR, LOCAL_IP);
    ssdp.setMulticastInterface(LOCAL_IP);
    sendAlive();
    setInterval(sendAlive, 15000);
  } catch (e) {
    console.error('SSDP setup error:', e.message);
  }
});
