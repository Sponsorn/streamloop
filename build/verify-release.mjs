// node build/verify-release.mjs <dist dir> [--release]
// Checks a built release: the manifest's signature, every checksum and size, the part paths against
// release-layout.js, the exe's --version, and the token server's /ping naming the version the manifest lists.
// Without --release the signature is checked against test-release-key.txt, which a build without
// STREAMLOOP_SIGNING_KEY writes. With --release it is checked against the key built into the exe
// (`streamloop.exe --release-key`), and a TEST-SIGNED build fails.
// The 3.3.0 bridge ZIP, when there is one, is checked against its layout and its two checksum files.
import { execFileSync, spawn } from 'node:child_process';
import { createHash, createPublicKey, verify } from 'node:crypto';
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { basename, join, resolve } from 'node:path';
import { BRIDGE_ZIP_LAYOUT, PART_PATHS, missingPaths } from './release-layout.js';
import { BRIDGE_VERSION, RELEASE_DOWNLOAD_BASE } from './manifest.mjs';

const TAR = 'C:\\Windows\\System32\\tar.exe';
const ED25519_SPKI_PREFIX = Buffer.from('302a300506032b6570032100', 'hex');

const freePort = () => new Promise((resolvePort, reject) => {
  const s = net.createServer().once('error', reject).listen(0, '127.0.0.1', () => {
    const { port } = s.address();
    s.close(() => resolvePort(port));
  });
});

/** What the token server names itself on /ping, or why it did not answer. Answering /ping asks YouTube nothing. */
async function tokenServerIdentity(exe, cwd) {
  const port = await freePort();
  const child = spawn(exe, ['server', '--host', '127.0.0.1', '--port', String(port)], { cwd, stdio: 'ignore', windowsHide: true });
  const exited = new Promise((done) => child.once('exit', done));
  try {
    for (const until = Date.now() + 10_000; Date.now() < until;) {
      if (child.exitCode !== null) return `an exit with code ${child.exitCode}`;
      const ping = await fetch(`http://127.0.0.1:${port}/ping`, { signal: AbortSignal.timeout(1000) })
        .then((r) => r.json())
        .catch(() => null);
      if (ping) return ping.implementation;
      await new Promise((done) => setTimeout(done, 250));
    }
    return 'no answer on /ping within 10 s';
  } finally {
    child.kill();
    await exited;
  }
}

const sha256Of = (path) => createHash('sha256').update(readFileSync(path)).digest('hex');

function fail(message) {
  console.error(message);
  process.exit(1);
}

const args = process.argv.slice(2);
const release = args.includes('--release');
const dirArg = args.find((a) => !a.startsWith('--'));
if (!dirArg) {
  console.error('usage: node build/verify-release.mjs <dist dir> [--release]');
  process.exit(2);
}
const dist = resolve(dirArg);

if (release && existsSync(join(dist, 'TEST-SIGNED'))) {
  fail(`${dist} is a test-signed build (TEST-SIGNED): it was signed with a throwaway key and cannot be released. Build again with STREAMLOOP_SIGNING_KEY set.`);
}

const manifestFile = readdirSync(dist).find((f) => /^streamloop-v.+\.json$/.test(f));
if (!manifestFile) fail(`no streamloop-vX.Y.Z.json in ${dist}`);
const version = manifestFile.match(/^streamloop-v(.+)\.json$/)[1];
const exePath = join(dist, `streamloop-v${version}.exe`);
const sigPath = join(dist, `${manifestFile}.sig`);
for (const p of [exePath, sigPath]) if (!existsSync(p)) fail(`${basename(p)} is missing from ${dist}`);

// The signature covers the file's exact bytes, so it is checked before anything is read from the manifest.
const manifestBytes = readFileSync(join(dist, manifestFile));
const signature = Buffer.from(readFileSync(sigPath, 'utf-8').trim(), 'base64');
let keyB64;
if (release) {
  keyB64 = execFileSync(exePath, ['--release-key'], { encoding: 'utf-8', timeout: 10000, windowsHide: true }).trim();
} else {
  const keyFile = join(dist, 'test-release-key.txt');
  if (!existsSync(keyFile)) fail(`test-release-key.txt is missing from ${dist}; without --release the signature is checked against it`);
  keyB64 = readFileSync(keyFile, 'utf-8').trim();
}
const keyBytes = Buffer.from(keyB64, 'base64');
if (keyBytes.length !== 32) fail(`the public key is not 32 bytes: ${keyB64}`);
const publicKey = createPublicKey({ key: Buffer.concat([ED25519_SPKI_PREFIX, keyBytes]), format: 'der', type: 'spki' });
if (!verify(null, manifestBytes, publicKey, signature)) {
  fail(`${manifestFile}: the signature does not match ${release ? "the key built into the exe" : 'test-release-key.txt'}`);
}

const manifest = JSON.parse(manifestBytes.toString('utf-8'));
if (manifest.version !== version) fail(`${manifestFile} names version ${manifest.version}`);
if (manifest.exe.name !== basename(exePath)) fail(`the manifest names the exe ${manifest.exe.name}, expected ${basename(exePath)}`);
if (manifest.exe.sha256 !== sha256Of(exePath) || manifest.exe.size !== statSync(exePath).size) fail(`${basename(exePath)} differs from the manifest's checksum or size`);
const printed = execFileSync(exePath, ['--version'], { encoding: 'utf-8', timeout: 10000, windowsHide: true }).trim();
if (printed !== version) fail(`${basename(exePath)} --version printed "${printed}", expected "${version}"`);

const listed = manifest.parts.map((p) => p.path);
if (JSON.stringify(listed) !== JSON.stringify(PART_PATHS)) fail(`the manifest's part paths ${JSON.stringify(listed)} differ from PART_PATHS`);

const notes = [];
const hosted = new Map();
for (const part of manifest.parts) {
  if (!part.url.startsWith(`${RELEASE_DOWNLOAD_BASE}/v`)) fail(`${part.path}: the url ${part.url} is not a StreamLoop release asset`);
  if (typeof part.update !== 'boolean' || !part.version) fail(`${part.path}: no version or update flag`);
  const file = join(dist, 'parts', decodeURIComponent(part.url.split('/').pop()));
  if (!existsSync(file)) {
    if (part.url.startsWith(`${RELEASE_DOWNLOAD_BASE}/v${version}/`)) fail(`${part.path}: the manifest names ${basename(file)} as an asset of this release, but dist\\parts has no such file`);
    notes.push(`${part.path} is hosted by an earlier release`);
    continue;
  }
  if (sha256Of(file) !== part.sha256 || statSync(file).size !== part.size) fail(`${basename(file)} differs from the manifest's checksum or size`);
  hosted.set(part.path, file);
}
const uploadFile = join(dist, 'upload.txt');
if (!existsSync(uploadFile)) fail('upload.txt is missing');
const listedUploads = readFileSync(uploadFile, 'utf-8').split(/\r?\n/).filter(Boolean);
const expectedUploads = [
  `streamloop-v${version}.exe`, `streamloop-v${version}.json`, `streamloop-v${version}.json.sig`,
  ...(version === BRIDGE_VERSION ? [`streamloop-v${version}.zip`, `streamloop-v${version}.sha256`, `streamloop-v${version}.exe.sha256`] : []),
  ...manifest.parts.filter((p) => p.url.startsWith(`${RELEASE_DOWNLOAD_BASE}/v${version}/`)).map((p) => `parts\\${decodeURIComponent(p.url.split('/').pop())}`),
];
for (const line of listedUploads) if (!existsSync(join(dist, ...line.split('\\')))) fail(`upload.txt lists ${line}, which is not in ${dist}`);
const missingUploads = expectedUploads.filter((f) => !listedUploads.includes(f));
if (missingUploads.length) fail(`upload.txt does not list: ${missingUploads.join(', ')}`);
if (manifest.parts.find((p) => p.path === 'yt-dlp/yt-dlp.exe').update !== false) fail('yt-dlp must be install only');

const pot = manifest.parts.find((p) => p.path === 'supervisor/streamloop-pot.exe');
if (hosted.has(pot.path)) {
  const work = mkdtempSync(join(tmpdir(), 'streamloop-verify-'));
  try {
    const identity = await tokenServerIdentity(hosted.get(pot.path), work);
    if (identity !== `streamloop-pot ${pot.version}`) fail(`the token server gave ${JSON.stringify(identity)}, expected "streamloop-pot ${pot.version}"`);
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
} else {
  notes.push('the token server was not run: its asset is not in this build');
}

if (version === BRIDGE_VERSION) {
  const zip = join(dist, `streamloop-v${version}.zip`);
  for (const f of [zip, join(dist, `streamloop-v${version}.sha256`), join(dist, `streamloop-v${version}.exe.sha256`)]) {
    if (!existsSync(f)) fail(`the bridge release needs ${basename(f)}`);
  }
  const entries = execFileSync(TAR, ['-tf', zip], { encoding: 'utf-8', maxBuffer: 1 << 28, windowsHide: true }).split(/\r?\n/).filter(Boolean);
  const missing = missingPaths(entries, BRIDGE_ZIP_LAYOUT);
  if (missing.length) fail(`${basename(zip)} is missing:\n${missing.map((p) => `  ${p}`).join('\n')}`);
  for (const [sumFile, target] of [[`streamloop-v${version}.sha256`, zip], [`streamloop-v${version}.exe.sha256`, exePath]]) {
    const [hash, name] = readFileSync(join(dist, sumFile), 'utf-8').trim().split(/\s+/);
    if (hash !== sha256Of(target) || name !== basename(target)) fail(`${sumFile} does not match ${basename(target)}`);
  }
  notes.push('the bridge ZIP and its checksums match');
}

console.log(`${basename(dist)}: ${manifestFile} signed (${release ? 'release key' : 'test key'}), ${manifest.parts.length} parts, streamloop.exe --version ${version}${notes.length ? `; ${notes.join('; ')}` : ''}`);
