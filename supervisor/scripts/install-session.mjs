// The install and update proof on the dev machine: dist's build installed by `streamloop.exe install` as a user
// installs it, a local release list signed with a throwaway key, and local MediaMTX.
//   node install-session.mjs <run>[,<run>...] | all | build
// Runs, each in a fresh install at %TEMP%\sl3 install Ö that is removed at its end. The spec's action rows:
//   install          I4 (a part that is not what the manifest lists is refused) and I3 (the network cut halfway: the
//                    download stopped), each leaving nothing behind; then the install again, from no config.json: the
//                    config is the built-in default, the app opens on the first-run setup with one keeper and one
//                    control process and no console window, and the wizard's calls take it live (I1); the exe opened
//                    again brings the installed app forward and installs nothing (I5); Settings, Apps and the Start
//                    menu link (I6); the key in no install file.
//   app              R4's checks with the keeper in place of START.bat: one app, keeper, control process and
//                    supervisor (A1); a second start brings the window forward (A2); a killed control process back
//                    10 s later (K1), and an app started in that wait starts no second keeper; the keeper and the
//                    control process killed, a new keeper from the app 30 s later (K3); /api/shutdown ends both for
//                    good (K5); another StreamLoop on the port ends the keeper (K2); forged Host and Origin refused
//                    (A15, A16); Quit ends everything (K4, A7); the Run value's command as logon runs it (I7);
//                    autostart off and on (A9); a start after Quit goes live (A8). The stream stays up through K1,
//                    K3, K5 and K2.
//   update           P1: N+1 (partChange, a new slate) at the planned break, N+2 by Update Now, N+3 while stopped and
//                    N+4 while waiting for Start, each with its own slate: the slate and the exe swapped, the slate
//                    the manifest's, data\manifest.json the release's, the .old files gone within 2 minutes, the
//                    keeper handed over (its PID changed, the control process's did not). The app follows each.
//   rollback         P2: N+1 whose supervisor exits at start, with a new slate: the control process puts the exe and
//                    the slate back, the .bad files stay until the next start, and the next break leaves it alone.
//   rollback-keeper  P3: N+1 whose control process exits at start: the keeper stops N+1's supervisor and puts the
//                    exe and the slate back, [RECOVER] in its log, data\update-rolled-back names N+1, and N starts a
//                    supervisor of its own.
//   parts            P4: N+1's manifest signed by another key stages nothing, and the notice says why. P5: ffmpeg.exe
//                    deleted while StreamLoop is quit: repair shows in /api/status, puts it back, and the stream goes
//                    live.
//   uninstall        U1: uninstall --quiet keeps only app\config.json and data\twitch-auth.json and takes out the Run
//                    value, the link and the entry; U2: an install into that folder keeps them and goes live with no
//                    first-run setup; U3: uninstall --quiet --remove-settings removes the folder.
//   from322          M1: v3.2.2's ZIP from its GitHub release (checksum checked), started by its START.bat with its
//                    app in the tray; its own updater lands the bridge 3.3.0 at the planned break; 3.3.0 confirms
//                    under START.bat, registers, and hands over to a keeper (`detach keeper --after`) with the same
//                    supervisor streaming; START.bat ends; START.bat and README.txt are gone by the next start; then
//                    3.3.1 lands every part that differs (P1). M2: a second 3.2.2 moved by Update Now under a
//                    START.bat left waiting at its pause, so the files stay; Quit, that START.bat closed, then
//                    started again as by hand: it hands over to a keeper and says StreamLoop stopped. With dist
//                    before 3.3.0 the bridge is this branch built as 3.3.0; with dist 3.3.0 it is dist itself, with
//                    dist's own ZIP and checksums; with dist past 3.3.0 the run is SKIPPED, since a 3.2.2 then moves
//                    through the released 3.3.0, which this run does not have.
//   faults           the stage 5 gate's fault checks through POST /debug/fault (STREAMLOOP_DEBUG_FAULTS=1).
//   all              every run above in that order. build: only the test builds.
// N is dist's build (package.json's version); `npm run build:release` first, and again after a change to the crates.
// The release list carries dist's own build as the base, re-signed with the run's key, and the test builds: partChange
// (N+1 with a re-muxed slate), N+2 to N+4 (each with its own slate) and the two broken N+1 builds (the
// test-supervisor-fails or test-control-fails feature, with partChange's slate); from322's list carries the bridge
// (BRIDGE_VERSION in build/manifest.mjs) with the ZIP and checksums that build/prepare-release.js writes, and the
// bridge's .1 with a slate of its own. cargo builds each into target\install-session\<build>\. The exes, manifests
// and parts are served on 127.0.0.1:8791; Discord posts go to a catcher on 127.0.0.1:8790. Every StreamLoop process
// gets the test switches, so nothing reaches the user's own Run value, Settings, Apps entry or Start menu; those are
// read before the first run and after each, and a change stops the session.
// Start it from PowerShell: a job that refuses breakaway (the Bash tool's) puts the supervisor in it.
// Each run prints PASS, FAIL or SKIPPED and writes supervisor\results\install\<run>\results.json. SKIPPED means
// no check failed but one was skipped: a step that opens or activates a window (every install opens the app's) waits
// while a full-screen app is in front, and after 30 min skips that step. from322 is also SKIPPED with dist past
// 3.3.0.
// Ctrl+C or Ctrl+Break tears the run down; a start after a killed run first sweeps what it left.
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync, rmSync, cpSync, readdirSync, statSync, copyFileSync, appendFileSync, unlinkSync, renameSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { join, relative, dirname, basename } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import http from 'node:http';
import net from 'node:net';
import { dailyFiles, EVENTS, PLAYLIST, redact, exeMode, installSandbox, testKeyDeleteArgs } from './lib.mjs';
import {
  run, KEY, INGEST, READ_URL, SUP, sleep, iso, Stop, useOut, note, waitFor, nodeUp, api, nodeStatus, supStatus, waitLive,
  packets, reconnects, runReader, stopReader, resetReader, gapStats, noDrop, packetsAround, sha256File, grepTree, portOpen,
  allProcesses, under, runningFrom, killAll, sweepLeftovers, onInterrupt, interrupted, quickStop, tempFolders, useApiPort,
  VARIANTS, exeName, ASSET_PORT, buildVariants, writeReleaseList, assetHost, discordMessages, makeTestKey, buildSlates, prepareBase,
  installWithExe, pathNoFfmpeg, signalQuit, realMachine, regValue, regValues, regKeyExists, linkTarget, spawn,
  installCensus, windowCensus, closeWindows, windowsOf, fullScreenApp, foregroundGate, runCommandParts, verdictOf, SKIPPED,
  cameToTheFront, endsOnTheQuitLine, startApp, explorerEnv, rawRequest, token, breakawayProbe,
  extract, releaseZip, writeQuietConfig, startBat, layOutParts, defaultPartsDirs, bridgeAssets, configDiff, entryOfInstall, bridgeRole,
} from './install-kit.mjs';
import { partAssetName, BRIDGE_VERSION } from '../../build/manifest.mjs';
import { PART_PATHS } from '../../build/release-layout.js';
import { writeBridge } from '../../build/prepare-release.js';

const REPO = fileURLToPath(new URL('../..', import.meta.url));
/** The key the run's releases are signed with; every StreamLoop process trusts it through STREAMLOOP_TEST_RELEASE_KEY. */
const RELEASE_KEY = makeTestKey();
// Autostart, the Uninstall entry and the Start menu link go to a test key and a temp folder, never the user's own.
const sandbox = installSandbox({ releaseKey: RELEASE_KEY.publicB64 });
const VERSION = JSON.parse(readFileSync(join(REPO, 'package.json'), 'utf8')).version;
const [V1, V2, V3, V4] = ['partChange', 'n2', 'n3', 'n4'].map((id) => VARIANTS[id].version);
/** The test builds the runs list. */
const BUILD_IDS = ['partChange', 'n2', 'n3', 'n4', 'n1-supervisor-fails', 'n1-control-fails'];
/** Where dist's build stands to the bridge, BRIDGE_VERSION: `before` it, `is` it or `past` it (from322 SKIPPED). */
const BRIDGE_ROLE = bridgeRole(VERSION);
/** The release list's id of the bridge 3.2.2's updater lands: dist's own build when dist is the bridge. */
const BRIDGE_ID = BRIDGE_ROLE === 'is' ? 'base' : 'next-minor';
/** from322's test builds: the bridge unless dist is it, and the part change after it. */
const FROM322_IDS = BRIDGE_ROLE === 'is' ? ['next-minor-1'] : ['next-minor', 'next-minor-1'];
const [VM0, VM1] = [BRIDGE_VERSION, VARIANTS['next-minor-1'].version];
/** The release whose ZIP install the from322 run moves, as the box runs it. */
const V322 = '3.2.2';
const DIST = join(REPO, 'dist');
const DIST_EXE = join(DIST, exeName(VERSION));
const RESULTS = join(REPO, 'supervisor', 'results');
const OUT_ROOT = join(RESULTS, 'install');
const WORK = join(RESULTS, 'install-releases');
const SERVE = join(WORK, 'serve');
const ROOT = join(tmpdir(), 'sl3 install Ö');
const DATA = join(ROOT, 'data');
const CONFIG = join(ROOT, 'app', 'config.json');
const EXE = join(ROOT, 'streamloop.exe');
const EXE_OLD = `${EXE}.old`;
const EXE_BAD = `${EXE}.bad`;
const SLATE_PATH = 'supervisor/slate.mp4';
const SLATE = join(ROOT, 'supervisor', 'slate.mp4');
const SLATE_OLD = `${SLATE}.old`;
const SLATE_BAD = `${SLATE}.bad`;
const FFMPEG_PATH = 'ffmpeg/ffmpeg.exe';
const FFMPEG_EXE = join(ROOT, 'ffmpeg', 'ffmpeg.exe');
const UPDATE_DIR = join(ROOT, '_update');
const STAGED = join(UPDATE_DIR, 'streamloop.exe');
const STAGED_RECORD = join(UPDATE_DIR, 'staged.json');
const LANDED = join(UPDATE_DIR, 'landed');
const ROLLED_BACK = join(DATA, 'update-rolled-back');
const STATE_FILE = join(DATA, 'update-state.json');
const WAITING = join(DATA, 'waiting-for-start');
const STOPPED_MARKER = join(DATA, 'stopped-by-user');
const KEEPER_RECORD = join(DATA, 'keeper.json');
const SAVED_MANIFEST = join(DATA, 'manifest.json');
const TWITCH_AUTH = join(DATA, 'twitch-auth.json');
const LOGS = join(ROOT, 'app', 'logs');
const START_BAT = join(ROOT, 'START.bat');
const README = join(ROOT, 'README.txt');
/** v3.2.2's ZIP, kept between sessions; it is fetched only when no copy matches the release's checksum. */
const V322_CACHE = join(RESULTS, 'v322-zip');
/** Where the ZIP is extracted before its streamloop\ folder becomes ROOT. */
const ZIP_STAGE = join(tmpdir(), 'sl3 install zip');
const INSTALL_LOG = join(tmpdir(), 'streamloop-install.log');
const UNINSTALL_LOG = join(tmpdir(), 'streamloop-uninstall.log');
/** The control process's quit line (crates/control/src/app.rs QUIT_LINE). */
const QUIT_LINE = 'Quitting StreamLoop. The stream goes off air.';
const REFUSED = 'Forbidden: requests from a browser are refused';
const NOT_WHAT_IT_LISTS = 'StreamLoop could not be installed: a downloaded file was not what this release lists, so it was not used.';
const DOWNLOAD_STOPPED = 'StreamLoop could not be installed: the download stopped. Check the internet connection.';
const NOT_SIGNED = 'The download failed: it was not signed by StreamLoop. It is tried again at the next check.';
const RECOVER = '[RECOVER] The updated StreamLoop stopped before it was confirmed, so the previous version is back.';
/** The keeper's lines as it stops the new version's supervisor before its rollback (keeper.rs `stop_supervisor`). */
const KEEPER_STOPPING = "Stopping the stream of the updated StreamLoop, so the previous version's files can be put back.";
const KEEPER_STOPPED = 'The stream has stopped.';
/** How soon after the new control process answers the app must run the version it reports. */
const FOLLOW_WITHIN_MS = 10_000;
/** How long the control process retries removing a held `.old` after the confirmation. */
const OLD_GONE_WITHIN_MS = 120_000;
/** The keeper's wait before it starts the control process again. */
const KEEPER_RESTART_MS = 10_000;
/** The app starts a keeper once nothing has answered for 30 s; K3 allows 45 s for the keeper and the control process. */
const NEW_KEEPER_WITHIN_MS = 45_000;
/** The earliest K3's new keeper can come: the 30 s count from the app's last answer, which can be one 5 s tray poll
 *  before the kill, less 1 s for when the kill is timed. */
const NEW_KEEPER_AFTER_MS = 30_000 - 5_000 - 1_000;
const CATCHER_PORT = 8790;
const WEBHOOK = `http://127.0.0.1:${CATCHER_PORT}/webhook/install`;
const BREAK_AT_S = 300;
/** The confirmation window (landing.rs CONFIRM_WITHIN). */
const CONFIRM_MS = 180_000;
/** How long a stop of the supervisor waits for a `launch` helper still running (landing.rs LAUNCH_EXIT_WAIT). */
const LAUNCH_EXIT_WAIT_MS = 10_000;

const RUNS = { install: runInstall, app: runApp, update: runUpdate, rollback: runRollback, 'rollback-keeper': runRollbackKeeper, parts: runParts, uninstall: runUninstall, from322: runFrom322, faults: runFaults };

const readJson = (file) => { try { return JSON.parse(readFileSync(file, 'utf8').replace(/^﻿/, '')); } catch { return null; } };
const readText = (file) => { try { return readFileSync(file, 'utf8'); } catch { return null; } };
const sha = (text) => createHash('sha256').update(text).digest('hex');
const shaOrNull = (file) => { try { return sha256File(file); } catch { return null; } };
let apiBase = '';
async function getJson(path, timeoutMs = 3000) {
  try {
    const res = await fetch(apiBase + path, { signal: AbortSignal.timeout(timeoutMs) });
    return res.ok ? await res.json() : null;
  } catch { return null; }
}
const updStatus = () => getJson('/update/status');
const timeline = async () => (await getJson('/events', 5000)) ?? [];
const supQuick = async (timeoutMs = 1500) => { try { return await (await fetch(`${SUP}/status`, { signal: AbortSignal.timeout(timeoutMs) })).json(); } catch { return null; } };

/** A step that cannot run without opening a window while a full-screen app stayed in front, or from322 with dist
 *  past the bridge: the run ends SKIPPED. */
class Skip extends Stop {}

// processes of the install

const IN_TEMP = tempFolders(['sl3 install ']);
const underS = () => runningFrom([ROOT], IN_TEMP);
const mode = (p) => p.mode ?? exeMode(p.CommandLine);
const isCore = (p) => p.Name === 'streamloop.exe' && mode(p) === 'supervisor';
const isControl = (p) => p.Name === 'streamloop.exe' && mode(p) === 'control';
const isCheck = (p) => p.Name === 'streamloop.exe' && mode(p) === 'check';
const cores = async () => (await underS()).filter(isCore);
const brief = (p) => ({ pid: p.ProcessId, name: p.Name, mode: mode(p) });

async function exeVersion(exe = EXE) {
  const r = await run(exe, ['--version'], { cwd: tmpdir(), encoding: 'utf8', timeout: 10_000 });
  return r.status === 0 ? r.stdout.trim() : `exit ${r.status}`;
}

let BUILT = {};
let BASE = null;
let SLATES = {};
const baseSlate = () => BASE.parts.find((p) => p.path === SLATE_PATH);
const assetOf = (part) => partAssetName(part.path, part.version, part.sha256);
const versionOf = (id) => (id === 'base' ? VERSION : VARIANTS[id].version);
const exeShaOf = (id) => (id === 'base' ? BASE.exe.sha256 : BUILT[id].sha256);
/** The manifest the release list serves for `id` (or `base`), as its bytes and parsed. */
function servedManifest(id) {
  const bytes = readFileSync(join(SERVE, id, `streamloop-v${versionOf(id)}.json`));
  return { bytes, manifest: JSON.parse(bytes) };
}
const slateOf = (id) => servedManifest(id).manifest.parts.find((p) => p.path === SLATE_PATH);

/** The list a run's StreamLoop reads, as releases-<name>.json in the run's work folder; the base is always on it. */
const writeReleases = (name, ids, { signers = {}, bridges = [] } = {}) => writeReleaseList(join(WORK, `releases-${name}.json`), ids, RELEASE_KEY, { serve: SERVE, base: BASE, builds: BUILT, slates: SLATES, signers, bridges });

// the local release host and the Discord catcher

const assetLog = [];
const assetServer = assetHost(SERVE, assetLog);
const fetchedSince = (ms) => assetLog.filter((a) => a.ms >= ms).map((a) => `${a.status} ${a.path}`);
/** The parts fetched since `ms`, by asset name. */
const partsFetchedSince = (ms) => assetLog.filter((a) => a.ms >= ms && a.status === 200 && a.path.startsWith('/parts/')).map((a) => a.path.slice('/parts/'.length));
const listenAssets = () => new Promise((resolve) => assetServer.listen(ASSET_PORT, '127.0.0.1', resolve));

const alerts = [];
let runOut = join(OUT_ROOT, 'session');
const catcher = http.createServer((req, res) => {
  let body = '';
  req.on('data', (c) => { body += c; });
  req.on('end', () => {
    let embed = {};
    try { embed = JSON.parse(body || '{}').embeds?.[0] ?? {}; } catch { /* not json */ }
    const { heldBack, messages } = discordMessages(String(embed.description ?? ''));
    const row = { ms: Date.now(), at: iso(), title: embed.title, color: embed.color, footer: embed.footer?.text, heldBack, messages };
    alerts.push(row);
    appendFileSync(join(runOut, 'catcher.jsonl'), `${JSON.stringify(row)}\n`);
    res.writeHead(204).end();
  });
});
const messagesSince = (ms, to = Infinity) => alerts.filter((a) => a.ms >= ms && a.ms <= to).flatMap((a) => a.messages);
const criticalsSince = (ms) => messagesSince(ms).filter((m) => m.startsWith('**CRITICAL:**'));

// the install

let API_PORT = 7654;
/** What every StreamLoop process of the run gets on top of this process's environment, the sandbox's switches among
 *  them: the install passes it to the app, the app to the keeper, the keeper to the control process. */
let runEnv = {};

/** `app\config.json` before the install, from the repo's example (the exe's built-in default) with the port, no yt-dlp
 *  self-update and the update checks on only for a run that lands updates. The install keeps a config it finds. */
function plantConfig(overrides = {}) {
  const c = JSON.parse(readFileSync(join(REPO, 'config.example.json'), 'utf8'));
  Object.assign(c, { port: API_PORT, autoUpdateYtdlp: false, autoUpdateCheck: false }, overrides);
  mkdirSync(dirname(CONFIG), { recursive: true });
  writeFileSync(CONFIG, JSON.stringify(c, null, 2));
}

/** `streamloop.exe install` from dist into ROOT, as a user runs it; the app it starts starts the keeper, and the
 *  wizard's calls take it live. Every install opens the app's window, so it goes through the foreground gate and a
 *  skipped gate ends the run SKIPPED. `plant: false` starts with no config.json; `fresh: false` installs into what
 *  ROOT holds; `autostart: false` installs with --no-autostart; `before` runs on the folder before the install. */
async function install(r, { env = {}, label, updates = false, plant = true, fresh = true, autostart = true, before = null }) {
  const shown = await gate(r, `${label}: the install opens the app's window`);
  if (!shown) throw new Skip(`${label}: the install opens the app's window, and a full-screen app stayed in front`);
  // A run that lists its own releases passes the list; one named after the run would be written over here.
  runEnv = { PATH: pathNoFfmpeg(), ...env, STREAMLOOP_TEST_RELEASES: env.STREAMLOOP_TEST_RELEASES ?? writeReleases(label, []) };
  if (fresh) rmSync(ROOT, { recursive: true, force: true, maxRetries: 5, retryDelay: 1000 });
  if (plant) plantConfig({ autoUpdateCheck: updates });
  if (before) await before();
  const i = r.install = { label, shown, planted: plant, fresh };
  const t0 = Date.now();
  const res = await installWithExe(DIST_EXE, ROOT, runEnv, { autostart });
  // What the release host serves from here on is the installed StreamLoop's, not the install's.
  i.tInstalled = Date.now();
  i.installMs = i.tInstalled - t0;
  i.exit = res.status;
  i.stdout = res.stdout.trim().split(/\r?\n/);
  i.stderr = res.stderr.trim();
  i.configText = readText(CONFIG);
  copyEvidence(INSTALL_LOG, `install-${label}.log`);
  if (res.status !== 0) throw new Stop(`${label}: streamloop.exe install exited ${res.status}: ${i.stderr}`);
  r.installed = true;
  KNOWN_EXES.set(sha256File(EXE), VERSION);
  i.controlUpMs = await nodeUp(`${label}: the control process the app's keeper started`);
  const first = await nodeStatus();
  i.firstRun = first?.firstRun ?? null;
  i.streamBeforeWizard = first?.stream?.state ?? null;
  i.beforeWizard = snapBrief(await installSnapshot());
  if (i.firstRun) await wizard(i);
  const live = await waitLive(`live after the install (${label})`);
  if (!live.value) throw new Stop(`${label} did not go live after the install`);
  i.toLiveMs = live.ms;
  i.installToLiveMs = Date.now() - t0;
  runReader();
  note('installed and live', i);
  return i;
}

/** The wizard's calls in its order: config, the system check and its settings, then Finish (key first). */
async function wizard(i) {
  const cfg = (await api('GET', '/config')).json;
  const check = await api('POST', '/setup-check/run');
  i.setupCheck = { status: check.status, encoder: check.json?.encoder ?? null, cacheMb: check.json?.cache?.recommendedMb ?? null, failedDeps: check.json?.dependencies?.filter((d) => !d.ok).map((d) => d.name) ?? null };
  const picked = { cacheBudgetMb: check.json?.cache?.recommendedMb };
  if (check.json?.encoder?.works) picked.encoder = check.json.encoder.chosen;
  const patch = Object.fromEntries(Object.entries(picked).filter(([k, v]) => v !== undefined && cfg?.supervisor?.[k] !== v));
  i.setupSave = Object.keys(patch).length ? { patch, status: (await api('POST', '/config', { supervisor: patch })).status } : 'nothing differed';
  i.keyStatus = (await api('POST', '/stream-key', { key: KEY })).status;
  i.saveStatus = (await api('POST', '/config', { playlists: [{ id: PLAYLIST }], discord: { webhookUrl: WEBHOOK }, supervisor: { ingestUrl: INGEST } })).status;
}

function configFacts() {
  const text = readText(CONFIG) ?? '';
  const c = readJson(CONFIG);
  return { sha256: sha(text), playlist: c?.playlists?.[0]?.id ?? null, ingest: c?.supervisor?.ingestUrl ?? null, encoder: c?.supervisor?.encoder ?? null, keyBlobSha256: sha(c?.supervisor?.streamKeyProtected ?? ''), keySet: Boolean(c?.supervisor?.streamKeyProtected), port: c?.port ?? null };
}

/** The update files, the supervisor and control processes, the versions. */
async function snapshot() {
  const procs = await underS();
  const s = await supStatus();
  const u = await updStatus();
  return {
    exeVersion: await exeVersion(), supervisorVersion: s?.version ?? null, encoderAlive: s?.encoder?.alive ?? null, uptimeS: s?.encoder?.uptimeS ?? null,
    currentVersion: u?.currentVersion ?? null, updateStatus: u?.status ?? null, notice: u?.notice ?? null,
    cores: procs.filter(isCore).map(brief), controls: procs.filter(isControl).map(brief),
    files: fileFlags(), config: configFacts(), stream: (await nodeStatus())?.stream?.state ?? null,
  };
}
const partFile = (path) => join(ROOT, ...path.split('/'));
const fileFlags = () => ({
  old: existsSync(EXE_OLD), bad: existsSync(EXE_BAD), slateOld: existsSync(SLATE_OLD), slateBad: existsSync(SLATE_BAD),
  partsOld: PART_PATHS.filter((p) => existsSync(`${partFile(p)}.old`)).length,
  update: existsSync(UPDATE_DIR), staged: existsSync(STAGED_RECORD), landed: existsSync(LANDED), rolledBack: existsSync(ROLLED_BACK),
  startBat: existsSync(START_BAT), readme: existsSync(README),
});
/** The keeper's record as the watch keeps it: which keeper, of which version, holds which control process. */
const keeperFacts = () => {
  const k = readJson(KEEPER_RECORD);
  return k && { keeperPid: k.keeperPid, version: k.version, controlPid: k.controlPid ?? null, holdsControl: k.holdsControl, lastExit: k.lastExit ?? null };
};

// watching an update: every loop records a value only when it changes, with the time

/** SHA-256 of each exe a run can install, with its version: the installed N and the test builds. */
const KNOWN_EXES = new Map();
/** streamloop.exe's file identity (its file index) and the version of the exe behind it, hashed once per file. */
const exeVersions = new Map();
function exeIdentity() {
  let ino;
  try { ino = String(statSync(EXE, { bigint: true }).ino); } catch { return null; }
  if (!exeVersions.has(ino)) {
    // A file half way through a rename cannot be read; the next look hashes it.
    try { exeVersions.set(ino, KNOWN_EXES.get(sha256File(EXE)) ?? null); } catch { return { ino, version: null }; }
  }
  return { ino, version: exeVersions.get(ino) };
}

/** The update watch. Besides the rows it keeps the SHA-256 of each `.bad` file the first time it is seen, since the
 *  next start removes them. */
function startWatch() {
  const w = { t0: Date.now(), rows: [], uptimes: [], bad: {}, stop: false };
  const push = (kind, v) => {
    const last = w.rows.findLast((x) => x.kind === kind);
    if (!last || JSON.stringify(last.v) !== JSON.stringify(v)) w.rows.push({ t: Date.now(), kind, v });
  };
  const loop = async (fn) => { while (!w.stop) { await fn(); await sleep(250); } };
  w.done = Promise.all([
    loop(async () => {
      const st = readJson(STATE_FILE);
      push('state', st ? { step: st.step, result: st.result, to: st.to, reason: st.reason ?? null } : null);
      const flags = fileFlags();
      push('files', flags);
      push('exe', exeIdentity());
      push('keeper', keeperFacts());
      for (const [name, file, on] of [['exe', EXE_BAD, flags.bad], ['slate', SLATE_BAD, flags.slateBad]]) {
        if (on && !w.bad[name]) { const h = shaOrNull(file); if (h) w.bad[name] = { t: Date.now(), sha256: h }; }
      }
    }),
    loop(async () => {
      const s = await supQuick();
      push('sup', s ? { version: s.version ?? null, state: s.state ?? null, alive: s.encoder?.alive ?? null } : null);
      if (s?.encoder?.uptimeS != null) w.uptimes.push({ t: Date.now(), s: s.encoder.uptimeS });
    }),
    loop(async () => {
      const u = await getJson('/update/status', 1500);
      push('control', u ? { status: u.status, current: u.currentVersion } : null);
    }),
  ]);
  return w;
}
async function endWatch(w) {
  if (!w) return null;
  w.stop = true;
  await w.done;
  return w;
}
/** The value of `kind` at time `t`: the last change at or before it. */
function valueAt(w, kind, t) {
  let v;
  for (const r of w.rows) { if (r.t > t) break; if (r.kind === kind) v = r.v; }
  return v;
}
/** The first time at or after `from` that `kind` satisfies `pred`, or null. */
function when(w, kind, from, pred) {
  if (pred(valueAt(w, kind, from) ?? null)) return from;
  return w.rows.find((r) => r.t > from && r.kind === kind && pred(r.v ?? null))?.t ?? null;
}
const uptimeBefore = (w, t) => w.uptimes.filter((u) => u.t <= t).at(-1)?.s ?? null;
const rel = (t, t0) => (t === null || t0 === null ? null : t - t0);

// the 409 probe: two changing routes, each with a body it refuses, so they answer 409 while an update runs
// and 400 otherwise, and change nothing either way

const PROBE_ROUTES = [
  { path: '/player/jump', body: '{}' },
  { path: '/config', body: '{"ytdlCookiesFromBrowser":0}' },
];
/** The probes running now, stopped by runOne when a run ends early. */
const PROBES = new Set();
function startProbe() {
  const p = { rows: [], stop: false };
  PROBES.add(p);
  let tok = '';
  let version = null;
  const post = (route) => fetch(`${apiBase}${route.path}`, { method: 'POST', headers: { 'x-api-token': tok, 'content-type': 'application/json' }, body: route.body, signal: AbortSignal.timeout(2000) });
  p.done = (async () => {
    for (let i = 0; !p.stop; i += 1) {
      const route = PROBE_ROUTES[i % PROBE_ROUTES.length];
      const before = readJson(STATE_FILE)?.result ?? null;
      let status = 0;
      try {
        let res = await post(route);
        // a new token means a new control process: note which version it is
        if (res.status === 403) {
          await res.text();
          tok = (await getJson('/token', 2000))?.token ?? '';
          version = (await getJson('/update/status', 2000))?.currentVersion ?? null;
          res = await post(route);
        }
        status = res.status;
        await res.text();
      } catch { status = 0; }
      const after = readJson(STATE_FILE)?.result ?? null;
      p.rows.push({ t: Date.now(), route: route.path, status, version, before, after });
      await sleep(250);
    }
  })();
  return p;
}
/** The routes refuse from the landing's first step, and update-state.json reads running a few ms later, after the
 *  timeline line and the Discord notice: a 409 that close before the file's `startedAt` is the landing's. */
const LEADING_EDGE_MS = 50;

/** `by` names the version whose control process must have answered at least one probe while the update ran. */
async function endProbe(p, { by = null } = {}) {
  if (!p) return null;
  p.stop = true;
  PROBES.delete(p);
  await p.done;
  const startedAt = Date.parse(readJson(STATE_FILE)?.startedAt ?? '');
  const answered = p.rows.filter((x) => x.status !== 0);
  const during = answered.filter((x) => x.before === 'running' && x.after === 'running');
  const leading = answered.filter((x) => x.status === 409 && x.before !== 'running' && x.after !== 'running'
    && x.t >= startedAt - LEADING_EDGE_MS && x.t <= startedAt + 5);
  const outside = answered.filter((x) => x.before !== 'running' && x.after !== 'running' && !leading.includes(x));
  const count = (rows) => Object.fromEntries(PROBE_ROUTES.map((r) => [r.path, rows.filter((x) => x.route === r.path).length]));
  const byVersion = {};
  for (const x of during) byVersion[x.version] = (byVersion[x.version] ?? 0) + 1;
  return {
    probes: p.rows.length, during: during.length, during409: during.filter((x) => x.status === 409).length, duringByRoute: count(during), duringByVersion: byVersion,
    leading: leading.map((x) => ({ route: x.route, version: x.version, msBeforeStartedAt: startedAt - x.t })),
    outside: outside.length, outside400: outside.filter((x) => x.status === 400).length,
    outsideOther: outside.filter((x) => x.status !== 400).map((x) => ({ t: new Date(x.t).toISOString(), route: x.route, status: x.status, version: x.version, before: x.before, after: x.after })),
    statuses: [...new Set(answered.map((x) => `${x.route} ${x.status}`))],
    ok: during.length > 0 && during.every((x) => x.status === 409) && outside.every((x) => x.status === 400)
      && PROBE_ROUTES.every((r) => during.some((x) => x.route === r.path)) && (by === null || (byVersion[by] ?? 0) > 0),
  };
}

/** Waits for `id` staged (staged.json written last, since `since`: a control process killed after its staging leaves
 *  one, which the next attempt clears) with the status idle and the offer up. `fetched` lists what the release host
 *  served since `since`. */
async function waitStaged(id, since, timeoutMs = 240_000) {
  const v = VARIANTS[id].version;
  const writtenSince = () => { try { return statSync(STAGED_RECORD).mtimeMs >= since; } catch { return false; } };
  const got = await waitFor(`${v} staged`, async () => {
    const u = await updStatus();
    return writtenSince() && u?.status === 'idle' && u.updateAvailable && u.latestVersion === v ? u : null;
  }, timeoutMs, 1000);
  const s = await supStatus();
  const slate = slateOf(id);
  const stagedSlate = join(UPDATE_DIR, 'parts', ...SLATE_PATH.split('/'));
  return {
    ms: got.ms, status: got.value?.status ?? null, latestVersion: got.value?.latestVersion ?? null, notice: got.value?.notice ?? null, downloadMb: got.value?.downloadMb ?? null,
    stagedSha256Matches: existsSync(STAGED) && sha256File(STAGED) === BUILT[id].sha256, stagedSlateMatches: shaOrNull(stagedSlate) === slate.sha256,
    stagedRecord: readJson(STAGED_RECORD), uptimeS: s?.encoder?.uptimeS ?? null,
    fetched: fetchedSince(since), parts: partsFetchedSince(since),
  };
}
/** The staging fetched the exe, the manifest and its signature of `id`, and of the parts exactly `assets`. */
function fetchedTheExeAnd(staged, id, assets) {
  const v = VARIANTS[id].version;
  const got = (f) => staged.fetched.includes(`200 /${id}/${f}`);
  return got(exeName(v)) && got(`streamloop-v${v}.json`) && got(`streamloop-v${v}.json.sig`)
    && JSON.stringify([...staged.parts].sort()) === JSON.stringify([...assets].sort());
}
/** fetchedTheExeAnd with `id`'s new slate the only part. */
const fetchedTheExeAndTheSlate = (staged, id) => fetchedTheExeAnd(staged, id, [assetOf(slateOf(id))]);

/** One landing from its first step to the result the next control process records for it. */
async function followLanding(w, to, { from = w.t0, onAir = true, label }) {
  const started = await waitFor(`the landing of ${to} (${label})`, async () => when(w, 'state', from, (v) => v?.to === to && v.result === 'running' && v.step !== 'download'), (BREAK_AT_S + 240) * 1000, 250);
  if (started.value === null) throw new Stop(`${to} did not start landing (${label})`);
  const tStart = started.value;
  const ended = await waitFor(`the result of ${to} (${label})`, async () => when(w, 'state', tStart, (v) => v?.to === to && v.result !== 'running'), CONFIRM_MS + 240_000, 500);
  const tResult = ended.value;
  const result = tResult === null ? null : valueAt(w, 'state', tResult);
  await nodeUp(`after the landing of ${to}`, 60_000).catch(() => null);
  return { tStart, tResult, result, uptimeAtStart: uptimeBefore(w, tStart), onAir };
}

/** The keeper running now, from a census: its PID, exe and command line. */
async function keeperNow() {
  const k = installCensus(await underS()).keepers;
  return k.length === 1 ? { pid: k[0].ProcessId, exe: k[0].ExecutablePath, cmd: k[0].CommandLine } : { count: k.length, pids: k.map((p) => p.ProcessId) };
}

/** P1's checks after the landing of `id` (version `to`) that began at `L.tStart`: the slate and each of `paths` the
 *  manifest lists, the saved manifest the release's, the `.old` files gone within 2 minutes of the confirmation, and
 *  the keeper handed over: from the first answer after the confirmation on, the control process's PID stays while a
 *  keeper started from the new exe (`--adopt` that PID) replaces `keeperBefore`. */
async function partsLanded(w, id, to, L, keeperBefore, slateBefore, { paths = [SLATE_PATH] } = {}) {
  const tOk = when(w, 'state', L.tStart, (v) => v?.to === to && v.result === 'ok');
  const olds = [EXE_OLD, ...PART_PATHS.map((p) => `${partFile(p)}.old`)];
  const goneWait = await waitFor(`the .old files gone after ${to}`, async () => (olds.every((f) => !existsSync(f)) ? true : null), OLD_GONE_WITHIN_MS + 20_000, 500);
  const tGone = tOk === null ? null : when(w, 'files', tOk, (v) => v && !v.old && !v.slateOld && !v.partsOld);
  // The control process the old keeper started after the landing's exited, as its record names it: the watch's loops
  // see the record and the API a few hundred ms apart, so the record is read for the first other PID.
  const landingControl = valueAt(w, 'keeper', L.tStart)?.controlPid ?? null;
  const tRecorded = when(w, 'keeper', L.tStart, (v) => v?.controlPid != null && v.controlPid !== landingControl);
  const controlAtAnswer = tRecorded === null ? null : valueAt(w, 'keeper', tRecorded).controlPid;
  const handed = await waitFor(`the keeper of ${to}`, async () => {
    const k = readJson(KEEPER_RECORD);
    return k && k.keeperPid !== keeperBefore && k.version === to && k.holdsControl ? k : null;
  }, 60_000, 500);
  const tHandover = tOk === null ? null : when(w, 'keeper', tOk, (v) => v && v.keeperPid !== keeperBefore && v.version === to);
  const keeper = await keeperNow();
  const controls = (await underS()).filter(isControl).map((p) => p.ProcessId);
  const slate = slateOf(id);
  const saved = readText(SAVED_MANIFEST);
  const listed = servedManifest(id).manifest.parts;
  const x = {
    confirmedMs: rel(tOk, L.tStart), oldGoneAfterConfirmMs: rel(tGone, tOk), handoverAfterConfirmMs: rel(tHandover, tOk),
    keeperBefore, keeper, controlAfterTheLanding: controlAtAnswer, controlsNow: controls, record: handed.value,
    slateSha256: shaOrNull(SLATE), slateListed: slate.sha256, slateBefore,
    parts: paths.map((p) => ({ path: p, sha256: shaOrNull(partFile(p)), listed: listed.find((l) => l.path === p)?.sha256 ?? null })),
  };
  x.checks = {
    slateIsTheManifests: x.slateSha256 === slate.sha256 && slate.sha256 !== slateBefore,
    partsAreTheManifests: x.parts.every((p) => p.listed !== null && p.sha256 === p.listed),
    exeIsTheBuild: shaOrNull(EXE) === BUILT[id].sha256,
    savedManifestIsTheReleases: saved !== null && saved === servedManifest(id).bytes.toString('utf8'),
    oldFilesGoneWithin2Min: goneWait.value === true && tGone !== null && tGone - tOk <= OLD_GONE_WITHIN_MS,
    keeperHandedOver: handed.value !== null && keeper.pid === handed.value.keeperPid && keeper.pid !== keeperBefore
      && String(keeper.exe ?? '').toLowerCase() === EXE.toLowerCase() && new RegExp(`--adopt ${controlAtAnswer}\\b`).test(keeper.cmd ?? ''),
    controlProcessKept: controlAtAnswer !== null && JSON.stringify(controls) === JSON.stringify([controlAtAnswer]) && handed.value?.controlPid === controlAtAnswer,
  };
  note(`the parts and the keeper after ${to}`, x);
  return x;
}

/** The checks every on-air landing shares, with the stream gap the reader saw. With `app` ({ ctx, windowOpen }),
 *  also that the app follows. */
async function onAirLanding(r, w, probe, to, label, before, app = null) {
  const L = await followLanding(w, to, { label });
  const tLive = await waitFor(`${to} on air (${label})`, async () => when(w, 'sup', L.tStart, (v) => v?.version === to && v.alive === true), 120_000, 500);
  const live = await waitLive(`live on ${to} (${label})`, 120_000);
  const tFilesGone = (await waitFor(`the update files gone (${label})`, async () => when(w, 'files', L.tStart, (v) => v && !v.landed && !v.update), CONFIRM_MS, 500)).value;
  await sleep(20_000);
  const p = await endProbe(probe);
  const tStop = when(w, 'sup', L.tStart, (v) => v === null);
  const tOldGone = when(w, 'control', L.tStart, (v) => v === null);
  const tNewControl = tOldGone === null ? null : when(w, 'control', tOldGone, (v) => v?.current === to);
  const after = await snapshot();
  const gapWindow = gapStats(L.tStart - 5000, (tLive.value ?? Date.now()) + 15_000);
  const steady = gapStats(Date.now() - 15_000, Date.now());
  const tl = (await timeline()).map((e) => e.message);
  const said = messagesSince(L.tStart - 10_000);
  const x = {
    times: { uptimeAtLandingS: L.uptimeAtStart, supervisorStoppedMs: rel(tStop, L.tStart), oldControlGoneMs: rel(tOldGone, L.tStart), newControlMs: rel(tNewControl, L.tStart),
      newVersionLiveMs: rel(tLive.value, L.tStart), resultMs: rel(L.tResult, L.tStart), filesGoneMs: rel(tFilesGone, L.tStart) },
    L, result: L.result, gap: gapWindow, steadyAfter: steady, probe: p, after, liveMs: live.ms,
    timeline: tl.filter((m) => /StreamLoop|supervisor/i.test(m)).slice(-12), discord: said,
  };
  x.checks = {
    confirmed: L.result?.result === 'ok' && L.result?.to === to,
    versionsAreNew: after.exeVersion === to && after.supervisorVersion === to && after.currentVersion === to,
    configAndKeyKept: after.config.sha256 === before.config.sha256 && after.config.keyBlobSha256 === before.config.keyBlobSha256 && after.config.keySet,
    updateFilesGoneWithin180s: tFilesGone !== null && tFilesGone - L.tStart <= CONFIRM_MS && !after.files.update && !after.files.landed,
    oneSupervisorOneControl: after.cores.length === 1 && after.controls.length === 1,
    liveAgainSteady: live.value !== null && stayedUp(steady, `${label} after ${to}`),
    changingRoutes409WhileLanding: p.ok,
    timelineSaysInstallingAndUpdated: tl.includes(`Installing StreamLoop ${to}. The stream restarts.`) && tl.includes(`Updated to StreamLoop ${to}.`),
    discordGotInstalling: said.includes(`Recovery action: **Installing StreamLoop ${to}. The stream restarts.**`),
    noCriticalAlert: !said.some((m) => m.startsWith('**CRITICAL:**')),
  };
  if (app) {
    x.app = await appFollowed(w, app.ctx, { from: tNewControl, version: to, label, windowOpen: app.windowOpen });
    Object.assign(x.checks, x.app.checks);
  }
  note(`${label}: landing of ${to}`, x);
  return x;
}

// the app: started as Explorer starts it, followed across updates, and the windows it shows

/** A step that opens or activates a window waits while a full-screen app is in front; false when it was skipped. */
async function gate(r, label) {
  const g = await foregroundGate({ label });
  (r.gates ??= []).push({ label, state: g.state, waitedMs: g.waitedMs, looks: g.looks, foreground: g.foreground });
  if (g.state === SKIPPED) note(`${label}: SKIPPED, a full-screen app stayed in front for 30 min`, g.foreground);
  return g.state !== SKIPPED;
}
/** A check that needs a window on screen: SKIPPED when its gate skipped the window. */
const onScreen = (shown, value) => (shown ? Boolean(value) : SKIPPED);

/** streamloop.exe started as Explorer starts it, with the run's environment. */
async function openApp(label, args = [], exe = EXE) {
  const t = Date.now();
  const pid = await startApp(exe, args, explorerEnv(runEnv));
  note(`app started (${label})`, { pid, args, exe });
  if (pid === null) throw new Stop(`the app did not start (${label})`);
  return { pid, t };
}

/** The install's processes by role, and the shown windows they own; a console host counts as its client's. */
async function installSnapshot() {
  const all = await allProcesses();
  const inst = under(all, [ROOT], IN_TEMP);
  const pids = inst.map((p) => p.ProcessId);
  const hosts = all.filter((p) => /^(conhost|openconsole)\.exe$/i.test(p.Name ?? '') && pids.includes(p.ParentProcessId)).map((p) => p.ProcessId);
  const roles = installCensus(inst);
  const census = await windowCensus();
  const windows = windowsOf(census, [...pids, ...hosts])
    .map((w) => ({ hwnd: w.hwnd, pid: w.pid, title: w.title, className: w.className, owner: inst.find((p) => p.ProcessId === w.pid)?.Name ?? 'console host' }));
  const fg = census.foreground;
  return {
    t: Date.now(), counts: { ...roles.counts, keepers: roles.keepers.length }, roles, appPids: roles.apps.map((p) => p.ProcessId), windows,
    foreground: fg && { pid: fg.pid, name: fg.name, title: fg.title }, censusError: census.error ?? null,
  };
}
/** A snapshot as the results keep it. */
const snapBrief = (s) => ({ counts: s.counts, appPids: s.appPids, apps: s.roles.apps.map((p) => ({ pid: p.ProcessId, created: p.created, cmd: p.CommandLine })),
  keepers: s.roles.keepers.map((p) => ({ pid: p.ProcessId, cmd: p.CommandLine })), controls: s.roles.controls.map((p) => p.ProcessId),
  supervisors: s.roles.supervisors.map((p) => p.ProcessId), startBats: s.roles.startBats.map((p) => p.ProcessId),
  windows: s.windows, foreground: s.foreground, censusError: s.censusError });
const appWindows = (snap, pid) => snap.windows.filter((w) => w.pid === pid);
/** One app, one keeper, one control process, one supervisor, and no START.bat. */
const oneOfEach = (s) => s.counts.apps === 1 && s.counts.keepers === 1 && s.counts.controls === 1 && s.counts.supervisors === 1 && s.counts.startBats === 0;
const pidsOf = (s, role) => s.roles[role].map((p) => p.ProcessId);

/** POST /api/quit as the app sends it: its token in X-API-Token and no body (crates/ui/src/api/http.rs). */
async function quitAsTheApp() {
  const tok = (await getJson('/token', 2000))?.token ?? token;
  try {
    const res = await fetch(`${apiBase}/quit`, { method: 'POST', headers: { 'X-API-Token': tok }, signal: AbortSignal.timeout(10_000) });
    const text = await res.text();
    let json = null;
    try { json = JSON.parse(text); } catch { /* not json */ }
    return { status: res.status, json };
  } catch (err) { return { status: 0, json: null, error: String(err) }; }
}

/** The app's Quit from outside: POST /api/quit as the app sends it, then, once the port has closed, the install's
 *  quit event, which ends the app as its own Quit does. Answers when nothing of the install runs. */
async function quitAndEnd(label) {
  const t = Date.now();
  const quit = await quitAsTheApp();
  const closed = await waitFor(`the port to close (${label})`, async () => ((await portOpen(API_PORT)) ? null : true), 60_000, 500);
  const tClosed = Date.now();
  const appsAtClose = installCensus(await underS()).apps.map((p) => p.ProcessId);
  const othersAtClose = (await underS()).filter((p) => !appsAtClose.includes(p.ProcessId));
  const signalled = await signalQuit(ROOT);
  const gone = await waitFor(`nothing of the install left (${label})`, async () => ((await underS()).length === 0 ? true : null), 60_000, 500);
  const x = {
    quit: quit.status, body: quit.json, portClosedMs: closed.value ? tClosed - t : null, appsWhenThePortClosed: appsAtClose,
    othersWhenThePortClosed: othersAtClose.map((p) => `${p.Name} ${p.ProcessId} ${mode(p) ?? ''}`), quitEventSet: signalled,
    nothingLeftMs: gone.value ? Date.now() - t : null, left: (await underS()).map((p) => `${p.Name} ${p.ProcessId}`),
  };
  x.ok = quit.status === 200 && quit.json?.ok === true && closed.value === true && signalled && gone.value === true;
  note(`quit (${label})`, x);
  return x;
}

/** Every app process of the install, sampled about once a second: PID, start time, command line, last seen. Each
 *  sample also holds the control processes with their parents, the keepers with their command lines, the START.bat
 *  windows and the supervisors. */
function startAppWatch() {
  const a = { t0: Date.now(), apps: new Map(), samples: [], stop: false };
  a.done = (async () => {
    while (!a.stop) {
      const roles = installCensus(await underS());
      const { apps } = roles;
      const t = Date.now();
      for (const p of apps) {
        const key = `${p.ProcessId}@${p.created}`;
        const x = a.apps.get(key) ?? { pid: p.ProcessId, created: p.created, cmd: p.CommandLine, firstSeen: t };
        x.lastSeen = t;
        a.apps.set(key, x);
      }
      a.samples.push({
        t, pids: apps.map((p) => p.ProcessId), controls: roles.controls.map((p) => ({ pid: p.ProcessId, parent: p.ParentProcessId })),
        keepers: roles.keepers.map((p) => ({ pid: p.ProcessId, exe: p.ExecutablePath, cmd: p.CommandLine })), startBats: roles.startBats.map((p) => p.ProcessId),
        supervisors: roles.supervisors.map((p) => p.ProcessId),
      });
      for (let i = 0; i < 4 && !a.stop; i += 1) await sleep(250);
    }
  })();
  return a;
}
async function endAppWatch(a) {
  if (!a) return null;
  a.stop = true;
  await a.done;
  return a;
}
const aliveApps = (aw) => aw.samples.at(-1)?.pids ?? [];

/** While a full-screen app is in front, the app's window goes to the tray (WM_CLOSE, as its close button), so no
 *  window that follows an update opens over it. A window check after such a close is SKIPPED. */
function startWindowGuard(aw) {
  const g = { closes: [], stop: false };
  g.done = (async () => {
    while (!g.stop) {
      const c = await windowCensus();
      const mine = windowsOf(c, aliveApps(aw));
      if (mine.length && fullScreenApp(c.foreground)) {
        await closeWindows(mine.map((x) => x.hwnd));
        g.closes.push({ t: Date.now(), at: iso(), foreground: c.foreground.name, windows: mine.length });
        note('a full-screen app is in front: the app\'s window went to the tray', g.closes.at(-1));
      }
      for (let i = 0; i < 10 && !g.stop; i += 1) await sleep(500);
    }
  })();
  return g;
}
async function endWindowGuard(g) {
  if (!g) return null;
  g.stop = true;
  await g.done;
  return g;
}

/** Posts WM_CLOSE to the app's windows, as their close button does: the window goes, the app stays in the tray. */
async function closeAppWindow(pids) {
  const c = await windowCensus();
  const mine = windowsOf(c, pids);
  const after = mine.length ? await closeWindows(mine.map((x) => x.hwnd)) : c;
  const apps = installCensus(await underS()).apps.map((p) => p.ProcessId);
  const x = { closed: mine.length, left: windowsOf(after, pids).length, pids, apps };
  x.ok = mine.length > 0 && x.left === 0 && pids.length > 0 && pids.every((p) => apps.includes(p));
  note('the app\'s window closed to the tray', x);
  return x;
}

/** The app the install started, watched from here on. With its window kept (`keepWindow`), a guard sends the window
 *  to the tray while a full-screen app is in front; otherwise the window goes to the tray now. Call after startWatch. */
async function theInstallsApp(r, label, { keepWindow }) {
  await endAppWatch(r.appWatch);
  await endWindowGuard(r.guard);
  const aw = startAppWatch();
  const seen = await waitFor(`the app of ${label}`, async () => (aliveApps(aw).length === 1 ? aliveApps(aw)[0] : null), 20_000, 500);
  let shown = keepWindow && r.install.shown;
  if (!shown && seen.value !== null) r.windowToTray = await closeAppWindow([seen.value]);
  // The API finished the first-run setup, so the window still shows the wizard, which never follows an update; a user
  // who finished it sees the dashboard, so a fresh window opens on it.
  if (shown && r.install.firstRun && seen.value !== null) {
    const toTray = await closeAppWindow([seen.value]);
    shown = toTray.ok && await gate(r, `${label}: the dashboard's window`);
    if (shown) {
      await openApp(`${label}: the dashboard's window`);
      const back = await waitFor(`the dashboard's window (${label})`, async () => (windowsOf(await windowCensus(), [seen.value]).length > 0 ? true : null), 20_000, 500);
      shown = back.value === true;
    }
    r.dashboardWindow = { toTray, shown };
  }
  const guard = shown ? startWindowGuard(aw) : null;
  r.appWatch = aw;
  r.guard = guard;
  r.appStart = { pid: seen.value, shown, seenMs: seen.ms };
  return { aw, shown, guard, pid: seen.value, started: seen.value !== null };
}

/** The version of the exe an app started from: streamloop.exe's file at the app's start. */
function appVersion(w, a) {
  const row = valueAt(w, 'exe', a.created);
  return row?.version ?? (a.created < w.t0 ? VERSION : null);
}

/** The app after a landing or rollback: within 10 s of `from` (the control process of `version` first answering)
 *  the install's one app runs from that version's exe; a follower names it in `--follow`, or with `follows: false`
 *  the app from before stays. `windowOpen`: with its window (SKIPPED when taken away), or none and `--tray`. */
async function appFollowed(w, ctx, { from, version, label, follows = true, windowOpen }) {
  const { aw, shown, guard } = ctx;
  const a = from === null ? null : [...aw.apps.values()].sort((x, y) => x.created - y.created)
    .find((x) => appVersion(w, x) === version && x.lastSeen >= from) ?? null;
  const readyMs = a ? Math.max(0, a.created - from) : null;
  const follow = /--follow\s+(\S+)/.exec(a?.cmd ?? '')?.[1] ?? null;
  const tray = /--tray\b/.test(a?.cmd ?? '');
  // The app it replaced quits right after starting it.
  const settleAt = a ? Math.max(from + FOLLOW_WITHIN_MS, a.created + 5000) : null;
  const settled = settleAt === null ? null : (aw.samples.find((s) => s.t >= settleAt) ?? aw.samples.at(-1))?.pids ?? null;
  const snap = await installSnapshot();
  const windows = a ? appWindows(snap, a.pid).length : 0;
  const u = await updStatus();
  const exeNow = await exeVersion();
  const windowTaken = !shown || (guard?.closes.length ?? 0) > 0;
  const x = { label, from: from === null ? null : iso(from), version, pid: a?.pid ?? null, created: a ? iso(a.created) : null, readyMs, follow, tray, cmd: a?.cmd ?? null,
    appsWhenSettled: settled, appsNow: snap.appPids, windows, currentVersion: u?.currentVersion ?? null, exeVersion: exeNow };
  const check = {
    runsTheVersionWithin10s: a !== null && readyMs <= FOLLOW_WITHIN_MS,
    isTheOnlyApp: a !== null && JSON.stringify(settled) === JSON.stringify([a.pid]),
    matchesExeAndControlProcess: a !== null && version === exeNow && version === u?.currentVersion,
    ...(follows ? { followedNamingTheVersion: a !== null && a.created >= from - 1000 && follow === version } : { stayedTheSameApp: a !== null && a.created < from }),
  };
  if (windowOpen === true) check.windowOpen = windowTaken ? SKIPPED : !tray && windows > 0;
  else if (windowOpen === false) check.noWindow = windows === 0 && (!follows || tray);
  x.checks = Object.fromEntries(Object.entries(check).map(([k, v]) => [`app.${k}`, v]));
  note(`the app after ${label}`, x);
  return x;
}

/** The timeline's messages on disk, oldest first, read once the control process has exited. */
function timelineOnDisk() {
  if (!existsSync(LOGS)) return [];
  const files = readdirSync(LOGS).filter((n) => /^events-\d{4}-\d{2}-\d{2}\.jsonl$/.test(n)).sort();
  return files.flatMap((n) => readFileSync(join(LOGS, n), 'utf8').split(/\r?\n/).filter(Boolean))
    .map((l) => { try { return JSON.parse(l).message ?? null; } catch { return null; } });
}
/** The keeper's log, every day of it. */
function keeperLog() {
  if (!existsSync(LOGS)) return '';
  return readdirSync(LOGS).filter((n) => /^keeper-\d{4}-\d{2}-\d{2}\.log$/.test(n)).sort().map((n) => readFileSync(join(LOGS, n), 'utf8')).join('');
}
/** The supervisor's own report of its exit, which the events tail may still add after the quit line. */
const SUPERVISOR_SHUT_DOWN = 'Supervisor shut down';

// the user's Windows, as the test switches leave it

const runValue = () => regValue(`${sandbox.key}\\Run`, 'StreamLoop');
const entryValues = () => regValues(sandbox.uninstallKey);
const LINK = join(sandbox.startMenuDir, 'StreamLoop.lnk');
/** The Run value, the Settings, Apps entry and the Start menu link the install wrote under the test switches. */
async function registration() {
  return { run: await runValue(), entry: await entryValues(), link: existsSync(LINK) ? await linkTarget(LINK) : null };
}
const nothingRegistered = (g) => g.run === null && g.entry === null && g.link === null;
/** The test key and the test Start menu link emptied, so one run's registration proves nothing for the next. */
async function clearTestRegistration() {
  const args = testKeyDeleteArgs(sandbox.key);
  if (!args) throw new Stop(`${sandbox.key} is not a test key of this harness`);
  await run('reg.exe', args);
  rmSync(LINK, { force: true });
}

/** Every file under `dir`, relative to it, sorted. */
function filesUnder(dir) {
  const out = [];
  const walk = (d) => {
    for (const e of readdirSync(d, { withFileTypes: true })) {
      const p = join(d, e.name);
      if (e.isDirectory()) walk(p);
      else out.push(relative(dir, p));
    }
  };
  if (existsSync(dir)) walk(dir);
  return out.sort();
}

function copyEvidence(file, name) {
  try { if (existsSync(file)) copyFileSync(file, join(runOut, name)); } catch { /* evidence only */ }
}

/** noDrop; on a drop the reader's packets around the longest gap go to packets-<label>.json in the run folder. */
function stayedUp(g, label) {
  const ok = noDrop(g);
  if (!ok && g?.packets > 0) {
    try { writeFileSync(join(runOut, `packets-${label.replace(/[^\w.-]+/g, '-')}.json`), JSON.stringify(packetsAround(g), null, 2)); } catch { /* evidence only */ }
  }
  return ok;
}

// runs

/** An install that failed: nothing of its run in the folder, nothing registered and nothing running. */
async function nothingLeft(label) {
  const x = { folder: existsSync(ROOT), files: filesUnder(ROOT).slice(0, 20), registration: await registration(), running: (await underS()).map((p) => `${p.Name} ${p.ProcessId}`) };
  x.ok = !x.folder && nothingRegistered(x.registration) && x.running.length === 0;
  note(`after the failed install (${label})`, x);
  return x;
}

/** I4 and I3, each failing and leaving nothing; then I1 from no config.json, I5 and I6. */
async function runInstall(r) {
  const c = r.checks = {};
  if (API_PORT !== 7654) throw new Stop(`the install run starts from the built-in config, which takes port 7654; ${API_PORT} was free instead`);
  const env = { PATH: pathNoFfmpeg(), STREAMLOOP_TEST_RELEASES: writeReleases('install-failing', []) };
  const parts = BASE.parts;
  const total = parts.reduce((n, p) => n + p.size, 0);
  rmSync(ROOT, { recursive: true, force: true, maxRetries: 5, retryDelay: 1000 });

  // I4: the first part comes with one byte changed.
  const ffmpeg = parts.find((p) => p.path === FFMPEG_PATH);
  assetServer.tamper(assetOf(ffmpeg));
  const i4 = await installWithExe(DIST_EXE, ROOT, env);
  assetServer.clearFaults();
  copyEvidence(INSTALL_LOG, 'install-I4.log');
  r.I4 = { exit: i4.status, stderr: i4.stderr.trim(), stdout: i4.stdout.trim().split(/\r?\n/).slice(-3), left: await nothingLeft('I4') };
  c['I4.refusedWithTheText'] = i4.status === 1 && r.I4.stderr === NOT_WHAT_IT_LISTS;
  c['I4.nothingLeft'] = r.I4.left.ok;

  // I3: the network goes away halfway through the parts, then comes back.
  assetServer.cutAfter(Math.floor(total / 2));
  const i3 = await installWithExe(DIST_EXE, ROOT, env);
  const cut = assetServer.wasCut();
  assetServer.clearFaults();
  copyEvidence(INSTALL_LOG, 'install-I3.log');
  r.I3 = { cutAtBytes: Math.floor(total / 2), totalBytes: total, cut, exit: i3.status, stderr: i3.stderr.trim(), stdout: i3.stdout.trim().split(/\r?\n/).slice(-3), left: await nothingLeft('I3') };
  if (!assetServer.listening) await listenAssets();
  c['I3.theNetworkWasCut'] = cut;
  c['I3.stoppedWithTheText'] = i3.status === 1 && r.I3.stderr === DOWNLOAD_STOPPED;
  c['I3.nothingLeft'] = r.I3.left.ok;

  // I1: installed again with the network back, from no config.json.
  const tInstall = Date.now();
  const i = await install(r, { label: 'install', plant: false });
  const example = readFileSync(join(REPO, 'config.example.json'), 'utf8');
  const totalMb = Math.ceil(total / (1024 * 1024));
  const before = i.beforeWizard;
  Object.assign(c, {
    'I1.configIsTheBuiltInDefault': i.configText === example,
    'I1.installedIntoTheFolder': i.exit === 0 && i.stdout.at(-1) === `StreamLoop is installed in ${ROOT}.` && existsSync(EXE) && sha256File(EXE) === sha256File(DIST_EXE),
    'I1.progressLines': i.stdout[0] === `Installing StreamLoop... Downloading 0 of ${totalMb} MB.` && i.stdout.includes(`Installing StreamLoop... Downloading ${Math.floor(total / (1024 * 1024))} of ${totalMb} MB.`),
    'I1.everyPartInPlace': parts.every((p) => shaOrNull(join(ROOT, ...p.path.split('/'))) === p.sha256),
    'I1.manifestSaved': readText(SAVED_MANIFEST) === servedManifest('base').bytes.toString('utf8'),
    'I1.opensOnTheFirstRunSetup': i.firstRun === true && before.counts.apps === 1 && before.counts.keepers === 1 && before.counts.controls === 1 && before.counts.supervisors === 0 && before.counts.startBats === 0,
    'I1.noConsoleWindow': before.windows.every((w) => before.appPids.includes(w.pid)) && before.windows.some((w) => before.appPids.includes(w.pid)),
    'I1.wizardTakesItLive': i.keyStatus === 200 && i.saveStatus === 200 && i.toLiveMs !== null,
  });
  await sleep(15_000);
  i.reader = gapStats(Date.now() - 12_000, Date.now());
  const s1 = await installSnapshot();
  const launched = supEvents().filter((e) => e.kind === 'launched').map((e) => ({ breakaway: e.breakaway, pid: e.pid }));
  i.after = snapBrief(s1);
  i.breakaway = { probe: BREAKAWAY, launched };
  const u = await updStatus();
  Object.assign(c, {
    'I1.oneOfEach': oneOfEach(s1),
    'I1.readerSteady': stayedUp(i.reader, 'I1'),
    // As the jobs this harness runs in allow one hop out after the app's and the keeper's detach (BREAKAWAY).
    'I1.supervisorLaunchedWithBreakawayWhereTheJobAllows': launched.length > 0 && launched.at(-1).breakaway === BREAKAWAY.secondHopBreaksAway,
    'I1.versionIsNAndNotDevMode': u?.currentVersion === VERSION && u?.isDevMode === false && (await supStatus())?.version === VERSION,
    'I1.keyStoredOnlyProtected': configFacts().keySet && !(readText(CONFIG) ?? '').includes(KEY),
  });
  const app = s1.appPids[0] ?? null;

  // I6: Settings, Apps and the Start menu, under the test switches; the link opens the app.
  const g = await registration();
  r.I6 = { registration: g };
  c['I6.listedWithItsVersion'] = entryOfInstall(g.entry, { exe: EXE, root: ROOT, version: VERSION });
  c['I6.startMenuLinkToTheExe'] = g.link?.target === EXE && g.link.args === '';
  c['I7.autostartTicked'] = g.run === `"${EXE}" ui --tray`;
  const shown6 = await gate(r, 'I6: the link opens the app');
  if (shown6 && app !== null) {
    const opened = await bringsTheAppForward(r, 'I6 the Start menu link', app, async () => {
      const q = (s) => `'${String(s).replace(/'/g, "''")}'`;
      await run('powershell', ['-NoProfile', '-NonInteractive', '-Command', `Start-Process -FilePath ${q(LINK)}`], { env: explorerEnv(runEnv), timeout: 60_000 });
    });
    r.I6.opened = opened;
    c['I6.linkOpensTheApp'] = opened.ok;
  } else c['I6.linkOpensTheApp'] = SKIPPED;

  // I5: the downloaded exe opened again brings the installed app forward and installs nothing.
  const shown5 = await gate(r, 'I5: the downloaded exe again');
  if (shown5 && app !== null) {
    const exeBefore = sha256File(EXE);
    const opened = await bringsTheAppForward(r, 'I5 the downloaded exe', app, () => openApp('I5', [], DIST_EXE), { front: true });
    r.I5 = { opened, exeUnchanged: sha256File(EXE) === exeBefore, installTmp: existsSync(join(ROOT, '_install')) };
    c['I5.theInstalledAppComesForward'] = opened.ok;
    c['I5.noSecondInstall'] = r.I5.exeUnchanged && !r.I5.installTmp && opened.otherWindows === 0;
  } else {
    c['I5.theInstalledAppComesForward'] = SKIPPED;
    c['I5.noSecondInstall'] = SKIPPED;
  }

  // Synchronous over thousands of files, so after the reader's windows: a blocked event loop reads as a gap.
  i.keyGrep = grepTree(ROOT, KEY);
  c.keyInNoInstallFile = i.keyGrep.files > 0 && i.keyGrep.hits.length === 0;
  r.figures = { installS: i.installMs / 1000, controlUpS: i.controlUpMs / 1000, wizardToLiveS: i.toLiveMs / 1000, installToLiveS: i.installToLiveMs / 1000,
    totalMb, sinceFirstTryS: (Date.now() - tInstall) / 1000 };
}

/** With the app's window closed to the tray, `open` starts something that must open the install's one app's (`app`)
 *  window: what it started exits, and no other window of the install or of what it started shows. With `front`, the
 *  window must also come to the front over the window that was there. */
async function bringsTheAppForward(r, label, app, open, { front = false } = {}) {
  const closedFirst = appWindows(await installSnapshot(), app).length > 0 ? await closeAppWindow([app]) : null;
  const fgBefore = (await windowCensus()).foreground;
  const before = fgBefore && { pid: fgBefore.pid, name: fgBefore.name, title: fgBefore.title };
  const t = Date.now();
  const started = await open();
  const shown = await waitFor(`the app's window (${label})`, async () => {
    const c = await windowCensus();
    return windowsOf(c, [app]).length > 0 && (!front || c.foreground?.pid === app) ? true : null;
  }, 20_000, 500);
  await sleep(5000);
  const s = await installSnapshot();
  const census = await windowCensus();
  const startedPid = started?.pid ?? null;
  const strangers = startedPid === null ? [] : windowsOf(census, [startedPid]);
  const startedGone = startedPid === null || !(await allProcesses()).some((p) => p.ProcessId === startedPid);
  const x = { closedFirst, foregroundBefore: before, shownMs: shown.ms, startedPid, startedGone, apps: s.appPids, foregroundAfter: s.foreground, windows: s.windows, tookMs: Date.now() - t };
  x.inFront = cameToTheFront(before, s.foreground, app);
  x.otherWindows = strangers.length + s.windows.filter((w) => w.pid !== app).length;
  x.ok = (closedFirst === null || closedFirst.ok) && shown.value === true && (!front || x.inFront)
    && JSON.stringify(s.appPids) === JSON.stringify([app]) && appWindows(s, app).length > 0 && startedGone && x.otherWindows === 0;
  note(`${label}: opens the app's window`, x);
  return x;
}

/** The app run: R4's checks with the keeper in place of START.bat, and K1 to K5 and I7. */
async function runApp(r) {
  const c = r.checks = {};
  const a = r.app = {};
  const expected = `"${EXE}" ui --tray`;

  // A1: the install starts the app, the app the keeper, the keeper the control process; the wizard takes it live.
  const i = await install(r, { label: 'app' });
  await sleep(15_000);
  const s1 = await installSnapshot();
  const app1 = s1.appPids[0] ?? null;
  a.A1 = { snapshot: snapBrief(s1), reader: gapStats(Date.now() - 12_000, Date.now()) };
  Object.assign(c, {
    'A1.oneOfEach': oneOfEach(s1),
    'A1.wizardTakesItLive': i.firstRun === true && i.keyStatus === 200 && i.saveStatus === 200 && stayedUp(a.A1.reader, 'A1'),
    'A1.windowsOnlyTheApps': onScreen(i.shown, app1 !== null && appWindows(s1, app1).length > 0 && s1.windows.every((w) => w.pid === app1)),
    'I7.installWroteTheRunValue': (await runValue()) === expected,
  });

  // A2: with the window closed to the tray, a second start opens it in front and exits.
  const shown2 = await gate(r, 'A2');
  if (shown2 && app1 !== null) {
    a.A2 = await bringsTheAppForward(r, 'A2 a second start', app1, () => openApp('A2'), { front: true });
    c['A2.secondStartBringsTheWindowForward'] = a.A2.ok;
  } else c['A2.secondStartBringsTheWindowForward'] = SKIPPED;
  // From here the window stays in the tray, so a window seen later is one a restart opened.
  if (app1 !== null && appWindows(await installSnapshot(), app1).length > 0) a.toTray = await closeAppWindow([app1]);

  // K1: a killed control process is started again by the keeper 10 s later; the same supervisor streams, no window.
  const k1 = a.K1 = { before: snapBrief(await installSnapshot()) };
  const [ctl1] = k1.before.controls;
  const [keeper1] = k1.before.keepers.map((k) => k.pid);
  const sups1 = k1.before.supervisors;
  const tKill1 = Date.now();
  await run('taskkill', ['/F', '/PID', String(ctl1)]);
  const back1 = await waitFor('a new control process (K1)', async () => {
    const ctls = (await underS()).filter(isControl).map((p) => p.ProcessId);
    return ctls.length === 1 && ctls[0] !== ctl1 ? ctls[0] : null;
  }, 40_000, 250);
  k1.newControlMs = back1.value === null ? null : Date.now() - tKill1;
  await nodeUp('K1 after the restart', 30_000);
  await sleep(10_000);
  const sK1 = await installSnapshot();
  k1.after = snapBrief(sK1);
  k1.record = readJson(KEEPER_RECORD);
  k1.gap = gapStats(tKill1 - 2000, Date.now());
  Object.assign(c, {
    'K1.startedAgain10sLater': k1.newControlMs !== null && k1.newControlMs >= KEEPER_RESTART_MS - 500 && k1.newControlMs <= KEEPER_RESTART_MS + 10_000,
    'K1.theKeeperRecordsTheCrash': k1.record?.lastExit?.action === 'restarted' && k1.record.lastExit.code === 1 && k1.record.keeperPid === keeper1 && k1.record.controlPid === back1.value,
    'K1.sameKeeperSameSupervisorSameApp': JSON.stringify(pidsOf(sK1, 'keepers')) === JSON.stringify([keeper1]) && JSON.stringify(pidsOf(sK1, 'supervisors')) === JSON.stringify(sups1)
      && JSON.stringify(sK1.appPids) === JSON.stringify([app1]),
    'K1.streamStaysUp': stayedUp(k1.gap, 'K1'),
    'K1.noWindowAfterTheRestart': app1 !== null && appWindows(sK1, app1).length === 0,
  });

  // An app started while the keeper waits out its 10 s finds the keeper's mutex held and starts no second keeper.
  const shownW = await gate(r, 'K1: an app in the keeper\'s wait');
  const ctl2 = pidsOf(sK1, 'controls')[0];
  if (app1 !== null) await run('taskkill', ['/F', '/PID', String(app1)]);
  const tKill2 = Date.now();
  await run('taskkill', ['/F', '/PID', String(ctl2)]);
  await waitFor('the port to close after the second kill', async () => ((await portOpen(API_PORT)) ? null : true), 15_000, 250);
  const inWait = await openApp('K1 in the keeper\'s wait', shownW ? [] : ['--tray']);
  await sleep(35_000);
  const sW = await installSnapshot();
  a.inWait = { pid: inWait.pid, startedAfterKillMs: inWait.t - tKill2, snapshot: snapBrief(sW) };
  c['K1.appInTheKeepersWaitStartsNoSecondKeeper'] = inWait.t - tKill2 < KEEPER_RESTART_MS && oneOfEach(sW) && sW.appPids[0] === inWait.pid
    && JSON.stringify(pidsOf(sW, 'keepers')) === JSON.stringify([keeper1]) && pidsOf(sW, 'controls')[0] !== ctl2 && sW.roles.apps[0].created < sW.roles.controls[0].created;
  const app2 = inWait.pid;
  if (appWindows(sW, app2).length > 0) await closeAppWindow([app2]);
  await nodeUp('after the app in the keeper\'s wait', 30_000);

  // K3: the keeper killed, then the control process: the app starts a new keeper once nothing has answered for 30 s.
  const k3 = a.K3 = { before: snapBrief(await installSnapshot()) };
  const [keeper3] = k3.before.keepers.map((k) => k.pid);
  const [ctl3] = k3.before.controls;
  const sups3 = k3.before.supervisors;
  await run('taskkill', ['/F', '/PID', String(keeper3)]);
  const tKill3 = Date.now();
  await run('taskkill', ['/F', '/PID', String(ctl3)]);
  const new3 = await waitFor('a new keeper and control process (K3)', async () => {
    const s = installCensus(await underS());
    return s.keepers.length === 1 && s.keepers[0].ProcessId !== keeper3 && s.controls.length === 1 && s.controls[0].ProcessId !== ctl3 ? s : null;
  }, NEW_KEEPER_WITHIN_MS + 30_000, 500);
  k3.newKeeperAndControlMs = new3.value === null ? null : Date.now() - tKill3;
  await nodeUp('K3 after the new keeper', 30_000);
  await sleep(10_000);
  const sK3 = await installSnapshot();
  k3.after = snapBrief(sK3);
  k3.gap = gapStats(tKill3 - 2000, Date.now());
  Object.assign(c, {
    'K3.newKeeperAfter24sWithin45s': k3.newKeeperAndControlMs !== null && k3.newKeeperAndControlMs >= NEW_KEEPER_AFTER_MS && k3.newKeeperAndControlMs <= NEW_KEEPER_WITHIN_MS,
    'K3.oneOfEachSameSupervisorSameApp': oneOfEach(sK3) && JSON.stringify(pidsOf(sK3, 'supervisors')) === JSON.stringify(sups3) && JSON.stringify(sK3.appPids) === JSON.stringify([app2]),
    'K3.streamStaysUp': stayedUp(k3.gap, 'K3'),
  });

  // K5: POST /api/shutdown with the app running: the control process and the keeper end, nothing starts them again
  // for 60 s, and the stream stays up.
  const k5 = a.K5 = { before: snapBrief(await installSnapshot()) };
  const sups5 = k5.before.supervisors;
  const tShut = Date.now();
  k5.shutdown = (await api('POST', '/shutdown')).status;
  const down5 = await waitFor('the control process and the keeper gone (K5)', async () => {
    const s = installCensus(await underS());
    return s.controls.length === 0 && s.keepers.length === 0 ? true : null;
  }, 30_000, 500);
  k5.downMs = down5.value ? Date.now() - tShut : null;
  const samples5 = [];
  while (Date.now() - tShut < 60_000 + (k5.downMs ?? 0)) {
    const s = installCensus(await underS());
    samples5.push({ keepers: s.keepers.length, controls: s.controls.length, apps: s.apps.length, supervisors: s.supervisors.map((p) => p.ProcessId) });
    await sleep(3000);
  }
  k5.samples = samples5.length;
  k5.record = readJson(KEEPER_RECORD);
  k5.gap = gapStats(tShut - 2000, Date.now());
  Object.assign(c, {
    'K5.controlProcessAndKeeperEnd': k5.shutdown === 200 && down5.value === true && k5.record?.lastExit?.action === 'ended' && k5.record.lastExit.code === 0,
    'K5.nothingStartsThemFor60s': samples5.length >= 15 && samples5.every((x) => x.keepers === 0 && x.controls === 0 && x.apps === 1),
    'K5.streamStaysUp': samples5.every((x) => JSON.stringify(x.supervisors) === JSON.stringify(sups5)) && stayedUp(k5.gap, 'K5'),
  });

  // K2: another program holds the port and drops every connection. The app's keeper finds the port taken, ends and
  // records it, and the app starts no keeper after that.
  const k2 = a.K2 = {};
  const holder = net.createServer((socket) => socket.destroy());
  await new Promise((resolve, reject) => { holder.once('error', reject); holder.listen(API_PORT, '127.0.0.1', resolve); });
  try {
    k2.appEnded = await endTheApp('K2');
    const tK2 = Date.now();
    const appK2 = await openApp('K2', ['--tray']);
    const ended = await waitFor('the keeper to record the port taken (K2)', async () => {
      const rec = readJson(KEEPER_RECORD);
      return rec?.lastExit?.code === 2 && Date.parse(rec.lastExit.at) >= tK2 - 1000 ? rec : null;
    }, 60_000, 500);
    const keeperGone = await waitFor('the keeper gone (K2)', async () => (installCensus(await underS()).keepers.length === 0 ? true : null), 20_000, 500);
    k2.endedMs = ended.value ? Date.now() - tK2 : null;
    k2.record = ended.value;
    const samples = [];
    const tWatch = Date.now();
    while (Date.now() - tWatch < 45_000) {
      const s = installCensus(await underS());
      samples.push({ keepers: s.keepers.length, controls: s.controls.length, apps: s.apps.map((p) => p.ProcessId) });
      await sleep(3000);
    }
    k2.samples = samples.length;
    k2.keeperLog = keeperLog().trim().split(/\r?\n/).slice(-3);
    k2.gap = gapStats(tShut - 2000, Date.now());
    Object.assign(c, {
      'K2.theKeeperEndsOnThePortTaken': ended.value?.lastExit?.action === 'port-taken' && keeperGone.value === true
        && k2.keeperLog.some((l) => l.includes('Another StreamLoop is already running on this PC, so this one stopped (exit code 2).')),
      'K2.theAppStartsNoKeeperAfter': samples.length >= 10 && samples.every((x) => x.keepers === 0 && x.controls === 0 && JSON.stringify(x.apps) === JSON.stringify([appK2.pid])),
      'K2.streamStaysUp': JSON.stringify(pidsOf(await installSnapshot(), 'supervisors')) === JSON.stringify(sups5) && stayedUp(k2.gap, 'K2'),
    });
  } finally {
    await new Promise((resolve) => { holder.close(() => resolve()); });
  }
  // Back as a user would: the app ended and started again, which starts the keeper; the control process attaches.
  await endTheApp('after K2');
  const shownBack = await gate(r, 'after K2: the app started again');
  const appBack = await openApp('after K2', shownBack ? [] : ['--tray']);
  await nodeUp('after K2', 60_000);
  await waitLive('live after K2');
  await sleep(5000);
  const sBack = await installSnapshot();
  a.back = snapBrief(sBack);
  c['K2.backWithTheSameSupervisor'] = oneOfEach(sBack) && sBack.appPids[0] === appBack.pid && JSON.stringify(pidsOf(sBack, 'supervisors')) === JSON.stringify(sups5)
    && stayedUp(gapStats(tShut - 2000, Date.now()), 'K5 to the return after K2');
  if (appWindows(sBack, appBack.pid).length > 0) await closeAppWindow([appBack.pid]);

  // A15 and A16: a foreign Host, no Host or any Origin is refused on 7654 and 4417, before routing and the token.
  await waitLive('live before A15');
  const supsBefore = (await cores()).map((p) => p.ProcessId);
  const tok = (await getJson('/token', 2000))?.token ?? token;
  const evil = 'http://evil.example';
  const forged = [
    { name: '7654 foreign Host', port: API_PORT, path: '/api/token', headers: { Host: `evil.example:${API_PORT}` } },
    { name: '7654 Origin', port: API_PORT, path: '/api/token', headers: { Origin: evil } },
    { name: '7654 no Host', port: API_PORT, path: '/api/token', noHost: true },
    { name: '7654 Origin on Stop with the token', port: API_PORT, method: 'POST', path: '/api/stream/stop', headers: { Origin: evil, 'X-API-Token': tok, 'Content-Type': 'application/json' }, body: '{}' },
    { name: '4417 foreign Host', port: 4417, path: '/status', headers: { Host: 'evil.example:4417' } },
    { name: '4417 Origin', port: 4417, path: '/status', headers: { Origin: evil } },
    { name: '4417 no Host', port: 4417, path: '/status', noHost: true },
    { name: '4417 Origin on shutdown', port: 4417, method: 'POST', path: '/shutdown', headers: { Origin: evil } },
    { name: '4417 foreign Host on shutdown', port: 4417, method: 'POST', path: '/shutdown', headers: { Host: 'evil.example:4417' } },
  ];
  const tA15 = Date.now();
  const refused = [];
  for (const f of forged) {
    const res = await rawRequest(f);
    let error = null;
    try { error = JSON.parse(res.body).error ?? null; } catch { /* not json */ }
    refused.push({ name: f.name, status: res.status, error });
  }
  const plain = [
    await rawRequest({ port: API_PORT, path: '/api/token' }),
    await rawRequest({ port: API_PORT, path: '/api/token', headers: { Host: `localhost:${API_PORT}` } }),
    await rawRequest({ port: 4417, path: '/status' }),
  ].map((x) => x.status);
  const admin = await rawRequest({ port: API_PORT, path: '/admin' });
  await sleep(10_000);
  const supsAfter = (await cores()).map((p) => p.ProcessId);
  const sup = await supStatus();
  a.A15 = { refused, plain, admin: admin.status, supsBefore, supsAfter, encoderAlive: sup?.encoder?.alive ?? null, gap: gapStats(tA15 - 2000, Date.now()), stream: (await nodeStatus())?.stream?.state ?? null };
  Object.assign(c, {
    'A15.refusedWith403': refused.every((x) => x.status === 403 && x.error === REFUSED),
    'A15.loopbackHostsAnswer': plain.every((s) => s === 200),
    'A15.supervisorStillStreams': supsBefore.length === 1 && JSON.stringify(supsAfter) === JSON.stringify(supsBefore) && sup?.encoder?.alive === true
      && a.A15.stream === 'live' && stayedUp(a.A15.gap, 'A15'),
    'A16.adminIs404': admin.status === 404,
  });

  // K4 and A7: Quit ends the keeper, the control process, the supervisor and the app; nothing of the install is left,
  // and the timeline ends on the quit line.
  const tQuit = Date.now();
  const x7 = a.K4 = await quitAndEnd('K4');
  const tl7 = timelineOnDisk();
  const quitAt = tl7.lastIndexOf(QUIT_LINE);
  x7.timelineFromTheQuitLine = quitAt < 0 ? [] : tl7.slice(quitAt);
  x7.stoppedMarker = existsSync(STOPPED_MARKER);
  x7.record = readJson(KEEPER_RECORD);
  x7.discord = messagesSince(tQuit - 1000).filter((m) => m.includes('Quitting'));
  Object.assign(c, {
    'K4.quitEndsEverythingWithin60s': x7.ok && x7.nothingLeftMs <= 60_000 && x7.appsWhenThePortClosed.length === 1,
    'K4.keeperRecordsADeliberateEnd': x7.record?.lastExit?.action === 'ended' && x7.record.lastExit.code === 0,
    'A7.timelineEndsOnTheQuitLine': endsOnTheQuitLine(tl7, QUIT_LINE, SUPERVISOR_SHUT_DOWN),
    'A7.discordGotTheQuitLine': x7.discord.includes(`Recovery action: **${QUIT_LINE}**`),
    'A7.noStoppedMarker': x7.stoppedMarker === false,
  });

  // I7 and A10: the Run value's command, run as logon runs it: the tray only, the stream up, no window.
  const shown10 = await gate(r, 'I7: the Run value at logon');
  const parts = runCommandParts(await runValue());
  const x10 = a.I7 = { parts };
  if (shown10 && parts) {
    const t10 = Date.now();
    const logon = await openApp('I7 as logon', parts.args, parts.exe);
    x10.pid = logon.pid;
    x10.apiUpMs = await nodeUp('I7 after the logon start', 60_000);
    const live10 = await waitLive('I7 live');
    x10.startToLiveMs = live10.value ? Date.now() - t10 : null;
    await sleep(10_000);
    const s10 = await installSnapshot();
    x10.snapshot = snapBrief(s10);
    c['I7.trayOnlyAndTheStreamUp'] = oneOfEach(s10) && s10.appPids[0] === logon.pid && /\bui --tray\b/.test(s10.roles.apps[0].CommandLine ?? '')
      && s10.windows.length === 0 && live10.value !== null;
  } else {
    c['I7.trayOnlyAndTheStreamUp'] = parts ? SKIPPED : false;
    await openApp('after I7 (skipped)', ['--tray']);
    await nodeUp('after I7 (skipped)', 60_000);
    await waitLive('live after I7 (skipped)');
  }

  // A9: autostart off removes the Run value, on writes it again.
  const off = await api('POST', '/autostart', { enabled: false });
  const valueOff = await runValue();
  const readOff = (await api('GET', '/autostart')).json;
  const on = await api('POST', '/autostart', { enabled: true });
  const valueOn = await runValue();
  const readOn = (await api('GET', '/autostart')).json;
  a.A9 = { off: { status: off.status, value: valueOff, read: readOff }, on: { status: on.status, value: valueOn, read: readOn } };
  c['A9.offRemovesTheValue'] = off.status === 200 && valueOff === null && readOff?.enabled === false;
  c['A9.onWritesItForThisInstall'] = on.status === 200 && valueOn === expected && readOn?.enabled === true && readOn?.thisInstall === true;

  // A8: Quit, then a plain start, live with autoStartStream on.
  a.beforeA8 = await quitAndEnd('before A8');
  const shown8 = await gate(r, 'A8');
  const t8 = Date.now();
  const app8 = await openApp('A8', shown8 ? [] : ['--tray']);
  const x8 = a.A8 = { pid: app8.pid, shown: shown8 };
  x8.apiUpMs = await nodeUp('A8 after Quit', 60_000);
  const live8 = await waitLive('A8 live with autoStartStream on');
  x8.startToLiveMs = live8.value ? Date.now() - t8 : null;
  await sleep(10_000);
  const s8 = await installSnapshot();
  x8.snapshot = snapBrief(s8);
  x8.autoStartStream = readJson(CONFIG)?.autoStartStream ?? null;
  Object.assign(c, {
    'A8.liveWithAutoStartOn': a.beforeA8.ok && live8.value !== null && x8.autoStartStream !== false,
    'A8.oneOfEach': oneOfEach(s8) && s8.appPids[0] === app8.pid,
    'A8.windowsOnlyTheApps': onScreen(shown8, appWindows(s8, app8.pid).length > 0 && s8.windows.every((w) => w.pid === app8.pid)),
  });

  r.figures = {
    A1: { installS: i.installMs / 1000, controlUpS: i.controlUpMs / 1000, toLiveS: i.toLiveMs / 1000 },
    K1: { newControlS: k1.newControlMs / 1000, gapMs: k1.gap.maxWallGapMs, reconnects: k1.gap.readerReconnects },
    K3: { newKeeperAndControlS: k3.newKeeperAndControlMs / 1000, gapMs: k3.gap.maxWallGapMs, reconnects: k3.gap.readerReconnects },
    K5: { downS: k5.downMs / 1000, gapMs: k5.gap.maxWallGapMs, reconnects: k5.gap.readerReconnects },
    K2: { endedS: k2.endedMs / 1000 },
    K4: { portClosedS: x7.portClosedMs / 1000, nothingLeftS: x7.nothingLeftMs / 1000 },
    I7: x10.startToLiveMs ? { startToLiveS: x10.startToLiveMs / 1000 } : 'skipped',
    A8: { startToLiveS: x8.startToLiveMs / 1000 },
  };
}

/** The install's quit event, which ends the app as its own Quit does; answers once no app of the install runs. */
async function endTheApp(label) {
  const set = await signalQuit(ROOT);
  const gone = await waitFor(`the app gone (${label})`, async () => (installCensus(await underS()).apps.length === 0 ? true : null), 20_000, 500);
  const x = { set, goneMs: gone.ms };
  note(`the app ended by the quit event (${label})`, x);
  return x;
}

/** One on-air or held landing of `id` with P1's checks added; `keeperBefore` from a census before it. */
const withParts = async (w, id, landing, keeperBefore, slateBefore, opts = {}) => {
  const L = landing.L;
  const p = await partsLanded(w, id, VARIANTS[id].version, L, keeperBefore, slateBefore, opts);
  landing.parts = p;
  Object.assign(landing.checks, Object.fromEntries(Object.entries(p.checks).map(([k, v]) => [`parts.${k}`, v])));
  return landing;
};

/** P1: partChange at the planned break, N+2 by Update Now, N+3 while stopped from the dashboard, N+4 while waiting for
 *  Start, each changing the slate and the exe together. */
async function runUpdate(r) {
  const c = r.checks = {};
  const releases = (ids) => writeReleases('update', ids);
  const env = { STREAMLOOP_TEST_RELEASES: releases(['partChange']), STREAMLOOP_TEST_BREAK_AT_S: String(BREAK_AT_S) };
  await install(r, { env, label: 'update', updates: true });
  const w = startWatch();
  r.watch = w;
  const ctx = await theInstallsApp(r, 'update', { keepWindow: true });
  c['app.started'] = ctx.started;

  // The first check stages partChange, and it lands at 300 s of encoder uptime, with the app's window open.
  const staged = await waitStaged('partChange', r.install.tInstalled);
  const before = await snapshot();
  const keeper0 = (await keeperNow()).pid;
  const probe = startProbe();
  const b = await withParts(w, 'partChange', await onAirLanding(r, w, probe, V1, 'break', before, { ctx, windowOpen: true }), keeper0, baseSlate().sha256);
  r.break = { staged, before, ...b };
  Object.assign(c, prefixed('break', {
    stagedBeforeTheBreak: staged.stagedSha256Matches && staged.stagedSlateMatches && staged.uptimeS !== null && staged.uptimeS < BREAK_AT_S,
    statusIdleWhileStaged: staged.status === 'idle',
    noticeGivesTheHoursLeft: staged.notice === 'It installs by itself in about 1 hour, just before Twitch\'s 48-hour cut. Update Now installs it at once and restarts the stream.',
    stagedTheExeAndOnlyTheNewSlate: fetchedTheExeAndTheSlate(staged, 'partChange') && staged.stagedRecord?.version === V1 && JSON.stringify(staged.stagedRecord?.parts) === JSON.stringify([SLATE_PATH]),
    landedAtTheBreak: b.times.uptimeAtLandingS !== null && b.times.uptimeAtLandingS >= BREAK_AT_S && b.times.uptimeAtLandingS < BREAK_AT_S + 30,
    ...b.checks,
  }));

  // Update Now to N+2, once N+1's first check (30 s after its confirmation) and the 60 s cooldown have passed.
  const tConfirmed = w.rows.find((x) => x.kind === 'state' && x.v?.to === V1 && x.v.result === 'ok')?.t ?? Date.now();
  const wait = tConfirmed + 30_000 + 62_000 - Date.now();
  if (wait > 0) await sleep(wait);
  releases(['partChange', 'n2']);
  const tCheck2 = Date.now();
  const checked = await checkOffers(V2);
  const staged2 = await waitStaged('n2', tCheck2, 120_000);
  // autoStartStream off: an on-air landing still relaunches the supervisor.
  const autoOff = await api('POST', '/config', { autoStartStream: false });
  // From here the app's window is closed: the app follows N+2 to N+4 in the tray.
  r.windowClosed = ctx.shown && !ctx.guard?.closes.length ? await closeAppWindow(aliveApps(ctx.aw)) : null;
  const before2 = await snapshot();
  const keeper2 = (await keeperNow()).pid;
  const probe2 = startProbe();
  const tApply = Date.now();
  const apply = await api('POST', '/update/apply');
  const n = await withParts(w, 'n2', await onAirLanding(r, w, probe2, V2, 'update-now', before2, { ctx, windowOpen: false }), keeper2, slateOf('partChange').sha256);
  const landingAt = w.rows.find((x) => x.t >= tApply && x.kind === 'state' && x.v?.to === V2 && x.v.result === 'running' && x.v.step !== 'download')?.t ?? null;
  r.updateNow = { check: checked, staged: staged2, autoStartStreamOff: { status: autoOff.status, inConfig: readJson(CONFIG)?.autoStartStream ?? null }, apply: { status: apply.status, body: apply.json }, applyToLandingMs: rel(landingAt, tApply), before: before2, ...n };
  Object.assign(c, prefixed('updateNow', {
    offered: checked !== null,
    stagedTheExeAndOnlyTheNewSlate: staged2.stagedSha256Matches && staged2.stagedSlateMatches && fetchedTheExeAndTheSlate(staged2, 'n2'),
    autoStartStreamOff: autoOff.status === 200 && r.updateNow.autoStartStreamOff.inConfig === false,
    applyAnswered: apply.status === 200 && apply.json?.ok === true,
    landedAtOnceNotAtTheBreak: landingAt !== null && landingAt - tApply < 30_000 && before2.uptimeS !== null && before2.uptimeS < BREAK_AT_S,
    relaunchedWithAutoStartOff: n.after.supervisorVersion === V2 && n.checks.liveAgainSteady,
    ...n.checks,
  }));

  // Stopped from the dashboard, N+3 lands without a supervisor and `check` confirms it.
  const stop = await api('POST', '/stream/stop');
  const down = await waitFor('the supervisor to exit after Stop', async () => ((await cores()).length === 0 ? true : null), 60_000, 500);
  const tConfirmed2 = w.rows.find((x) => x.kind === 'state' && x.v?.to === V2 && x.v.result === 'ok')?.t ?? Date.now();
  const wait2 = tConfirmed2 + 30_000 + 62_000 - Date.now();
  if (wait2 > 0) await sleep(wait2);
  releases(['partChange', 'n2', 'n3']);
  let offered = null;
  const keeper3 = (await keeperNow()).pid;
  const h = await heldLanding(w, 'n3', 'stopped', async () => {
    const tCheck = Date.now();
    offered = await checkOffers(V3);
    return tCheck;
  }, { ctx, windowOpen: false }, keeper3, slateOf('n2').sha256);
  r.held = { stop: stop.status, supervisorExitMs: down.ms, offered: offered?.latestVersion ?? null, ...h.summary };
  Object.assign(c, prefixed('stopped', {
    stopped: stop.status === 200 && down.value === true,
    offered: offered !== null,
    landedSoonAfterTheCheck: h.L.tStart !== null && h.L.tStart - h.tFrom < 30_000,
    ...h.checks,
    stillStoppedAfter: h.after.stream === 'stopped' && h.after.reason === 'The stream was stopped from the dashboard. It stays stopped, even after a restart, until you press Start.',
  }));

  // Waiting for Start: autoStartStream off and a fresh start as a user makes one (everything ended, the app started
  // again, which starts a keeper), then N+4 by Update Now.
  const wt = r.waiting = {};
  // Listed before the fresh start, whose first check runs 30 s after it.
  releases(['partChange', 'n2', 'n3', 'n4']);
  wt.shutdown = (await api('POST', '/shutdown')).status;
  await waitFor('the control process and the keeper to exit', async () => { const s = installCensus(await underS()); return s.controls.length === 0 && s.keepers.length === 0 ? true : null; }, 30_000, 500);
  try { await fetch(`${SUP}/shutdown`, { method: 'POST', signal: AbortSignal.timeout(5000) }); } catch { /* it went away */ }
  wt.supervisorGoneMs = (await waitFor('the supervisor to exit', async () => ((await cores()).length === 0 ? true : null), 60_000, 500)).ms;
  wt.appEnded = await endTheApp('waiting');
  const tFresh = Date.now();
  await openApp('waiting for Start', ['--tray']);
  await nodeUp(`${V3} waiting for Start`);
  await sleep(10_000);
  const st0 = await nodeStatus();
  wt.before = { stream: st0?.stream ?? null, launcher: st0?.launcher ?? null, marker: existsSync(WAITING), cores: (await cores()).length };
  // The first check runs 30 s after the start.
  wt.staged = await waitStaged('n4', tFresh, 120_000);
  let applyW = null;
  const keeper4 = (await keeperNow()).pid;
  const hw = await heldLanding(w, 'n4', 'waiting', async () => {
    const t = Date.now();
    applyW = await api('POST', '/update/apply');
    return t;
  }, { ctx, windowOpen: false }, keeper4, slateOf('n3').sha256);
  Object.assign(wt, { apply: applyW && { status: applyW.status, body: applyW.json } }, hw.summary);
  Object.assign(c, prefixed('waiting', {
    waitingBeforeTheLanding: wt.before.stream?.state === 'stopped' && wt.before.stream?.reason === 'Ready to stream. Press Start.' && wt.before.launcher === 'ready' && wt.before.cores === 0,
    stagedTheExeAndOnlyTheNewSlate: wt.staged.stagedSha256Matches && wt.staged.stagedSlateMatches && fetchedTheExeAndTheSlate(wt.staged, 'n4'),
    applyAnswered: applyW?.status === 200 && applyW.json?.ok === true,
    landedAtOnce: hw.L.tStart !== null && hw.L.tStart - hw.tFrom < 30_000,
    ...hw.checks,
    stillWaitingAfter: hw.after.stream === 'stopped' && hw.after.reason === 'Ready to stream. Press Start.' && hw.after.launcher === 'ready',
  }));
  await endWatch(w);
  await endAppWatch(ctx.aw);
  await endWindowGuard(ctx.guard);
  c['app.windowClosedToTheTray'] = r.windowClosed === null ? SKIPPED : r.windowClosed.ok;

  const landings = { break: r.break, updateNow: r.updateNow, stopped: r.held, waiting: r.waiting };
  r.figures = {
    breakGapS: r.break.gap.maxWallGapMs / 1000, breakReconnects: r.break.gap.readerReconnects, breakUptimeAtLandingS: r.break.times.uptimeAtLandingS,
    breakNewVersionLiveS: (r.break.times.newVersionLiveMs ?? NaN) / 1000, breakConfirmedS: (r.break.times.resultMs ?? NaN) / 1000,
    updateNowGapS: r.updateNow.gap.maxWallGapMs / 1000, updateNowReconnects: r.updateNow.gap.readerReconnects, updateNowApplyToLandingS: (r.updateNow.applyToLandingMs ?? NaN) / 1000,
    stoppedLandingToConfirmedS: (r.held.landing.resultMs ?? NaN) / 1000, waitingLandingToConfirmedS: (r.waiting.landing.resultMs ?? NaN) / 1000,
    oldGoneAfterConfirmS: Object.fromEntries(Object.entries(landings).map(([k, x]) => [k, (x.parts?.oldGoneAfterConfirmMs ?? NaN) / 1000])),
    handoverAfterConfirmS: Object.fromEntries(Object.entries(landings).map(([k, x]) => [k, (x.parts?.handoverAfterConfirmMs ?? NaN) / 1000])),
    keepers: Object.fromEntries(Object.entries(landings).map(([k, x]) => [k, `${x.parts?.keeperBefore} -> ${x.parts?.keeper?.pid}, control ${x.parts?.controlAfterTheLanding}`])),
    probes409: { break: r.break.probe.duringByVersion, updateNow: r.updateNow.probe.duringByVersion, stopped: r.held.probe.duringByVersion, waiting: r.waiting.probe.duringByVersion },
    appFollowS: { break: r.break.app.readyMs / 1000, updateNow: r.updateNow.app.readyMs / 1000, stopped: r.held.app.readyMs / 1000, waiting: r.waiting.app.readyMs / 1000 },
  };
}

const prefixed = (prefix, checks) => Object.fromEntries(Object.entries(checks).map(([k, v]) => [`${prefix}.${k}`, v]));

/** POST /update/check until it offers `v` (the check has a 60 s cooldown), at most 2 minutes. */
async function checkOffers(v) {
  const got = await waitFor(`the check to offer ${v}`, async () => {
    const c = (await api('POST', '/update/check')).json;
    if (c?.latestVersion === v && c.updateAvailable) return c;
    await sleep(10_000);
    return null;
  }, 120_000, 0);
  return got.value;
}

/** A landing that starts nothing (stopped from the dashboard, or waiting for Start). `land` starts it and returns the
 *  time to count from. No supervisor may run, `streamloop.exe check` confirms it, and the new control process answers
 *  changing routes with 409 while it does; then Start takes it live. With `app`, as in `onAirLanding`. */
async function heldLanding(w, id, label, land, app, keeperBefore, slateBefore) {
  const to = VARIANTS[id].version;
  const samples = [];
  let sampling = true;
  const t0 = Date.now();
  const sampler = (async () => {
    while (sampling && Date.now() - t0 < 600_000) {
      const procs = await underS();
      samples.push({ t: Date.now(), cores: procs.filter(isCore).length, checks: procs.filter(isCheck).length, controls: procs.filter(isControl).length });
    }
  })();
  const probe = startProbe();
  const tFrom = await land();
  const L = await followLanding(w, to, { from: tFrom, onAir: false, label });
  await sleep(30_000);
  sampling = false;
  await sampler;
  const p = await endProbe(probe, { by: to });
  const after = await snapshot();
  const st = await nodeStatus();
  after.reason = st?.stream?.reason ?? null;
  after.launcher = st?.launcher ?? null;
  const tl = (await timeline()).map((e) => e.message);
  const summary = {
    landing: { fromMs: rel(L.tStart, tFrom), resultMs: rel(L.tResult, L.tStart), result: L.result },
    samples: { n: samples.length, maxCores: Math.max(...samples.map((x) => x.cores)), checkSeen: samples.some((x) => x.checks > 0) },
    probe: p, after,
  };
  const checks = {
    confirmedByCheck: L.result?.result === 'ok' && L.result?.to === to && summary.samples.checkSeen,
    noSupervisorWhileHeld: summary.samples.maxCores === 0 && after.cores.length === 0,
    changingRoutes409WhileTheNewControlProcessConfirms: p.ok,
    exeIsNew: after.exeVersion === to && after.currentVersion === to,
    updateFilesGone: !after.files.update && !after.files.landed,
    timelineSaysUpdated: tl.includes(`Updated to StreamLoop ${to}.`),
    timelineSaysItStaysStopped: tl.includes(`Installing StreamLoop ${to}. The stream stays stopped.`) && !tl.includes(`Installing StreamLoop ${to}. The stream restarts.`),
  };
  const tOld = when(w, 'control', L.tStart, (v) => v === null);
  const tNew = tOld === null ? null : when(w, 'control', tOld, (v) => v?.current === to);
  summary.app = await appFollowed(w, app.ctx, { from: tNew, version: to, label, windowOpen: app.windowOpen });
  Object.assign(checks, summary.app.checks);
  const result = { tFrom, L, after, summary, checks };
  await withParts(w, id, result, keeperBefore, slateBefore);
  summary.parts = result.parts;
  // Start last: the checks above saw the stream held.
  const tStart = Date.now();
  const start = await api('POST', '/stream/start');
  const liveAgain = await waitLive(`live on ${to} after Start (${label})`, 180_000);
  const s = await supStatus();
  summary.start = { status: start.status, liveMs: liveAgain.ms, supervisorVersion: s?.version ?? null, startToLiveMs: Date.now() - tStart };
  checks.startTakesItLive = start.status === 200 && liveAgain.value !== null && s?.version === to;
  note(`${label}: landing of ${to}`, { ...summary, checks });
  return result;
}

/** After a rollback: N stages the version again, and the planned break comes and goes without landing it. */
async function nextBreakLeavesItAlone(id, liveFrom) {
  const v = VARIANTS[id].version;
  const staged = await waitStaged(id, liveFrom, 180_000);
  const pidsAtStart = (await cores()).map((p) => p.ProcessId);
  const passed = await waitFor(`encoder uptime past ${BREAK_AT_S + 30} s`, async () => {
    const s = await supStatus();
    return (s?.encoder?.uptimeS ?? 0) >= BREAK_AT_S + 30 ? s.encoder.uptimeS : null;
  }, (BREAK_AT_S + 180) * 1000, 5000);
  const after = await snapshot();
  const st = readJson(STATE_FILE);
  const tl = await timeline();
  const installingAgain = tl.filter((e) => Date.parse(e.timestamp) >= liveFrom && e.message === `Installing StreamLoop ${v}. The stream restarts.`).length;
  const x = { staged, uptimeS: passed.value, pidsAtStart, after, state: st, installingAgain };
  x.checks = {
    stagedAgainUpdateNowOnly: staged.stagedSha256Matches && staged.notice === 'Update Now installs it and restarts the stream.',
    breakPassed: passed.value !== null,
    notLandedAgain: after.exeVersion === VERSION && after.supervisorVersion === VERSION && installingAgain === 0 && st?.result !== 'running' && after.updateStatus !== 'ready',
    sameSupervisorThroughTheBreak: pidsAtStart.length === 1 && JSON.stringify(after.cores.map((p) => p.pid)) === JSON.stringify(pidsAtStart),
  };
  note(`the break after the rollback of ${v}`, x);
  return x;
}

/** What a rollback leaves: `.bad` files of the exe and the slate holding N+1's, kept through the keeper's 10 s wait
 *  until the next start removes them; the old exe, slate and saved manifest back; and data\update-rolled-back naming
 *  N+1. `tRollback` is when the first `.bad` appeared, `tNextStart` when the next control process answered. */
async function rolledBackFiles(w, id, tRollback, tNextStart) {
  const gone = await waitFor('the .bad files gone after the next start', async () => (!existsSync(EXE_BAD) && !existsSync(SLATE_BAD) ? true : null), 60_000, 500);
  const tGone = tRollback === null ? null : when(w, 'files', tRollback, (v) => v && !v.bad && !v.slateBad);
  const rolled = readJson(ROLLED_BACK);
  const x = {
    badSeen: w.bad, badGoneAfterRollbackMs: rel(tGone, tRollback), nextStartAfterRollbackMs: rel(tNextStart, tRollback), rolledBack: rolled,
    exe: shaOrNull(EXE), slate: shaOrNull(SLATE),
  };
  x.checks = {
    badFilesHoldN1: w.bad.exe?.sha256 === BUILT[id].sha256 && w.bad.slate?.sha256 === slateOf(id).sha256,
    badFilesKeptUntilTheNextStart: gone.value === true && tGone !== null && tGone - tRollback >= KEEPER_RESTART_MS / 2,
    exeAndSlateBack: x.exe === sha256File(DIST_EXE) && x.slate === baseSlate().sha256 && !existsSync(EXE_OLD) && !existsSync(SLATE_OLD),
    savedManifestStillNs: readText(SAVED_MANIFEST) === servedManifest('base').bytes.toString('utf8'),
    rolledBackNamesN1: rolled?.to === VARIANTS[id].version && rolled?.from === VERSION && JSON.stringify(rolled?.parts) === JSON.stringify([SLATE_PATH]),
  };
  note(`the files after the rollback of ${id}`, x);
  return x;
}

/** P2: N+1's supervisor exits at start; the new control process rolls back the exe and the slate within 180 s. */
async function runRollback(r) {
  const c = r.checks = {};
  const id = 'n1-supervisor-fails';
  const env = { STREAMLOOP_TEST_RELEASES: writeReleases('rollback', [id]), STREAMLOOP_TEST_BREAK_AT_S: String(BREAK_AT_S) };
  await install(r, { env, label: 'rollback', updates: true });
  const w = startWatch();
  r.watch = w;
  const ctx = await theInstallsApp(r, 'rollback', { keepWindow: true });
  c['app.started'] = ctx.started;
  const staged = await waitStaged(id, r.install.tInstalled);
  const before = await snapshot();
  // through the landing and the 180 s that N+1's control process confirms
  const probe = startProbe();
  // The app follows onto N+1 within 10 s of N+1's control process answering, and is looked at while it runs.
  const ontoN1 = (async () => {
    const t = await waitFor(`${V1}'s control process`, async () => {
      const ts = when(w, 'state', w.t0, (v) => v?.to === V1 && v.result === 'running' && v.step !== 'download');
      const tg = ts === null ? null : when(w, 'control', ts, (v) => v === null);
      return tg === null ? null : when(w, 'control', tg, (v) => v?.current === V1);
    }, (BREAK_AT_S + 300) * 1000, 500);
    if (t.value === null) return null;
    await sleep(Math.max(0, t.value + FOLLOW_WITHIN_MS + 5000 - Date.now()));
    return appFollowed(w, ctx, { from: t.value, version: V1, label: `the landing of ${V1}`, windowOpen: true });
  })();
  const L = await followLanding(w, V1, { label: 'rollback' });
  const tOldGone = when(w, 'control', L.tStart, (v) => v === null);
  const tN1 = tOldGone === null ? null : when(w, 'control', tOldGone, (v) => v?.current === V1);
  // The rollback's first rename (streamloop.exe to .bad) marks when N+1's control process gave up.
  const tSwapBack = tN1 === null ? null : when(w, 'files', tN1, (v) => v?.bad === true);
  const back = await waitFor(`${VERSION} on air again`, async () => when(w, 'sup', L.tResult ?? L.tStart, (v) => v?.version === VERSION && v.alive === true), 180_000, 500);
  const live = await waitLive(`live on ${VERSION} after the rollback`, 180_000);
  await sleep(20_000);
  const p = await endProbe(probe, { by: V1 });
  const after = await snapshot();
  // ...and back onto N within 10 s of N's control process answering.
  const tN1Gone = tN1 === null ? null : when(w, 'control', tN1, (v) => v === null);
  const tNBack = tN1Gone === null ? null : when(w, 'control', tN1Gone, (v) => v?.current === VERSION);
  const appOntoN1 = await ontoN1;
  const appBackToN = await appFollowed(w, ctx, { from: tNBack, version: VERSION, label: `the rollback to ${VERSION}`, windowOpen: true });
  const files = await rolledBackFiles(w, id, tSwapBack, tNBack);
  const tl = (await timeline()).map((e) => e.message);
  const criticals = criticalsSince(L.tStart - 10_000);
  const text = `The update to ${V1} did not come up, so StreamLoop went back to ${VERSION}.`;
  r.rollback = {
    staged, before, landing: { uptimeAtLandingS: L.uptimeAtStart, n1ControlMs: rel(tN1, L.tStart), swapBackAfterN1ControlMs: rel(tSwapBack, tN1), rolledBackMs: rel(L.tResult, L.tStart),
      rolledBackAfterN1ControlMs: rel(L.tResult, tN1), liveOnNMs: rel(back.value, L.tStart), result: L.result },
    after, files, criticals, timeline: tl.slice(-12), probe: p,
    gap: gapStats(L.tStart - 5000, (back.value ?? Date.now()) + 15_000), steadyAfter: gapStats(Date.now() - 15_000, Date.now()),
  };
  r.rollback.app = { ontoN1: appOntoN1, backToN: appBackToN };
  note('rollback by the control process', r.rollback);
  r.nextBreak = await nextBreakLeavesItAlone(id, back.value ?? Date.now());
  await endWatch(w);
  await endAppWatch(ctx.aw);
  await endWindowGuard(ctx.guard);
  r.figures = { rollbackS: (r.rollback.landing.liveOnNMs ?? NaN) / 1000, swapBackAfterN1ControlS: (r.rollback.landing.swapBackAfterN1ControlMs ?? NaN) / 1000, offAirS: r.rollback.gap.maxWallGapMs / 1000,
    badKeptS: (files.badGoneAfterRollbackMs ?? NaN) / 1000, probes409: p.duringByVersion, appOntoN1S: (appOntoN1?.readyMs ?? NaN) / 1000, appBackToNS: (appBackToN.readyMs ?? NaN) / 1000 };
  Object.assign(c, {
    ...prefixed('ontoN1', appOntoN1?.checks ?? { 'app.runsTheVersionWithin10s': false }),
    ...prefixed('backToN', appBackToN.checks),
    stagedTheExeAndOnlyTheNewSlate: staged.stagedSha256Matches && staged.stagedSlateMatches && fetchedTheExeAndTheSlate(staged, id),
    landedAtTheBreak: L.uptimeAtStart !== null && L.uptimeAtStart >= BREAK_AT_S && L.uptimeAtStart < BREAK_AT_S + 30,
    n1ControlRan: tN1 !== null,
    // the window, plus a 2 s poll and its 1 s client timeout, and the supervisor's stop before the files move, which
    // waits up to 10 s for a launch helper of the failing supervisor
    rolledBackWithin180s: L.result?.result === 'rolled-back' && L.result?.to === V1 && tSwapBack !== null && tSwapBack - tN1 <= CONFIRM_MS + LAUNCH_EXIT_WAIT_MS + 5000,
    exeIsNAgain: after.exeVersion === VERSION && after.currentVersion === VERSION,
    streamingOnN: live.value !== null && after.supervisorVersion === VERSION && after.cores.length === 1 && stayedUp(r.rollback.steadyAfter, 'after the rollback'),
    ...prefixed('files', files.checks),
    changingRoutes409WhileN1Confirms: p.ok,
    oneCritical: criticals.length === 1 && criticals[0] === `**CRITICAL:** ${text}`,
    timelineSaysWhy: tl.includes(text),
    updateFilesGone: !after.files.old && !after.files.landed,
    ...prefixed('nextBreak', r.nextBreak.checks),
  });
}

/** P3: N+1's control process exits at start; the keeper stops N+1's supervisor, puts the exe and the slate back, and
 *  N's control process starts a supervisor of its own. */
async function runRollbackKeeper(r) {
  const c = r.checks = {};
  const id = 'n1-control-fails';
  const env = { STREAMLOOP_TEST_RELEASES: writeReleases('rollback-keeper', [id]), STREAMLOOP_TEST_BREAK_AT_S: String(BREAK_AT_S) };
  await install(r, { env, label: 'rollback-keeper', updates: true });
  const w = startWatch();
  r.watch = w;
  const ctx = await theInstallsApp(r, 'rollback-keeper', { keepWindow: true });
  c['app.started'] = ctx.started;
  const staged = await waitStaged(id, r.install.tInstalled);
  const before = await snapshot();
  const keeperBefore = (await keeperNow()).pid;
  const started = await waitFor(`the landing of ${V1}`, async () => when(w, 'state', w.t0, (v) => v?.to === V1 && v.result === 'running' && v.step !== 'download'), (BREAK_AT_S + 240) * 1000, 250);
  if (started.value === null) throw new Stop(`${V1} did not start landing`);
  const tStart = started.value;
  // N+1's supervisor comes up from the landing; its PID is the one N must replace.
  const n1Sup = await waitFor(`the ${V1} supervisor`, async () => (when(w, 'sup', tStart, (v) => v?.version === V1) !== null ? (await cores()).map((p) => p.ProcessId) : null), 120_000, 500);
  const tN1Sup = when(w, 'sup', tStart, (v) => v?.version === V1);
  const recovered = await waitFor('the keeper\'s [RECOVER] line', async () => (keeperLog().includes(RECOVER) ? true : null), 120_000, 250);
  const tRecover = Date.now();
  // N+1's control process never answers, so the first after the old one went is N's again.
  const tOldGone = when(w, 'control', tStart, (v) => v === null);
  const tNControl = await waitFor(`${VERSION}'s control process`, async () => (tOldGone === null ? null : when(w, 'control', tOldGone, (v) => v?.current === VERSION)), 90_000, 250);
  await nodeUp(`${VERSION} after the keeper's rollback`, 90_000);
  // N's supervisor alive again after N+1's, which the landing started.
  const back = await waitFor(`${VERSION} on air again`, async () => (tN1Sup === null ? null : when(w, 'sup', tN1Sup, (v) => v?.version === VERSION && v.alive === true)), 180_000, 500);
  const live = await waitLive(`live on ${VERSION} after the keeper's rollback`, 180_000);
  await sleep(20_000);
  const after = await snapshot();
  // N+1's control process never answered, so the app from before stays.
  const appStays = await appFollowed(w, ctx, { from: tNControl.value, version: VERSION, label: 'the keeper\'s rollback', follows: false, windowOpen: true });
  // Read only now: the keeper logs [RECOVER] within a millisecond of its swap, before the watch's next look.
  const tSwapBack = when(w, 'files', tStart, (v) => v?.bad === true);
  const files = await rolledBackFiles(w, id, tSwapBack, tNControl.value);
  const kLog = keeperLog();
  const tl = (await timeline()).map((e) => e.message);
  // The keeper stopped N+1's supervisor before its rollback, so N's version rule has nothing to replace.
  const replaceText = `Restarting the supervisor: it runs ${V1}, this is ${VERSION}.`;
  const [iStopping, iStopped, iRecover] = [KEEPER_STOPPING, KEEPER_STOPPED, RECOVER].map((line) => kLog.lastIndexOf(line));
  // N settles the progress the keeper's rollback left at the landing's start step, and reports it as the check that
  // failed: N+1's stream did start, but N+1 never confirmed itself.
  const whyText = `The update to ${V1} failed at checking the new version: The updated StreamLoop stopped before it was confirmed. Still on ${VERSION}.`;
  const st = readJson(STATE_FILE);
  const keeper = await keeperNow();
  r.rollbackKeeper = {
    staged, before, keeperBefore, keeper, n1SupervisorPids: n1Sup.value, n1SupervisorMs: rel(tN1Sup, tStart), recoverSeenMs: rel(tRecover, tStart), swapBackMs: rel(tSwapBack, tStart),
    nControlMs: rel(tNControl.value, tStart), liveOnNMs: rel(back.value, tStart), nSupervisorAfterNControlMs: rel(back.value, tNControl.value), uptimeAtLandingS: uptimeBefore(w, tStart),
    after, files, state: st, keeperLogTail: kLog.trim().split(/\r?\n/).slice(-12), timeline: tl.slice(-12),
    gap: gapStats(tStart - 5000, (tN1Sup ?? tStart) + 15_000), replaceGap: gapStats(tNControl.value ?? tRecover, (back.value ?? Date.now()) + 15_000), steadyAfter: gapStats(Date.now() - 15_000, Date.now()),
    criticals: criticalsSince(tStart - 10_000),
  };
  r.rollbackKeeper.app = { stays: appStays };
  note('rollback by the keeper', r.rollbackKeeper);
  r.nextBreak = await nextBreakLeavesItAlone(id, back.value ?? Date.now());
  await endWatch(w);
  await endAppWatch(ctx.aw);
  await endWindowGuard(ctx.guard);
  r.figures = { rollbackS: (r.rollbackKeeper.liveOnNMs ?? NaN) / 1000, recoverLineS: (r.rollbackKeeper.recoverSeenMs ?? NaN) / 1000, nSupervisorS: (r.rollbackKeeper.nSupervisorAfterNControlMs ?? NaN) / 1000,
    landingGapS: r.rollbackKeeper.gap.maxWallGapMs / 1000, replaceGapS: r.rollbackKeeper.replaceGap.maxWallGapMs / 1000, badKeptS: (files.badGoneAfterRollbackMs ?? NaN) / 1000 };
  Object.assign(c, {
    ...appStays.checks,
    stagedTheExeAndOnlyTheNewSlate: staged.stagedSha256Matches && staged.stagedSlateMatches && fetchedTheExeAndTheSlate(staged, id),
    landedAtTheBreak: r.rollbackKeeper.uptimeAtLandingS !== null && r.rollbackKeeper.uptimeAtLandingS >= BREAK_AT_S && r.rollbackKeeper.uptimeAtLandingS < BREAK_AT_S + 30,
    n1SupervisorCameUp: n1Sup.value?.length === 1,
    n1ControlProcessExited1: /StreamLoop stopped unexpectedly \(exit code 1\)\./.test(kLog),
    recoverInTheKeepersLog: recovered.value === true,
    ...prefixed('files', files.checks),
    // the keeper's log: the stop asked, the port closed, then the files put back
    n1SupervisorStoppedByTheKeeperBeforeTheSwap: iStopping !== -1 && iStopping < iStopped && iStopped < iRecover,
    nStartedASupervisorOfItsOwn: n1Sup.value?.length === 1 && after.cores.length === 1 && after.cores[0].pid !== n1Sup.value[0] && after.supervisorVersion === VERSION && !tl.includes(replaceText),
    exeIsNAgain: after.exeVersion === VERSION && after.currentVersion === VERSION,
    streamBack: live.value !== null && stayedUp(r.rollbackKeeper.steadyAfter, 'after the keeper rollback'),
    progressSaysRolledBack: st?.to === V1 && st.result === 'rolled-back',
    timelineSaysWhy: tl.includes(whyText),
    oneCritical: r.rollbackKeeper.criticals.length === 1 && r.rollbackKeeper.criticals[0] === `**CRITICAL:** ${whyText}`,
    oneKeeper: keeper.pid !== undefined,
    ...prefixed('nextBreak', r.nextBreak.checks),
  });
}

/** P4: N+1's manifest signed by another key stages nothing. P5: ffmpeg.exe deleted while StreamLoop is quit comes
 *  back through repair at the next start, before the stream goes live. */
async function runParts(r) {
  const c = r.checks = {};
  const other = makeTestKey();
  const env = { STREAMLOOP_TEST_RELEASES: writeReleases('parts', ['partChange'], { signers: { partChange: other } }) };
  await install(r, { env, label: 'parts', updates: true });
  await theInstallsApp(r, 'parts', { keepWindow: false });

  // P4: the first check, 30 s after the start, fetches N+1's manifest and signature and refuses them.
  const refused = await waitFor('the notice that the download was refused', async () => {
    const u = await updStatus();
    return u?.notice === NOT_SIGNED ? u : null;
  }, 180_000, 1000);
  await sleep(5000);
  const u4 = await updStatus();
  const v = VARIANTS.partChange.version;
  const fetched = fetchedSince(r.install.tInstalled);
  const p4 = r.P4 = {
    noticeMs: refused.ms, status: u4?.status ?? null, latestVersion: u4?.latestVersion ?? null, notice: u4?.notice ?? null, fetched,
    update: existsSync(UPDATE_DIR) ? filesUnder(UPDATE_DIR) : null, exeVersion: await exeVersion(),
  };
  Object.assign(c, {
    'P4.noticeSaysTheDownloadWasRefused': refused.value !== null && p4.notice === NOT_SIGNED,
    'P4.fetchedOnlyTheManifestAndItsSignature': fetched.includes(`200 /partChange/streamloop-v${v}.json`) && fetched.includes(`200 /partChange/streamloop-v${v}.json.sig`)
      && !fetched.some((f) => f.includes(`/partChange/${exeName(v)}`)) && !fetched.some((f) => f.includes(assetOf(slateOf('partChange')))),
    'P4.nothingStaged': !existsSync(STAGED) && !existsSync(STAGED_RECORD) && !existsSync(join(UPDATE_DIR, 'parts')) && p4.status !== 'ready',
    'P4.stillN': p4.exeVersion === VERSION && (await supStatus())?.version === VERSION,
  });

  // P5: quit, ffmpeg.exe deleted, the app started again. Its keeper's control process finds the part missing, holds the
  // stream and downloads it; the host holds that download until /api/status has shown the repair.
  const p5 = r.P5 = {};
  p5.quit = await quitAndEnd('P5');
  const ffmpeg = BASE.parts.find((p) => p.path === FFMPEG_PATH);
  unlinkSync(FFMPEG_EXE);
  p5.deleted = !existsSync(FFMPEG_EXE);
  const release = assetServer.hold(assetOf(ffmpeg));
  let released = false;
  try {
    const shown = await gate(r, 'P5: the app started again');
    const t5 = Date.now();
    await openApp('P5', shown ? [] : ['--tray']);
    p5.apiUpMs = await nodeUp('P5 with ffmpeg.exe missing', 60_000);
    const shownRepair = await waitFor('/api/status.repair', async () => (await nodeStatus())?.repair ?? null, 60_000, 250);
    const held = await waitFor('the repair\'s download at the host', async () => (assetLog.some((a) => a.ms >= t5 && a.status === 'held' && a.path === `/parts/${assetOf(ffmpeg)}`) ? true : null), 60_000, 250);
    await sleep(3000);
    p5.whileHeld = { repair: shownRepair.value, coresWhileHeld: (await cores()).length, stream: (await nodeStatus())?.stream ?? null };
    release();
    released = true;
    const tRelease = Date.now();
    const back = await waitFor('ffmpeg.exe back', async () => (shaOrNull(FFMPEG_EXE) === ffmpeg.sha256 ? true : null), 120_000, 500);
    p5.backMs = back.value ? Date.now() - tRelease : null;
    const cleared = await waitFor('/api/status.repair cleared', async () => (((await nodeStatus())?.repair ?? null) === null ? true : null), 60_000, 500);
    const live = await waitLive('live after the repair', 240_000);
    p5.liveAfterReleaseMs = live.value ? Date.now() - tRelease : null;
    p5.timeline = (await timeline()).map((e) => e.message).slice(-10);
    const totalMb = Math.ceil(ffmpeg.size / (1024 * 1024));
    Object.assign(c, {
      'P5.deletedWhileQuit': p5.quit.ok && p5.deleted,
      'P5.repairShowsInStatus': shownRepair.value !== null && shownRepair.value.totalMb === totalMb && shownRepair.value.error === null && held.value === true,
      'P5.noStreamWhileItIsMissing': p5.whileHeld.coresWhileHeld === 0,
      'P5.theFileIsBack': back.value === true && cleared.value === true && !existsSync(`${FFMPEG_EXE}.part`),
      'P5.theStreamGoesLive': live.value !== null && (await supStatus())?.version === VERSION,
      'P5.noRepairFailure': !p5.timeline.includes('StreamLoop is missing a file it needs and could not download it. Check the internet connection.'),
    });
  } finally {
    if (!released) release();
  }
  r.figures = { P4noticeS: (p4.noticeMs ?? NaN) / 1000, P5backS: (p5.backMs ?? NaN) / 1000, P5liveS: (p5.liveAfterReleaseMs ?? NaN) / 1000 };
}

/** A role a later version may add to data\twitch-auth.json: nothing signs in with it, and the store keeps it. */
const TWITCH_AUTH_TEXT = `${JSON.stringify({ chatBot: { login: 'streamloop-harness', userId: '0', note: 'a role this version does not know' } }, null, 2)}\n`;

/** `ROOT\streamloop.exe uninstall --quiet ARGS`, as Settings, Apps runs the quiet one; its copy in %TEMP% removes the
 *  files once the uninstall has exited, then itself. Answers once that copy's file is gone. */
async function uninstallQuiet(label, args) {
  const t = Date.now();
  const res = await run(EXE, ['uninstall', '--quiet', ...args], { cwd: tmpdir(), env: { ...process.env, ...runEnv }, encoding: 'utf8', timeout: 180_000 });
  const exitedMs = Date.now() - t;
  const log = () => readText(UNINSTALL_LOG) ?? '';
  const copy = /This exe was copied to (.+\.exe)\./.exec(log())?.[1] ?? null;
  // The copy logs its start, then removes the folder and, through cmd.exe, about 2 s after it exits, itself.
  const ran = await waitFor(`the uninstall's copy to run (${label})`, async () => (/Removing .+ once process \d+ has exited\./.test(log()) ? true : null), 60_000, 500);
  const gone = await waitFor(`the uninstall's copy gone (${label})`, async () => (copy !== null && !existsSync(copy) ? true : null), 120_000, 500);
  copyEvidence(UNINSTALL_LOG, `uninstall-${label}.log`);
  const x = {
    exit: res.status, stdout: String(res.stdout ?? '').trim().split(/\r?\n/), stderr: String(res.stderr ?? '').trim(), exitedMs, copy,
    copyRan: ran.value === true, copyGoneMs: gone.value ? Date.now() - t : null, log: log().trim().split(/\r?\n/).slice(-10),
  };
  note(`uninstall (${label})`, x);
  return x;
}

/** U1, U2 and U3. */
async function runUninstall(r) {
  const c = r.checks = {};
  // A settings folder before the install, as a kept uninstall leaves one: the config (playlist still the example's)
  // and a sign-in file with only a role this version does not know.
  await install(r, { label: 'uninstall', before: () => { mkdirSync(DATA, { recursive: true }); writeFileSync(TWITCH_AUTH, TWITCH_AUTH_TEXT); } });
  await theInstallsApp(r, 'uninstall', { keepWindow: false });
  await sleep(10_000);
  const s0 = await installSnapshot();
  const configBefore = readText(CONFIG);
  r.before = { snapshot: snapBrief(s0), registration: await registration(), config: configFacts(), twitchAuth: readText(TWITCH_AUTH) };
  c['setup.registeredAndLive'] = oneOfEach(s0) && r.before.registration.run !== null && r.before.registration.entry !== null && r.before.registration.link !== null
    && r.before.twitchAuth === TWITCH_AUTH_TEXT && r.before.config.keySet;
  r.keyGrep = grepTree(ROOT, KEY);

  // U1: settings kept.
  const u1 = r.U1 = await uninstallQuiet('U1', []);
  const tU1 = Date.now();
  u1.files = filesUnder(ROOT);
  u1.registration = await registration();
  u1.running = (await underS()).map((p) => `${p.Name} ${p.ProcessId}`);
  u1.supervisor = await supQuick();
  u1.port4417 = await portOpen(4417);
  u1.packetsAfter = packets.filter((p) => p.ms >= tU1 + 2000).length;
  Object.assign(c, {
    'U1.saysItIsRemoved': u1.exit === 0 && u1.stdout[0] === 'Removing StreamLoop...'
      && u1.stdout.at(-1) === `StreamLoop is being removed from this PC. Your settings and sign-ins stay in ${ROOT} for when you install it again.`,
    'U1.theStreamStops': u1.supervisor === null && !u1.port4417 && u1.packetsAfter === 0,
    'U1.appKeeperControlAndSupervisorEnd': u1.running.length === 0,
    'U1.onlyTheSettingsStay': JSON.stringify(u1.files) === JSON.stringify([join('app', 'config.json'), join('data', 'twitch-auth.json')]),
    'U1.configAndSignInByteForByte': readText(CONFIG) === configBefore && readText(TWITCH_AUTH) === TWITCH_AUTH_TEXT,
    'U1.noRunValueLinkOrEntry': nothingRegistered(u1.registration),
    'U1.theCopyRemovedItself': u1.copyRan && u1.copyGoneMs !== null,
  });

  // U2: an install into that folder keeps the config, the key and the sign-in file, and goes live without the
  // first-run setup. It runs with --no-autostart, so it writes no Run value.
  stopReader();
  resetReader();
  const i2 = await install(r, { label: 'uninstall-again', fresh: false, plant: false, autostart: false });
  r.U2 = { install: { exit: i2.exit, firstRun: i2.firstRun, toLiveMs: i2.toLiveMs, beforeWizard: i2.beforeWizard }, config: configFacts(), twitchAuth: readText(TWITCH_AUTH), registration: await registration() };
  Object.assign(c, {
    'U2.installedIntoTheKeptFolder': i2.exit === 0 && i2.configText === configBefore,
    'U2.configKeyAndSignInBack': r.U2.config.keyBlobSha256 === r.before.config.keyBlobSha256 && r.U2.config.keySet && r.U2.twitchAuth === TWITCH_AUTH_TEXT,
    'U2.noFirstRunSetup': i2.firstRun === false && i2.setupCheck === undefined,
    'U2.liveByItself': i2.toLiveMs !== null,
    'U2.registeredAgain': r.U2.registration.entry?.InstallLocation === ROOT && r.U2.registration.link?.target === EXE,
    'U2.noRunValueWithNoAutostart': r.U2.registration.run === null,
  });
  await theInstallsApp(r, 'uninstall-again', { keepWindow: false });
  await sleep(10_000);
  r.keyGrep2 = grepTree(ROOT, KEY);

  // U3: the settings removed too.
  const u3 = r.U3 = await uninstallQuiet('U3', ['--remove-settings']);
  u3.folder = existsSync(ROOT);
  u3.registration = await registration();
  u3.running = (await underS()).map((p) => `${p.Name} ${p.ProcessId}`);
  r.removedByRun = !u3.folder;
  Object.assign(c, {
    'U3.saysItIsRemoved': u3.exit === 0 && u3.stdout[0] === 'Removing StreamLoop...' && u3.stdout.at(-1) === 'StreamLoop is being removed from this PC.',
    'U3.theFolderIsGone': !u3.folder,
    'U3.nothingRunsOrIsRegistered': u3.running.length === 0 && nothingRegistered(u3.registration),
    'U3.theCopyRemovedItself': u3.copyRan && u3.copyGoneMs !== null,
    keyInNoInstallFile: r.keyGrep.files > 0 && r.keyGrep.hits.length === 0 && r.keyGrep2.files > 0 && r.keyGrep2.hits.length === 0,
  });
  r.figures = { U1exitS: u1.exitedMs / 1000, U1copyGoneS: (u1.copyGoneMs ?? NaN) / 1000, U2toLiveS: (i2.toLiveMs ?? NaN) / 1000, U3exitS: u3.exitedMs / 1000, U3copyGoneS: (u3.copyGoneMs ?? NaN) / 1000 };
}

// the move of a 3.2.2 ZIP install: its own updater lands the bridge, which hands START.bat over to the keeper

/** The START.bat windows this session started; a teardown ends those still open. */
const BATS = new Set();
/** The control process's log, every day of it. */
function controlLog() {
  if (!existsSync(LOGS)) return '';
  return readdirSync(LOGS).filter((n) => /^streamloop-\d{4}-\d{2}-\d{2}\.log$/.test(n)).sort().map((n) => readFileSync(join(LOGS, n), 'utf8')).join('');
}
/** What a START.bat this run started wrote to its console. */
const consoleOf = (label) => readText(join(runOut, `console-${label}.log`)) ?? '';
const MOVING_OFF = 'Moving off START.bat: StreamLoop closes and starts again in a moment. The stream stays on air.';
/** The keeper's log has it starting `pid` with `restart`, and no control process of its found the port taken. */
const keeperStartedAgain = (pid) => pid != null && keeperLog().includes(`Started StreamLoop again (process ${pid}).`) && !keeperLog().includes('(exit code 2)');
const STAYS_OPEN = 'START.bat is still open, so it stays until a later start';
const sameSet = (a, b) => JSON.stringify([...(a ?? [])].sort()) === JSON.stringify([...(b ?? [])].sort());
const ids = (procs) => procs.map((p) => p.ProcessId);

/** v3.2.2's ZIP extracted as a person extracts it, its streamloop\ folder becoming ROOT, with app\config.json from the
 *  ZIP's own example and dist's yt-dlp in place of the ZIP's week-older one, as the box's own yt-dlp update keeps it
 *  current (off here). START.bat starts it as its app does, and the wizard's calls take it live. */
async function zipInstall(r, zip, { env, label, updates, holdPause = false }) {
  runEnv = { PATH: pathNoFfmpeg(), ...env };
  for (const dir of [ROOT, ZIP_STAGE]) rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 1000 });
  exeVersions.clear();
  const i = { label, zip: basename(zip) };
  i.extractMs = await extract(zip, ZIP_STAGE);
  renameSync(join(ZIP_STAGE, 'streamloop'), ROOT);
  rmSync(ZIP_STAGE, { recursive: true, force: true });
  r.installed = true;
  i.shipped = { startBat: existsSync(START_BAT), readme: existsSync(README), configExample: existsSync(join(ROOT, 'app', 'config.example.json')), config: existsSync(CONFIG) };
  KNOWN_EXES.set(sha256File(EXE), V322);
  i.exeVersion = await exeVersion();
  const ytdlp = BASE.parts.find((p) => p.path === 'yt-dlp/yt-dlp.exe');
  copyFileSync(join(BASE.partsDir, assetOf(ytdlp)), partFile(ytdlp.path));
  writeQuietConfig(ROOT, { port: API_PORT, autoUpdateCheck: updates });
  i.parts = Object.fromEntries(PART_PATHS.map((p) => [p, shaOrNull(partFile(p))]));
  i.tStart = Date.now();
  const bat = startBat(ROOT, label, runEnv, { fromApp: true, holdPause });
  BATS.add(bat);
  i.batPid = bat.pid;
  i.controlUpMs = await nodeUp(`${label}: ${V322} under its START.bat`);
  i.firstRun = (await nodeStatus())?.firstRun ?? null;
  if (i.firstRun) await wizard(i);
  const live = await waitLive(`live on ${V322} (${label})`);
  if (!live.value) throw new Stop(`${label}: ${V322} did not go live`);
  i.startToLiveMs = Date.now() - i.tStart;
  i.tLive = Date.now();
  runReader();
  i.versions = { exe: i.exeVersion, supervisor: (await supStatus())?.version ?? null, control: (await updStatus())?.currentVersion ?? null };
  note(`${label}: v${V322} live`, i);
  return { i, bat };
}

/** Waits for 3.2.2's updater to stage `id`'s exe as `_update\streamloop.exe`, which it renames there only once the
 *  checksum and `--version` match, with the offer up. */
async function waitExeStaged(id, since, timeoutMs = 240_000) {
  const v = versionOf(id);
  const got = await waitFor(`${v} staged by ${V322}`, async () => {
    const u = await updStatus();
    return existsSync(STAGED) && u?.status === 'idle' && u.updateAvailable && u.latestVersion === v ? u : null;
  }, timeoutMs, 1000);
  return {
    ms: got.ms, status: got.value?.status ?? null, latestVersion: got.value?.latestVersion ?? null, notice: got.value?.nodeNotice ?? got.value?.notice ?? null,
    stagedSha256Matches: shaOrNull(STAGED) === exeShaOf(id), uptimeS: (await supStatus())?.encoder?.uptimeS ?? null, fetched: fetchedSince(since),
  };
}
/** 3.2.x's staging fetched `id`'s exe and its checksum and nothing else: not the ZIP it requires, no manifest, no part. */
const fetchedOnlyTheExeAndItsChecksum = (staged, id) => sameSet(staged.fetched, [`200 /${id}/${exeName(versionOf(id))}`, `200 /${id}/${exeName(versionOf(id))}.sha256`]);

/** M1 and P1 on one 3.2.2 install moved at the planned break, then M2 on a second one moved by Update Now. */
async function runFrom322(r) {
  r.checks = {};
  if (BRIDGE_ROLE === 'past') {
    throw new Skip(`dist is ${VERSION}, past the bridge ${BRIDGE_VERSION}: a ${V322} now moves through the released ${BRIDGE_VERSION}, which this run does not have`);
  }
  const { zip, facts } = await releaseZip(`v${V322}`, V322_CACHE);
  r.v322 = facts;
  r.checks.v322ZipMatchesItsChecksum = facts.match;
  if (!facts.match) throw new Stop(`v${V322}'s ZIP does not match its release's checksum`);
  // 3.2.2 moves the StreamLoop.vbs it finds in the Startup folder at start: here an empty one of the run's own.
  const startup = mkdtempSync(join(tmpdir(), 'sl-startup-'));
  try {
    await moveAtTheBreak(r, zip, startup);
    await endInstall(r, false, 'M1');
    resetReader();
    await moveUnderAnOpenStartBat(r, zip, startup);
  } finally {
    rmSync(startup, { recursive: true, force: true });
  }
}

/** M1: 3.2.2 under START.bat, its app in the tray, lands the bridge at the planned break; the bridge confirms under
 *  START.bat and hands over to a keeper; a start under it removes START.bat and README.txt. P1: 3.3.1 then lands every
 *  part that differs from its manifest. */
async function moveAtTheBreak(r, zip, startup) {
  const c = r.checks;
  const m = r.M1 = {};
  const env = { STREAMLOOP_TEST_RELEASES: writeReleases('from322', FROM322_IDS, { bridges: [BRIDGE_ID] }), STREAMLOOP_TEST_BREAK_AT_S: String(BREAK_AT_S), STREAMLOOP_TEST_STARTUP_DIR: startup };
  const { i, bat } = await zipInstall(r, zip, { env, label: 'from322', updates: true });
  m.install = i;
  const w = r.watch = startWatch();
  const aw = r.appWatch = startAppWatch();
  const app = await openApp('from322: the 3.2.2 app in the tray', ['--tray']);
  const seen = await waitFor('the 3.2.2 app', async () => (aliveApps(aw).includes(app.pid) ? true : null), 30_000, 500);
  const ctx = { aw, shown: false, guard: null };
  m.registrationBefore = await registration();

  // 3.2.2's first check, 30 s after its start, stages the bridge's exe; it lands at 300 s of encoder uptime.
  const staged = m.staged = await waitExeStaged(BRIDGE_ID, i.tStart);
  const configBefore = readJson(CONFIG);
  const before = await snapshot();
  const landing = m.landing = await onAirLanding(r, w, startProbe(), VM0, 'from322 break', before, { ctx, windowOpen: false });
  const { L } = landing;
  const tOk = when(w, 'state', L.tStart, (v) => v?.to === VM0 && v.result === 'ok');
  // 3.2.2's control process, START.bat's child before the landing.
  const ctl322 = aw.samples.flatMap((s) => s.controls).find((x) => x.parent === bat.pid)?.pid ?? null;
  // The keeper the bridge's first control process started under START.bat, and the PID it named with --after.
  const keeperRow = w.rows.find((x) => x.kind === 'keeper' && x.t >= L.tStart && x.v?.controlPid != null);
  const kept = keeperRow?.v ?? null;
  const supsAtConfirm = aw.samples.find((s) => s.t >= (tOk ?? Infinity))?.supervisors ?? null;
  const saved = await waitFor('the bridge\'s manifest saved', async () => (readText(SAVED_MANIFEST) === servedManifest(BRIDGE_ID).bytes.toString('utf8') ? true : null), 60_000, 1000);
  const sNow = installCensus(await underS());
  const k = sNow.keepers.find((p) => p.ProcessId === kept?.keeperPid) ?? null;
  const keeper = k && { pid: k.ProcessId, exe: k.ExecutablePath, cmd: k.CommandLine };
  const first = Number(/--after (\d+)$/.exec(String(keeper?.cmd ?? '').trim())?.[1] ?? 0) || null;
  m.handover = {
    confirmedMs: rel(tOk, L.tStart), control322: ctl322, firstControl: first, batPid: bat.pid,
    // It may live only a second under START.bat, so a census once a second can miss it.
    firstControlSeenUnderStartBat: aw.samples.some((s) => s.controls.some((x) => x.pid === first && x.parent === bat.pid)),
    batExit: bat.exitCode, batEndedAfterConfirmMs: rel(bat.exitedAt, tOk), keeper, keeperStartedControlAfterConfirmMs: rel(keeperRow?.t ?? null, tOk), record: kept,
    supervisorsAtConfirm: supsAtConfirm, now: { keepers: ids(sNow.keepers), controls: sNow.controls.map((p) => ({ pid: p.ProcessId, parent: p.ParentProcessId })), startBats: ids(sNow.startBats), supervisors: ids(sNow.supervisors) },
    // From 2 s before the confirmation or START.bat's end, whichever came first, as the watch may see either late.
    gap: gapStats(Math.min(tOk ?? L.tStart, bat.exitedAt ?? Infinity) - 2000, Date.now()), console: consoleOf('from322').trim().split(/\r?\n/).slice(-6),
    filesAfterTheFirstKeeperStart: { startBat: existsSync(START_BAT), readme: existsSync(README) },
    filesGoneAfterConfirmMs: rel(tOk === null ? null : when(w, 'files', tOk, (v) => v && !v.startBat && !v.readme), tOk),
  };
  const h = m.handover;
  h.waitedForIt = keeperLog().includes(`Waiting for StreamLoop (process ${first}) to close before starting it again.`);
  // 3.2.2's exe, which its app runs from until it follows, goes by the keeper's first start's retries, before the kill below.
  const oldGone = await waitFor('streamloop.exe.old gone after the move', async () => (!existsSync(EXE_OLD) ? true : null), OLD_GONE_WITHIN_MS + 20_000, 500);
  h.exeOldGoneAfterConfirmMs = rel(oldGone.value ? when(w, 'files', tOk ?? L.tStart, (v) => v && !v.old) : null, tOk);
  m.registration = await registration();
  m.registrationLines = controlLog().split(/\r?\n/).filter((l) => l.includes('Checked the entry in Settings, Apps'));
  // 3.3.0's load writes the config back without autoOpenAdmin, which its schema dropped; every other setting stays.
  m.configDiff = configDiff(configBefore, readJson(CONFIG));
  const { configAndKeyKept, ...landingChecks } = landing.checks;
  m.configAndKeyKeptByteForByte = configAndKeyKept;
  const text = consoleOf('from322');
  const CAME_UP = `INFO: The update came up {"version":"${VM0}"}`;
  Object.assign(c, prefixed('M1', {
    v322Live: i.versions.exe === V322 && i.versions.supervisor === V322 && i.versions.control === V322 && i.shipped.startBat && i.shipped.readme,
    appStarted: seen.value === true,
    nothingRegisteredBefore: nothingRegistered(m.registrationBefore),
    stagedTheBridgeExeBeforeTheBreak: staged.stagedSha256Matches && fetchedOnlyTheExeAndItsChecksum(staged, BRIDGE_ID) && staged.uptimeS !== null && staged.uptimeS < BREAK_AT_S,
    landedAtTheBreak: landing.times.uptimeAtLandingS !== null && landing.times.uptimeAtLandingS >= BREAK_AT_S && landing.times.uptimeAtLandingS < BREAK_AT_S + 30,
    ...landingChecks,
    configKeptButTheDroppedKey: sameSet(m.configDiff.dropped, ['autoOpenAdmin']) && m.configDiff.added.length === 0 && m.configDiff.changed.length === 0
      && landing.after.config.keyBlobSha256 === before.config.keyBlobSha256 && landing.after.config.keySet,
    // Its log lines went to START.bat's console: the confirmation, then the move.
    confirmedUnderStartBat: tOk !== null && text.includes(CAME_UP) && text.indexOf(CAME_UP) < text.indexOf(MOVING_OFF),
    registeredAtTheMove: entryOfInstall(m.registration.entry, { exe: EXE, root: ROOT, version: VM0 }) && m.registration.link?.target === EXE
      && /"outcome":"Registered"/.test(m.registrationLines[0] ?? ''),
    // The keeper writes its wait line only when that process is still there to open; it may have exited already.
    startedDetachKeeperAfterItself: keeper !== null && first !== null && first !== ctl322 && String(keeper.exe ?? '').toLowerCase() === EXE.toLowerCase()
      && /\bkeeper --root .+ --after \d+$/.test(String(keeper.cmd ?? '').trim()) && text.includes(MOVING_OFF) && keeperStartedAgain(kept?.controlPid),
    // The watch reads the confirmation off a poll, which can come after START.bat ended; its console has the order.
    startBatEnded: bat.exitedAt !== null && bat.exitCode === 0 && bat.exitedAt > L.tStart
      && text.indexOf(MOVING_OFF) > text.indexOf(CAME_UP) && text.indexOf('StreamLoop stopped.') > text.indexOf(MOVING_OFF),
    aKeeperAndANewControlProcessRun: kept !== null && kept.controlPid !== first && JSON.stringify(h.now.keepers) === JSON.stringify([kept.keeperPid])
      && h.now.controls.length === 1 && h.now.controls[0].parent === kept.keeperPid && h.now.startBats.length === 0,
    sameSupervisorThroughTheMove: supsAtConfirm?.length === 1 && JSON.stringify(h.now.supervisors) === JSON.stringify(supsAtConfirm) && stayedUp(h.gap, 'M1 hand-over'),
    savedTheBridgesManifest: saved.value === true,
    oldExeGoneWithin2Min: oldGone.value === true && h.exeOldGoneAfterConfirmMs !== null && h.exeOldGoneAfterConfirmMs <= OLD_GONE_WITHIN_MS,
  }));

  // The keeper starts the next control process after a kill; START.bat and README.txt are gone by then at the latest.
  const [ctl] = h.now.controls.map((x) => x.pid);
  const tKill = Date.now();
  await run('taskkill', ['/F', '/PID', String(ctl)]);
  const back = await waitFor('the keeper\'s next control process', async () => {
    const ctls = (await underS()).filter(isControl).map((p) => p.ProcessId);
    return ctls.length === 1 && ctls[0] !== ctl ? ctls[0] : null;
  }, 40_000, 250);
  const tBack = Date.now();
  await nodeUp('from322 after the keeper\'s restart', 30_000);
  const gone = await waitFor('START.bat and README.txt gone', async () => (!existsSync(START_BAT) && !existsSync(README) ? true : null), 30_000, 500);
  await sleep(10_000);
  const sRestart = installCensus(await underS());
  m.nextStart = {
    killed: ctl, control: back.value, newControlMs: back.value === null ? null : tBack - tKill, gone: gone.value === true,
    // A START.bat still closing when the keeper's first control process starts keeps them until the next start.
    goneAt: !h.filesAfterTheFirstKeeperStart.startBat && !h.filesAfterTheFirstKeeperStart.readme ? 'the keeper\'s first start' : 'the next start',
    removedLines: controlLog().split(/\r?\n/).filter((l) => /Removed .*(START\.bat|README\.txt), which StreamLoop no longer uses/.test(l)),
    supervisors: ids(sRestart.supervisors), gap: gapStats(tKill - 2000, Date.now()),
  };
  Object.assign(c, prefixed('M1', {
    startBatAndReadmeGoneByTheNextStart: m.nextStart.gone && m.nextStart.removedLines.length === 2,
    theKeeperStartedTheNextControlProcess: back.value !== null && m.nextStart.newControlMs >= KEEPER_RESTART_MS - 500 && m.nextStart.newControlMs <= KEEPER_RESTART_MS + 10_000
      && readJson(KEEPER_RECORD)?.keeperPid === kept?.keeperPid,
    sameSupervisorThroughTheRestart: JSON.stringify(m.nextStart.supervisors) === JSON.stringify(supsAtConfirm) && stayedUp(m.nextStart.gap, 'M1 next start'),
  }));

  // P1: 3.3.1, listed from the start, is staged by the keeper's control process and lands at the planned break of
  // the supervisor the bridge launched, with every part whose file differs from 3.3.1's manifest.
  const p = r.P1 = {};
  const listed = servedManifest('next-minor-1').manifest.parts.filter((x) => x.update);
  p.differing = listed.filter((x) => shaOrNull(partFile(x.path)) !== x.sha256).map((x) => x.path);
  const slateBefore = shaOrNull(SLATE);
  p.staged = await waitStaged('next-minor-1', tBack);
  const before1 = await snapshot();
  const keeperBefore = (await keeperNow()).pid;
  const landing1 = p.landing = await withParts(w, 'next-minor-1', await onAirLanding(r, w, startProbe(), VM1, 'from322 P1', before1, { ctx, windowOpen: false }),
    keeperBefore, slateBefore, { paths: listed.map((x) => x.path) });
  Object.assign(c, prefixed('P1', {
    stagedTheExeAndEveryPartThatDiffers: p.differing.includes(SLATE_PATH) && p.staged.stagedSha256Matches && p.staged.stagedSlateMatches
      && fetchedTheExeAnd(p.staged, 'next-minor-1', listed.filter((x) => p.differing.includes(x.path)).map(assetOf)) && sameSet(p.staged.stagedRecord?.parts, p.differing),
    stagedBeforeTheBreak: p.staged.uptimeS !== null && p.staged.uptimeS < BREAK_AT_S,
    landedAtTheBreak: landing1.times.uptimeAtLandingS !== null && landing1.times.uptimeAtLandingS >= BREAK_AT_S && landing1.times.uptimeAtLandingS < BREAK_AT_S + 30,
    ...landing1.checks,
  }));
  await endWatch(w);
  await endAppWatch(aw);
  m.watch = { rows: w.rows };
  r.figures = {
    M1: {
      stagedAtUptimeS: staged.uptimeS, landedAtUptimeS: landing.times.uptimeAtLandingS, newVersionLiveS: (landing.times.newVersionLiveMs ?? NaN) / 1000,
      confirmedS: (h.confirmedMs ?? NaN) / 1000, offAirS: landing.gap.maxWallGapMs / 1000, reconnects: landing.gap.readerReconnects,
      startBatEndedAfterConfirmS: (h.batEndedAfterConfirmMs ?? NaN) / 1000, keeperControlAfterConfirmS: (h.keeperStartedControlAfterConfirmMs ?? NaN) / 1000,
      handoverGapMs: h.gap.maxWallGapMs, handoverReconnects: h.gap.readerReconnects, appFollowS: (landing.app?.readyMs ?? NaN) / 1000,
      filesGoneAfterConfirmS: (h.filesGoneAfterConfirmMs ?? NaN) / 1000, filesGoneAt: m.nextStart.goneAt, keeperWaitedForIt: h.waitedForIt,
      configDropped: m.configDiff.dropped, oldExeGoneAfterConfirmS: (h.exeOldGoneAfterConfirmMs ?? NaN) / 1000, nextStartS: (m.nextStart.newControlMs ?? NaN) / 1000, nextStartGapMs: m.nextStart.gap.maxWallGapMs,
    },
    P1: {
      parts: p.differing, stagedAtUptimeS: p.staged.uptimeS, downloadMb: p.staged.downloadMb, landedAtUptimeS: landing1.times.uptimeAtLandingS,
      confirmedS: (landing1.times.resultMs ?? NaN) / 1000, offAirS: landing1.gap.maxWallGapMs / 1000, oldGoneAfterConfirmS: (landing1.parts.oldGoneAfterConfirmMs ?? NaN) / 1000,
      handoverAfterConfirmS: (landing1.parts.handoverAfterConfirmMs ?? NaN) / 1000, keepers: `${keeperBefore} -> ${landing1.parts.keeper?.pid}, control ${landing1.parts.controlAfterTheLanding}`,
      appFollowS: (landing1.app?.readyMs ?? NaN) / 1000,
    },
  };
}

/** M2: a second 3.2.2, moved by Update Now under a START.bat whose window waits at its pause after the bridge hands
 *  over, so the keeper's control process leaves START.bat and README.txt; then Quit, that START.bat let go, and
 *  START.bat started again as by hand while StreamLoop is quit. */
async function moveUnderAnOpenStartBat(r, zip, startup) {
  const c = r.checks;
  const m = r.M2 = {};
  const env = { STREAMLOOP_TEST_RELEASES: writeReleases('from322-m2', FROM322_IDS.filter((id) => id === BRIDGE_ID), { bridges: [BRIDGE_ID] }), STREAMLOOP_TEST_STARTUP_DIR: startup };
  const { i, bat } = await zipInstall(r, zip, { env, label: 'from322-m2', updates: false, holdPause: true });
  m.install = i;
  const w = r.watch = startWatch();
  const aw = r.appWatch = startAppWatch();
  m.offered = (await checkOffers(VM0))?.latestVersion ?? null;
  m.staged = await waitExeStaged(BRIDGE_ID, i.tStart, 120_000);
  const tApply = Date.now();
  m.apply = (await api('POST', '/update/apply')).status;
  const L = await followLanding(w, VM0, { from: tApply, label: 'M2' });
  m.landing = { fromApplyMs: rel(L.tStart, tApply), resultMs: rel(L.tResult, L.tStart), result: L.result };
  const ctl322 = aw.samples.flatMap((s) => s.controls).find((x) => x.parent === bat.pid)?.pid ?? null;
  const keeperRow = await waitFor('the keeper\'s control process (M2)', async () => w.rows.find((x) => x.kind === 'keeper' && x.v?.controlPid != null) ?? null, 60_000, 500);
  await nodeUp('M2 under the keeper', 30_000);
  await sleep(10_000);
  const kept = keeperRow.value?.v ?? null;
  const sOpen = installCensus(await underS());
  const keeperOpen = sOpen.keepers.find((k) => k.ProcessId === kept?.keeperPid);
  // The bridge's first control process, which the keeper was started to wait for.
  const first = Number(/--after (\d+)$/.exec(String(keeperOpen?.CommandLine ?? '').trim())?.[1] ?? 0) || null;
  const textOpen = consoleOf('from322-m2');
  m.whileOpen = {
    control322: ctl322, firstControl: first, firstControlSeenUnderStartBat: aw.samples.some((s) => s.controls.some((x) => x.pid === first && x.parent === bat.pid)),
    waitedForIt: keeperLog().includes(`Waiting for StreamLoop (process ${first}) to close before starting it again.`),
    batRunning: bat.exitedAt === null, startBat: existsSync(START_BAT), readme: existsSync(README), keeper: keeperOpen && { pid: keeperOpen.ProcessId, cmd: keeperOpen.CommandLine },
    controls: sOpen.controls.map((p) => ({ pid: p.ProcessId, parent: p.ParentProcessId })), console: textOpen.trim().split(/\r?\n/).slice(-4), saysItStays: controlLog().includes(STAYS_OPEN),
  };
  const o = m.whileOpen;
  Object.assign(c, prefixed('M2', {
    movedByUpdateNow: m.offered === VM0 && m.staged.stagedSha256Matches && fetchedOnlyTheExeAndItsChecksum(m.staged, BRIDGE_ID) && m.apply === 200
      && L.result?.result === 'ok' && L.result?.to === VM0,
    handedOverWhileStartBatWaitsAtItsPause: first !== null && first !== ctl322 && o.batRunning && keeperStartedAgain(kept?.controlPid)
      && o.controls.length === 1 && o.controls[0].parent === kept?.keeperPid && textOpen.includes(MOVING_OFF) && textOpen.includes('StreamLoop stopped.'),
    filesStayWhileThatStartBatIsOpen: o.startBat && o.readme && o.saysItStays,
  }));

  // Quit as the app sends it: the keeper, the control process and the supervisor end, and only that START.bat waits.
  const tQuit = Date.now();
  const quit = await quitAsTheApp();
  const closed = await waitFor('the port to close (M2)', async () => ((await portOpen(API_PORT)) ? null : true), 60_000, 500);
  const onlyBat = await waitFor('only the waiting START.bat left (M2)', async () => {
    const left = await underS();
    return left.length === 1 && left[0].ProcessId === bat.pid ? true : null;
  }, 60_000, 500);
  m.quit = { status: quit.status, body: quit.json, portClosedMs: closed.value ? Date.now() - tQuit : null, onlyTheStartBatLeft: onlyBat.value === true, lastExit: readJson(KEEPER_RECORD)?.lastExit ?? null };
  // A key pressed in that window: its pause returns and START.bat ends.
  bat.stdin.end();
  const ended = await waitFor('the waiting START.bat to end (M2)', async () => (bat.exitedAt !== null ? true : null), 15_000, 250);
  m.released = { ended: ended.value === true, exitCode: bat.exitCode, startBat: existsSync(START_BAT), readme: existsSync(README) };
  Object.assign(c, prefixed('M2', {
    quitLeavesOnlyThatStartBat: quit.status === 200 && closed.value === true && onlyBat.value === true && m.quit.lastExit?.action === 'ended',
    thatStartBatEndsAtAKey: m.released.ended && m.released.exitCode === 0 && m.released.startBat && m.released.readme,
  }));

  // START.bat started again as by hand: the bridge under it hands over at once, and START.bat says StreamLoop stopped.
  const tHand = Date.now();
  const byHand = startBat(ROOT, 'from322-m2-by-hand', runEnv, { fromApp: false });
  BATS.add(byHand);
  const handed = await waitFor('a keeper and its control process after START.bat by hand (M2)', async () => {
    if (byHand.exitedAt === null) return null;
    const s = installCensus(await underS());
    return s.keepers.length === 1 && s.controls.length === 1 && s.controls[0].ParentProcessId === s.keepers[0].ProcessId ? s : null;
  }, 60_000, 500);
  await nodeUp('M2 after START.bat by hand', 30_000);
  const live = await waitLive('live after START.bat by hand (M2)', 180_000);
  const k = handed.value?.keepers[0] ?? null;
  const after = /--after (\d+)$/.exec(String(k?.CommandLine ?? '').trim())?.[1] ?? null;
  const text = consoleOf('from322-m2-by-hand');
  m.byHand = {
    exitCode: byHand.exitCode, endedMs: rel(byHand.exitedAt, tHand), keeper: k && { pid: k.ProcessId, exe: k.ExecutablePath, cmd: k.CommandLine }, afterPid: after,
    control: handed.value?.controls[0]?.ProcessId ?? null, seenUnderStartBat: aw.samples.some((s) => s.controls.some((x) => String(x.pid) === after && x.parent === byHand.pid)),
    waitedForIt: keeperLog().includes(`Waiting for StreamLoop (process ${after}) to close before starting it again.`),
    liveMs: live.value ? Date.now() - tHand : null, console: text.trim().split(/\r?\n/).slice(-6),
  };
  // The files go at the keeper's first start once no START.bat runs; if that START.bat was still closing then, at the next.
  let gone = await waitFor('START.bat and README.txt gone (M2)', async () => (!existsSync(START_BAT) && !existsSync(README) ? true : null), 10_000, 500);
  m.byHand.goneAt = gone.value ? 'the first keeper start' : null;
  if (!gone.value && m.byHand.control !== null) {
    const ctl = m.byHand.control;
    await run('taskkill', ['/F', '/PID', String(ctl)]);
    await waitFor('the keeper\'s next control process (M2)', async () => ((await underS()).filter(isControl).some((p) => p.ProcessId !== ctl) ? true : null), 40_000, 250);
    gone = await waitFor('START.bat and README.txt gone after the next start (M2)', async () => (!existsSync(START_BAT) && !existsSync(README) ? true : null), 30_000, 500);
    m.byHand.goneAt = gone.value ? 'the next start' : null;
  }
  Object.assign(c, prefixed('M2', {
    byHandTheConsoleSaysStreamLoopStopped: byHand.exitCode === 0 && text.includes(MOVING_OFF) && text.includes('StreamLoop stopped.'),
    byHandItHandsOverToAKeeper: after !== null && String(k?.ExecutablePath ?? '').toLowerCase() === EXE.toLowerCase()
      && keeperStartedAgain(m.byHand.control) && live.value !== null && (await supStatus())?.version === VM0,
    byHandStartBatAndReadmeGone: gone.value === true,
  }));
  await endWatch(w);
  await endAppWatch(aw);
  r.figures.M2 = {
    applyToLandingS: (m.landing.fromApplyMs ?? NaN) / 1000, landingToConfirmedS: (m.landing.resultMs ?? NaN) / 1000, quitPortClosedS: (m.quit.portClosedMs ?? NaN) / 1000,
    byHandEndedS: (m.byHand.endedMs ?? NaN) / 1000, byHandLiveS: (m.byHand.liveMs ?? NaN) / 1000, filesGoneAt: m.byHand.goneAt,
  };
}

// the stage 5 gate's fault checks, unchanged, against this install

function supEvents() {
  const dir = join(DATA, 'logs');
  if (!existsSync(dir)) return [];
  return dailyFiles(readdirSync(dir), EVENTS, 'jsonl')
    .flatMap((n) => readFileSync(join(dir, n), 'utf8').split(/\r?\n/).filter(Boolean))
    .map((l) => { try { const e = JSON.parse(l); return { ...e, ms: Date.parse(e.ts) }; } catch { return null; } }).filter(Boolean);
}
const eventsSince = (ms, kinds) => supEvents().filter((e) => e.ms >= ms && (!kinds || kinds.includes(e.kind)));
const QUIET = ['handover', 'spare-resolve', 'spare-used', 'youtube-probe', 'download-cancel'];
const briefEvent = (e) => Object.fromEntries(Object.entries(e).filter(([k]) => !['level', 'at', 'ms'].includes(k)));
const eventsOf = (ms) => eventsSince(ms).filter((e) => !QUIET.includes(e.kind)).map(briefEvent);
const firstEvent = (from, kind, timeoutMs, where = () => true) => waitFor(kind, async () => eventsSince(from, [kind]).find(where), timeoutMs, 500);
const supervisors = async () => (await cores()).map((p) => p.ProcessId);

const ALERT_KINDS = {
  error: /^Playback error/, skip: /^Skipping video/, frozen: /^Output frozen/, drop: /^Stream stopped unexpectedly/, restart: /^Stream restarted successfully/,
  down: /supervisor has stopped answering/, back: /Supervisor answering again/, resume: /^Playback resumed/,
};
const alertKind = (m) => Object.keys(ALERT_KINDS).find((k) => ALERT_KINDS[k].test(m)) ?? 'other';
/** Alerts caught in [from, to] against the expected count per kind; `optional` kinds may also appear, up to their count. */
function alertCheck(from, to, want, optional = {}) {
  const got = alerts.filter((a) => a.ms >= from && a.ms <= to).flatMap((a) => a.messages.map((m) => ({ at: a.at, kind: alertKind(m), m })));
  const counts = {};
  for (const g of got) counts[g.kind] = (counts[g.kind] ?? 0) + 1;
  const ok = Object.entries(want).every(([k, n]) => (counts[k] ?? 0) === n)
    && Object.entries(counts).every(([k, n]) => k in want || (k in optional && n <= optional[k]));
  return { ok, counts, messages: got };
}
function alertSummary(from) {
  const messages = alerts.filter((a) => a.ms >= from).flatMap((a) => a.messages.map((m) => ({ ms: a.ms, m })));
  const dupes = messages.filter((x, i) => messages.some((y, j) => j < i && y.m === x.m && x.ms - y.ms < 120_000));
  return { posts: alerts.filter((a) => a.ms >= from).length, messages: messages.length, duplicatesWithin2Min: dupes.map((d) => d.m) };
}

async function fault(kind) {
  const playing = (await supStatus())?.playing ?? null;
  const ms = Date.now();
  let reply;
  try {
    reply = await (await fetch(`${SUP}/debug/fault`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ kind }), signal: AbortSignal.timeout(10_000) })).json();
  } catch (err) { reply = { error: String(err) }; }
  note(`fault ${kind}`, { playing, reply });
  return { ms, playing, reply };
}

/** Mean absolute difference of two grabs, 5 s apart, of a picture patch clear of the overlay, read
 *  from the output as a viewer gets it. About 0 is a still picture. */
async function grabDiff(crop = 'crop=400:200:760:300') {
  const grab = async () => {
    const r = await run(join(ROOT, 'ffmpeg', 'ffmpeg.exe'), ['-hide_banner', '-loglevel', 'error', '-i', READ_URL, '-frames:v', '1', '-vf', `${crop},format=gray`, '-f', 'rawvideo', '-'], { timeout: 30_000, encoding: 'buffer' });
    return r.stdout?.length > 0 ? r.stdout : null;
  };
  const a = await grab();
  await sleep(5000);
  const b = await grab();
  if (!a || !b || a.length !== b.length) return null;
  let sum = 0;
  for (let i = 0; i < a.length; i += 1) sum += Math.abs(a[i] - b[i]);
  return Math.round((sum / a.length) * 1000) / 1000;
}
const MOVING = 0.5;

/** A freeze or a silence needs the read-ahead plus the watchdog's duration on one video. A fault
 *  that takes the retry ladder also needs a retry left: cold-start stalls can spend both. */
async function roomLeft(seconds, retriesLeft = false) {
  const r = await waitFor(`${seconds} s left in a video${retriesLeft ? ' with a retry left' : ''}`, async () => {
    const s = await supStatus();
    const p = s?.playing;
    const ok = p && p.source !== 'slate' && p.duration && p.duration - p.position >= seconds && (!retriesLeft || (s.recovery?.step === 'none' && s.recovery.retries < 2));
    return ok ? { ...p, retries: s.recovery?.retries } : null;
  }, 20 * 60_000, 2000);
  if (!r.value) throw new Stop(`no video with ${seconds} s left`);
  return r.value;
}
const liveNow = async () => (await nodeStatus())?.stream?.state === 'live';

/** Records the checks; a failed one stops the run before the next fault. */
function verdict(r, name, f, checks) {
  f.checks = checks;
  f.pass = Object.values(checks).every(Boolean);
  r.faults[name] = f;
  note(`${name}: ${f.pass ? 'PASS' : 'FAIL'}`, f);
  if (!f.pass) throw new Stop(`${name} failed: ${Object.keys(checks).filter((k) => !checks[k]).join(', ')}`);
}

/** The stage 5 gate, one fault at a time, each checked before the next. */
async function runFaults(r) {
  await install(r, { env: { STREAMLOOP_DEBUG_FAULTS: '1' }, label: 'faults' });
  await theInstallsApp(r, 'faults', { keepWindow: false });
  const t0 = Date.now();
  r.faults = {};
  // Past the cold start's URL feeder before anything is injected.
  await sleep(30_000);
  r.alertsBeforeFaults = alertCheck(t0 - 300_000, Date.now(), {});

  // 1. kill-feeder: a retry in place, covered by the read-ahead.
  {
    const room = await roomLeft(60, true);
    const f = await fault('kill-feeder');
    const retry = await firstEvent(f.ms, 'retry', 30_000);
    await sleep(20_000);
    const live = await waitFor('live after kill-feeder', liveNow, 30_000, 1000);
    const x = { at: iso(f.ms), playing: f.playing, retriesBefore: room.retries, reply: f.reply, retryMs: retry.value ? retry.value.ms - f.ms : null, retry: retry.value && briefEvent(retry.value),
      events: eventsOf(f.ms), gap: gapStats(f.ms - 5000, Date.now()), alerts: alertCheck(f.ms, Date.now(), { error: 1 }) };
    verdict(r, 'kill-feeder', x, { accepted: f.reply?.accepted === true, retry: Boolean(retry.value), live: Boolean(live.value),
      gapUnder2s: x.gap.maxWallGapMs < 2000 && x.gap.readerReconnects === 0, oneErrorAlert: x.alerts.ok });
  }

  // 2. freeze-video: the frozen picture goes out after the read-ahead; the watchdog retries it.
  {
    const room = await roomLeft(120, true);
    const before = await grabDiff();
    const f = await fault('freeze-video');
    await sleep(25_000);
    const frozen = await grabDiff();
    const wd = await firstEvent(f.ms, 'watchdog-freeze', 120_000);
    // On air: the reader's first video packet at the freeze's start (reader dts = encoder media time).
    const since = wd.value?.since;
    const onAir = since === undefined ? null : packets.find((p) => p.ms >= f.ms && p.s === 0 && p.dts >= since)?.ms ?? null;
    const retry = await firstEvent(f.ms, 'retry', 30_000, (e) => e.why === 'freeze');
    await sleep(15_000);
    const after = [];
    for (let i = 0; i < 3 && !(after.at(-1) >= MOVING); i += 1) after.push(await grabDiff());
    await sleep(10_000);
    const x = { at: iso(f.ms), playing: f.playing, retriesBefore: room.retries, reply: f.reply, watchdog: wd.value && briefEvent(wd.value), faultToVerdictMs: wd.value ? wd.value.ms - f.ms : null,
      frozenOnAirToVerdictMs: onAir && wd.value ? wd.value.ms - onAir : null, retry: retry.value && briefEvent(retry.value),
      pictureDiff: { before, frozen, after }, events: eventsOf(f.ms), gap: gapStats(f.ms - 5000, Date.now()), alerts: alertCheck(f.ms, Date.now(), { frozen: 1 }) };
    verdict(r, 'freeze-video', x, { accepted: f.reply?.accepted === true, verdictRetry: wd.value?.outcome === 'retry',
      // stage 2 run B acted 25.1 s after the frozen picture went out; 35 s allows for the reader's timing
      verdictInTime: x.frozenOnAirToVerdictMs !== null && x.frozenOnAirToVerdictMs <= 35_000, retried: Boolean(retry.value),
      movingAgain: after.at(-1) >= MOVING, live: await liveNow(), oneFrozenAlert: x.alerts.ok });
  }

  // 3. mute-audio: silence alone never acts, so the verdict is content and play goes on.
  {
    await roomLeft(120);
    const f = await fault('mute-audio');
    const wd = await firstEvent(f.ms, 'watchdog-silence', 150_000);
    await sleep(30_000);
    const restarts = eventsSince(f.ms, ['feeder-start']).filter((e) => e.reason === 'watchdog');
    const x = { at: iso(f.ms), playing: f.playing, reply: f.reply, watchdog: wd.value && briefEvent(wd.value), faultToVerdictMs: wd.value ? wd.value.ms - f.ms : null,
      watchdogFeederStarts: restarts.map(briefEvent), events: eventsOf(f.ms), gap: gapStats(f.ms - 5000, Date.now()), alerts: alertCheck(f.ms, Date.now(), {}) };
    verdict(r, 'mute-audio', x, { accepted: f.reply?.accepted === true, verdictContent: wd.value?.outcome === 'content', noWatchdogRestart: restarts.length === 0,
      noRetry: !x.events.some((e) => e.kind === 'retry'), live: await liveNow(), noGap: x.gap.maxWallGapMs < 2000 && x.gap.readerReconnects === 0, noAlert: x.alerts.ok });
  }

  // 4. kill-encoder: the one fault here that drops the RTMP connection.
  {
    const gen = (await supStatus())?.encoder?.generation ?? null;
    const segAtFault = reconnects.length - 1;
    const f = await fault('kill-encoder');
    const states = [];
    const back = await waitFor('live after kill-encoder', async () => {
      const s = (await nodeStatus())?.stream?.state ?? null;
      if (states.at(-1)?.state !== s) states.push({ ms: Date.now() - f.ms, state: s });
      return s === 'live' && states.some((x) => x.state !== 'live') ? s : null;
    }, 60_000, 250);
    // The restart alert waits until the new encoder has run 30 s, and Discord batches it for 5 s more.
    await waitFor('the restart alert after kill-encoder', async () => alertCheck(f.ms, Date.now(), {}).counts.restart, 60_000, 500);
    await sleep(10_000);
    const s = await supStatus();
    const encStart = eventsSince(f.ms, ['encoder-start'])[0];
    const outputBack = packets.find((p) => p.ms > f.ms && p.seg > segAtFault);
    // The control process says live only after the viewer has watched 10 s past the fault (the supervisor's
    // step rule), so on air is judged on the encoder and the reader, and its live time is recorded beside it.
    const x = { at: iso(f.ms), playing: f.playing, reply: f.reply, states, controlLiveMs: back.value ? states.at(-1).ms : null,
      encoderStartMs: encStart ? encStart.ms - f.ms : null, outputBackMs: outputBack ? outputBack.ms - f.ms : null,
      generation: { before: gen, after: s?.encoder?.generation ?? null }, events: eventsOf(f.ms), gap: gapStats(f.ms - 5000, Date.now()),
      alerts: alertCheck(f.ms, Date.now(), { drop: 1, restart: 1 }) };
    verdict(r, 'kill-encoder', x, { accepted: f.reply?.accepted === true, sawRecovering: states.some((y) => y.state !== 'live'),
      onAirWithin10s: x.encoderStartMs !== null && x.encoderStartMs <= 10_000 && x.outputBackMs !== null && x.outputBackMs <= 10_000,
      controlLive: back.value !== null, oneDropOneRestart: x.alerts.ok });
  }

  // 5. The supervisor process alone (no /T): its Job Object takes the children, the control process relaunches it.
  {
    const [pid] = await supervisors();
    const playing = (await supStatus())?.playing ?? null;
    const t = Date.now();
    const kill = await run('taskkill', ['/F', '/PID', String(pid)], { encoding: 'utf8' });
    const relaunched = await waitFor('a new supervisor process', async () => (await supervisors()).some((p) => p !== pid), 60_000, 250);
    const orphans = (await allProcesses()).filter((p) => p.ParentProcessId === pid).map((p) => `${p.Name} ${p.ProcessId}`);
    const live = await waitLive('live after the supervisor kill', 180_000);
    const liveMs = live.value ? Date.now() - t : null;
    const resume = await firstEvent(t, 'resume', 30_000);
    // A post that got no answer is held back and tried again 30 s later, so the back alert can take that long.
    await waitFor('the back alert after the supervisor kill', async () => alertCheck(t, Date.now(), {}).counts.back, 90_000, 500);
    await sleep(10_000);
    const x = { at: iso(t), oldPid: pid, newPids: await supervisors(), kill: kill.stdout.trim(), playing, relaunchMs: relaunched.ms, orphansOfOldPid: orphans,
      liveMs, resume: resume.value && briefEvent(resume.value), events: eventsOf(t), gap: gapStats(t - 5000, Date.now()),
      // the resume event's own alert may ride along with "back"
      alerts: alertCheck(t, Date.now(), { down: 1, back: 1 }, { resume: 1 }) };
    const order = x.alerts.messages.map((m) => m.kind);
    verdict(r, 'supervisor-kill', x, { relaunchWithin10s: relaunched.ms !== null && relaunched.ms <= 10_000, noOrphans: orphans.length === 0, live: Boolean(live.value),
      sameVideo: resume.value?.index === playing?.index && resume.value?.id === playing?.id, downThenBack: x.alerts.ok && order.indexOf('down') < order.indexOf('back') });
  }
  r.alertsOverall = alertSummary(t0);
  r.figures = Object.fromEntries(Object.entries(r.faults).map(([k, f]) => [k, { pass: f.pass, maxGapMs: f.gap?.maxWallGapMs ?? null, reconnects: f.gap?.readerReconnects ?? null }]));
  r.checks = { ...Object.fromEntries(Object.entries(r.faults).map(([k, f]) => [k, f.pass])), noAlertRepeatedWithin2Min: r.alertsOverall.duplicatesWithin2Min.length === 0 };
}

// session

/** Ends an install: stop and shut down through the API unless an interrupt wants speed, the app ended by the quit
 *  event, a kill of what still runs, the evidence copied and grepped for the key, the folder and the test
 *  registration removed. `tag` names the evidence of a run's earlier install, which the next one would overwrite. */
async function endInstall(r, fast = false, tag = null) {
  stopReader();
  const c = { fast };
  if (!fast) {
    try {
      if (await getJson('/token', 2000)) {
        await nodeUp('cleanup', 10_000).catch(() => null);
        // A confirmation may still hold every changing route.
        const stop = await waitFor('Stop to be taken', async () => { const s = (await api('POST', '/stream/stop')).status; return s === 409 ? null : { s }; }, 240_000, 5000);
        c.stop = stop.value?.s ?? null;
        c.supervisorExitMs = (await waitFor('the supervisor to exit', async () => ((await cores()).length === 0 ? true : null), 60_000, 1000)).ms;
        c.shutdown = (await api('POST', '/shutdown')).status;
        c.controlExitMs = (await waitFor('the control process and the keeper to exit', async () => { const s = installCensus(await underS()); return s.controls.length === 0 && s.keepers.length === 0 ? true : null; }, 30_000, 500)).ms;
      }
      if (existsSync(ROOT)) c.appQuitEvent = await signalQuit(ROOT);
      if (c.appQuitEvent) await waitFor('the app to end', async () => (installCensus(await underS()).apps.length === 0 ? true : null), 20_000, 500);
    } catch (err) { c.error = String(err); }
  }
  const out = runOut;
  mkdirSync(out, { recursive: true });
  c.killed = await killAll(await underS());
  await sleep(2000);
  const named = (name) => (tag ? `${tag}-${name}` : name);
  for (const [from, to] of [[join(DATA, 'logs'), 'supervisor-logs'], [LOGS, 'control-logs']]) {
    try { if (existsSync(from)) cpSync(from, join(out, named(to)), { recursive: true }); } catch (err) { note(`could not copy ${from}`, { error: String(err) }); }
  }
  for (const f of ['update-state.json', 'update-rolled-back', 'state.json', 'keeper.json', 'manifest.json']) {
    try { if (existsSync(join(DATA, f))) copyFileSync(join(DATA, f), join(out, named(f))); } catch { /* evidence only */ }
  }
  const grep = { install: grepTree(ROOT, KEY), output: grepTree(out, KEY) };
  c.keyGrep = { installFiles: grep.install.files, outputFiles: grep.output.files, hits: [...grep.install.hits.map((h) => `install: ${h}`), ...grep.output.hits.map((h) => `output: ${h}`)] };
  for (const dir of [ROOT, ZIP_STAGE]) {
    try { rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 1000 }); } catch (err) { c.removeError = String(err); }
  }
  c.removed = !existsSync(ROOT) && !existsSync(ZIP_STAGE);
  await clearTestRegistration();
  c.testRegistrationCleared = nothingRegistered(await registration());
  c.stillRunning = (await underS()).map((p) => `${p.Name} ${p.ProcessId}`);
  // A grep that read nothing would pass on a folder that was already gone, unless the run removed it and grepped first.
  const grepped = r.installed && !r.removedByRun ? c.keyGrep.installFiles > 0 : true;
  c.ok = c.removed && c.stillRunning.length === 0 && grepped && c.keyGrep.hits.length === 0 && c.testRegistrationCleared;
  (r.cleanups ??= []).push(c);
  note('cleanup', c);
  return c;
}

const summary = { at: iso(), runs: {} };
let current = null;
let runStartMs = 0;
let mediamtx = null;
let machineBefore = null;

function judge(r) {
  if (r.endedAt) return;
  r.cleanupOk = (r.cleanups ?? []).every((c) => c.ok) && (r.cleanups ?? []).length > 0;
  const v = verdictOf(r.checks, { stopped: Boolean(r.failed), cleanupOk: r.cleanupOk });
  Object.assign(r, { verdict: v.verdict, failedChecks: v.failedChecks, skippedChecks: v.skippedChecks, pass: v.verdict === 'PASS' });
  r.endedAt = iso();
  const plain = {
    ...r,
    watch: r.watch ? { rows: r.watch.rows, uptimes: r.watch.uptimes.length, bad: r.watch.bad } : undefined,
    appWatch: r.appWatch ? { apps: [...r.appWatch.apps.values()].map((x) => ({ ...x, created: iso(x.created) })), samples: r.appWatch.samples.length } : undefined,
    guard: r.guard ? { closes: r.guard.closes } : undefined,
  };
  writeFileSync(join(OUT_ROOT, r.run, 'results.json'), redact(JSON.stringify(plain, null, 2), KEY));
  for (const [k, x] of Object.entries(r.checks ?? {})) note(`check ${x === SKIPPED ? 'SKIP' : x ? 'ok  ' : 'FAIL'} ${k}`);
  note(`${r.run}: ${r.verdict}`, { failedChecks: r.failedChecks, skippedChecks: r.skippedChecks, failed: r.failed?.split('\n')[0], figures: r.figures ?? null, cleanup: r.cleanupOk });
  summary.runs[r.run] = { verdict: r.verdict, pass: r.pass, failedChecks: r.failedChecks, skippedChecks: r.skippedChecks, failed: r.failed?.split('\n')[0] ?? null, figures: r.figures ?? null };
}

/** The user's own Run value, Settings, Apps entry and Start menu link, as before the first run; a change fails the run. */
async function machineUnchanged(r) {
  const after = await realMachine();
  r.realMachine = { unchanged: after === machineBefore, ...(after === machineBefore ? {} : { before: machineBefore, after }) };
  (r.checks ??= {}).realMachineUnchanged = r.realMachine.unchanged;
  return r.realMachine.unchanged;
}

async function runOne(name) {
  const out = join(OUT_ROOT, name);
  useOut(out);
  runOut = out;
  resetReader();
  runStartMs = Date.now();
  const r = { run: name, startedAt: iso(), version: VERSION };
  const taken = await portsTaken();
  if (taken.length) {
    r.blocked = taken;
    note(`${name}: BLOCKED, a port is taken by a process this session did not start`, taken);
    writeFileSync(join(out, 'results.json'), JSON.stringify(r, null, 2));
    summary.runs[name] = { pass: false, blocked: taken };
    return r;
  }
  current = r;
  try {
    await RUNS[name](r);
  } catch (err) {
    if (err instanceof Skip) {
      r.skipped = err.message;
      (r.checks ??= {})[`gate: ${err.message}`] = SKIPPED;
    } else r.failed = String(err?.stack ?? err);
    note('run stopped', { error: String(err?.message ?? err) });
  }
  assetServer.clearFaults();
  if (!assetServer.listening) await listenAssets();
  await endWatch(r.watch);
  await endAppWatch(r.appWatch);
  await endWindowGuard(r.guard);
  await endInstall(r);
  const same = await machineUnchanged(r);
  current = null;
  judge(r);
  if (!same) r.machineChanged = true;
  return r;
}

async function portHolder(port) {
  const r = await run('powershell', ['-NoProfile', '-Command',
    `$c = Get-NetTCPConnection -LocalPort ${port} -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1; if ($c) { Get-CimInstance Win32_Process -Filter "ProcessId=$($c.OwningProcess)" | Select-Object ProcessId,Name,ExecutablePath,CommandLine | ConvertTo-Json -Compress }`],
    { encoding: 'utf8' });
  try { return JSON.parse(r.stdout); } catch { return { raw: r.stdout.trim() }; }
}
/** The install's own ports; held by something else, a run would drive or stop another session's StreamLoop, or its
 *  supervisor would use another session's token server. */
async function portsTaken() {
  const taken = [];
  for (const port of [API_PORT, 4416, 4417, 4418]) if (await portOpen(port)) taken.push({ port, holder: await portHolder(port) });
  return taken;
}
/** A control process: on another port it would still poll 4417 and attach to this run's supervisor. */
const isBackend = (p) => p?.Name === 'streamloop.exe';

/** The source files newer than dist's exe, which was then built without them. */
function distIsStale() {
  const built = statSync(DIST_EXE).mtimeMs;
  const newer = [];
  const walk = (dir) => {
    if (!existsSync(dir)) return;
    for (const e of readdirSync(dir, { withFileTypes: true })) {
      const p = join(dir, e.name);
      if (e.isDirectory()) { if (!['target', 'tests', 'fixtures', 'scripts'].includes(e.name)) walk(p); } else if (statSync(p).mtimeMs > built) newer.push(p.slice(REPO.length));
    }
  };
  for (const d of ['crates', join('supervisor', 'src'), join('tokenserver', 'src'), join('tokenserver', 'vendor'), join('vendor', 'tiny_http', 'src')]) walk(join(REPO, d));
  for (const f of ['Cargo.toml', 'Cargo.lock', join('supervisor', 'Cargo.toml'), 'config.example.json',
    join('tokenserver', 'Cargo.toml'), join('tokenserver', 'Cargo.lock'), join('tokenserver', '.cargo', 'config.toml')]) if (statSync(join(REPO, f)).mtimeMs > built) newer.push(f);
  return newer;
}

/** The bridge assets beside `id`'s exe in the serve folder: the ZIP that 3.2.x's updater requires and never
 *  downloads, its checksum and the exe's. For the base, dist's own, as the release uploads them; for a test build,
 *  made by the release build's own writeBridge from the base's parts. */
async function makeBridge(id) {
  const v = versionOf(id);
  const dir = join(SERVE, id);
  if (id === 'base') {
    for (const f of bridgeAssets(v)) {
      if (!existsSync(join(DIST, f))) throw new Stop(`dist is the bridge ${v} but has no ${f}: npm run build:release first`);
      copyFileSync(join(DIST, f), join(dir, f));
    }
  } else {
    const files = layOutParts({ parts: BASE.parts, partsDirs: defaultPartsDirs(SERVE), dest: join(WORK, 'bridge-files') });
    try {
      await writeBridge(dir, v, exeName(v), files);
    } finally {
      rmSync(files, { recursive: true, force: true });
    }
  }
  const [zipName, zipSum, exeSum] = bridgeAssets(v);
  const facts = { id, version: v, zip: zipName, bytes: statSync(join(dir, zipName)).size, zipChecksum: readText(join(dir, zipSum))?.trim() ?? null, exeChecksum: readText(join(dir, exeSum))?.trim() ?? null };
  if (facts.exeChecksum?.split(/\s+/)[0] !== exeShaOf(id)) throw new Stop(`${exeSum} does not name the ${id} build`);
  note('made the bridge assets', facts);
  return facts;
}

const LOCK = join(WORK, 'harness.json');
/** The harness the lock file names, when it is a node.exe running this script other than this one. */
async function otherHarness() {
  const lock = readJson(LOCK);
  if (!lock?.pid || lock.pid === process.pid) return null;
  const p = (await allProcesses()).find((x) => x.ProcessId === lock.pid && x.Name === 'node.exe' && /install-session\.mjs/.test(x.CommandLine ?? ''));
  return p ? { pid: p.ProcessId, cmd: p.CommandLine } : null;
}

/** A path in this checkout, or in the main checkout when this is a worktree: spikes\tools holds files git ignores. */
async function inRepo(...parts) {
  const common = await run('git', ['rev-parse', '--path-format=absolute', '--git-common-dir'], { cwd: REPO, encoding: 'utf8' });
  const main = common.status === 0 ? dirname(common.stdout.trim()) : REPO;
  return [join(REPO, ...parts), join(main, ...parts)].find((p) => existsSync(p)) ?? join(REPO, ...parts);
}

let sessionEnd = null;
/** Stops the reader, MediaMTX if this session started it, the release host and the catcher, then fails the
 *  session on anything left or on a change to the user's own Run value, entry or link. */
function endSession() {
  sessionEnd ??= (async () => {
    useOut(join(OUT_ROOT, 'session-end'));
    runOut = join(OUT_ROOT, 'session-end');
    stopReader();
    mediamtx?.kill();
    assetServer.clearFaults();
    assetServer.close();
    assetServer.closeAllConnections();
    catcher.close();
    await sleep(3000);
    const all = await allProcesses();
    const mtx = MEDIAMTX.toLowerCase();
    summary.leftovers = {
      underInstall: under(all, [ROOT], IN_TEMP).map((p) => `${p.Name} ${p.ProcessId}`),
      mediamtx: mediamtx ? all.filter((p) => p.Name === 'mediamtx.exe' && String(p.ExecutablePath).toLowerCase() === mtx).map((p) => p.ProcessId) : [],
      readers: all.filter((p) => p.Name === 'ffprobe.exe' && (p.CommandLine ?? '').includes(READ_URL)).map((p) => p.ProcessId),
      uninstallCopies: all.filter((p) => /^streamloop-uninstall-\d+\.exe$/i.test(p.Name ?? '')).map((p) => p.ProcessId),
    };
    summary.installRemoved = !existsSync(ROOT) && !existsSync(ZIP_STAGE);
    // The test key and Start menu folder go; the user's own entries must read as before.
    sandbox.cleanup();
    const after = machineBefore === null ? null : await realMachine();
    summary.machine = { testKey: sandbox.key, testKeyGone: !(await regKeyExists(sandbox.key)), testStartMenuGone: !existsSync(sandbox.startMenuDir), unchanged: machineBefore === null || after === machineBefore };
    if (!summary.machine.unchanged) Object.assign(summary.machine, { before: machineBefore, after });
    summary.clean = summary.installRemoved && Object.values(summary.leftovers).every((l) => l.length === 0)
      && summary.machine.testKeyGone && summary.machine.testStartMenuGone && summary.machine.unchanged;
    summary.interrupted = interrupted();
    writeFileSync(join(OUT_ROOT, 'summary.json'), JSON.stringify(summary, null, 2));
    for (const [name, x] of Object.entries(summary.runs)) {
      console.log(`${name}: ${x.blocked ? 'BLOCKED' : x.verdict}${x.failedChecks?.length ? ` failed: ${x.failedChecks.join(', ')}` : ''}${x.skippedChecks?.length ? ` skipped: ${x.skippedChecks.join(', ')}` : ''}${x.failed ? ` stopped: ${x.failed}` : ''} ${JSON.stringify(x.figures ?? {})}`);
    }
    note('session end', { clean: summary.clean, leftovers: summary.leftovers, installRemoved: summary.installRemoved, machine: { ...summary.machine, before: undefined, after: undefined } });
    return summary.clean;
  })();
  return sessionEnd;
}

const arg = process.argv[2] ?? 'all';
const names = arg === 'all' ? Object.keys(RUNS) : arg === 'build' ? [] : arg.split(',');
const unknown = names.filter((n) => !(n in RUNS));
mkdirSync(OUT_ROOT, { recursive: true });
mkdirSync(WORK, { recursive: true });
useOut(join(OUT_ROOT, 'session'));
if (unknown.length) { note(`unknown run: ${unknown.join(', ')}; runs: ${Object.keys(RUNS).join(', ')}, all, build`); process.exit(2); }
// An install has no process left whose parent is the harness (the keeper's and the app's starters exit), so the sweep
// below cannot tell a running harness's install from a killed one's: the lock file names the harness.
const other = await otherHarness();
if (other) { note('BLOCKED: another install-session.mjs is running', other); process.exit(3); }
writeFileSync(LOCK, JSON.stringify({ pid: process.pid, at: iso() }));
process.on('exit', () => { if (readJson(LOCK)?.pid === process.pid) rmSync(LOCK, { force: true }); });
for (const f of [DIST_EXE, join(DIST, `streamloop-v${VERSION}.json`)]) if (!existsSync(f)) { note(`missing ${f}: npm run build:release first`); process.exit(2); }
const stale = distIsStale();
if (stale.length) { note('dist is older than the code it is built from: npm run build:release first', { newer: stale.slice(0, 10) }); process.exit(2); }
if ((await exeVersion(DIST_EXE)) !== VERSION) { note(`dist's exe does not print ${VERSION}`); process.exit(2); }
BASE = prepareBase({ dist: DIST, serve: SERVE });
const wantsFrom322 = (arg === 'build' || names.includes('from322')) && BRIDGE_ROLE !== 'past';
const buildIds = [...BUILD_IDS, ...(wantsFrom322 ? FROM322_IDS : [])];
BUILT = await buildVariants({ repo: REPO, serve: SERVE, ids: buildIds }).catch((err) => { note('the test builds failed', { error: String(err?.message ?? err) }); process.exit(2); });
SLATES = await buildSlates({ source: join(BASE.partsDir, assetOf(baseSlate())), serve: SERVE, versions: [...new Set(buildIds.filter((id) => VARIANTS[id].slate).map((id) => VARIANTS[id].version))] })
  .catch((err) => { note('the slates could not be made', { error: String(err?.message ?? err) }); process.exit(2); });
summary.builds = BUILT;
if (wantsFrom322) summary.bridge = await makeBridge(BRIDGE_ID).catch((err) => { note('the bridge assets could not be made', { error: String(err?.message ?? err) }); process.exit(2); });
/** Whether `launch` can break away from the jobs this harness runs in, one hop out. */
const BREAKAWAY = await breakawayProbe();
summary.breakaway = BREAKAWAY;
summary.slates = SLATES;
for (const b of Object.values(BUILT)) KNOWN_EXES.set(b.sha256, b.version);
if (arg === 'build') process.exit(0);
// Read only, and again after each run and at the end.
machineBefore = await realMachine();
const MEDIAMTX = await inRepo('spikes', 'tools', 'mediamtx.exe');

const swept = await sweepLeftovers({ dirs: [ROOT, ZIP_STAGE], ascii: IN_TEMP, mediamtx: MEDIAMTX });
if (swept.owner) { note('BLOCKED: the install folder belongs to a harness that is still running', swept); process.exit(3); }
if (swept.found.length || swept.removed.length) note('swept what an earlier run left', swept);
// 7654 is shared with other sessions: another API port when it is taken, unless a StreamLoop holds it.
if (await portOpen(7654)) {
  const holder = await portHolder(7654);
  if (isBackend(holder)) { note('BLOCKED: a StreamLoop holds 7654 and would attach to this run\'s supervisor', holder); process.exit(3); }
}
for (const port of [7654, 7664, 7674, 7684]) { if (!(await portOpen(port))) { API_PORT = port; break; } }
apiBase = useApiPort(API_PORT);
const taken = await portsTaken();
for (const port of [ASSET_PORT, CATCHER_PORT]) if (await portOpen(port)) taken.push({ port, holder: await portHolder(port) });
if (taken.length) { note('BLOCKED: ports taken by processes this session did not start', taken); process.exit(3); }
summary.apiPort = API_PORT;

onInterrupt(async (signal) => {
  stopReader();
  note('quick stop', await quickStop([...BATS], [ROOT]));
  mediamtx?.kill();
  const r = current;
  if (r) {
    r.failed ??= `interrupted by ${signal}`;
    await endWatch(r.watch);
    await endAppWatch(r.appWatch);
    await endWindowGuard(r.guard);
    await endInstall(r, true);
    judge(r);
  }
  await endSession();
});
await listenAssets();
await new Promise((resolve) => catcher.listen(CATCHER_PORT, '127.0.0.1', resolve));
// MediaMTX: this session's own unless one already listens, which is never stopped here.
if (!(await portOpen(1935))) {
  mediamtx = spawn(MEDIAMTX, [], { cwd: dirname(MEDIAMTX), stdio: 'ignore' });
  await sleep(3000);
  if (!(await portOpen(1935))) { note('MediaMTX did not open :1935'); await endSession(); process.exit(2); }
}
note('preflight done', { apiPort: API_PORT, mediamtx: mediamtx ? `own, pid ${mediamtx.pid}` : 'already running, not ours', builds: Object.keys(BUILT), testKey: sandbox.key });

for (const name of names) {
  const r = await runOne(name);
  if (interrupted() || r.blocked || r.machineChanged || /YouTube breaker open/.test(r.failed ?? '')) { note('stopping the session'); break; }
}
const clean = await endSession();
if (interrupted()) process.exit(130);
// A run with a skipped check is no pass.
process.exit(names.every((n) => summary.runs[n]?.pass) && clean ? 0 : 1);
