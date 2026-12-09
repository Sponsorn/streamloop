/**
 * prepare-release.js
 *
 * node build/prepare-release.js writes, in dist\:
 *
 *   streamloop-vX.Y.Z.exe           streamloop.exe, which the updater and the setup download
 *   streamloop-vX.Y.Z.json          the manifest: the exe and every part with url, SHA-256 and size
 *   streamloop-vX.Y.Z.json.sig      its Ed25519 signature, base64
 *   parts\<asset name>              each part as its release asset (ffmpeg-8.0.exe, deno-<version>.exe, ...)
 *   upload.txt                      the files to upload: the exe, the manifest, the signature and the parts no
 *                                   earlier release hosts
 *
 * Only for the bridge release (BRIDGE_VERSION, 3.3.0), whose ZIP 3.2.x's updater requires, also:
 *   streamloop-vX.Y.Z.zip, streamloop-vX.Y.Z.sha256 and streamloop-vX.Y.Z.exe.sha256
 *
 * The manifest is signed with the PEM named by STREAMLOOP_SIGNING_KEY. Without it the build signs with a
 * throwaway key, writes its public half to test-release-key.txt and marks dist\ with TEST-SIGNED, which
 * `verify-release.mjs dist --release` refuses. The previous release's manifest, read with `gh`, tells which parts
 * are already hosted; with none readable every part is new. Its signature is checked against the release key once
 * the exe is built, and a manifest that is not signed by it, or that lists a url installs refuse, stops the build.
 * When the token server's version did not move, that release's token server ships again in place of the fresh build,
 * so a change to tokenserver/ or vendor/tiny_http/ since that release's tag with no version bump stops the build.
 *
 * Before anything is built, every release file of any version (streamloop-v*), parts\, work\ and the build's marks
 * go from dist\; anything else there stays.
 *
 * It then runs verify-release.mjs on dist\. The build needs cargo for both Cargo projects (the root workspace and
 * tokenserver/, which links V8 and has its own static-CRT config) and spikes/buffer/media/slate.mp4. ffmpeg, deno,
 * yt-dlp and the yt-dlp plugin are pinned by SHA-256 (PINNED and YTDLP); a mismatch fails the build.
 */

import { execSync, execFileSync } from 'child_process';
import { createHash } from 'crypto';
import { mkdirSync, cpSync, existsSync, rmSync, writeFileSync, readFileSync, readdirSync, statSync, createReadStream, createWriteStream } from 'fs';
import { join, resolve } from 'path';
import { pipeline } from 'stream/promises';
import { BRIDGE_ZIP_LAYOUT } from './release-layout.js';
import {
  buildManifest, checkPreviousManifest, makeTestKeyPair, partAssetName, publicKeyB64FromPem, releaseOutputs, reusedTokenServer, sameKey,
  signManifest, staleOutputs, uploadLines, verifiedPreviousManifest, checkTokenServerVersion, tokenServerVersion,
} from './manifest.mjs';

// Every part's bytes change only on purpose: each download is checked against its SHA-256 and a mismatch fails the build.
// The checksums come from the publishers' own files (deno's .sha256sum, yt-dlp's SHA2-256SUMS, gyan.dev's and the plugin's release).
export const PINNED = {
  ffmpeg: {
    version: '8.0',
    url: 'https://github.com/GyanD/codexffmpeg/releases/download/8.0/ffmpeg-8.0-essentials_build.zip',
    sha256: '647e467caf82b9fa200a562769b5ff4d736aaf725804ed2c64ea9752106fa569',
    exe: 'ffmpeg-8.0-essentials_build/bin/ffmpeg.exe',
  },
  deno: {
    version: '2.9.8',
    url: 'https://github.com/denoland/deno/releases/download/v2.9.8/deno-x86_64-pc-windows-msvc.zip',
    sha256: 'cba84b26e0df5ae7f74fc66b86a95b866872a86292ebd84fa1e959927edd93bf',
  },
  plugin: {
    version: '2.0.0',
    url: 'https://github.com/Brainicism/bgutil-ytdlp-pot-provider/releases/download/2.0.0/bgutil-ytdlp-pot-provider.zip',
    sha256: 'bce874dfa25896c2798e0f4f8147b7b22e785479eb1e459ab232bf2506c95016',
  },
};
export const YTDLP = {
  version: '2026.12.07.232651',
  url: 'https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/download/2026.12.07.232651/yt-dlp.exe',
  sha256: 'af63e62847bf2dc26dd840709f5955f894d733b66f8e3a6f8ef45d61e848395b',
};

const TAR = 'C:\\Windows\\System32\\tar.exe';
const ROOT = resolve(import.meta.dirname, '..');
const DIST = join(ROOT, 'dist');
const PARTS = join(DIST, 'parts');
const WORK = join(DIST, 'work');

/**
 * The newest non-draft release's tag, and the newest manifest's bytes and signature (null when its release has none),
 * not yet verified; `manifest` is null when no release has one, and every part is then new. Null, with the reason
 * printed, when `gh` cannot be read.
 * @returns {{ newest: string | null, manifest: { asset: string, tag: string, bytes: Buffer, signature: string | null } | null } | null}
 */
function fetchPreviousRelease() {
  const gh = (args, encoding = 'utf-8') => execFileSync('gh', args, { encoding, maxBuffer: 1 << 26, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
  try {
    const releases = JSON.parse(gh(['release', 'list', '--limit', '30', '--json', 'tagName,isDraft'])).filter((r) => !r.isDraft);
    const newest = releases[0]?.tagName ?? null;
    for (const { tagName } of releases) {
      const { assets } = JSON.parse(gh(['release', 'view', tagName, '--json', 'assets']));
      const asset = assets.find((a) => /^streamloop-v.+\.json$/.test(a.name));
      if (!asset) continue;
      console.log(`Previous manifest: ${asset.name} of ${tagName}`);
      const download = (name, encoding) => gh(['release', 'download', tagName, '--pattern', name, '--output', '-'], encoding);
      const hasSignature = assets.some((a) => a.name === `${asset.name}.sig`);
      return { newest, manifest: { asset: asset.name, tag: tagName, bytes: download(asset.name, 'buffer'), signature: hasSignature ? download(`${asset.name}.sig`) : null } };
    }
    console.log('No release has a manifest yet: every part is new.');
    return { newest, manifest: null };
  } catch (err) {
    const reason = err instanceof Error ? err.message : String(err);
    console.log(`Could not read the previous release's manifest (${reason.split('\n')[0]}): every part is new.`);
    return null;
  }
}

/** Whether tokenserver/ or vendor/tiny_http/ changed between `tag` and HEAD, and the token server's version at `tag`. */
function tokenServerSince(tag) {
  const git = (args) => execFileSync('git', args, { cwd: ROOT, encoding: 'utf-8', windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
  try {
    git(['rev-parse', '--verify', '--quiet', `${tag}^{commit}`]);
  } catch {
    throw new Error(`git does not know ${tag}, the previous release's tag, so the build cannot tell whether the token server changed since it. Run git fetch --tags, then build again.`);
  }
  let changed = false;
  try {
    git(['diff', '--quiet', tag, 'HEAD', '--', 'tokenserver', 'vendor/tiny_http']);
  } catch (err) {
    if (err?.status !== 1) throw err;
    changed = true;
  }
  let previousVersion = null;
  try {
    previousVersion = tokenServerVersion(git(['show', `${tag}:tokenserver/Cargo.toml`]));
  } catch {
    // That release had no token server of its own.
  }
  return { changed, previousVersion };
}

/** Downloads one asset of a GitHub release to `dest`, over a file already there. */
function downloadReleaseAsset(tag, asset, dest) {
  execFileSync('gh', ['release', 'download', tag, '--pattern', asset, '--output', dest, '--clobber'], { stdio: ['ignore', 'inherit', 'inherit'], windowsHide: true });
}

async function main() {
  console.log('=== StreamLoop Release Builder ===\n');
  try {
    execSync('cargo --version', { stdio: 'ignore', windowsHide: true });
  } catch {
    throw new Error('Rust (cargo) is needed for the build');
  }

  const pkg = JSON.parse(readFileSync(join(ROOT, 'package.json'), 'utf-8'));
  const version = pkg.version;
  const potVersion = tokenServerVersion(readFileSync(join(ROOT, 'tokenserver', 'Cargo.toml'), 'utf-8'));
  if (!potVersion) throw new Error('no version line in tokenserver/Cargo.toml');
  const outputs = releaseOutputs(version);
  const exeFilename = `streamloop-v${version}.exe`;

  const signingKey = process.env.STREAMLOOP_SIGNING_KEY;
  let privatePem;
  let testKey = null;
  if (signingKey) {
    try {
      privatePem = readFileSync(signingKey, 'utf-8');
    } catch {
      throw new Error(`STREAMLOOP_SIGNING_KEY names ${signingKey}, which cannot be read`);
    }
    try {
      publicKeyB64FromPem(privatePem);
    } catch {
      throw new Error(`STREAMLOOP_SIGNING_KEY names ${signingKey}, which is not an Ed25519 private key in PEM form`);
    }
  } else {
    testKey = makeTestKeyPair();
    privatePem = testKey.privatePem;
    console.log('STREAMLOOP_SIGNING_KEY is not set: signing with a throwaway key. This build cannot be released.\n');
  }

  const release = fetchPreviousRelease();
  const fetched = release?.manifest ?? null;
  // Against the release whose manifest is read, else the newest one, before anything is built.
  const since = fetched?.tag ?? release?.newest;
  if (since) {
    checkTokenServerVersion({ tag: since, ...tokenServerSince(since), version: potVersion });
  } else {
    console.log('No earlier release could be read, so the token server ships fresh and is not compared with one.');
  }

  // An earlier build's manifest left in dist would be the one verify-release checks, whatever its version.
  mkdirSync(DIST, { recursive: true });
  for (const name of staleOutputs(readdirSync(DIST))) rmSync(join(DIST, name), { recursive: true, force: true });
  mkdirSync(WORK, { recursive: true });
  mkdirSync(PARTS, { recursive: true });

  console.log('streamloop.exe...');
  execSync('cargo build --release -p streamloop', { cwd: ROOT, stdio: 'inherit', windowsHide: true });
  const builtExe = join(ROOT, 'target', 'release', 'streamloop.exe');
  cpSync(builtExe, join(DIST, exeFilename));
  const builtIn = execFileSync(join(DIST, exeFilename), ['--release-key'], { encoding: 'utf-8', timeout: 10000, windowsHide: true }).trim();
  if (!testKey && !sameKey(publicKeyB64FromPem(privatePem), builtIn)) {
    throw new Error('The key named by STREAMLOOP_SIGNING_KEY is not the release key built into streamloop.exe (RELEASE_PUBLIC_KEY), so installs would refuse this release. Nothing was signed.');
  }

  // The previous manifest's checksums, sizes and urls go into this release's signed manifest, so it is verified
  // against the release key, never a throwaway one, before any of it is used.
  let previous = null;
  if (fetched) {
    previous = verifiedPreviousManifest({ ...fetched, publicKeyB64: testKey ? builtIn : publicKeyB64FromPem(privatePem) });
    checkPreviousManifest(previous, `${fetched.asset} of ${fetched.tag}`);
    console.log(`${fetched.asset} of ${fetched.tag} is signed by StreamLoop's release key.`);
  }

  // tokenserver/ is no workspace member: its .cargo/config.toml (static CRT) applies only from its own folder.
  // RUSTFLAGS or CARGO_ENCODED_RUSTFLAGS in the environment override that file and drop +crt-static, so the build runs without them.
  console.log('streamloop-pot.exe...');
  const { RUSTFLAGS, CARGO_ENCODED_RUSTFLAGS, ...potEnv } = process.env;
  execSync('cargo build --release', { cwd: join(ROOT, 'tokenserver'), env: potEnv, stdio: 'inherit', windowsHide: true });
  const builtPot = join(ROOT, 'tokenserver', 'target', 'release', 'streamloop-pot.exe');

  // Each part is made at its install path under WORK\files, then copied to PARTS under its asset name.
  const files = join(WORK, 'files');
  const at = (path) => join(files, ...path.split('/'));
  for (const dir of ['supervisor', 'ffmpeg', 'yt-dlp/plugins']) mkdirSync(join(files, ...dir.split('/')), { recursive: true });
  cpSync(join(ROOT, 'spikes', 'buffer', 'media', 'slate.mp4'), at('supervisor/slate.mp4'));
  cpSync(builtPot, at('supervisor/streamloop-pot.exe'));
  const reuse = reusedTokenServer(previous, { version: potVersion, sha256: await sha256File(at('supervisor/streamloop-pot.exe')) });
  if (reuse) {
    console.log(`The token server is still ${potVersion}: ${reuse.asset} of ${reuse.tag} ships again in place of this build's.`);
    downloadReleaseAsset(reuse.tag, reuse.asset, at('supervisor/streamloop-pot.exe'));
    const got = { sha256: await sha256File(at('supervisor/streamloop-pot.exe')), size: statSync(at('supervisor/streamloop-pot.exe')).size };
    if (got.sha256 !== reuse.sha256 || got.size !== reuse.size) {
      throw new Error(`${reuse.asset} of ${reuse.tag} is not the file the previous manifest lists: SHA-256 ${got.sha256} and ${got.size} bytes, where it lists ${reuse.sha256} and ${reuse.size} bytes`);
    }
  }

  console.log('ffmpeg...');
  const ffmpegZip = join(WORK, 'ffmpeg.zip');
  await downloadPinned(PINNED.ffmpeg, ffmpegZip);
  execFileSync(TAR, ['-xf', ffmpegZip, '-C', WORK, PINNED.ffmpeg.exe], { stdio: 'inherit', windowsHide: true });
  cpSync(join(WORK, PINNED.ffmpeg.exe), at('ffmpeg/ffmpeg.exe'));

  // yt-dlp nightly tracks YouTube's challenge changes faster than stable (pinned to one nightly); deno solves
  // the n-param challenge; the plugin fetches PO tokens from the token server.
  console.log('yt-dlp, deno, plugin...');
  await downloadPinned(YTDLP, at('yt-dlp/yt-dlp.exe'));
  const denoZip = join(WORK, 'deno.zip');
  await downloadPinned(PINNED.deno, denoZip);
  execFileSync(TAR, ['-xf', denoZip, '-C', join(files, 'yt-dlp')], { stdio: 'inherit', windowsHide: true });
  await downloadPinned(PINNED.plugin, at('yt-dlp/plugins/bgutil-ytdlp-pot-provider.zip'));

  const partInputs = [];
  for (const [path, partVersion, update] of [
    ['ffmpeg/ffmpeg.exe', PINNED.ffmpeg.version, true],
    ['yt-dlp/deno.exe', PINNED.deno.version, true],
    ['yt-dlp/yt-dlp.exe', YTDLP.version, false],
    ['yt-dlp/plugins/bgutil-ytdlp-pot-provider.zip', PINNED.plugin.version, true],
    ['supervisor/streamloop-pot.exe', potVersion, true],
    ['supervisor/slate.mp4', null, true],
  ]) {
    const sha256 = await sha256File(at(path));
    const v = partVersion ?? sha256.slice(0, 8);
    cpSync(at(path), join(PARTS, partAssetName(path, v, sha256)));
    partInputs.push({ path, version: v, sha256, size: statSync(at(path)).size, update });
  }

  const exePath = join(DIST, exeFilename);
  const exe = { name: exeFilename, sha256: await sha256File(exePath), size: statSync(exePath).size };
  const { manifest, upload } = buildManifest({ version, exe, parts: partInputs, previous });
  const manifestBytes = Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`);
  writeFileSync(join(DIST, `streamloop-v${version}.json`), manifestBytes);
  writeFileSync(join(DIST, `streamloop-v${version}.json.sig`), signManifest(manifestBytes, privatePem));
  if (testKey) {
    writeFileSync(join(DIST, 'test-release-key.txt'), testKey.publicKeyB64);
    writeFileSync(join(DIST, 'TEST-SIGNED'), 'Signed with a throwaway key. Do not upload.\n');
  }
  writeFileSync(join(DIST, 'upload.txt'), `${uploadLines(version, upload).join('\r\n')}\r\n`);
  console.log(`Parts to upload: ${upload.length} of ${partInputs.length}`);

  if (outputs.bridge.length) await writeBridge(DIST, version, exeFilename, files);
  rmSync(WORK, { recursive: true, force: true });

  execFileSync(process.execPath, [join(ROOT, 'build', 'verify-release.mjs'), DIST, ...(testKey ? [] : ['--release'])], { stdio: 'inherit', windowsHide: true });

  console.log('\nRelease built:');
  for (const f of [...outputs.always, ...outputs.bridge, 'upload.txt']) console.log(`  ${join(DIST, f)}`);
}

const tarZip = (zipPath, dir, name) => execFileSync(TAR, ['-acf', zipPath, '-C', dir, name], { stdio: 'inherit', windowsHide: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/**
 * The bridge ZIP in `outDir`: the install layout under streamloop\ (the parts in `files` at their install paths and
 * `outDir`\`exeFilename` as streamloop.exe), with empty app\ and data\, and the two checksum files 3.2.x's updater
 * requires. `zip(zipPath, dir, name)` packs `dir`\`name`; the harness's tests hand in another zip and wait.
 */
export async function writeBridge(outDir, version, exeFilename, files, { zip = tarZip, wait = sleep } = {}) {
  const top = join(outDir, 'streamloop');
  const zipFilename = `streamloop-v${version}.zip`;
  const zipPath = join(outDir, zipFilename);
  rmSync(top, { recursive: true, force: true });
  rmSync(zipPath, { force: true });
  try {
    cpSync(files, top, { recursive: true });
    cpSync(join(outDir, exeFilename), join(top, 'streamloop.exe'));
    mkdirSync(join(top, 'app'));
    mkdirSync(join(top, 'data'));
    for (const p of BRIDGE_ZIP_LAYOUT) if (!existsSync(join(top, ...p.split('/')))) throw new Error(`the bridge ZIP lacks ${p}`);

    // antivirus may still hold freshly written files, so the ZIP is retried
    console.log('Creating ZIP...');
    for (let attempt = 1; attempt <= 3; attempt++) {
      try {
        await wait(attempt === 1 ? 5000 : 10000);
        zip(zipPath, outDir, 'streamloop');
        if (existsSync(zipPath)) break;
      } catch (err) {
        if (attempt === 3) throw err;
        console.warn(`  ZIP attempt ${attempt} failed, retrying...`);
        rmSync(zipPath, { force: true });
      }
    }
    writeFileSync(join(outDir, `streamloop-v${version}.sha256`), `${await sha256File(zipPath)}  ${zipFilename}\n`);
    writeFileSync(join(outDir, `${exeFilename}.sha256`), `${await sha256File(join(outDir, exeFilename))}  ${exeFilename}\n`);
  } finally {
    rmSync(top, { recursive: true, force: true });
  }
}

async function downloadFile(url, dest) {
  const res = await fetch(url);
  if (!res.ok) throw new Error(`Failed to download ${url}: ${res.status} ${res.statusText}`);
  await pipeline(res.body, createWriteStream(dest));
}

async function downloadPinned({ url, sha256 }, dest) {
  await downloadFile(url, dest);
  const actual = await sha256File(dest);
  if (actual !== sha256) {
    rmSync(dest, { force: true });
    throw new Error(`Checksum mismatch for ${url}\n  expected ${sha256}\n  actual   ${actual}`);
  }
}

async function sha256File(path) {
  const hash = createHash('sha256');
  await pipeline(createReadStream(path), hash);
  return hash.digest('hex');
}

if (process.argv[1] && resolve(process.argv[1]) === resolve(import.meta.filename)) {
  main().catch((err) => {
    console.error('Build failed:', err);
    process.exit(1);
  });
}
