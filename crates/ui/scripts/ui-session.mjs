// R3's click-through session: a real StreamLoop install, local MediaMTX and a Discord catcher, for
// driving the app (streamloop.exe ui) by hand (or by computer use) through every action.
//   node crates/ui/scripts/ui-session.mjs dev|update|update-fail [--no-app] | installer
// dev:         release N (dist's build) with nothing newer listed, so it is up to date.
// update:      N with N+1 (N's patch number plus one) listed: Update Now lands it at once; left alone, the first check stages it
//              and it lands at the planned break, brought forward to encoder uptime BREAK_AT_S.
// update-fail: N with the N+1 whose supervisor mode exits at start: the landing rolls back within 180 s and
//              the banner shows the failure.
// installer:   N with nothing newer listed and nothing installed: it waits as a download in %TEMP%\sl3 ui Ö downloads\
//              for the install window and the uninstall dialog. It starts only through trigger files in
//              supervisor\results\ui-installer\ or the .cmd launchers beside it, which set the test switches a start
//              from Explorer lacks. The session refuses to start while %LOCALAPPDATA%\Programs\StreamLoop, the user's
//              own folder, exists.
// N comes from `npm run build:release`; N+1 and the broken N+1 are install-session.mjs's test builds, built
// here by cargo when they are missing or stale. Outside installer, dist's build installs itself with `streamloop.exe
// install` into %TEMP%\sl3 ui Ö\, from a local release list signed with a throwaway key and served on 127.0.0.1, and
// starts the app, which starts the keeper. --no-app ends that app once StreamLoop answers, leaving the keeper, the
// control process and the supervisor. Start it from PowerShell: a job that refuses breakaway (the Bash tool's) puts the
// supervisor in it. The session holds until supervisor\results\ui-<mode>\stop exists or Ctrl+C (a `restart` file there
// starts the app again, as the Start menu does), then stops everything it started, removes the install and lists what
// still runs.
import { existsSync, readFileSync, rmSync, writeFileSync, appendFileSync, mkdirSync, copyFileSync, readdirSync, statSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import http from 'node:http';
import { PLAYLIST, SECOND_PLAYLIST, installSandbox } from '../../../supervisor/scripts/lib.mjs';
import {
  spawn, run, KEY, INGEST, sleep, iso, useOut, note, nodeUp, portOpen, waitFor,
  allProcesses, sweepLeftovers, quickStop, tempFolders, onInterrupt, foregroundGate, SKIPPED, startApp, explorerEnv, signalQuit, installCensus, under,
  VARIANTS, ASSET_PORT, exeName, buildVariants, buildSlates, prepareBase, makeTestKey, writeReleaseList, assetHost, installWithExe,
  wizard, waitLive, nodeStatus, cmdLauncher, regValue, regValues, linkTarget, realMachine, runCommandParts, runningFrom, killAll,
  uninstallLauncherLines, mayRemoveDefaultFolder, exesUnder,
} from '../../../supervisor/scripts/install-kit.mjs';
import { partAssetName } from '../../../build/manifest.mjs';

const MODES = ['dev', 'update', 'update-fail', 'installer'];
const MODE = process.argv[2];
const KEEP_APP = !process.argv.includes('--no-app');
const INSTALLER = MODE === 'installer';
if (!MODES.includes(MODE) || (INSTALLER && !KEEP_APP)) {
  console.error('usage: node crates/ui/scripts/ui-session.mjs dev|update|update-fail [--no-app] | installer');
  process.exit(2);
}

const REPO = fileURLToPath(new URL('../../..', import.meta.url));
/** The key the session's releases are signed with; every StreamLoop process trusts it through STREAMLOOP_TEST_RELEASE_KEY. */
const RELEASE_KEY = makeTestKey();
// Autostart, the Uninstall entry and the Start menu link go to a test key and a temp folder, never the user's own.
const sandbox = installSandbox({ releaseKey: RELEASE_KEY.publicB64 });
// A worktree has no spikes\tools: those are ignored files of the main checkout.
const common = await run('git', ['rev-parse', '--path-format=absolute', '--git-common-dir'], { cwd: REPO, encoding: 'utf8' });
const MAIN = common.status === 0 ? dirname(common.stdout.trim()) : REPO;
const inRepo = (...parts) => [join(REPO, ...parts), join(MAIN, ...parts)].find((p) => existsSync(p)) ?? join(REPO, ...parts);
const TOOLS = dirname(inRepo('spikes', 'tools', 'mediamtx.exe'));

const VERSION = JSON.parse(readFileSync(join(REPO, 'package.json'), 'utf8')).version;
const DIST = join(REPO, 'dist');
const DIST_EXE = join(DIST, exeName(VERSION));
const WORK = join(REPO, 'supervisor', 'results', 'ui-releases');
const SERVE = join(WORK, 'serve');
const LOCK = join(WORK, 'session.json');
const LISTED = { dev: [], update: ['n1'], 'update-fail': ['n1-supervisor-fails'], installer: [] }[MODE];
const BREAK_AT_S = 300;

const STARTED = Date.now();
const OUT = join(REPO, 'supervisor', 'results', `ui-${MODE}`);
const STOP = join(OUT, 'stop');
const RESTART = join(OUT, 'restart');
const ROOT = join(tmpdir(), 'sl3 ui Ö');
const EXE = join(ROOT, 'streamloop.exe');
const IN_TEMP = tempFolders(['sl3 ui ']);
// installer: the download with no app\ beside it, and a folder with a file of its own and an empty one for I2.
const DOWNLOADS = join(tmpdir(), 'sl3 ui Ö downloads');
const DOWNLOAD_EXE = join(DOWNLOADS, exeName(VERSION));
const TAKEN = join(tmpdir(), 'sl3 ui Ö taken');
const EMPTY = join(tmpdir(), 'sl3 ui Ö empty');
const DEFAULT_ROOT = join(process.env.LOCALAPPDATA ?? '', 'Programs', 'StreamLoop');
const LINK = join(sandbox.startMenuDir, 'StreamLoop.lnk');
const STATE = join(OUT, 'state.json');
const CATCHER_PORT = 8790;
const WEBHOOK = `http://127.0.0.1:${CATCHER_PORT}/webhook/ui-${MODE}`;
// The Twitch read-back reads the local HLS and the channel counts as live, so nothing reaches Twitch.
const HLS = `http://127.0.0.1:8888/live/${KEY}/index.m3u8`;

useOut(OUT);
mkdirSync(WORK, { recursive: true });
const servers = [];
let mediamtx = null;

// preflight

for (const f of [DIST_EXE, join(DIST, `streamloop-v${VERSION}.json`)]) if (!existsSync(f)) { note(`missing ${f}: run npm run build:release first`); process.exit(2); }
// An install has no process left whose parent is this session, so the sweep cannot tell a running session's install
// from a killed one's: the lock file names the session.
const lock = (() => { try { return JSON.parse(readFileSync(LOCK, 'utf8')); } catch { return null; } })();
const owner = lock?.pid && lock.pid !== process.pid
  ? (await allProcesses()).find((p) => p.ProcessId === lock.pid && p.Name === 'node.exe' && /ui-session\.mjs/.test(p.CommandLine ?? '')) : null;
if (owner) { note('BLOCKED: another ui-session.mjs is running', { pid: owner.ProcessId }); process.exit(3); }
writeFileSync(LOCK, JSON.stringify({ pid: process.pid, at: iso() }));
process.on('exit', () => { try { if (JSON.parse(readFileSync(LOCK, 'utf8')).pid === process.pid) rmSync(LOCK, { force: true }); } catch { /* gone */ } });
if (INSTALLER && !process.env.LOCALAPPDATA) { note('LOCALAPPDATA is not set, so the install window\'s default folder is unknown'); process.exit(2); }
// The teardown removes the default folder, so it must be one this session made.
if (INSTALLER && existsSync(DEFAULT_ROOT)) { note(`BLOCKED: ${DEFAULT_ROOT} exists. Uninstall that StreamLoop, or remove the folder if a killed session left it.`); process.exit(3); }
/** Every folder the session stops and removes at its end. The default folder is added by the teardown, only when
 *  the install in it is the session's (`mayRemoveDefaultFolder`), since a real one may have been put there meanwhile. */
const DIRS = INSTALLER ? [ROOT, DOWNLOADS, TAKEN, EMPTY] : [ROOT];
/** Whether the test Uninstall entry has named the default folder at any look of this run. */
let sandboxNamedDefault = false;
/** The user's own Run value, Settings, Apps entry and Start menu link, read only; the teardown checks them unchanged. */
const machineBefore = INSTALLER ? await realMachine() : null;
const swept = await sweepLeftovers({ dirs: DIRS, ascii: IN_TEMP, mediamtx: join(TOOLS, 'mediamtx.exe') });
if (swept.found.length || swept.removed.length) note('swept what an earlier session left', swept);
const taken = [];
for (const port of [7654, 4417, 4416, CATCHER_PORT, ASSET_PORT]) if (await portOpen(port)) taken.push(port);
if (taken.length) { note('BLOCKED: ports taken by processes this session did not start', { taken }); process.exit(3); }
const base = prepareBase({ dist: DIST, serve: SERVE });
const built = await buildVariants({ repo: REPO, serve: SERVE, ids: LISTED })
  .catch((err) => { note('the test builds failed', { error: String(err?.message ?? err) }); process.exit(2); });
const slateVersions = [...new Set(LISTED.filter((id) => VARIANTS[id].slate).map((id) => VARIANTS[id].version))];
const baseSlate = base.parts.find((p) => p.path === 'supervisor/slate.mp4');
const slates = await buildSlates({ source: join(base.partsDir, partAssetName(baseSlate.path, baseSlate.version, baseSlate.sha256)), serve: SERVE, versions: slateVersions })
  .catch((err) => { note('the slates could not be made', { error: String(err?.message ?? err) }); process.exit(2); });
note('releases listed', Object.fromEntries(Object.entries(built).map(([id, b]) => [id, { version: b.version, sha256: b.sha256 }])));

onInterrupt(async () => { await teardown(); });

// the release host and the Discord catcher

// The install and repair fetch dist's own manifest and parts from it, so it runs in every mode.
const hostLog = { push: (row) => appendFileSync(join(OUT, 'assets.jsonl'), `${JSON.stringify(row)}\n`) };
const host = assetHost(SERVE, hostLog);
await new Promise((resolve) => host.listen(ASSET_PORT, '127.0.0.1', resolve));
servers.push(host);
// With nothing listed the updater still reads this file, so no check reaches GitHub.
const releasesFile = writeReleaseList(join(OUT, 'releases.json'), LISTED, RELEASE_KEY, { serve: SERVE, base, builds: built, slates });

const catcher = http.createServer((req, res) => {
  let body = '';
  req.on('data', (c) => { body += c; });
  req.on('end', () => {
    let parsed = {};
    try { parsed = JSON.parse(body || '{}'); } catch { /* not json */ }
    const embed = parsed.embeds?.[0] ?? {};
    const row = { at: iso(), path: req.url, username: parsed.username ?? null, content: parsed.content ?? null, title: embed.title ?? null, description: embed.description ?? null, footer: embed.footer?.text ?? null };
    appendFileSync(join(OUT, 'catcher.jsonl'), `${JSON.stringify(row)}\n`);
    res.writeHead(204).end();
  });
});
await new Promise((resolve) => catcher.listen(CATCHER_PORT, '127.0.0.1', resolve));
servers.push(catcher);

if (await portOpen(1935)) {
  note('MediaMTX already up on 1935: using it');
} else {
  mediamtx = spawn(join(TOOLS, 'mediamtx.exe'), [], { cwd: TOOLS, stdio: 'ignore' });
  await sleep(3000);
  if (!(await portOpen(1935))) { note('MediaMTX did not open 1935'); await teardown(); process.exit(2); }
  note('MediaMTX started', { pid: mediamtx.pid });
}

if (INSTALLER) await installerSession();

// the install

// The install opens the app's window, which must not land on a full-screen game.
const gate = await foregroundGate({ label: 'the install opens the app\'s window' });
if (gate.state === SKIPPED) { note('a full-screen app stayed in front for 30 min, so nothing was installed'); await teardown(); process.exit(3); }
// The install keeps a config it finds: quiet (no yt-dlp self-update, update checks only in the update modes), with the
// local ingest, so a wizard left at its default streams to MediaMTX and never to Twitch.
const config = JSON.parse(readFileSync(join(REPO, 'config.example.json'), 'utf8'));
Object.assign(config, { autoUpdateYtdlp: false, autoUpdateCheck: LISTED.length > 0 });
config.supervisor = { ...config.supervisor, ingestUrl: INGEST };
rmSync(ROOT, { recursive: true, force: true, maxRetries: 5, retryDelay: 1000 });
mkdirSync(join(ROOT, 'app'), { recursive: true });
writeFileSync(join(ROOT, 'app', 'config.json'), JSON.stringify(config, null, 2));
const env = {
  STREAMLOOP_TEST_HLS_URL: HLS,
  STREAMLOOP_TEST_RELEASES: releasesFile,
  ...(LISTED.length ? { STREAMLOOP_TEST_BREAK_AT_S: String(BREAK_AT_S) } : {}),
};
const installed = await installWithExe(DIST_EXE, ROOT, env);
note('installed', { exit: installed.status, stdout: installed.stdout.trim().split(/\r?\n/).at(-1), stderr: installed.stderr.trim() });
if (installed.status !== 0) { await teardown(); process.exit(2); }
await nodeUp(`${MODE} first start`);
if (!KEEP_APP) {
  // The install's app ends at the install's quit event, as after an install over it; the keeper stays.
  note('the app the install started ends', { quitEvent: await signalQuit(ROOT) });
  const ended = await waitFor('the app to end', async () => (installCensus(under(await allProcesses(), [ROOT], IN_TEMP)).apps.length === 0 ? true : null), 20_000, 500);
  if (!ended.value) {
    // An app left running would answer for the one the person means to start, so the session is not ready.
    console.error(`ui-session ${MODE}: the app the install started did not end within 20 s, so --no-app could not be honoured.`);
    await teardown();
    process.exit(2);
  }
}

const listed = LISTED.map((id) => `v${VARIANTS[id].version}${VARIANTS[id].feature ? ` (${VARIANTS[id].feature})` : ''}`).join(', ');
console.log([
  '',
  `ui-session ${MODE}: v${VERSION} runs from ${ROOT}`,
  `  Ingest URL:  ${INGEST}`,
  `  Stream key:  ${KEY}   (a dummy key for local MediaMTX)`,
  `  Playlists:   ${PLAYLIST}   and   ${SECOND_PLAYLIST}`,
  `  Webhook URL: ${WEBHOOK}   (posts land in ${join(OUT, 'catcher.jsonl')})`,
  ...(LISTED.length ? [
    `  Listed:      ${listed}`,
    `  Update:      Update Now lands it at once; left alone it lands at the planned break, ${BREAK_AT_S} s into the encoder's uptime`,
  ] : ['  Listed:      nothing newer']),
  `  Restart:     after Quit, create ${RESTART}: it starts the app again, as the Start menu does`,
  `  Stop:        create ${STOP}, or press Ctrl+C`,
  '',
].join('\n'));

while (!existsSync(STOP)) {
  if (existsSync(RESTART)) {
    rmSync(RESTART, { force: true });
    const pid = await startApp(EXE, [], explorerEnv(env));
    note('app started again', { pid });
    await nodeUp(`${MODE} restart`).catch((err) => note('the restart did not answer', { error: String(err?.message ?? err) }));
  }
  await sleep(2000);
}
note('stop file found');
await teardown();
process.exit(0);

// installer

async function installerSession() {
  // The sandbox's switches are in process.env already; the launchers need them named.
  const env = {
    STREAMLOOP_TEST_AUTOSTART_KEY: sandbox.key,
    STREAMLOOP_TEST_UNINSTALL_KEY: sandbox.uninstallKey,
    STREAMLOOP_TEST_START_MENU_DIR: sandbox.startMenuDir,
    STREAMLOOP_TEST_RELEASES: releasesFile,
    STREAMLOOP_TEST_RELEASE_KEY: sandbox.releaseKey,
    STREAMLOOP_TEST_HLS_URL: HLS,
  };
  for (const dir of [DOWNLOADS, TAKEN, EMPTY]) {
    rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 1000 });
    mkdirSync(dir, { recursive: true });
  }
  copyFileSync(DIST_EXE, DOWNLOAD_EXE);
  writeFileSync(join(TAKEN, 'notes.txt'), 'A file of your own. StreamLoop must not install into this folder.\r\n');

  const pct = (s) => s.replaceAll('%', '%%');
  const launchers = {
    'Open the download.cmd': [`start "" "%~dp0${exeName(VERSION)}"`],
    'Open the Start menu link.cmd': [
      `if not exist "${pct(LINK)}" (`,
      '  echo There is no StreamLoop link in the test Start menu folder yet. Install StreamLoop first.',
      '  pause',
      '  exit /b 1',
      ')',
      `start "" "${pct(LINK)}"`,
    ],
    'Uninstall as Settings, Apps does.cmd': uninstallLauncherLines(sandbox.uninstallKey),
  };
  for (const [name, lines] of Object.entries(launchers)) writeFileSync(join(DOWNLOADS, name), cmdLauncher(env, lines), 'utf8');

  const totalBytes = base.parts.reduce((n, p) => n + p.size, 0);
  let liveRun = null;
  const triggers = {
    open: async () => {
      note('open: started the download as Explorer does', { exe: DOWNLOAD_EXE, pid: await startApp(DOWNLOAD_EXE, [], explorerEnv(env)) });
    },
    link: async () => {
      if (!existsSync(LINK)) { note('link: there is no StreamLoop.lnk in the test Start menu folder, so nothing was opened', { folder: sandbox.startMenuDir }); return; }
      const target = await linkTarget(LINK);
      // Verbatim, so cmd sees start's empty title; the link's own target and working folder are what starts.
      const r = await run('cmd.exe', ['/d', '/c', `start "" "${LINK}"`], { windowsVerbatimArguments: true, env: explorerEnv(env), cwd: tmpdir(), timeout: 60_000 });
      note('link: opened StreamLoop.lnk through cmd\'s start', { link: LINK, target, exit: r.status });
    },
    uninstall: async () => {
      const command = (await regValues(sandbox.uninstallKey))?.UninstallString ?? null;
      const parts = runCommandParts(command);
      if (!parts) { note('uninstall: the test entry has no UninstallString, so nothing ran', { key: sandbox.uninstallKey }); return; }
      // Not hidden: the dialog's first ShowWindow takes the show state a hidden start would pass.
      const child = spawn(parts.exe, parts.args, { cwd: tmpdir(), env: explorerEnv(env), detached: true, stdio: 'ignore', windowsHide: false });
      child.on('error', (err) => note('uninstall: the UninstallString did not start', { command, error: String(err?.message ?? err) }));
      child.unref();
      note('uninstall: ran the test entry\'s UninstallString, as Settings, Apps does', { command, pid: child.pid ?? null });
    },
    cut: async () => {
      host.cutAfter(Math.floor(totalBytes / 2));
      note('cut: the next install\'s downloads break off halfway, and the release host stops listening', { afterBytes: Math.floor(totalBytes / 2), ofBytes: totalBytes });
    },
    restore: async () => {
      const wasCut = host.wasCut();
      host.clearFaults();
      if (!host.listening) {
        await new Promise((resolve, reject) => {
          host.once('error', reject);
          host.listen(ASSET_PORT, '127.0.0.1', () => { host.off('error', reject); resolve(); });
        });
      }
      note('restore: the release host answers again', { wasCut, listening: host.listening });
    },
    live: async () => {
      if (liveRun) { note('live: already under way'); return; }
      liveRun = takeLive().catch((err) => note('live: failed', { error: String(err?.message ?? err) })).finally(() => { liveRun = null; });
    },
    state: async () => {
      const s = await installerState();
      writeFileSync(STATE, JSON.stringify(s, null, 2));
      note('state: wrote state.json', {
        folders: Object.fromEntries(s.folders.map((f) => [f.dir, f.entries?.length ?? 'absent'])), entry: s.entry !== null, runValue: s.runValue !== null,
        link: s.link.exists, counts: s.processes.counts, realMachineUnchanged: s.realMachineUnchanged,
      });
    },
  };

  const triggerLines = [
    ['open', 'opens the download as Explorer does'],
    ['link', 'opens StreamLoop.lnk from the test Start menu folder'],
    ['uninstall', 'runs the test entry\'s UninstallString, as Settings, Apps does'],
    ['cut', 'the next install\'s downloads stop halfway, and the release host stops answering'],
    ['restore', 'the release host answers again'],
    ['live', 'takes the installed StreamLoop live through the setup\'s own calls, to local MediaMTX'],
    ['state', `writes ${STATE}: the folders, the test entry, the Run value, the link and the processes`],
    ['stop', 'ends the session and removes what it made; Ctrl+C does the same'],
  ];
  const width = Math.max(...triggerLines.map(([name]) => join(OUT, name).length));
  console.log([
    '',
    `ui-session installer: v${VERSION} waits as a download, with nothing installed`,
    `  Download:      ${DOWNLOAD_EXE}`,
    '                 Start StreamLoop only with a launcher or a trigger below, never from Explorer. Double-clicked, the',
    '                 download or the installed streamloop.exe runs without the test switches, and StreamLoop would add',
    '                 itself to this PC\'s own Settings, Apps and Start menu.',
    `  Install into:  ${DEFAULT_ROOT}   (the install window's default; removed at the end)`,
    `  For I2:        ${TAKEN}   (holds notes.txt)`,
    `                 ${EMPTY}   (empty)`,
    `  Start menu:    ${sandbox.startMenuDir}   (StreamLoop.lnk goes here)`,
    `  Test key:      HKCU\\${sandbox.key}   (the Run value under Run, the Settings, Apps entry under Uninstall\\StreamLoop)`,
    `  Ingest URL:    ${INGEST}   (enter it in the setup: the default sends to Twitch)`,
    `  Stream key:    ${KEY}   (a dummy key for local MediaMTX)`,
    `  Playlists:     ${PLAYLIST}   and   ${SECOND_PLAYLIST}`,
    `  Webhook URL:   ${WEBHOOK}   (posts land in ${join(OUT, 'catcher.jsonl')})`,
    '  Launchers, to double-click:',
    ...Object.keys(launchers).map((name) => `    ${join(DOWNLOADS, name)}`),
    '  Triggers: create the file. The session removes it once taken and writes what it did to session.log.',
    ...triggerLines.map(([name, what]) => `    ${join(OUT, name).padEnd(width)}   ${what}`),
    '',
  ].join('\n'));

  let tick = 0;
  while (!existsSync(STOP)) {
    if (tick++ % 5 === 0) await lookAtEntry();
    for (const [name, act] of Object.entries(triggers)) {
      const file = join(OUT, name);
      if (!existsSync(file)) continue;
      rmSync(file, { force: true });
      if (['state', 'uninstall', 'link'].includes(name)) await lookAtEntry();
      try { await act(); } catch (err) { note(`${name}: failed`, { error: String(err?.message ?? err) }); }
    }
    await sleep(1000);
  }
  note('stop file found');
  await teardown();
  process.exit(0);
}

async function takeLive() {
  const t0 = Date.now();
  await nodeUp('live');
  const record = { firstRun: (await nodeStatus())?.firstRun ?? null };
  await wizard(record, { webhook: WEBHOOK, extra: { autoUpdateYtdlp: false } });
  note('live: the setup\'s calls went through', record);
  const live = await waitLive('live: the stream to go live');
  note(live.value ? 'live: on air' : 'live: not on air 4 minutes after the setup\'s calls', { msAfterSetup: live.ms, msAfterTrigger: Date.now() - t0 });
}

// Function declarations, not consts: the session's top-level await never returns, so a const below it never gets set.
/** Reads the test entry (the test key only) and remembers when it names the default folder; answers its location. */
async function lookAtEntry() {
  const at = (await regValues(sandbox.uninstallKey))?.InstallLocation ?? null;
  if (at && at.replace(/[\\/]+$/, '').toLowerCase() === DEFAULT_ROOT.replace(/[\\/]+$/, '').toLowerCase()) sandboxNamedDefault = true;
  return at;
}
function isStreamLoop(p) { return /^streamloop[\w.-]*\.exe$/i.test(p.Name ?? ''); }
function brief(p) { return { pid: p.ProcessId, exe: p.ExecutablePath ?? null, commandLine: p.CommandLine ?? null }; }

/** state.json: each install folder's top-level entries (null when it is not there), the test registration, the
 *  StreamLoop processes, and whether this PC's own Run value, Settings, Apps entry and Start menu link are unchanged. */
async function installerState() {
  const entry = await regValues(sandbox.uninstallKey);
  const folders = [...new Set([DEFAULT_ROOT, TAKEN, EMPTY, ...(entry?.InstallLocation ? [entry.InstallLocation] : [])])];
  const procs = under(await allProcesses(), [...folders, DOWNLOADS], IN_TEMP);
  const census = installCensus(procs);
  // An install or an uninstall can make or remove the folder between a look and the read.
  const entries = (dir) => { try { return readdirSync(dir, { withFileTypes: true }).map((e) => (e.isDirectory() ? `${e.name}\\` : e.name)).sort(); } catch { return null; } };
  return {
    at: iso(),
    folders: folders.map((dir) => ({ dir, entries: entries(dir) })),
    entry,
    runValue: await regValue(`${sandbox.key}\\Run`, 'StreamLoop'),
    link: existsSync(LINK) ? { exists: true, ...(await linkTarget(LINK)) } : { exists: false },
    processes: {
      counts: census.counts,
      ...Object.fromEntries(['apps', 'detaches', 'keepers', 'controls', 'supervisors', 'launches', 'checks'].map((k) => [k, census[k].map(brief)])),
      installWindows: procs.filter((p) => String(p.ExecutablePath ?? '').toLowerCase() === DOWNLOAD_EXE.toLowerCase()).map(brief),
      uninstalls: procs.filter((p) => p.mode === 'uninstall' || /^streamloop-uninstall-\d+\.exe$/i.test(p.Name ?? '')).map(brief),
    },
    realMachineUnchanged: (await realMachine()) === machineBefore,
  };
}

/** The test entry's install folder when it is none of the session's own and no drive's top: its StreamLoop is
 *  stopped at the end, and the folder is left in place. */
function installedElsewhere(at, dirs) {
  if (!at || dirname(at) === at) return null;
  return dirs.some((d) => d.toLowerCase() === at.toLowerCase()) ? null : at;
}

/** Removes the uninstall's copies in %TEMP% made since the session started; each normally removes itself. */
function removeUninstallCopies() {
  return readdirSync(tmpdir()).filter((n) => /^streamloop-uninstall-\d+\.exe$/i.test(n)).flatMap((name) => {
    const file = join(tmpdir(), name);
    try {
      if (statSync(file).birthtimeMs < STARTED) return [];
      rmSync(file, { force: true });
    } catch { /* gone already, or still running */ }
    return [{ name, gone: !existsSync(file) }];
  });
}

// teardown

async function teardown() {
  if (teardown.done) return;
  teardown.done = true;
  // Read before the test key goes: the entry says where the session's own install is.
  const sandboxAt = INSTALLER ? await lookAtEntry() : null;
  let dirs = DIRS;
  if (INSTALLER) {
    const realAt = (await regValues('Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\StreamLoop'))?.InstallLocation ?? null;
    const mayRemove = mayRemoveDefaultFolder({ folder: DEFAULT_ROOT, sandboxLocation: sandboxAt, realLocation: realAt, hasInstall: existsSync(join(DEFAULT_ROOT, 'app', 'config.json')), seenDuringSession: sandboxNamedDefault });
    if (mayRemove) dirs = [...DIRS, DEFAULT_ROOT];
    else note(`left ${DEFAULT_ROOT} alone: ${realAt ? 'the StreamLoop registered in Settings, Apps on this PC is installed there' : 'there is an install in it that this session did not make'}`, { realAt, sandboxAt });
  }
  const elsewhere = INSTALLER ? installedElsewhere(sandboxAt, [...DIRS, DEFAULT_ROOT]) : null;
  // The keepers first, so nothing starts the control process again; the sweep then ends the app and the rest.
  note('quick stop', await quickStop([], elsewhere ? [...dirs, elsewhere] : dirs));
  await sleep(3000);
  if (elsewhere) {
    const killed = await killAll(exesUnder(await allProcesses(), elsewhere).filter(isStreamLoop));
    note('stopped the StreamLoop installed outside the session\'s folders, and left the folder', { folder: elsewhere, killed });
  }
  note('sweep', await sweepLeftovers({ dirs, ascii: IN_TEMP, mediamtx: join(TOOLS, 'mediamtx.exe') }));
  if (INSTALLER) note('removed the uninstall\'s copies in %TEMP%', removeUninstallCopies());
  if (mediamtx && mediamtx.exitCode === null) await run('taskkill', ['/F', '/T', '/PID', String(mediamtx.pid)]);
  for (const s of servers) { s.clearFaults?.(); s.close(); s.closeAllConnections?.(); }
  // The test key holds the Run value, the Uninstall entry and Task Manager's flag; the link's folder goes with it.
  sandbox.cleanup();
  note('removed the test key and Start menu folder', { key: sandbox.key });
  const names = ['streamloop.exe', 'streamloop-pot.exe', 'ffmpeg.exe', 'ffprobe.exe', 'yt-dlp.exe', 'mediamtx.exe'];
  const left = (await allProcesses())
    .filter((p) => (names.includes(String(p.Name).toLowerCase()) || isStreamLoop(p)) && p.ProcessId !== process.pid)
    .map((p) => ({ pid: p.ProcessId, name: p.Name, path: p.ExecutablePath ?? null }));
  note('still running after the teardown (other sessions may own some)', left);
  writeFileSync(join(OUT, 'leftovers.json'), JSON.stringify(left, null, 2));
  if (INSTALLER) {
    const after = await realMachine();
    if (after === machineBefore) note('this PC\'s own Run value, Settings, Apps entry and Start menu link are as they were');
    else note('CHANGED: this PC\'s own Run value, Settings, Apps entry or Start menu link', { before: machineBefore, after });
  }
}
