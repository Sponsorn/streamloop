// R3's click-through session: a real StreamLoop install, local MediaMTX and a Discord catcher, for
// driving the app (streamloop.exe ui) by hand (or by computer use) through every action.
//   node crates/ui/scripts/ui-session.mjs dev|update|update-fail [--no-app]
// dev:         release N (dist's build) with nothing newer listed, so it is up to date.
// update:      N with N+1 (N's patch number plus one) listed: Update Now lands it at once; left alone, the first check stages it
//              and it lands at the planned break, brought forward to encoder uptime BREAK_AT_S.
// update-fail: N with the N+1 whose supervisor mode exits at start: the landing rolls back within 180 s and
//              the banner shows the failure.
// N comes from `npm run build:release`; N+1 and the broken N+1 are install-session.mjs's test builds, built
// here by cargo when they are missing or stale. dist's build installs itself with `streamloop.exe install` into
// %TEMP%\sl3 ui Ö\, from a local release list signed with a throwaway key and served on 127.0.0.1, and starts the app,
// which starts the keeper. --no-app ends that app once StreamLoop answers, leaving the keeper, the control process and
// the supervisor. Start it from PowerShell: a job that refuses breakaway (the Bash tool's) puts the supervisor in it.
// The session holds until supervisor\results\ui-<mode>\stop exists or Ctrl+C (a `restart` file there starts the app
// again, as the Start menu does), then stops everything it started, removes the install and lists what still runs.
import { existsSync, readFileSync, rmSync, writeFileSync, appendFileSync, mkdirSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import http from 'node:http';
import { PLAYLIST, SECOND_PLAYLIST, installSandbox } from '../../../supervisor/scripts/lib.mjs';
import {
  spawn, run, KEY, INGEST, sleep, iso, useOut, note, nodeUp, portOpen, waitFor,
  allProcesses, sweepLeftovers, quickStop, tempFolders, onInterrupt, foregroundGate, SKIPPED, startApp, explorerEnv, signalQuit, installCensus, under,
  VARIANTS, ASSET_PORT, exeName, buildVariants, buildSlates, prepareBase, makeTestKey, writeReleaseList, assetHost, installWithExe,
} from '../../../supervisor/scripts/install-kit.mjs';
import { partAssetName } from '../../../build/manifest.mjs';

const MODES = ['dev', 'update', 'update-fail'];
const MODE = process.argv[2];
if (!MODES.includes(MODE)) {
  console.error(`usage: node crates/ui/scripts/ui-session.mjs ${MODES.join('|')} [--no-app]`);
  process.exit(2);
}
const KEEP_APP = !process.argv.includes('--no-app');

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
const LISTED = { dev: [], update: ['n1'], 'update-fail': ['n1-supervisor-fails'] }[MODE];
const BREAK_AT_S = 300;

const OUT = join(REPO, 'supervisor', 'results', `ui-${MODE}`);
const STOP = join(OUT, 'stop');
const RESTART = join(OUT, 'restart');
const ROOT = join(tmpdir(), 'sl3 ui Ö');
const EXE = join(ROOT, 'streamloop.exe');
const IN_TEMP = tempFolders(['sl3 ui ']);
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
const swept = await sweepLeftovers({ dirs: [ROOT], ascii: IN_TEMP, mediamtx: join(TOOLS, 'mediamtx.exe') });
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

// teardown

async function teardown() {
  if (teardown.done) return;
  teardown.done = true;
  // The keepers first, so nothing starts the control process again; the sweep then ends the app and the rest.
  note('quick stop', await quickStop([], [ROOT]));
  await sleep(3000);
  note('sweep', await sweepLeftovers({ dirs: [ROOT], ascii: IN_TEMP, mediamtx: join(TOOLS, 'mediamtx.exe') }));
  if (mediamtx && mediamtx.exitCode === null) await run('taskkill', ['/F', '/T', '/PID', String(mediamtx.pid)]);
  for (const s of servers) { s.clearFaults?.(); s.close(); s.closeAllConnections?.(); }
  // The test key holds the Run value, the Uninstall entry and Task Manager's flag; the link's folder goes with it.
  sandbox.cleanup();
  note('removed the test key and Start menu folder', { key: sandbox.key });
  const names = ['streamloop.exe', 'streamloop-pot.exe', 'ffmpeg.exe', 'ffprobe.exe', 'yt-dlp.exe', 'mediamtx.exe'];
  const left = (await allProcesses())
    .filter((p) => names.includes(String(p.Name).toLowerCase()) && p.ProcessId !== process.pid)
    .map((p) => ({ pid: p.ProcessId, name: p.Name, path: p.ExecutablePath ?? null }));
  note('still running after the teardown (other sessions may own some)', left);
  writeFileSync(join(OUT, 'leftovers.json'), JSON.stringify(left, null, 2));
}
