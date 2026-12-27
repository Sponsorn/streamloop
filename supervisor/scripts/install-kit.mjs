// Helpers shared by install-session.mjs and R3's ui-session.mjs: the test releases (signed manifests, parts,
// the release host and the network faults it plays), an install made by `streamloop.exe install`, a released ZIP
// from GitHub started from its START.bat (releaseZip and startBat, for 3.2.2's ZIP), the install's named objects,
// its control process's API, the RTMP reader, file hashes, the interrupt teardown and the sweep of what a killed
// harness left. Every child is spawned hidden, except the app, which startApp() starts as Explorer does. The process
// and window censuses, the foreground gate and the registry reads serve the app's runs.
// useOut() names the results folder that note(), the console logs and requests.jsonl go to.
import * as cp from 'node:child_process';
import { mkdirSync, rmSync, readFileSync, writeFileSync, appendFileSync, readdirSync, openSync, closeSync, existsSync, statSync, copyFileSync, renameSync, createReadStream } from 'node:fs';
import { createHash } from 'node:crypto';
import { join, relative, basename, dirname } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import net from 'node:net';
import http from 'node:http';
import { FFMPEG, FFPROBE, PLAYLIST, redact, exeMode, withModes } from './lib.mjs';
import { PINNED } from '../../build/prepare-release.js';
import { BRIDGE_VERSION, buildManifest, makeTestKeyPair, partAssetName, signManifest } from '../../build/manifest.mjs';

const REPO = fileURLToPath(new URL('../..', import.meta.url));

export const spawn = (cmd, args, opts = {}) => cp.spawn(cmd, args, { windowsHide: true, ...opts });
export const run = (cmd, args, opts = {}) => new Promise((resolve) => {
  cp.execFile(cmd, args, { windowsHide: true, maxBuffer: 64 * 1024 * 1024, ...opts }, (err, stdout, stderr) => resolve({ status: err ? (err.code ?? 1) : 0, stdout, stderr }));
});
export const TAR = 'C:\\Windows\\System32\\tar.exe';
export const KEY = 'live_TESTKEY';
export const INGEST = 'rtmp://127.0.0.1:1935/live';
export const READ_URL = `${INGEST}/${KEY}`;
export const NODE_API = 'http://127.0.0.1:7654/api';
export const SUP = 'http://127.0.0.1:4417';
/** The API nodeUp() and api() talk to: NODE_API unless useApiPort() named another port. */
let apiBase = NODE_API;
export function useApiPort(port) {
  apiBase = `http://127.0.0.1:${port}/api`;
  return apiBase;
}
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
export const iso = (ms = Date.now()) => new Date(ms).toISOString();
export class Stop extends Error {}

let OUT = null;
/** Empties `dir` and sends the output from here on to it. */
export function useOut(dir) {
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  OUT = dir;
}
/** A line on the console and, once useOut() named a folder, in its session.log. */
export const note = (msg, data) => {
  const line = redact(`${iso()} ${msg}${data === undefined ? '' : ` ${JSON.stringify(data)}`}`, KEY);
  console.log(line);
  if (OUT) appendFileSync(join(OUT, 'session.log'), `${line}\n`);
};

export async function ps() {
  const r = await run('powershell', ['-NoProfile', '-Command',
    "[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-CimInstance Win32_Process | Where-Object { $_.Name -in @('node.exe','cmd.exe','streamloop.exe','streamloop-supervisor.exe','streamloop-pot.exe','ffmpeg.exe','ffprobe.exe','yt-dlp.exe','mediamtx.exe') } | Select-Object ProcessId,ParentProcessId,Name,ExecutablePath,CommandLine | ConvertTo-Json"],
    { encoding: 'utf8' });
  const v = JSON.parse(r.stdout || '[]');
  return withModes(Array.isArray(v) ? v : [v]);
}

export async function waitFor(what, fn, timeoutMs, everyMs = 1000) {
  const t0 = Date.now();
  for (;;) {
    const v = await fn();
    if (v) return { ms: Date.now() - t0, value: v };
    if (Date.now() - t0 > timeoutMs) { note(`timed out waiting for ${what}`, { timeoutMs }); return { ms: null, value: null }; }
    await sleep(everyMs);
  }
}

/** The alerts in a Discord post's description: a batch's messages, or each line of a held-back summary, without
 *  their emoji, time or the summary's count of the rest. */
export function discordMessages(description) {
  const heldBack = description.startsWith('StreamLoop could not reach Discord');
  const parts = heldBack ? description.split('\n').slice(1).filter((l) => !l.startsWith('\u2026and ')) : description.split('\n\n');
  const messages = parts.map((m) => m.replace(/^(ℹ️|⚠️|\u{1F6A8}) /u, '').replace(/^<t:\d+:T> /, '')).filter(Boolean);
  return { heldBack, messages };
}

/** PATH without the Chocolatey ffmpeg, so the install can only find its own tools. */
export const pathNoFfmpeg = () => (process.env.PATH ?? '').split(';').filter((d) => !/chocolatey\\bin|ffmpeg/i.test(d)).join(';');

// One START.bat in a hidden cmd. Its console output goes to a file; stdin is NUL, so its
// `pause` lines return at once. STREAMLOOP_FROM_APP=1 says an app started it, so a 3.2.x control process opens no
// window of its own at its first start; a START.bat started as by hand passes `{ fromApp: false }`. With
// `holdPause` its stdin is a pipe that stays open, so a `pause` waits as in a window nobody closed, until
// `child.stdin.end()`. `child.exitedAt` is when it exited.
export function startBat(root, label, extraEnv = {}, { fromApp = true, holdPause = false } = {}) {
  const log = openSync(join(OUT, `console-${label}.log`), 'a');
  const env = { ...process.env, PATH: pathNoFfmpeg(), ...extraEnv };
  if (fromApp) env.STREAMLOOP_FROM_APP ??= '1';
  else delete env.STREAMLOOP_FROM_APP;
  const child = spawn('cmd.exe', ['/d', '/s', '/c', `""${join(root, 'START.bat')}""`], {
    windowsVerbatimArguments: true, stdio: [holdPause ? 'pipe' : 'ignore', log, log], cwd: root, env,
  });
  child.exitedAt = null;
  child.on('exit', (code) => { child.exitedAt = Date.now(); closeSync(log); note(`START.bat (${label}) exited`, { code }); });
  return child;
}

export let token = '';
async function fetchToken() {
  try {
    const res = await fetch(`${apiBase}/token`, { signal: AbortSignal.timeout(2000) });
    return res.ok ? (await res.json()).token : null;
  } catch { return null; }
}
/** Waits for the API (the control process, or a 3.0 install's Node) and takes its token. */
export async function nodeUp(label, timeoutMs = 120_000) {
  const t0 = Date.now();
  const r = await waitFor(`the API (${label})`, fetchToken, timeoutMs, 500);
  if (!r.value) throw new Stop(`the API did not answer (${label})`);
  token = r.value;
  note(`API up (${label})`, { ms: Date.now() - t0 });
  return Date.now() - t0;
}
export async function api(method, path, body) {
  let status = 0;
  let text = '';
  // A restarted control process has a new token: one 403 takes the new one and tries again.
  for (let attempt = 0; attempt < 2; attempt += 1) {
    const headers = method === 'POST' ? { 'x-api-token': token, 'content-type': 'application/json' } : {};
    try {
      const res = await fetch(apiBase + path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(120_000) });
      status = res.status;
      text = await res.text();
    } catch (err) { status = 0; text = String(err); }
    if (status !== 403 || method !== 'POST' || attempt > 0) break;
    const fresh = await fetchToken();
    if (!fresh || fresh === token) break;
    token = fresh;
  }
  const recorded = path === '/stream-key' ? '[stream key, not recorded]' : body;
  // Not redacted: both harnesses grep their output folder for the key, which catches Node echoing it.
  appendFileSync(join(OUT, 'requests.jsonl'), `${JSON.stringify({ at: iso(), method, path, request: recorded ?? null, status, response: text.slice(0, 4000) })}\n`);
  let json = null;
  try { json = JSON.parse(text); } catch { /* not json */ }
  return { status, json };
}
export const nodeStatus = async () => (await api('GET', '/status')).json;
export const supStatus = async () => { try { return await (await fetch(`${SUP}/status`, { signal: AbortSignal.timeout(3000) })).json(); } catch { return null; } };

/** Waits for live; a YouTube breaker that opens stops the run (no retry loop against YouTube). */
export async function waitLive(what, timeoutMs = 240_000) {
  return waitFor(what, async () => {
    const s = await nodeStatus();
    if (s?.supervisor?.youtube?.breaker === 'open') throw new Stop(`YouTube breaker open (${what}): ${JSON.stringify(s.supervisor.youtube)}`);
    return s?.stream?.state === 'live' ? s : null;
  }, timeoutMs, 2000);
}

/** The first-run setup's calls in its order, each answer into `record`: the config, the system check and its settings,
 *  then Finish (key first), which saves `extra` with the playlist, `webhook` and the local ingest `extra` cannot replace. */
export async function wizard(record, { webhook, extra = {}, call = api } = {}) {
  const cfg = (await call('GET', '/config')).json;
  const check = await call('POST', '/setup-check/run');
  record.setupCheck = { status: check.status, encoder: check.json?.encoder ?? null, cacheMb: check.json?.cache?.recommendedMb ?? null, failedDeps: check.json?.dependencies?.filter((d) => !d.ok).map((d) => d.name) ?? null };
  const picked = { cacheBudgetMb: check.json?.cache?.recommendedMb };
  if (check.json?.encoder?.works) picked.encoder = check.json.encoder.chosen;
  const patch = Object.fromEntries(Object.entries(picked).filter(([k, v]) => v !== undefined && cfg?.supervisor?.[k] !== v));
  record.setupSave = Object.keys(patch).length ? { patch, status: (await call('POST', '/config', { supervisor: patch })).status } : 'nothing differed';
  record.keyStatus = (await call('POST', '/stream-key', { key: KEY, ingestUrl: INGEST })).status;
  record.saveStatus = (await call('POST', '/config', { ...extra, playlists: [{ id: PLAYLIST }], discord: { webhookUrl: webhook }, supervisor: { ingestUrl: INGEST } })).status;
}

// reader: one ffprobe on the RTMP output, reconnecting
export const packets = [];
export const reconnects = [];
let readerStop = false;
let probe = null;
// A reconnect still pending from a stopped reader must not start beside the next one.
let readerGen = 0;
export function runReader(gen = readerGen) {
  if (readerStop || gen !== readerGen) return;
  const seg = reconnects.length;
  reconnects.push(Date.now());
  probe = spawn(FFPROBE, ['-v', 'error', '-show_entries', 'packet=stream_index,dts_time', '-of', 'csv=p=0', READ_URL], { stdio: ['ignore', 'pipe', 'ignore'] });
  let tail = '';
  probe.stdout.on('data', (chunk) => {
    const lines = (tail + chunk).split(/\r?\n/);
    tail = lines.pop();
    const now = Date.now();
    for (const line of lines) {
      const [si, dts] = line.split(',');
      if (dts && dts !== 'N/A') packets.push({ ms: now, s: Number(si), dts: Number(dts), seg });
    }
  });
  probe.on('close', () => { if (!readerStop) sleep(1000).then(() => runReader(gen)); });
}
export function stopReader() {
  readerStop = true;
  probe?.kill();
}
/** Forgets the packets of a stopped reader, so the next runReader() starts a fresh record. */
export function resetReader() {
  readerGen += 1;
  readerStop = false;
  packets.length = 0;
  reconnects.length = 0;
}
/** What a viewer got in [fromMs, toMs]: packets, reader reconnects and the longest stretch with no packet,
 *  the window's edges included (a window with no packet is all gap), with when it began. Inside the window,
 *  `maxGapDtsS` is how far the next packet's stream moved across it: about a frame when packets came late, about
 *  the gap when they were lost. */
export function gapStats(fromMs, toMs) {
  const win = packets.filter((p) => p.ms >= fromMs && p.ms <= toMs);
  const end = Math.min(toMs, Date.now());
  let maxWallGapMs = end - fromMs;
  let atMs = fromMs;
  let after = -1;
  if (win.length) {
    maxWallGapMs = win[0].ms - fromMs;
    if (end - win.at(-1).ms > maxWallGapMs) [maxWallGapMs, atMs] = [end - win.at(-1).ms, win.at(-1).ms];
  }
  for (let i = 1; i < win.length; i += 1) {
    if (win[i].ms - win[i - 1].ms > maxWallGapMs) [maxWallGapMs, atMs, after] = [win[i].ms - win[i - 1].ms, win[i - 1].ms, i];
  }
  let maxGapDtsS = null;
  for (let j = after - 1; after > 0 && j >= 0; j -= 1) {
    if (win[j].s === win[after].s) { maxGapDtsS = Math.round((win[after].dts - win[j].dts) * 1000) / 1000; break; }
  }
  return {
    packets: win.length, readerReconnects: reconnects.filter((t) => t > fromMs && t <= toMs).length, maxWallGapMs,
    maxGapAt: new Date(atMs).toISOString(), maxGapDtsS,
  };
}
/** No reader reconnect, packets throughout and no stretch of `limitMs` or more without one. */
export const noDrop = (g, limitMs = 1000) => g != null && g.packets > 0 && g.readerReconnects === 0 && g.maxWallGapMs < limitMs;

/** Which keys of two parsed configs differ, by name only, since the values hold the key: the top level and the
 *  `supervisor` object's keys one by one, anything deeper as a whole. */
export function configDiff(a, b) {
  const flat = (c) => Object.fromEntries(Object.entries(c ?? {}).flatMap(([k, v]) => (k === 'supervisor' && v !== null && typeof v === 'object' && !Array.isArray(v)
    ? Object.entries(v).map(([s, x]) => [`supervisor.${s}`, JSON.stringify(x)])
    : [[k, JSON.stringify(v)]])));
  const fa = flat(a);
  const fb = flat(b);
  return {
    dropped: Object.keys(fa).filter((k) => !(k in fb)),
    added: Object.keys(fb).filter((k) => !(k in fa)),
    changed: Object.keys(fa).filter((k) => k in fb && fa[k] !== fb[k]),
  };
}

/** The reader's packets and reconnects from `marginMs` before `g`'s longest gap began to `marginMs` after it ended,
 *  each packet with its arrival time: whether the stream stopped or the packets came late shows there. */
export function packetsAround(g, { marginMs = 3000, list = packets, reconnectList = reconnects } = {}) {
  const at = Date.parse(g.maxGapAt);
  const from = at - marginMs;
  const to = at + g.maxWallGapMs + marginMs;
  return {
    from: iso(from), to: iso(to), gap: { at: g.maxGapAt, ms: g.maxWallGapMs, dtsS: g.maxGapDtsS },
    reconnects: reconnectList.filter((t) => t >= from && t <= to).map((t) => iso(t)),
    packets: list.filter((p) => p.ms >= from && p.ms <= to).map((p) => ({ at: iso(p.ms), s: p.s, dts: p.dts, seg: p.seg })),
  };
}

export function hashTree(dir) {
  const h = createHash('sha256');
  let files = 0;
  const walk = (d) => {
    for (const e of readdirSync(d, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
      const p = join(d, e.name);
      if (e.isDirectory()) walk(p);
      else { files += 1; h.update(relative(dir, p)); h.update(readFileSync(p)); }
    }
  };
  walk(dir);
  return { files, sha256: h.digest('hex') };
}
export const sha256File = (f) => createHash('sha256').update(readFileSync(f)).digest('hex');
/** The files under `dir` that hold `needle`. A live install renames and deletes files as it goes (yt-dlp's
 *  `.ytdl` parts), so a file gone by the time it is read is skipped and not counted. */
export function grepTree(dir, needle, { read = readFileSync } = {}) {
  const hits = [];
  let files = 0;
  const walk = (d) => {
    for (const e of readdirSync(d, { withFileTypes: true })) {
      const p = join(d, e.name);
      if (e.isDirectory()) walk(p);
      else if (e.isFile()) {
        let bytes;
        try { bytes = read(p); } catch (err) { if (err?.code === 'ENOENT') continue; throw err; }
        files += 1;
        if (bytes.includes(needle)) hits.push(relative(dir, p));
      }
    }
  };
  if (existsSync(dir)) walk(dir);
  return { files, hits };
}

export async function extract(zip, dest) {
  // Retries: the folder has stayed locked (EPERM) for some seconds after the last run's processes exited.
  rmSync(dest, { recursive: true, force: true, maxRetries: 5, retryDelay: 1000 });
  mkdirSync(dest, { recursive: true });
  const t0 = Date.now();
  const r = await run(TAR, ['-xf', zip, '-C', dest], { timeout: 600_000 });
  if (r.status !== 0) throw new Stop(`tar failed on ${zip}: ${r.stderr}`);
  return Date.now() - t0;
}

/** The full ZIP of the project's GitHub release `tag`, read-only, kept in `cache` and checked against the release's
 *  .sha256 asset. A copy that already matches is not fetched again. */
export async function releaseZip(tag, cache) {
  const base = `https://github.com/Sponsorn/streamloop/releases/download/${tag}/streamloop-${tag}`;
  mkdirSync(cache, { recursive: true });
  const zip = join(cache, `streamloop-${tag}.zip`);
  const want = checksumOf(await (await fetch(`${base}.sha256`, { signal: AbortSignal.timeout(30_000) })).text());
  if (want !== null && (!existsSync(zip) || sha256File(zip) !== want)) {
    const res = await fetch(`${base}.zip`, { signal: AbortSignal.timeout(600_000) });
    writeFileSync(zip, Buffer.from(await res.arrayBuffer()));
  }
  const got = existsSync(zip) ? sha256File(zip) : null;
  return { zip, facts: { url: `${base}.zip`, bytes: got === null ? null : statSync(zip).size, sha256: got, expected: want, match: want !== null && got === want } };
}
/** No browser, no yt-dlp self-update, no update check: the test must not open a window or touch yt-dlp\.
 *  `overrides` sets more keys, or turns one of these back on. */
export function quietConfig(file, overrides = {}) {
  const c = JSON.parse(readFileSync(file, 'utf8'));
  Object.assign(c, { autoOpenAdmin: false, autoUpdateYtdlp: false, autoUpdateCheck: false }, overrides);
  writeFileSync(file, JSON.stringify(c, null, 2));
}
/** Writes `app\config.json` of an extracted install before its first start, from the example the ZIP ships (the text
 *  the exe builds in as its default), with `quietConfig`'s settings: the exe ignores `config.example.json`. */
export function writeQuietConfig(root, overrides = {}) {
  const file = join(root, 'app', 'config.json');
  copyFileSync(join(root, 'app', 'config.example.json'), file);
  quietConfig(file, overrides);
}
export const portOpen = (port) => new Promise((resolve) => {
  const s = net.connect(port, '127.0.0.1');
  s.on('connect', () => { s.destroy(); resolve(true); });
  s.on('error', () => resolve(false));
});

/** Every process with its exe path, command line and start time (`created`, epoch ms), in UTF-8 so a
 *  non-ASCII install path comes back intact; each streamloop.exe also has its `mode` (`withModes`). */
export async function allProcesses() {
  const r = await run('powershell', ['-NoProfile', '-Command',
    '[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name,ExecutablePath,CommandLine,CreationDate | ConvertTo-Json -Compress'],
    { encoding: 'utf8' });
  return parseProcessCensus(r.stdout);
}

/** `Get-CimInstance Win32_Process | Select-Object ... | ConvertTo-Json` as `allProcesses` reads it: an array, the
 *  single object PowerShell writes for one process, or nothing. ConvertTo-Json writes a date as "/Date(<ms>)/". */
export function parseProcessCensus(text) {
  const body = String(text ?? '').replace(/^﻿/, '').trim();
  let v = null;
  try { v = JSON.parse(body); } catch { return []; }
  if (v === null || typeof v !== 'object') return [];
  return withModes((Array.isArray(v) ? v : [v]).map((p) => ({ ...p, created: Number(/\d+/.exec(String(p.CreationDate))?.[0] ?? 0) })));
}

/** An install's processes by role. `counts` holds the four a running StreamLoop has one each of (a 3.2 one with its
 *  START.bat); `keepers` lists the keepers. */
export function installCensus(procs) {
  const exe = (mode) => procs.filter((p) => String(p.Name ?? '').toLowerCase() === 'streamloop.exe' && (p.mode ?? exeMode(p.CommandLine)) === mode);
  const startBats = procs.filter((p) => String(p.Name ?? '').toLowerCase() === 'cmd.exe' && /\bstart\.bat\b/i.test(p.CommandLine ?? ''));
  const c = {
    apps: exe('ui'), detaches: exe('detach'), keepers: exe('keeper'), startBats, controls: exe('control'), supervisors: exe('supervisor'), launches: exe('launch'), checks: exe('check'),
  };
  return { ...c, counts: { apps: c.apps.length, startBats: c.startBats.length, controls: c.controls.length, supervisors: c.supervisors.length } };
}

// The window census, through a PowerShell script: EnumWindows for the visible top-level windows and their owners,
// and the foreground window with its monitor. Nothing here activates a window or sends input.

const WINDOW_TYPES = String.raw`using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class SlWindows {
  public class Info { public long Hwnd; public uint Pid; public string Title; public string ClassName; public int Left, Top, Right, Bottom; public bool Cloaked; public int MonLeft, MonTop, MonRight, MonBottom; }
  delegate bool EnumProc(IntPtr h, IntPtr l);
  [StructLayout(LayoutKind.Sequential)] struct RECT { public int Left, Top, Right, Bottom; }
  [StructLayout(LayoutKind.Sequential)] struct MONITORINFO { public int cbSize; public RECT rcMonitor; public RECT rcWork; public uint dwFlags; }
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] static extern IntPtr MonitorFromWindow(IntPtr h, uint flags);
  [DllImport("user32.dll")] static extern bool GetMonitorInfoW(IntPtr m, ref MONITORINFO mi);
  [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr h, uint msg, IntPtr w, IntPtr l);
  [DllImport("dwmapi.dll")] static extern int DwmGetWindowAttribute(IntPtr h, int attr, out int v, int size);
  static Info Describe(IntPtr h) {
    var i = new Info();
    i.Hwnd = h.ToInt64();
    uint pid; GetWindowThreadProcessId(h, out pid); i.Pid = pid;
    var title = new StringBuilder(512); GetWindowTextW(h, title, title.Capacity); i.Title = title.ToString();
    var cls = new StringBuilder(256); GetClassNameW(h, cls, cls.Capacity); i.ClassName = cls.ToString();
    RECT r; if (GetWindowRect(h, out r)) { i.Left = r.Left; i.Top = r.Top; i.Right = r.Right; i.Bottom = r.Bottom; }
    int cloaked; i.Cloaked = DwmGetWindowAttribute(h, 14, out cloaked, 4) == 0 && cloaked != 0;
    var mi = new MONITORINFO(); mi.cbSize = Marshal.SizeOf(typeof(MONITORINFO));
    if (GetMonitorInfoW(MonitorFromWindow(h, 2), ref mi)) { i.MonLeft = mi.rcMonitor.Left; i.MonTop = mi.rcMonitor.Top; i.MonRight = mi.rcMonitor.Right; i.MonBottom = mi.rcMonitor.Bottom; }
    return i;
  }
  public static List<Info> Visible() { var list = new List<Info>(); EnumWindows((h, l) => { if (IsWindowVisible(h)) list.Add(Describe(h)); return true; }, IntPtr.Zero); return list; }
  public static Info Foreground() { var h = GetForegroundWindow(); return h == IntPtr.Zero ? null : Describe(h); }
  public static bool Close(long h) { return PostMessageW(new IntPtr(h), 0x0010, IntPtr.Zero, IntPtr.Zero); }
}`;

/** The census script; it first posts WM_CLOSE to each of `close`. */
function windowScript(close = []) {
  return [
    '[Console]::OutputEncoding = [Text.Encoding]::UTF8',
    `Add-Type -TypeDefinition @'\n${WINDOW_TYPES}\n'@`,
    ...close.map((h) => `[void][SlWindows]::Close(${Number(h)})`),
    ...(close.length ? ['Start-Sleep -Milliseconds 1500'] : []),
    '$fg = [SlWindows]::Foreground()',
    '$name = $null',
    'if ($fg) { $p = Get-Process -Id $fg.Pid -ErrorAction SilentlyContinue; if ($p) { $name = $p.ProcessName } }',
    '[ordered]@{ foreground = $fg; foregroundName = $name; windows = @([SlWindows]::Visible()) } | ConvertTo-Json -Depth 3 -Compress',
  ].join('\n');
}
const encoded = (script) => Buffer.from(script, 'utf16le').toString('base64');

/** The foreground window (with its process `name`) and every visible top-level window. */
export async function windowCensus() {
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded(windowScript())], { encoding: 'utf8', timeout: 60_000 });
  return parseWindowCensus(r.stdout);
}
/** Posts WM_CLOSE to each window, as its close button does, and answers the census 1.5 s later. */
export async function closeWindows(hwnds) {
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded(windowScript(hwnds))], { encoding: 'utf8', timeout: 60_000 });
  return parseWindowCensus(r.stdout);
}

/** What the census script prints. A census that is not JSON comes back empty, with the text as `error`. */
export function parseWindowCensus(text) {
  const body = String(text ?? '').replace(/^﻿/, '').trim();
  let v = null;
  try { v = JSON.parse(body); } catch { return { foreground: null, windows: [], error: body.slice(0, 300) }; }
  const one = (w) => (w && typeof w === 'object' ? {
    hwnd: Number(w.Hwnd), pid: Number(w.Pid), title: w.Title ?? '', className: w.ClassName ?? '', cloaked: Boolean(w.Cloaked),
    rect: { left: w.Left, top: w.Top, right: w.Right, bottom: w.Bottom }, monitor: { left: w.MonLeft, top: w.MonTop, right: w.MonRight, bottom: w.MonBottom },
  } : null);
  const list = v?.windows == null ? [] : [v.windows].flat();
  const fg = one(v?.foreground);
  return { foreground: fg && { ...fg, name: v.foregroundName ?? null }, windows: list.map(one).filter(Boolean) };
}

/** The shown windows (visible and not cloaked) whose owner is one of `pids`. */
export const windowsOf = (census, pids) => census.windows.filter((w) => !w.cloaked && pids.includes(w.pid));

const SHELL_PROCESSES = new Set(['explorer', 'lockapp']);
const SHELL_CLASSES = new Set(['Progman', 'WorkerW', 'Shell_TrayWnd', 'Shell_SecondaryTrayWnd']);
/** A foreground window that covers its whole monitor and is not Explorer, the desktop or the lock screen. */
export function fullScreenApp(fg) {
  if (!fg || fg.cloaked) return false;
  if (SHELL_PROCESSES.has(String(fg.name ?? '').toLowerCase()) || SHELL_CLASSES.has(fg.className)) return false;
  const { rect: r, monitor: m } = fg;
  if (!(m?.right > m?.left && m?.bottom > m?.top)) return false;
  return r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom;
}

/** What owns the foreground now, for `foregroundGate`. */
export async function foregroundNow() {
  const fg = (await windowCensus()).foreground;
  return { fullScreen: fullScreenApp(fg), name: fg?.name ?? null, title: fg?.title ?? null };
}

export const SKIPPED = 'SKIPPED';
/** Before a step that opens or activates a window, whose Alt and SetForegroundWindow must never land on a game:
 *  while a full-screen app is in front this looks again every 30 s, and after 30 min answers SKIPPED. */
export async function foregroundGate({ label, probe = foregroundNow, wait = sleep, now = Date.now, limitMs = 30 * 60_000, everyMs = 30_000, say = note }) {
  const t0 = now();
  let looks = 0;
  for (;;) {
    const f = await probe();
    looks += 1;
    const waitedMs = now() - t0;
    if (!f.fullScreen) return { state: 'clear', waitedMs, looks, foreground: f };
    if (waitedMs >= limitMs) return { state: SKIPPED, waitedMs, looks, foreground: f };
    say(`${label} waits: a full-screen app is in front (${f.name ?? 'unknown'}); looking again in ${everyMs / 1000} s`);
    await wait(everyMs);
  }
}

/** The exe and the arguments of a Run value such as `"ROOT\streamloop.exe" ui --tray`; null for no value. */
export function runCommandParts(value) {
  const v = String(value ?? '').trim();
  if (!v) return null;
  const [, exe, rest] = /^"([^"]*)"\s*(.*)$/.exec(v) ?? /^(\S+)\s*(.*)$/.exec(v);
  return { exe, args: rest.split(/\s+/).filter(Boolean) };
}

/** A run's verdict from its checks: FAIL on a failed check, a stop, a failed cleanup or no checks at all;
 *  SKIPPED when a check was skipped and none failed, so a skip never reads as a plain PASS. */
export function verdictOf(checks, { stopped = false, cleanupOk = true } = {}) {
  const entries = Object.entries(checks ?? {});
  const skippedChecks = entries.filter(([, v]) => v === SKIPPED).map(([k]) => k);
  const failedChecks = entries.filter(([, v]) => v !== SKIPPED && !v).map(([k]) => k);
  const verdict = stopped || checks == null || failedChecks.length > 0 || !cleanupOk ? 'FAIL' : skippedChecks.length > 0 ? SKIPPED : 'PASS';
  return { verdict, failedChecks, skippedChecks };
}

/** Whether an app may start with its window: its gate was clear and no full-screen app is in front at this moment,
 *  since a gate taken before an install is half a minute old by the time the app starts. */
export const opensItsWindow = (gateClear, foregroundNow) => gateClear === true && foregroundNow?.fullScreen !== true;

/** Whether the app's window came to the front: another window (or none) was there before, and the app's is after. */
export const cameToTheFront = (before, after, pid) => before?.pid !== pid && after?.pid === pid;

/** Whether the timeline ends on the last `quitLine`, followed by at most one `exitReport` (the supervisor's own). */
export function endsOnTheQuitLine(lines, quitLine, exitReport) {
  const at = lines.lastIndexOf(quitLine);
  if (at < 0) return false;
  const after = lines.slice(at + 1);
  return after.length === 0 || (after.length === 1 && after[0] === exitReport);
}

/** The environment Explorer would give the app: no STREAMLOOP_START (which would make it the control process) and
 *  no STREAMLOOP_KEEPER. */
export function explorerEnv(extra = {}) {
  const env = { ...process.env, PATH: pathNoFfmpeg(), ...extra };
  for (const k of Object.keys(env)) if (/^STREAMLOOP_(START|KEEPER)$/i.test(k)) delete env[k];
  return env;
}
/** A .cmd that sets `vars` and clears STREAMLOOP_START and STREAMLOOP_KEEPER, as explorerEnv does, then runs `lines`.
 *  Write it as UTF-8 with no BOM: its chcp 65001 lets cmd read a path with an Ö. A `%` in a value is doubled; a quote
 *  or a line break in a value, or a name that is not one, would break its set line and throws. */
export function cmdLauncher(vars, lines) {
  const sets = Object.entries(vars).map(([name, value]) => {
    const v = String(value);
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(name) || /["\r\n]/.test(v)) throw new Stop(`${name} cannot be set in a .cmd: ${JSON.stringify(v)}`);
    return `set "${name}=${v.replaceAll('%', '%%')}"`;
  });
  return [...['@echo off', 'setlocal', 'chcp 65001 >nul', 'set "STREAMLOOP_START="', 'set "STREAMLOOP_KEEPER="'], ...sets, ...lines, ''].join('\r\n');
}

/** Lines for a .cmd that runs the UninstallString of the HKCU `uninstallKey` entry as Settings, Apps does. PowerShell
 *  reads the value and splits off its quoted exe, so a folder name with `&`, `^` or `%` never reaches cmd's parser. */
export function uninstallLauncherLines(uninstallKey) {
  const key = `HKCU:\\${uninstallKey}`.replace(/'/g, "''");
  const script = `$v = (Get-ItemProperty -LiteralPath '${key}' -Name UninstallString -ErrorAction SilentlyContinue).UninstallString
if (-not $v -or $v -notmatch '^"([^"]+)"\\s*(.*)$') { exit 1 }
$a = @{ FilePath = $Matches[1] }
if ($Matches[2]) { $a.ArgumentList = $Matches[2] }
Start-Process @a`;
  return [
    `powershell -NoProfile -NonInteractive -EncodedCommand ${encoded(script)}`,
    'if errorlevel 1 (',
    '  echo StreamLoop is not installed with the test switches, so there is nothing to uninstall.',
    '  pause',
    ')',
  ];
}

/** Whether the teardown may stop and remove `folder`, the install window's default: only when it is the session's own.
 *  `sandboxLocation` and `realLocation` are the InstallLocation of the test and of the user's own Uninstall entry
 *  (null when none); `hasInstall` is whether the folder holds an install (`app\config.json`); `seenDuringSession` is
 *  whether the test entry named the folder at any look during the run, which an uninstall that kept the settings
 *  leaves behind as a config with no entry. */
export function mayRemoveDefaultFolder({ folder, sandboxLocation, realLocation, hasInstall, seenDuringSession = false }) {
  const norm = (p) => String(p ?? '').replace(/[\\/]+$/, '').toLowerCase();
  const f = norm(folder);
  if (realLocation && norm(realLocation) === f) return false;
  if (seenDuringSession || (sandboxLocation && norm(sandboxLocation) === f)) return true;
  return !hasInstall;
}

/** The processes whose exe lies under `dir`, not merely a command line that names it. */
export function exesUnder(procs, dir) {
  const prefix = `${dir.replace(/[\\/]+$/, '')}\\`.toLowerCase();
  return procs.filter((p) => String(p.ExecutablePath ?? '').toLowerCase().startsWith(prefix));
}

/** Starts `exe` as Explorer does, through PowerShell's Start-Process (ShellExecute): no console, its own folder as
 *  the working folder, `env` as its environment. Answers its PID, or null when it did not start. */
export async function startApp(exe, args = [], env = explorerEnv()) {
  const q = (s) => `'${String(s).replace(/'/g, "''")}'`;
  const list = args.length ? ` -ArgumentList ${args.map(q).join(',')}` : '';
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-Command', `(Start-Process -FilePath ${q(exe)} -WorkingDirectory ${q(dirname(exe))}${list} -PassThru).Id`], { env, encoding: 'utf8', timeout: 60_000 });
  const pid = Number(String(r.stdout).trim());
  return Number.isInteger(pid) && pid > 0 ? pid : null;
}

/** A value under HKCU, read only: a string, a REG_BINARY as hex, or null when it is not there. */
export async function regValue(subkey, name) {
  const q = (s) => `'${String(s).replace(/'/g, "''")}'`;
  const script = `[Console]::OutputEncoding = [Text.Encoding]::UTF8
$v = Get-ItemProperty -LiteralPath ${q(`HKCU:\\${subkey}`)} -Name ${q(name)} -ErrorAction SilentlyContinue
if ($null -eq $v) { [Console]::Out.Write('<none>') } else { $x = $v.${q(name)}; if ($x -is [byte[]]) { $x = ($x | ForEach-Object { $_.ToString('x2') }) -join '' }; [Console]::Out.Write([string]$x) }`;
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded(script)], { encoding: 'utf8', timeout: 60_000 });
  const out = String(r.stdout ?? '').replace(/^﻿/, '');
  return out === '<none>' ? null : out;
}
/** Whether HKCU\`subkey` exists, read only. */
export async function regKeyExists(subkey) {
  const q = `'${`HKCU:\\${subkey}`.replace(/'/g, "''")}'`;
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded(`[Console]::Out.Write([string](Test-Path -LiteralPath ${q}))`)], { encoding: 'utf8', timeout: 60_000 });
  return String(r.stdout).trim() === 'True';
}

/** The user's own autostart entries, read only: StreamLoop under Run and StartupApproved\Run, StreamLoop.vbs under
 *  StartupApproved\StartupFolder, the Startup folder's files and the Run key's value names. Runs must leave this text
 *  as it was. */
export async function realAutostart() {
  const script = `[Console]::OutputEncoding = [Text.Encoding]::UTF8
$run = 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run'
$approved = 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run'
$v = (Get-ItemProperty -LiteralPath $run -Name StreamLoop -ErrorAction SilentlyContinue).StreamLoop
$a = (Get-ItemProperty -LiteralPath $approved -Name StreamLoop -ErrorAction SilentlyContinue).StreamLoop
if ($a -is [byte[]]) { $a = ($a | ForEach-Object { $_.ToString('x2') }) -join '' }
$folder = 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\StartupFolder'
$f = (Get-ItemProperty -LiteralPath $folder -Name 'StreamLoop.vbs' -ErrorAction SilentlyContinue).'StreamLoop.vbs'
if ($f -is [byte[]]) { $f = ($f | ForEach-Object { $_.ToString('x2') }) -join '' }
$dir = [Environment]::GetFolderPath('Startup')
$lines = @("Run\\StreamLoop: $v", "StartupApproved\\Run\\StreamLoop: $a", "StartupApproved\\StartupFolder\\StreamLoop.vbs: $f", "Startup folder: $dir")
$lines += Get-ChildItem -LiteralPath $dir -Force | ForEach-Object { "  $($_.Name) $($_.Length) $($_.LastWriteTime.ToString('yyyy-MM-ddTHH:mm:ss'))" }
$lines += 'Run values: ' + ((Get-Item -LiteralPath $run).Property -join ', ')
[Console]::Out.Write(($lines -join [char]10))`;
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded(script)], { encoding: 'utf8', timeout: 60_000 });
  return String(r.stdout ?? '').replace(/^﻿/, '');
}

/** What an install writes into the user's own Windows, read only: `realAutostart`'s lines, every value of
 *  HKCU\...\Uninstall\StreamLoop, and StreamLoop.lnk in the Start menu Programs folder with its size and time. Runs
 *  must leave this text as it was. */
export async function realMachine() {
  const script = `[Console]::OutputEncoding = [Text.Encoding]::UTF8
$k = 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\StreamLoop'
$lines = @()
if (Test-Path -LiteralPath $k) { $i = Get-Item -LiteralPath $k; $lines += 'Uninstall\\StreamLoop:'; $lines += $i.Property | Sort-Object | ForEach-Object { "  $_ = $($i.GetValue($_))" } } else { $lines += 'Uninstall\\StreamLoop: none' }
$l = Join-Path ([Environment]::GetFolderPath('Programs')) 'StreamLoop.lnk'
if (Test-Path -LiteralPath $l) { $f = Get-Item -LiteralPath $l; $lines += "Start menu StreamLoop.lnk: $($f.Length) $($f.LastWriteTime.ToString('o'))" } else { $lines += 'Start menu StreamLoop.lnk: none' }
[Console]::Out.Write(($lines -join [char]10))`;
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded(script)], { encoding: 'utf8', timeout: 60_000 });
  return `${await realAutostart()}\n${String(r.stdout ?? '').replace(/^﻿/, '')}`;
}

/** Every value of HKCU\`subkey` as name to text, read only; null when the key is not there. */
export async function regValues(subkey) {
  const q = `'${`HKCU:\\${subkey}`.replace(/'/g, "''")}'`;
  const script = `[Console]::OutputEncoding = [Text.Encoding]::UTF8
if (-not (Test-Path -LiteralPath ${q})) { [Console]::Out.Write('null'); return }
$i = Get-Item -LiteralPath ${q}; $o = [ordered]@{}
foreach ($n in $i.Property) { $o[$n] = [string]$i.GetValue($n) }
[Console]::Out.Write(($o | ConvertTo-Json -Compress))`;
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded(script)], { encoding: 'utf8', timeout: 60_000 });
  try { return JSON.parse(String(r.stdout ?? '').replace(/^﻿/, '').trim() || 'null'); } catch { return null; }
}

/** Whether a Settings, Apps entry, as regValues reads it, holds every value registration.rs writes for the install
 *  of `exe` in `root` at `version`. */
export function entryOfInstall(e, { exe, root, version }) {
  return e != null && e.DisplayName === 'StreamLoop' && e.Publisher === 'StreamLoop' && e.DisplayVersion === version && e.DisplayIcon === exe
    && e.InstallLocation === root && e.UninstallString === `"${exe}" uninstall` && e.QuietUninstallString === `"${exe}" uninstall --quiet`
    && e.NoModify === '1' && e.NoRepair === '1' && Number(e.EstimatedSize) > 0;
}

/** Where a shell link points: its target and arguments, read through WScript.Shell; null when it is not there. */
export async function linkTarget(lnk) {
  const q = `'${String(lnk).replace(/'/g, "''")}'`;
  const script = `[Console]::OutputEncoding = [Text.Encoding]::UTF8
if (-not (Test-Path -LiteralPath ${q})) { [Console]::Out.Write('null'); return }
$s = (New-Object -ComObject WScript.Shell).CreateShortcut(${q})
[Console]::Out.Write((@{ target = $s.TargetPath; args = $s.Arguments; dir = $s.WorkingDirectory } | ConvertTo-Json -Compress))`;
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded(script)], { encoding: 'utf8', timeout: 60_000 });
  try { return JSON.parse(String(r.stdout ?? '').replace(/^﻿/, '').trim() || 'null'); } catch { return null; }
}

/** The install's named objects (crates/common/src/instance.rs): H is the first 16 hex digits of the SHA-256 of the
 *  root's full path, lowercased. */
export function instanceNames(root) {
  const h = createHash('sha256').update(Buffer.from(String(root).toLowerCase(), 'utf8')).digest('hex').slice(0, 16);
  const name = (what) => `Local\\StreamLoop-${what}-${h}`;
  return { app: name('app'), show: name('show'), keeper: name('keeper'), quit: name('quit') };
}

/** Sets the install's quit event, as an install or an uninstall does once it has quit the control process: the app
 *  of `root` then ends as its own Quit does. Answers whether the event was there to set. */
export async function signalQuit(root) {
  const q = `'${instanceNames(root).quit.replace(/'/g, "''")}'`;
  const script = `$e = $null
if ([System.Threading.EventWaitHandle]::TryOpenExisting(${q}, [ref]$e)) { [void]$e.Set(); $e.Dispose(); [Console]::Out.Write('set') } else { [Console]::Out.Write('none') }`;
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded(script)], { encoding: 'utf8', timeout: 60_000 });
  return String(r.stdout ?? '').trim() === 'set';
}

const SPAWN_TYPES = String.raw`using System;
using System.Runtime.InteropServices;
public static class SlSpawn {
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct SI { public int cb; public string r, d, t; public int x, y, xs, ys, xc, yc, fill, flags; public short show, r2; public IntPtr r3, i, o, e; }
  [StructLayout(LayoutKind.Sequential)] struct PI { public IntPtr hp, ht; public int pid, tid; }
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool CreateProcessW(string app, string cmd, IntPtr pa, IntPtr ta, bool inherit, uint flags, IntPtr env, string dir, ref SI si, out PI pi);
  [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr h, uint ms);
  [DllImport("kernel32.dll")] static extern bool GetExitCodeProcess(IntPtr h, out uint code);
  [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
  // CREATE_NO_WINDOW, plus CREATE_BREAKAWAY_FROM_JOB when asked. Answers the Windows error (0 once started) and the
  // child's exit code.
  public static int[] Run(string cmd, bool breakaway) {
    var si = new SI(); si.cb = Marshal.SizeOf(si); PI pi;
    if (!CreateProcessW(null, cmd, IntPtr.Zero, IntPtr.Zero, false, 0x08000000u | (breakaway ? 0x01000000u : 0u), IntPtr.Zero, null, ref si, out pi)) return new[] { Marshal.GetLastWin32Error(), -1 };
    WaitForSingleObject(pi.hp, 60000); uint code; GetExitCodeProcess(pi.hp, out code); CloseHandle(pi.hp); CloseHandle(pi.ht);
    return new[] { 0, (int)code };
  }
}`;

/** `first=E1 second=E2` from `breakawayProbe`'s script: E1 the Windows error of a start with breakaway from this
 *  process's jobs, E2 that of one more start with breakaway from the process the first one started. */
export function parseBreakaway(text) {
  const m = /first=(\d+) second=(\d+)/.exec(String(text ?? ''));
  if (!m) return { first: null, second: null, secondHopBreaksAway: null };
  const [first, second] = [Number(m[1]), Number(m[2])];
  return { first, second, secondHopBreaksAway: second === 0 };
}

/** Whether a start with breakaway works one hop out, as `launch`'s does after `detach` already broke away. Inside
 *  nested jobs whose outer one refuses it, the second hop gets error 5 and `launch` reports `breakaway: false`. */
export async function breakawayProbe() {
  const ps = (script) => `powershell.exe -NoProfile -NonInteractive -EncodedCommand ${encoded(script)}`;
  const addType = `Add-Type -TypeDefinition @'\n${SPAWN_TYPES}\n'@`;
  const inner = `${addType}\n$r = [SlSpawn]::Run('cmd.exe /d /c exit 0', $true)\nexit $r[0]`;
  const outer = `${addType}
$r = [SlSpawn]::Run('${ps(inner)}', $true)
$first = $r[0]
if ($first -eq 5) { $r = [SlSpawn]::Run('${ps(inner)}', $false) }
[Console]::Out.Write("first=$first second=$($r[1])")`;
  const r = await run('powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded(outer)], { encoding: 'utf8', timeout: 120_000 });
  return parseBreakaway(r.stdout);
}

/** One HTTP request through node:http, which sends the Host and Origin it is given (fetch replaces a Host header
 *  with the URL's). `noHost` sends none. Answers the status and the body, status 0 when nothing answered. */
export function rawRequest({ port, method = 'GET', path, headers = {}, body = null, noHost = false, timeoutMs = 5000 }) {
  return new Promise((resolve) => {
    const req = http.request({ host: '127.0.0.1', port, method, path, headers, setHost: !noHost, timeout: timeoutMs }, (res) => {
      let text = '';
      res.setEncoding('utf8');
      res.on('data', (c) => { text += c; });
      res.on('end', () => resolve({ status: res.statusCode, body: text }));
    });
    req.on('timeout', () => req.destroy(new Error('timed out')));
    req.on('error', (err) => resolve({ status: 0, body: String(err) }));
    if (body !== null) req.write(body);
    req.end();
  });
}
/** The processes whose exe or command line names one of `dirs`; `ascii` also matches, in case a command
 *  line comes back in another codepage. */
export function under(procs, dirs, ascii = null) {
  const wanted = dirs.map((d) => d.toLowerCase());
  return procs.filter((p) => p.ProcessId !== process.pid && [p.ExecutablePath, p.CommandLine].some((x) => typeof x === 'string'
    && (wanted.some((d) => x.toLowerCase().includes(d)) || (ascii !== null && ascii.test(x)))));
}
export const runningFrom = async (dirs, ascii = null) => under(await allProcesses(), dirs, ascii);

// The app first, so it cannot start a keeper; the keeper next, so it cannot restart the control process; then a
// START.bat (a 3.2 install's); the control process before the supervisor, so its launcher cannot relaunch it.
// streamloop.exe ranks by its mode (the census's `mode`, else its command line alone).
const KILL_ORDER = ['streamloop.exe detach', 'streamloop.exe ui', 'streamloop.exe keeper', 'cmd.exe', 'node.exe', 'streamloop.exe control', 'streamloop.exe launch', 'streamloop.exe supervisor', 'streamloop-supervisor.exe', 'streamloop-pot.exe'];
const taskkill = (pid) => run('taskkill', ['/F', '/T', '/PID', String(pid)]);
export async function killAll(procs, { kill = taskkill } = {}) {
  const key = (p) => { const name = String(p.Name).toLowerCase(); return name === 'streamloop.exe' ? `${name} ${p.mode ?? exeMode(p.CommandLine)}` : name; };
  const rank = (p) => { const i = KILL_ORDER.indexOf(key(p)); return i < 0 ? KILL_ORDER.length : i; };
  const killed = [];
  for (const p of [...procs].sort((a, b) => rank(a) - rank(b))) {
    await kill(p.ProcessId);
    killed.push(`${p.Name} ${p.ProcessId}`);
  }
  return killed;
}

/** Ends what a harness killed outright left (processes under `dirs`, its orphaned MediaMTX and reader) and
 *  removes `dirs`; an install whose START.bat has a live parent is a running harness's, named in `owner`. */
export async function sweepLeftovers({ dirs, ascii = null, mediamtx }) {
  const report = { found: [], removed: [], owner: null };
  for (let pass = 0; pass < 3; pass += 1) {
    const all = await allProcesses();
    const byPid = new Map(all.map((p) => [p.ProcessId, p]));
    // A parent started after its child is a new process that took over a dead parent's PID.
    const parentOf = (p) => { const pp = byPid.get(p.ParentProcessId); return pp && pp.created <= p.created ? pp : null; };
    const inst = under(all, dirs, ascii);
    const owner = inst.filter((p) => p.Name === 'cmd.exe' && /start\.bat/i.test(p.CommandLine ?? ''))
      .map(parentOf).find((pp) => pp && !inst.includes(pp));
    if (owner) {
      report.owner = `${owner.Name} ${owner.ProcessId}`;
      return report;
    }
    const orphan = (p) => parentOf(p) === null;
    const tools = all.filter((p) => orphan(p) && ((p.Name === 'mediamtx.exe' && String(p.ExecutablePath).toLowerCase() === mediamtx.toLowerCase())
      || (p.Name === 'ffprobe.exe' && (p.CommandLine ?? '').includes(READ_URL))));
    const left = [...inst, ...tools];
    if (left.length === 0) break;
    report.found.push(...left.map((p) => `${p.Name} ${p.ProcessId}`).filter((x) => !report.found.includes(x)));
    await killAll(left);
    await sleep(2000);
  }
  for (const d of dirs.filter((x) => existsSync(x))) {
    try { rmSync(d, { recursive: true, force: true, maxRetries: 5, retryDelay: 1000 }); } catch { /* reported below */ }
    report.removed.push({ dir: basename(d), gone: !existsSync(d) });
  }
  return report;
}

/** The exe path of the process listening on 127.0.0.1:`port`, or null when nothing listens there. */
export async function listenerPath(port) {
  const r = await run('powershell', ['-NoProfile', '-Command',
    `[Console]::OutputEncoding = [Text.Encoding]::UTF8; $c = Get-NetTCPConnection -LocalPort ${Number(port)} -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1; if ($c) { (Get-Process -Id $c.OwningProcess -ErrorAction SilentlyContinue).Path }`],
    { encoding: 'utf8' });
  return r.stdout.trim() || null;
}

/** First in a teardown, since a tool that interrupts can end this process within seconds. The keepers running from
 *  `installDirs` and any START.bat go first, so nothing starts the control process again; /shutdown goes only to a
 *  listener whose exe lies under `installDirs`, as other sessions use 4417. */
export async function quickStop(bats, installDirs, { port = 4417, findListener = listenerPath, list = allProcesses, kill = taskkill } = {}) {
  for (const b of bats.filter(Boolean)) if (b.exitCode === null) await kill(b.pid);
  // A keeper runs from the install's own exe, or from its .old until it hands over after an update.
  const ownExes = installDirs.flatMap((d) => ['streamloop.exe', 'streamloop.exe.old'].map((n) => `${d}\\${n}`.toLowerCase()));
  const keepers = (await list()).filter((p) => ownExes.includes(String(p.ExecutablePath ?? '').toLowerCase())
    && (p.mode ?? exeMode(p.CommandLine)) === 'keeper');
  for (const k of keepers) await kill(k.ProcessId);
  const path = await findListener(port);
  const ours = path !== null && installDirs.some((d) => path.toLowerCase().startsWith(`${d.toLowerCase()}\\`));
  if (!ours) return { shutdown: false, why: path === null ? `nothing listens on ${port}` : `the ${port} listener runs from outside this harness's installs` };
  try { await fetch(`http://127.0.0.1:${port}/shutdown`, { method: 'POST', signal: AbortSignal.timeout(2000) }); } catch { /* it went away */ }
  return { shutdown: true, why: `the ${port} listener runs from this harness's install` };
}

/** Command lines naming one of the harness's temp folders (`names` are their ASCII starts). Any non-ASCII
 *  in the temp path itself matches any run of characters, so a line in another codepage still matches. */
export function tempFolders(names) {
  const esc = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const prefix = esc(tmpdir()).replace(/[^\x00-\x7f]+/g, '[^\\\\]+');
  return new RegExp(`${prefix}\\\\(?:${names.map(esc).join('|')})`, 'i');
}

// SIGINT, SIGTERM or SIGBREAK runs every registered teardown, newest first, then exits 130. A second
// signal exits at once and leaves the rest to the next start's sweep.
const teardowns = [];
let signalled = null;
export function onInterrupt(fn) {
  teardowns.push(fn);
}
export const interrupted = () => signalled;
async function interrupt(signal) {
  if (signalled) {
    console.error(`${signal} again: exiting without finishing the teardown`);
    process.exit(130);
  }
  signalled = signal;
  try { note(`${signal}: tearing down`); } catch { console.error(`${signal}: tearing down`); }
  for (const fn of [...teardowns].reverse()) {
    try { await fn(signal); } catch (err) { console.error(`teardown failed: ${err?.stack ?? err}`); }
  }
  process.exit(130);
}
for (const s of ['SIGINT', 'SIGTERM', 'SIGBREAK']) process.on(s, () => void interrupt(s));

// The test releases, shared by install-session.mjs and crates/ui/scripts/ui-session.mjs

const numbers = (version) => version.split('-')[0].split('.').map(Number);

/** The test builds after release `version`: N+1 to N+4, the two broken N+1s, `partChange` (an N+1 whose manifest
 *  lists another slate), then `next-minor`, the bridge a 3.2.x install's own updater lands (always BRIDGE_VERSION),
 *  and `next-minor-1`, the part change that follows it (the bridge's patch + 1). A build with `slate: true` lists a
 *  re-muxed slate of its own version, and one with `pinned: true` (the update chain) the parts `pinnedDeno` made.
 *  A dev version counts from its release number. */
export function variantsAfter(version) {
  const [major, minor, patch] = numbers(version);
  const v = (k) => `${major}.${minor}.${patch + k}`;
  const [bMajor, bMinor, bPatch] = numbers(BRIDGE_VERSION);
  return {
    n1: { version: v(1) },
    partChange: { version: v(1), slate: true, pinned: true },
    'n1-supervisor-fails': { version: v(1), feature: 'test-supervisor-fails', slate: true },
    'n1-control-fails': { version: v(1), feature: 'test-control-fails', slate: true },
    n2: { version: v(2), slate: true, pinned: true },
    n3: { version: v(3), slate: true, pinned: true },
    n4: { version: v(4), slate: true, pinned: true },
    'next-minor': { version: BRIDGE_VERSION },
    'next-minor-1': { version: `${bMajor}.${bMinor}.${bPatch + 1}`, slate: true },
  };
}

/** Where release `version` stands to the bridge: `before` it (a dev build of the bridge's number too), `is` the
 *  bridge, or `past` it. */
export function bridgeRole(version) {
  if (version === BRIDGE_VERSION) return 'is';
  const [a, b] = [numbers(version), numbers(BRIDGE_VERSION)];
  const i = a.findIndex((n, k) => n !== b[k]);
  return i !== -1 && a[i] > b[i] ? 'past' : 'before';
}

/** The SHA-256 in a release's `.sha256` file (`<hash>  <file>`), or null when the text holds none. */
export function checksumOf(text) {
  const first = String(text ?? '').trim().split(/\s+/)[0].toLowerCase();
  return /^[0-9a-f]{64}$/.test(first) ? first : null;
}

/** Above package.json's version, which names dist\'s build. */
export const VARIANTS = variantsAfter(JSON.parse(readFileSync(new URL('../../package.json', import.meta.url), 'utf8')).version);
export const exeName = (v) => `streamloop-v${v}.exe`;
/** Where the release list points the control process for each build's exe and checksum. */
export const ASSET_PORT = 8791;

/** Exit code and output of one run of a build, from the temp folder. */
async function exeRun(exe, args, runner = run) {
  const r = await runner(exe, args, { cwd: tmpdir(), encoding: 'utf8', timeout: 20_000 });
  return { code: r.status, out: `${r.stdout ?? ''}${r.stderr ?? ''}`.trim().split(/\r?\n/)[0]?.slice(0, 160) ?? '' };
}

/** The first id in VARIANTS whose version and features are `id`'s: builds that differ only in what their
 *  manifests list (n1 and partChange) are one exe. */
const buildOf = (id) => Object.keys(VARIANTS).find((k) => VARIANTS[k].version === VARIANTS[id].version && VARIANTS[k].feature === VARIANTS[id].feature);

/** cargo builds each exe `ids` needs into its own target folder under `repo`, so one never rebuilds another; an
 *  unchanged one takes seconds, and ids that are the same exe share one build. Each exe is checked for what it does
 *  at start, then put in `serve`\<id>\ with its checksum. `runner` runs cargo and the exes; it is `run` unless a
 *  test hands in another. */
export async function buildVariants({ repo, serve, ids = Object.keys(VARIANTS), runner = run }) {
  const built = {};
  const cargoDone = new Set();
  mkdirSync(serve, { recursive: true });
  for (const id of ids) {
    const v = VARIANTS[id];
    const t0 = Date.now();
    const target = join('target', 'install-session', buildOf(id));
    if (!cargoDone.has(target)) {
      const args = ['build', '--release', '-p', 'streamloop', '--target-dir', target];
      if (v.feature) args.push('--features', v.feature);
      const r = await runner('cargo', args, { cwd: repo, encoding: 'utf8', timeout: 1_800_000, env: { ...process.env, STREAMLOOP_BUILD_VERSION: v.version } });
      if (r.status !== 0) throw new Stop(`cargo build of ${id} failed: ${String(r.stderr).slice(-2000)}`);
      cargoDone.add(target);
    }
    const dir = join(serve, id);
    mkdirSync(dir, { recursive: true });
    const exe = join(dir, exeName(v.version));
    copyFileSync(join(repo, target, 'release', 'streamloop.exe'), exe);
    const hash = sha256File(exe);
    writeFileSync(join(dir, `${exeName(v.version)}.sha256`), `${hash}  ${exeName(v.version)}\n`);
    const runs = {
      version: await exeRun(exe, ['--version'], runner),
      supervisor: await exeRun(exe, v.feature === 'test-supervisor-fails' ? ['supervisor', '--root', tmpdir()] : ['supervisor', '--bogus'], runner),
      control: await exeRun(exe, v.feature === 'test-control-fails' ? ['control', '--root', tmpdir()] : ['control', '--bogus'], runner),
    };
    // A plain build refuses a bad flag (3, 64); a broken one exits 1 in its mode before it reads anything.
    const ok = runs.version.code === 0 && runs.version.out === v.version
      && runs.supervisor.code === (v.feature === 'test-supervisor-fails' ? 1 : 3)
      && runs.control.code === (v.feature === 'test-control-fails' ? 1 : 64);
    if (!ok) throw new Stop(`the ${id} build does not behave as built: ${JSON.stringify(runs)}`);
    built[id] = { ...v, sha256: hash, bytes: statSync(exe).size, buildMs: Date.now() - t0, runs };
    note(`built ${id}`, built[id]);
  }
  return built;
}

/** A signing key for the test releases: the public half as base64 (what STREAMLOOP_TEST_RELEASE_KEY takes) and a
 *  `sign` that answers the base64 Ed25519 signature of some bytes. */
export function makeTestKey() {
  const { privatePem, publicKeyB64 } = makeTestKeyPair();
  return { publicB64: publicKeyB64, sign: (bytes) => signManifest(bytes, privatePem) };
}

const SLATE = 'supervisor/slate.mp4';
const ffmpegRunner = async (args) => (await run(FFMPEG, args, { cwd: tmpdir(), timeout: 120_000 })).status;

/** One slate per version, re-muxed from `source` without re-encoding and with `comment=<version>` set, so its bytes
 *  and SHA-256 differ from the source's. Each file is put in `serve`\parts\ under its asset name. `runner(args)`
 *  runs ffmpeg and answers its exit code; it is ffmpeg itself unless a test hands in another. Answers
 *  `{ [version]: { asset, sha256, size } }`. */
export async function buildSlates({ source, serve, versions, runner = ffmpegRunner }) {
  const dir = join(serve, 'parts');
  mkdirSync(dir, { recursive: true });
  const slates = {};
  for (const version of versions) {
    const temp = join(dir, `slate-${version}.tmp.mp4`);
    const code = await runner(['-y', '-i', source, '-c', 'copy', '-metadata', `comment=${version}`, temp]);
    if (code !== 0) throw new Stop(`the slate re-mux for ${version} failed (exit ${code})`);
    const bytes = readFileSync(temp);
    const sha256 = createHash('sha256').update(bytes).digest('hex');
    const asset = partAssetName(SLATE, version, sha256);
    renameSync(temp, join(dir, asset));
    slates[version] = { asset, sha256, size: bytes.length };
  }
  return slates;
}

/** The deno this tree pins, for the builds flagged `pinned`. Answers null when `base` already lists `pinned.version`.
 *  Otherwise downloads `pinned.url`, checks the zip against `pinned.sha256`, unzips it, puts `deno.exe` in
 *  `serve`\parts\ under its asset name and answers the part as writeReleaseList lists it, with the exe's own hash
 *  and size. `download(url, dest)` and `unzip(zip, dir)` are replaceable for tests. */
export async function pinnedDeno({ serve, base, pinned = PINNED.deno, download = downloadFile, unzip = extract }) {
  const path = 'yt-dlp/deno.exe';
  const listed = base.parts.find((p) => p.path === path);
  if (listed?.version === pinned.version) return null;
  const dir = join(serve, 'parts');
  mkdirSync(dir, { recursive: true });
  const zip = join(dir, `deno-${pinned.version}.zip`);
  const unzipped = join(dir, `deno-${pinned.version}.unzipped`);
  try {
    await download(pinned.url, zip);
    const got = sha256File(zip);
    if (got !== pinned.sha256) throw new Stop(`${pinned.url} is not the pinned deno: its SHA-256 is ${got}, not ${pinned.sha256}`);
    await unzip(zip, unzipped);
    const bytes = readFileSync(join(unzipped, 'deno.exe'));
    const sha256 = createHash('sha256').update(bytes).digest('hex');
    const asset = partAssetName(path, pinned.version, sha256);
    renameSync(join(unzipped, 'deno.exe'), join(dir, asset));
    return { path, version: pinned.version, sha256, size: bytes.length, asset, update: listed?.update ?? true };
  } finally {
    rmSync(zip, { force: true });
    rmSync(unzipped, { recursive: true, force: true });
  }
}

async function downloadFile(url, dest) {
  const res = await fetch(url, { redirect: 'follow' });
  if (res.status !== 200) throw new Stop(`${url} answered ${res.status}`);
  writeFileSync(dest, Buffer.from(await res.arrayBuffer()));
}

/** dist's own build as the release list's base: its version from package.json, its exe copied to `serve`\base\ and
 *  its exe and parts as dist's manifest lists them. The parts' files stay in `partsDir`, `dist`\parts\, which
 *  assetHost's default folders include. */
export function prepareBase({ dist, serve }) {
  const { version } = JSON.parse(readFileSync(new URL('../../package.json', import.meta.url), 'utf8'));
  const manifest = JSON.parse(readFileSync(join(dist, `streamloop-v${version}.json`), 'utf8'));
  mkdirSync(join(serve, 'base'), { recursive: true });
  copyFileSync(join(dist, exeName(version)), join(serve, 'base', exeName(version)));
  return {
    version,
    exe: { sha256: manifest.exe.sha256, size: manifest.exe.size },
    parts: manifest.parts.map(({ path, version: v, sha256, size, update }) => ({ path, version: v, sha256, size, update })),
    partsDir: join(dist, 'parts'),
  };
}

/** Copies each of `parts` from the first of `partsDirs` that holds its asset to `dest`\<its install path>, the
 *  layout the release build packs into a ZIP. */
export function layOutParts({ parts, partsDirs, dest }) {
  rmSync(dest, { recursive: true, force: true });
  for (const p of parts) {
    const asset = partAssetName(p.path, p.version, p.sha256);
    const from = partsDirs.map((d) => join(d, asset)).find((f) => existsSync(f));
    if (!from) throw new Stop(`no file for the part ${p.path} (${asset}) in ${partsDirs.join(', ')}`);
    const to = join(dest, ...p.path.split('/'));
    mkdirSync(dirname(to), { recursive: true });
    copyFileSync(from, to);
  }
  return dest;
}

/** The assets 3.2.x's updater requires of a release beside its exe, the full ZIP and the exe's checksum, with the
 *  ZIP's checksum that the bridge build writes beside them. */
export const bridgeAssets = (v) => [`streamloop-v${v}.zip`, `streamloop-v${v}.sha256`, `${exeName(v)}.sha256`];

/** The release list a control process reads (STREAMLOOP_TEST_RELEASES), written to `file`: GitHub's shape. Each
 *  build in `ids`, and the base (dist's own build, whose manifest `streamloop.exe install` and repair fetch), has
 *  three assets: its exe, its manifest and the manifest's signature by `key`, or by `signers[id]` for a build named
 *  there. A build in `bridges`, which may be `base` when dist is the bridge, also lists `bridgeAssets`, which must
 *  already be in `serve`\<id>\. No build may share a version with another or with the base. The manifests are
 *  written to `serve`\<id>\ beside the exe; their part urls are `http://127.0.0.1:ASSET_PORT/parts/<asset>`. A build
 *  with `slate: true` lists the re-muxed slate of its version from `slates`; every other part, and the slate of a
 *  build without the flag, is the base's. A build with `pinned: true` lists each part of `pinned` (path, version,
 *  sha256, size) in place of the base's part with that path. `builds` holds each id's `{ sha256, bytes }` as buildVariants answers. */
export function writeReleaseList(file, ids, key, { serve, base, builds, slates = {}, signers = {}, bridges = [], pinned = [] }) {
  for (const id of ids) {
    if (!(id in VARIANTS)) throw new Stop(`${id} is not a test build: ${Object.keys(VARIANTS).join(', ')}`);
    if (!builds?.[id]) throw new Stop(`${id} has no build: build it with buildVariants first`);
  }
  for (const id of bridges) {
    if (id !== 'base' && !ids.includes(id)) throw new Stop(`${id} is a bridge but not on the list`);
    const missing = bridgeAssets(id === 'base' ? base.version : VARIANTS[id].version).filter((f) => !existsSync(join(serve, id, f)));
    if (missing.length) throw new Stop(`the bridge ${id} lacks ${missing.join(', ')} in ${join(serve, id)}`);
  }
  for (const [i, id] of ids.entries()) {
    const twin = ids.slice(0, i).find((other) => VARIANTS[other].version === VARIANTS[id].version);
    if (twin) throw new Stop(`${twin} and ${id} are both v${VARIANTS[id].version}: a release list holds one release per tag`);
    if (VARIANTS[id].version === base.version) throw new Stop(`${id} and the base are both v${base.version}: a release list holds one release per tag`);
  }
  const entry = (id, version, exe, parts) => {
    const { manifest } = buildManifest({ version, exe: { name: exeName(version), ...exe }, parts, previous: null });
    for (const p of manifest.parts) p.url = `http://127.0.0.1:${ASSET_PORT}/parts/${partAssetName(p.path, p.version, p.sha256)}`;
    const bytes = Buffer.from(JSON.stringify(manifest, null, 2));
    const json = `streamloop-v${version}.json`;
    mkdirSync(join(serve, id), { recursive: true });
    writeFileSync(join(serve, id, json), bytes);
    writeFileSync(join(serve, id, `${json}.sig`), (signers[id] ?? key).sign(bytes));
    const files = [exeName(version), json, `${json}.sig`, ...(bridges.includes(id) ? bridgeAssets(version) : [])];
    return { tag_name: `v${version}`, draft: false, prerelease: true, html_url: '', assets: files.map((f) => ({ name: f, browser_download_url: `http://127.0.0.1:${ASSET_PORT}/${id}/${f}` })) };
  };
  const list = ids.map((id) => {
    const { version, slate, pinned: listsPinned } = VARIANTS[id];
    const own = slate ? slates[version] : null;
    if (slate && !own) throw new Stop(`no re-muxed slate for ${id} (${version})`);
    const parts = base.parts.map((p) => {
      const pin = listsPinned ? pinned.find((x) => x.path === p.path) : null;
      if (pin) return { ...p, version: pin.version, sha256: pin.sha256, size: pin.size };
      return own && p.path === SLATE ? { ...p, version, sha256: own.sha256, size: own.size } : p;
    });
    return entry(id, version, { sha256: builds[id].sha256, size: builds[id].bytes }, parts);
  });
  list.push(entry('base', base.version, base.exe, base.parts));
  writeFileSync(file, JSON.stringify(list, null, 2));
  return file;
}

/** Runs `exe install --dir DIR` as a user would, from the temp folder, with `env` added to this process's
 *  environment (the test switches among them); `autostart: false` adds `--no-autostart`. Answers
 *  `{ status, stdout, stderr }`. */
export async function installWithExe(exe, dir, env = {}, { runner = run, autostart = true } = {}) {
  const args = ['install', '--dir', dir, ...(autostart ? [] : ['--no-autostart'])];
  const r = await runner(exe, args, { cwd: tmpdir(), env: { ...process.env, ...env }, encoding: 'utf8', timeout: 600_000 });
  return { status: r.status, stdout: r.stdout ?? '', stderr: r.stderr ?? '' };
}

/** Where assetHost looks for a part: the run's own (the re-muxed slates) and dist's, where the base's parts are. */
export const defaultPartsDirs = (serve) => [join(serve, 'parts'), join(REPO, 'dist', 'parts')];

/** The release host: serves `serve`\<id>\<file> for the test builds and the base, and `/parts/<asset>` from the first
 *  of `partsDirs` that holds it, and pushes each request to `log`. A path with `..` or an unknown id is a 404.
 *  The network faults a run plays: `hold(asset)` keeps that part's answers waiting until the function it returns is
 *  called, logged as `held`; `tamper(asset)` changes the first byte of that part; `cutAfter(bytes)` breaks the answer
 *  off once that many part bytes have gone out and stops listening, as a network that goes away does (`wasCut()`
 *  tells, and `listen` again brings it back). `clearFaults()` lets every hold go and ends the faults. */
export function assetHost(serve, log, { partsDirs = defaultPartsDirs(serve) } = {}) {
  const holds = new Map();
  const tampered = new Set();
  let cut = null;
  const server = http.createServer(async (req, res) => {
    const parts = decodeURIComponent(new URL(req.url, 'http://127.0.0.1').pathname).split('/').filter(Boolean);
    const clean = parts.length === 2 && !parts[1].includes('..') && !/[\\/]/.test(parts[1]);
    let file = null;
    if (clean && (parts[0] in VARIANTS || parts[0] === 'base')) file = join(serve, parts[0], parts[1]);
    else if (clean && parts[0] === 'parts') file = partsDirs.map((d) => join(d, parts[1])).find((f) => existsSync(f)) ?? null;
    const row = { ms: Date.now(), at: iso(), method: req.method, path: req.url };
    if (!file || !existsSync(file)) {
      res.writeHead(404).end();
      log.push({ ...row, status: 404 });
      return;
    }
    const asset = parts[0] === 'parts' ? parts[1] : null;
    if (asset && holds.has(asset)) {
      log.push({ ...row, status: 'held' });
      await holds.get(asset).promise;
    }
    const bytes = statSync(file).size;
    res.writeHead(200, { 'content-length': bytes, 'content-type': 'application/octet-stream' });
    log.push({ ...row, status: 200, bytes });
    const stream = createReadStream(file);
    let first = true;
    stream.on('data', (chunk) => {
      let out = chunk;
      if (first && asset && tampered.has(asset)) {
        out = Buffer.from(chunk);
        out[0] ^= 0xff;
      }
      first = false;
      if (asset && cut && !cut.done) {
        const room = cut.at - cut.sent;
        if (out.length >= room) {
          cut.done = true;
          stream.destroy();
          res.write(out.subarray(0, room), () => {
            res.socket?.destroy();
            server.close();
            server.closeAllConnections();
          });
          log.push({ ...row, status: 'cut', sent: cut.at });
          return;
        }
        cut.sent += out.length;
      }
      if (!res.write(out)) {
        stream.pause();
        res.once('drain', () => stream.resume());
      }
    });
    stream.on('end', () => res.end());
    res.on('close', () => stream.destroy());
  });
  server.hold = (asset) => {
    let release;
    const promise = new Promise((resolve) => { release = resolve; });
    holds.set(asset, { promise, release });
    return () => {
      holds.delete(asset);
      release();
    };
  };
  server.tamper = (asset) => { tampered.add(asset); };
  server.cutAfter = (bytes) => { cut = { at: bytes, sent: 0, done: false }; };
  server.wasCut = () => cut?.done === true;
  server.clearFaults = () => {
    for (const h of holds.values()) h.release();
    holds.clear();
    tampered.clear();
    cut = null;
  };
  return server;
}
