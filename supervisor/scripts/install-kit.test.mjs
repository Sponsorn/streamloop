import { mkdtempSync, writeFileSync, rmSync, readFileSync, mkdirSync, existsSync } from 'node:fs';
import { createHash, createPublicKey, verify } from 'node:crypto';
import http from 'node:http';
import net from 'node:net';
import { join, dirname } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { describe, expect, test } from 'vitest';
import {
  variantsAfter, grepTree, checksumOf, discordMessages, makeTestKey, writeReleaseList, buildSlates, assetHost, installWithExe,
  killAll, quickStop, VARIANTS, ASSET_PORT, exeName, prepareBase, defaultPartsDirs, buildVariants, instanceNames, parseBreakaway,
  gapStats, packets, resetReader, packetsAround, layOutParts, bridgeAssets, configDiff, entryOfInstall, bridgeRole, wizard, cmdLauncher, uninstallLauncherLines, mayRemoveDefaultFolder, exesUnder,
  KEY, INGEST, pinnedDeno, Stop,
} from './install-kit.mjs';
import { PINNED } from '../../build/prepare-release.js';
import { PLAYLIST } from './lib.mjs';
import { partAssetName, BRIDGE_VERSION } from '../../build/manifest.mjs';
import { PART_PATHS } from '../../build/release-layout.js';

const sha = (bytes) => createHash('sha256').update(bytes).digest('hex');
const SPKI_ED25519 = Buffer.from('302a300506032b6570032100', 'hex');
const verifies = (publicB64, bytes, sigB64) => verify(null, bytes, createPublicKey({ key: Buffer.concat([SPKI_ED25519, Buffer.from(publicB64, 'base64')]), format: 'der', type: 'spki' }), Buffer.from(sigB64, 'base64'));

/** A serve folder, a base build whose parts have fixed hashes, and what buildVariants would have answered. */
function fixture(ids) {
  const serve = mkdtempSync(join(tmpdir(), 'sl-kit-serve-'));
  const base = {
    version: JSON.parse(readFileSync(new URL('../../package.json', import.meta.url), 'utf8')).version,
    exe: { sha256: sha('base exe'), size: 8 },
    parts: PART_PATHS.map((path, i) => ({ path, version: `1.${i}.0`, sha256: sha(`part ${path}`), size: 100 + i, update: true })),
  };
  const builds = Object.fromEntries(ids.map((id) => [id, { sha256: sha(`exe ${id}`), bytes: 50 }]));
  return { serve, base, builds };
}
const slateOf = (m) => m.parts.find((p) => p.path === 'supervisor/slate.mp4');
const manifestOf = (serve, id) => {
  const v = VARIANTS[id].version;
  const bytes = readFileSync(join(serve, id, `streamloop-v${v}.json`));
  return { bytes, manifest: JSON.parse(bytes), sig: readFileSync(join(serve, id, `streamloop-v${v}.json.sig`), 'utf8') };
};
const fakeMux = (writes = []) => async (args) => {
  writes.push(args);
  writeFileSync(args.at(-1), `remuxed ${args[args.indexOf('-metadata') + 1]}`);
  return 0;
};
const slatesFor = (ids, serve) => buildSlates({
  source: join(serve, 'src.mp4'), serve, runner: fakeMux(),
  versions: [...new Set(ids.filter((id) => VARIANTS[id].slate).map((id) => VARIANTS[id].version))],
});

describe('writeReleaseList', () => {
  test('writeReleaseList signs each manifest with the test key, over the exact bytes of the file', async () => {
    // Arrange
    const ids = ['partChange', 'n2'];
    const { serve, base, builds } = fixture(ids);
    const key = makeTestKey();
    const slates = await slatesFor(ids, serve);
    // Act
    writeReleaseList(join(serve, 'releases.json'), ids, key, { serve, base, builds, slates });
    // Assert
    for (const id of ids) {
      const { bytes, sig } = manifestOf(serve, id);
      expect(verifies(key.publicB64, bytes, sig)).toBe(true);
      expect(verifies(makeTestKey().publicB64, bytes, sig)).toBe(false);
    }
  });

  test('lists each release with exactly its exe, manifest and signature, and the base build beside them', () => {
    // Arrange
    const { serve, base, builds } = fixture(['n1']);
    // Act
    writeReleaseList(join(serve, 'releases.json'), ['n1'], makeTestKey(), { serve, base, builds, slates: {} });
    const list = JSON.parse(readFileSync(join(serve, 'releases.json'), 'utf8'));
    // Assert
    const v = VARIANTS.n1.version;
    expect(list.map((r) => r.tag_name)).toEqual([`v${v}`, `v${base.version}`]);
    expect(list[0].assets.map((a) => a.name)).toEqual([exeName(v), `streamloop-v${v}.json`, `streamloop-v${v}.json.sig`]);
    expect(list[1].assets.map((a) => a.name)).toEqual([exeName(base.version), `streamloop-v${base.version}.json`, `streamloop-v${base.version}.json.sig`]);
    expect(list[0].assets[0].browser_download_url).toBe(`http://127.0.0.1:${ASSET_PORT}/n1/${exeName(v)}`);
    expect(list[1].assets[1].browser_download_url).toBe(`http://127.0.0.1:${ASSET_PORT}/base/streamloop-v${base.version}.json`);
    const { manifest } = manifestOf(serve, 'n1');
    expect(manifest.exe).toEqual({ name: exeName(v), sha256: builds.n1.sha256, size: 50 });
    for (const p of manifest.parts) expect(p.url).toBe(`http://127.0.0.1:${ASSET_PORT}/parts/${partAssetName(p.path, p.version, p.sha256)}`);
  });

  test('a part change gives the N+1 a slate whose sha256 differs, shared by the broken builds, with the plain N+1 on the base slate', async () => {
    // Arrange
    const ids = ['n1', 'partChange', 'n1-control-fails', 'n2'];
    const { serve, base, builds } = fixture(ids);
    const slates = await slatesFor(ids, serve);
    // Act: one list per build, since three of them are the same N+1 tag
    for (const id of ids) writeReleaseList(join(serve, `releases-${id}.json`), [id], makeTestKey(), { serve, base, builds, slates });
    const slate = Object.fromEntries(ids.map((id) => [id, slateOf(manifestOf(serve, id).manifest)]));
    // Assert
    const text = `remuxed comment=${VARIANTS.partChange.version}`;
    expect(slate.n1.sha256).toBe(slateOf(base).sha256);
    expect(slate.partChange.sha256).not.toBe(slateOf(base).sha256);
    expect(slate.partChange.sha256).toBe(sha(text));
    expect(slate.partChange.size).toBe(text.length);
    expect(slate['n1-control-fails']).toEqual(slate.partChange);
    expect(slate.n2.sha256).not.toBe(slate.partChange.sha256);
  });

  test('refuses an id that has no build, naming it', () => {
    // Arrange
    const { serve, base, builds } = fixture(['n2']);

    // Act, assert
    expect(() => writeReleaseList(join(serve, 'releases.json'), ['n1'], makeTestKey(), { serve, base, builds, slates: {} })).toThrow(/n1 has no build/);
    expect(() => writeReleaseList(join(serve, 'releases.json'), ['nope'], makeTestKey(), { serve, base, builds, slates: {} })).toThrow(/nope is not a test build/);
  });

  test('refuses two builds of the same version, which would list one tag twice', async () => {
    // Arrange
    const ids = ['n1', 'partChange'];
    const { serve, base, builds } = fixture(ids);
    const slates = await slatesFor(ids, serve);

    // Act, assert
    expect(() => writeReleaseList(join(serve, 'releases.json'), ids, makeTestKey(), { serve, base, builds, slates }))
      .toThrow(new RegExp(`n1 and partChange are both v${VARIANTS.n1.version}`));
  });

  test('signs a build named in signers with that key and every other manifest with the list\'s key', async () => {
    // Arrange
    const ids = ['partChange'];
    const { serve, base, builds } = fixture(ids);
    const slates = await slatesFor(ids, serve);
    const key = makeTestKey();
    const other = makeTestKey();

    // Act
    writeReleaseList(join(serve, 'releases.json'), ids, key, { serve, base, builds, slates, signers: { partChange: other } });

    // Assert
    const n1 = manifestOf(serve, 'partChange');
    expect(verifies(other.publicB64, n1.bytes, n1.sig)).toBe(true);
    expect(verifies(key.publicB64, n1.bytes, n1.sig)).toBe(false);
    const baseBytes = readFileSync(join(serve, 'base', `streamloop-v${base.version}.json`));
    const baseSig = readFileSync(join(serve, 'base', `streamloop-v${base.version}.json.sig`), 'utf8');
    expect(verifies(key.publicB64, baseBytes, baseSig)).toBe(true);
  });

  test('lists the ZIP and both checksums beside a bridge\'s exe, and none beside the release after it', async () => {
    // Arrange
    const ids = ['next-minor', 'next-minor-1'];
    const fx = fixture(ids);
    const { serve, builds } = fx;
    const base = { ...fx.base, version: '3.2.2' };
    const slates = await slatesFor(ids, serve);
    const v = VARIANTS['next-minor'].version;
    mkdirSync(join(serve, 'next-minor'), { recursive: true });
    for (const f of bridgeAssets(v)) writeFileSync(join(serve, 'next-minor', f), f);

    // Act
    writeReleaseList(join(serve, 'releases.json'), ids, makeTestKey(), { serve, base, builds, slates, bridges: ['next-minor'] });
    const list = JSON.parse(readFileSync(join(serve, 'releases.json'), 'utf8'));

    // Assert
    const v1 = VARIANTS['next-minor-1'].version;
    expect(list[0].assets.map((a) => a.name)).toEqual([exeName(v), `streamloop-v${v}.json`, `streamloop-v${v}.json.sig`,
      `streamloop-v${v}.zip`, `streamloop-v${v}.sha256`, `${exeName(v)}.sha256`]);
    expect(list[0].assets[3].browser_download_url).toBe(`http://127.0.0.1:${ASSET_PORT}/next-minor/streamloop-v${v}.zip`);
    expect(list[1].assets.map((a) => a.name)).toEqual([exeName(v1), `streamloop-v${v1}.json`, `streamloop-v${v1}.json.sig`]);
    expect(slateOf(manifestOf(serve, 'next-minor-1').manifest).sha256).not.toBe(slateOf(base).sha256);
    expect(slateOf(manifestOf(serve, 'next-minor').manifest).sha256).toBe(slateOf(base).sha256);
  });

  test('lists the ZIP and both checksums beside the base when the base is the bridge', () => {
    // Arrange
    const ids = ['next-minor-1'];
    const fx = fixture([]);
    const { serve } = fx;
    const base = { ...fx.base, version: BRIDGE_VERSION };
    const builds = { 'next-minor-1': { sha256: sha('exe next-minor-1'), bytes: 50 } };
    const slates = { [VARIANTS['next-minor-1'].version]: { asset: 'slate-x.mp4', sha256: sha('slate'), size: 5 } };
    mkdirSync(join(serve, 'base'), { recursive: true });
    for (const f of bridgeAssets(BRIDGE_VERSION)) writeFileSync(join(serve, 'base', f), f);

    // Act
    writeReleaseList(join(serve, 'releases.json'), ids, makeTestKey(), { serve, base, builds, slates, bridges: ['base'] });
    const list = JSON.parse(readFileSync(join(serve, 'releases.json'), 'utf8'));

    // Assert
    const v = BRIDGE_VERSION;
    expect(list.map((r) => r.tag_name)).toEqual([`v${VARIANTS['next-minor-1'].version}`, `v${v}`]);
    expect(list[1].assets.map((a) => a.name)).toEqual([exeName(v), `streamloop-v${v}.json`, `streamloop-v${v}.json.sig`,
      `streamloop-v${v}.zip`, `streamloop-v${v}.sha256`, `${exeName(v)}.sha256`]);
    expect(list[1].assets[3].browser_download_url).toBe(`http://127.0.0.1:${ASSET_PORT}/base/streamloop-v${v}.zip`);
    expect(list[0].assets).toHaveLength(3);
  });

  test('refuses a build of the base\'s version, which would list its tag twice', () => {
    // Arrange
    const fx = fixture(['n1']);
    const base = { ...fx.base, version: VARIANTS.n1.version };

    // Act, assert
    expect(() => writeReleaseList(join(fx.serve, 'releases.json'), ['n1'], makeTestKey(), { serve: fx.serve, base, builds: fx.builds, slates: {} }))
      .toThrow(`n1 and the base are both v${VARIANTS.n1.version}`);
  });

  test('refuses a bridge whose ZIP was not made, naming what it lacks', () => {
    // Arrange
    const { serve, base, builds } = fixture(['next-minor']);
    const v = VARIANTS['next-minor'].version;
    mkdirSync(join(serve, 'next-minor'), { recursive: true });
    writeFileSync(join(serve, 'next-minor', `${exeName(v)}.sha256`), 'x');

    // Act, assert
    expect(() => writeReleaseList(join(serve, 'releases.json'), ['next-minor'], makeTestKey(), { serve, base, builds, bridges: ['next-minor'] }))
      .toThrow(`the bridge next-minor lacks streamloop-v${v}.zip, streamloop-v${v}.sha256`);
  });
});

describe('writeReleaseList with pinned parts', () => {
  const DENO = 'yt-dlp/deno.exe';
  const pinnedPart = () => ({ path: DENO, version: '2.9.9', sha256: sha('new deno'), size: 777, asset: 'deno-2.9.9.exe', update: true });
  const denoOf = (m) => m.parts.find((p) => p.path === DENO);

  test('lists the pinned part in the flagged builds and the base\'s part in the others', async () => {
    // Arrange
    const ids = ['n1', 'n2', 'n3'];
    const { serve, base, builds } = fixture(ids);
    const slates = await slatesFor(ids, serve);
    // Act
    writeReleaseList(join(serve, 'releases.json'), ids, makeTestKey(), { serve, base, builds, slates, pinned: [pinnedPart()] });
    // Assert
    const baseDeno = base.parts.find((p) => p.path === DENO);
    for (const id of ['n2', 'n3']) {
      const deno = denoOf(manifestOf(serve, id).manifest);
      expect([deno.version, deno.sha256, deno.size]).toEqual(['2.9.9', sha('new deno'), 777]);
      expect(deno.url).toBe(`http://127.0.0.1:${ASSET_PORT}/parts/deno-2.9.9.exe`);
    }
    const n1 = manifestOf(serve, 'n1').manifest;
    expect([denoOf(n1).version, denoOf(n1).sha256, denoOf(n1).size]).toEqual([baseDeno.version, baseDeno.sha256, baseDeno.size]);
    const flagged = manifestOf(serve, 'n2').manifest;
    for (const p of flagged.parts.filter((x) => x.path !== DENO && x.path !== 'supervisor/slate.mp4')) {
      const b = base.parts.find((x) => x.path === p.path);
      expect([p.version, p.sha256, p.size]).toEqual([b.version, b.sha256, b.size]);
    }
  });

  test('writes the same bytes with an empty pinned list as without the option', async () => {
    // Arrange
    const ids = ['n2', 'n1'];
    const { serve, base, builds } = fixture(ids);
    const slates = await slatesFor(ids, serve);
    const key = makeTestKey();
    const opts = { serve, base, builds, slates };
    // Act
    writeReleaseList(join(serve, 'a.json'), ids, key, opts);
    const without = ids.map((id) => manifestOf(serve, id).bytes);
    writeReleaseList(join(serve, 'b.json'), ids, key, { ...opts, pinned: [] });
    // Assert
    expect(ids.map((id) => manifestOf(serve, id).bytes)).toEqual(without);
    expect(readFileSync(join(serve, 'b.json'))).toEqual(readFileSync(join(serve, 'a.json')));
  });
});

describe('pinnedDeno', () => {
  const PIN = { version: '2.9.9', url: 'https://example.invalid/deno.zip', sha256: sha('the zip') };
  const baseWith = (version) => ({ parts: [{ path: 'yt-dlp/deno.exe', version, sha256: sha('x'), size: 1, update: true }] });

  test('answers null and downloads nothing when the base already lists the pinned version', async () => {
    // Arrange
    const serve = mkdtempSync(join(tmpdir(), 'sl-kit-pin-'));
    let downloads = 0;
    // Act
    const got = await pinnedDeno({ serve, base: baseWith('2.9.9'), pinned: PIN, download: async () => { downloads += 1; } });
    // Assert
    expect(got).toBeNull();
    expect(downloads).toBe(0);
  });

  test('refuses a zip whose SHA-256 differs and names both hashes', async () => {
    // Arrange
    const serve = mkdtempSync(join(tmpdir(), 'sl-kit-pin-'));
    const download = async (url, dest) => writeFileSync(dest, 'another zip');
    // Act
    const err = await pinnedDeno({ serve, base: baseWith('2.9.8'), pinned: PIN, download, unzip: async () => {} }).catch((e) => e);
    // Assert
    expect(err).toBeInstanceOf(Stop);
    expect(err.message).toContain(PIN.url);
    expect(err.message).toContain(PIN.sha256);
    expect(err.message).toContain(sha('another zip'));
  });

  test('puts the unzipped deno.exe in the parts folder and answers its own SHA-256 and size', async () => {
    // Arrange
    const serve = mkdtempSync(join(tmpdir(), 'sl-kit-pin-'));
    const download = async (url, dest) => writeFileSync(dest, 'the zip');
    const unzip = async (zip, dir) => { mkdirSync(dir, { recursive: true }); writeFileSync(join(dir, 'deno.exe'), 'deno bytes'); };
    // Act
    const got = await pinnedDeno({ serve, base: baseWith('2.9.8'), pinned: PIN, download, unzip });
    // Assert
    expect(got).toEqual({ path: 'yt-dlp/deno.exe', version: '2.9.9', sha256: sha('deno bytes'), size: 10, asset: 'deno-2.9.9.exe', update: true });
    expect(readFileSync(join(serve, 'parts', 'deno-2.9.9.exe'), 'utf8')).toBe('deno bytes');
  });
});

describe('layOutParts', () => {
  test('puts each part at its install path, taken from the first folder that holds its asset', () => {
    // Arrange
    const dir = mkdtempSync(join(tmpdir(), 'sl-kit-lay-'));
    const [own, dist] = [join(dir, 'own'), join(dir, 'dist')];
    mkdirSync(own);
    mkdirSync(dist);
    const parts = PART_PATHS.map((path, i) => ({ path, version: `1.${i}.0`, sha256: sha(`part ${path}`) }));
    for (const p of parts) writeFileSync(join(dist, partAssetName(p.path, p.version, p.sha256)), `dist ${p.path}`);
    const slate = parts.find((p) => p.path === 'supervisor/slate.mp4');
    writeFileSync(join(own, partAssetName(slate.path, slate.version, slate.sha256)), 'own slate');

    // Act
    const dest = layOutParts({ parts, partsDirs: [own, dist], dest: join(dir, 'files') });

    // Assert
    for (const p of parts) expect(readFileSync(join(dest, ...p.path.split('/')), 'utf8')).toBe(p === slate ? 'own slate' : `dist ${p.path}`);
    rmSync(dir, { recursive: true, force: true });
  });

  test('stops on a part that no folder holds', () => {
    // Arrange
    const dir = mkdtempSync(join(tmpdir(), 'sl-kit-lay-'));
    const parts = [{ path: 'ffmpeg/ffmpeg.exe', version: '8.0', sha256: sha('x') }];

    // Act, assert
    expect(() => layOutParts({ parts, partsDirs: [dir], dest: join(dir, 'files') })).toThrow(/no file for the part ffmpeg\/ffmpeg\.exe \(ffmpeg-8\.0\.exe\)/);
    rmSync(dir, { recursive: true, force: true });
  });
});

describe('prepareBase', () => {
  test('takes dist\'s exe and manifest as the base, with the parts\' folder where assetHost serves them from', () => {
    // Arrange
    const { version } = JSON.parse(readFileSync(new URL('../../package.json', import.meta.url), 'utf8'));
    const dist = mkdtempSync(join(tmpdir(), 'sl-kit-dist-'));
    const serve = mkdtempSync(join(tmpdir(), 'sl-kit-serve-'));
    writeFileSync(join(dist, exeName(version)), 'dist exe');
    const manifest = {
      version,
      exe: { name: exeName(version), sha256: sha('dist exe'), size: 8 },
      parts: [{ path: 'ffmpeg/ffmpeg.exe', version: '8.0', url: 'https://github.com/x/ffmpeg-8.0.exe', sha256: sha('ff'), size: 2, update: true }],
    };
    writeFileSync(join(dist, `streamloop-v${version}.json`), JSON.stringify(manifest));

    // Act
    const base = prepareBase({ dist, serve });

    // Assert
    expect(readFileSync(join(serve, 'base', exeName(version)), 'utf8')).toBe('dist exe');
    expect(base).toEqual({
      version,
      exe: { sha256: sha('dist exe'), size: 8 },
      parts: [{ path: 'ffmpeg/ffmpeg.exe', version: '8.0', sha256: sha('ff'), size: 2, update: true }],
      partsDir: join(dist, 'parts'),
    });
    rmSync(dist, { recursive: true, force: true });
    rmSync(serve, { recursive: true, force: true });
  });
});

describe('buildVariants', () => {
  /** cargo and the built exes, answered: cargo writes an exe naming its version, and each exe answers as a plain build. */
  const fakeBuild = (calls) => async (cmd, args, opts) => {
    calls.push({ cmd, args });
    if (cmd === 'cargo') {
      const dir = args[args.indexOf('--target-dir') + 1];
      mkdirSync(join(opts.cwd, dir, 'release'), { recursive: true });
      writeFileSync(join(opts.cwd, dir, 'release', 'streamloop.exe'), `exe ${opts.env.STREAMLOOP_BUILD_VERSION}`);
      return { status: 0, stdout: '', stderr: '' };
    }
    const version = readFileSync(cmd, 'utf8').slice(4);
    const answer = { '--version': { status: 0, stdout: version }, supervisor: { status: 3, stdout: '' }, control: { status: 64, stdout: '' } }[args[0]];
    return { ...answer, stderr: '' };
  };

  test('builds the N+1 once for n1 and partChange, which differ only in what their manifests list', async () => {
    // Arrange
    const repo = mkdtempSync(join(tmpdir(), 'sl-kit-repo-'));
    const serve = mkdtempSync(join(tmpdir(), 'sl-kit-serve-'));
    const calls = [];

    // Act
    const built = await buildVariants({ repo, serve, ids: ['partChange', 'n1', 'n2'], runner: fakeBuild(calls) });

    // Assert
    const cargo = calls.filter((c) => c.cmd === 'cargo').map((c) => c.args[c.args.indexOf('--target-dir') + 1]);
    expect(cargo).toEqual([join('target', 'install-session', 'n1'), join('target', 'install-session', 'n2')]);
    expect(built.partChange.sha256).toBe(built.n1.sha256);
    expect(existsSync(join(serve, 'partChange', exeName(VARIANTS.partChange.version)))).toBe(true);
    expect(existsSync(join(serve, 'n1', exeName(VARIANTS.n1.version)))).toBe(true);
    rmSync(repo, { recursive: true, force: true });
    rmSync(serve, { recursive: true, force: true });
  });
});

describe('instanceNames', () => {
  test('hashes the root\'s full path lowercased into the install\'s named objects, as the exe does', () => {
    // Arrange
    const root = 'C:\\Users\\Åsa\\AppData\\Local\\Temp\\sl3 install Ö';
    const h = createHash('sha256').update(Buffer.from(root.toLowerCase(), 'utf8')).digest('hex').slice(0, 16);

    // Act
    const names = instanceNames(root);
    const other = instanceNames(root.toUpperCase());

    // Assert
    expect(names).toEqual({ app: `Local\\StreamLoop-app-${h}`, show: `Local\\StreamLoop-show-${h}`, keeper: `Local\\StreamLoop-keeper-${h}`, quit: `Local\\StreamLoop-quit-${h}` });
    expect(other).toEqual(names);
  });
});

describe('parseBreakaway', () => {
  test('reads the Windows error of each hop, 0 for a start that broke away', () => {
    // Arrange
    const outer = 'first=0 second=5';
    const none = 'first=0 second=0';

    // Act
    const nested = parseBreakaway(outer);
    const free = parseBreakaway(none);
    const garbled = parseBreakaway('Add-Type failed');

    // Assert
    expect(nested).toEqual({ first: 0, second: 5, secondHopBreaksAway: false });
    expect(free).toEqual({ first: 0, second: 0, secondHopBreaksAway: true });
    expect(garbled).toEqual({ first: null, second: null, secondHopBreaksAway: null });
  });
});

describe('gapStats', () => {
  test('says where the longest gap began and how far the stream after it moved across it', () => {
    // Arrange: video (0) and audio (1) packets 100 ms apart, then 2 s with none, then video again 1 frame on
    resetReader();
    const t0 = Date.now() - 60_000;
    packets.push(
      { ms: t0, s: 0, dts: 10.0, seg: 0 }, { ms: t0 + 100, s: 1, dts: 10.05, seg: 0 },
      { ms: t0 + 200, s: 0, dts: 10.033, seg: 0 }, { ms: t0 + 2200, s: 0, dts: 10.066, seg: 0 },
      { ms: t0 + 2300, s: 1, dts: 10.1, seg: 0 },
    );

    // Act
    const late = gapStats(t0, t0 + 2300);
    const edge = gapStats(t0 - 1500, t0 + 300);

    // Assert
    expect(late).toEqual({ packets: 5, readerReconnects: 0, maxWallGapMs: 2000, maxGapAt: new Date(t0 + 200).toISOString(), maxGapDtsS: 0.033 });
    expect(edge).toMatchObject({ maxWallGapMs: 1500, maxGapAt: new Date(t0 - 1500).toISOString(), maxGapDtsS: null });
    resetReader();
  });
});

describe('packetsAround', () => {
  test('keeps the packets and reconnects from 3 s before the longest gap to 3 s after it, with their arrival times', () => {
    // Arrange: a packet every 500 ms, then 2 s with none, then a reconnect and packets again
    const t0 = Date.parse('2026-12-09T04:00:00.000Z');
    const list = [];
    for (let ms = 0; ms <= 10_000; ms += 500) list.push({ ms: t0 + ms, s: 0, dts: ms / 1000, seg: 0 });
    for (let ms = 12_000; ms <= 20_000; ms += 500) list.push({ ms: t0 + ms, s: 0, dts: ms / 1000, seg: 1 });
    const g = { maxGapAt: new Date(t0 + 10_000).toISOString(), maxWallGapMs: 2000, maxGapDtsS: 2 };

    // Act
    const around = packetsAround(g, { list, reconnectList: [t0, t0 + 11_000] });

    // Assert
    expect(around.from).toBe('2026-12-09T04:00:07.000Z');
    expect(around.to).toBe('2026-12-09T04:00:15.000Z');
    expect(around.gap).toEqual({ at: g.maxGapAt, ms: 2000, dtsS: 2 });
    expect(around.reconnects).toEqual(['2026-12-09T04:00:11.000Z']);
    expect(around.packets.map((p) => p.at)).toEqual([
      ...[7, 7.5, 8, 8.5, 9, 9.5, 10].map((s) => new Date(t0 + s * 1000).toISOString()),
      ...[12, 12.5, 13, 13.5, 14, 14.5, 15].map((s) => new Date(t0 + s * 1000).toISOString()),
    ]);
    expect(around.packets[0]).toEqual({ at: '2026-12-09T04:00:07.000Z', s: 0, dts: 7, seg: 0 });
  });
});

describe('entryOfInstall', () => {
  const exe = 'C:\\Temp\\sl3 install Ö\\streamloop.exe';
  const root = 'C:\\Temp\\sl3 install Ö';
  /** The entry as regValues reads what registration.rs writes: every value a string. */
  const written = () => ({
    DisplayName: 'StreamLoop', Publisher: 'StreamLoop', DisplayVersion: '3.3.0', DisplayIcon: exe, InstallLocation: root,
    UninstallString: `"${exe}" uninstall`, QuietUninstallString: `"${exe}" uninstall --quiet`, NoModify: '1', NoRepair: '1', EstimatedSize: '299082',
  });

  test('takes the entry the control process writes for the install', () => {
    // Act
    const ok = entryOfInstall(written(), { exe, root, version: '3.3.0' });

    // Assert
    expect(ok).toBe(true);
  });

  test('refuses an entry with any one value missing or wrong', () => {
    // Arrange
    const wrong = { DisplayName: 'Other', Publisher: 'Other', DisplayVersion: '3.2.2', DisplayIcon: 'C:\\other.exe', InstallLocation: 'C:\\other',
      UninstallString: `"${exe}" remove`, QuietUninstallString: `"${exe}" uninstall`, NoModify: '0', NoRepair: '0', EstimatedSize: '0' };

    // Act
    const results = Object.keys(written()).flatMap((k) => {
      const missing = written();
      delete missing[k];
      return [[`${k} missing`, entryOfInstall(missing, { exe, root, version: '3.3.0' })], [`${k} wrong`, entryOfInstall({ ...written(), [k]: wrong[k] }, { exe, root, version: '3.3.0' })]];
    });

    // Assert
    expect(results.filter(([, ok]) => ok).map(([name]) => name)).toEqual([]);
    expect(entryOfInstall(null, { exe, root, version: '3.3.0' })).toBe(false);
  });
});

describe('configDiff', () => {
  test('names the keys a config lost, gained or changed, the supervisor object key by key, and no value', () => {
    // Arrange
    const before = { port: 7654, autoOpenAdmin: false, playlists: [{ id: 'PL1' }], supervisor: { encoder: 'h264_nvenc', streamKeyProtected: 'blob' } };
    const after = { port: 7654, autoStartStream: true, playlists: [{ id: 'PL2' }], supervisor: { encoder: 'h264_nvenc', streamKeyProtected: 'other' } };

    // Act
    const d = configDiff(before, after);

    // Assert
    expect(d).toEqual({ dropped: ['autoOpenAdmin'], added: ['autoStartStream'], changed: ['playlists', 'supervisor.streamKeyProtected'] });
    expect(JSON.stringify(d)).not.toContain('blob');
  });

  test('finds nothing between a config and the same settings written in another order', () => {
    // Arrange
    const a = { port: 7654, supervisor: { encoder: 'h264_nvenc', overlay: true } };
    const b = { supervisor: { overlay: true, encoder: 'h264_nvenc' }, port: 7654 };

    // Act
    const d = configDiff(a, b);

    // Assert
    expect(d).toEqual({ dropped: [], added: [], changed: [] });
  });
});

describe('buildSlates', () => {
  test('re-muxes the slate without re-encoding and with its version as the comment, one file per version', async () => {
    // Arrange
    const { serve } = fixture([]);
    const writes = [];
    const source = join(serve, 'slate.mp4');
    // Act
    const got = await buildSlates({ source, serve, versions: ['3.3.1', '3.3.2'], runner: fakeMux(writes) });
    // Assert
    expect(writes).toHaveLength(2);
    expect(writes[0].slice(0, -1)).toEqual(['-y', '-i', source, '-c', 'copy', '-metadata', 'comment=3.3.1']);
    expect(got['3.3.1'].sha256).not.toBe(got['3.3.2'].sha256);
    expect(readFileSync(join(serve, 'parts', got['3.3.1'].asset), 'utf8')).toBe('remuxed comment=3.3.1');
    expect(got['3.3.1'].asset).toBe(partAssetName('supervisor/slate.mp4', '', got['3.3.1'].sha256));
  });

  test('stops when the re-mux fails', async () => {
    // Arrange
    const { serve } = fixture([]);
    // Act, assert
    await expect(buildSlates({ source: 'x.mp4', serve, versions: ['3.3.1'], runner: async () => 1 })).rejects.toThrow(/re-mux/);
  });
});

describe('assetHost', () => {
  const get = (port, path) => new Promise((resolve) => {
    http.get({ host: '127.0.0.1', port, path }, (res) => {
      let body = '';
      res.on('data', (c) => { body += c; });
      res.on('end', () => resolve({ status: res.statusCode, body }));
    });
  });
  /** The body as far as it came, and whether it came whole: a connection that breaks off ends it early. */
  const getRaw = (port, path) => new Promise((resolve) => {
    http.get({ host: '127.0.0.1', port, path }, (res) => {
      let body = '';
      res.on('data', (c) => { body += c; });
      res.on('end', () => resolve({ body, complete: res.complete }));
      res.on('error', () => resolve({ body, complete: false }));
      res.on('aborted', () => resolve({ body, complete: false }));
    }).on('error', () => resolve({ body: '', complete: false }));
  });
  const connects = (port) => new Promise((resolve) => {
    const s = net.connect(port, '127.0.0.1');
    s.on('connect', () => { s.destroy(); resolve(true); });
    s.on('error', () => resolve(false));
  });
  const withHost = async (fn, log = []) => {
    const serve = mkdtempSync(join(tmpdir(), 'sl-kit-host-'));
    mkdirSync(join(serve, 'n1'));
    mkdirSync(join(serve, 'parts'));
    writeFileSync(join(serve, 'n1', 'file.txt'), 'exe bytes');
    writeFileSync(join(serve, 'parts', 'slate-abcd1234.mp4'), 'slate bytes');
    writeFileSync(join(serve, 'secret.txt'), 'outside');
    const server = assetHost(serve, log, { partsDirs: [join(serve, 'parts')] });
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    const { port } = server.address();
    try { await fn(port, server); } finally { server.clearFaults(); server.close(); server.closeAllConnections(); rmSync(serve, { recursive: true, force: true }); }
  };

  test('serves a part from /parts/ beside a build\'s files', async () => {
    await withHost(async (port) => {
      // Act
      const part = await get(port, '/parts/slate-abcd1234.mp4');
      const exe = await get(port, '/n1/file.txt');
      // Assert
      expect(part).toEqual({ status: 200, body: 'slate bytes' });
      expect(exe).toEqual({ status: 200, body: 'exe bytes' });
    });
  });

  test('refuses a path with .., an unknown build and a part that is not there', async () => {
    await withHost(async (port) => {
      // Act
      const answers = await Promise.all(['/parts/%2e%2e', '/parts/..%2fsecret.txt', '/nope/file.txt', '/parts/none.mp4', '/n1/%2e%2e'].map((p) => get(port, p)));
      // Assert
      expect(answers.map((a) => a.status)).toEqual([404, 404, 404, 404, 404]);
    });
  });

  test('looks for a part in the run\'s own parts and in dist\'s, where the base build\'s parts are', () => {
    // Arrange
    const serve = join(tmpdir(), 'sl-kit-any');
    const repo = dirname(dirname(dirname(fileURLToPath(import.meta.url))));

    // Act
    const dirs = defaultPartsDirs(serve);

    // Assert
    expect(dirs).toEqual([join(serve, 'parts'), join(repo, 'dist', 'parts')]);
  });

  test('holds a part\'s answer until the hold is let go, and logs the request as held meanwhile', async () => {
    const log = [];
    await withHost(async (port, server) => {
      // Arrange
      const release = server.hold('slate-abcd1234.mp4');
      let answered = null;
      const pending = get(port, '/parts/slate-abcd1234.mp4').then((r) => { answered = r; });
      await new Promise((r) => setTimeout(r, 300));
      const whileHeld = { answered, held: log.filter((x) => x.status === 'held').map((x) => x.path) };

      // Act
      release();
      await pending;

      // Assert
      expect(whileHeld).toEqual({ answered: null, held: ['/parts/slate-abcd1234.mp4'] });
      expect(answered).toEqual({ status: 200, body: 'slate bytes' });
    }, log);
  });

  test('sends a tampered part with one byte changed and its length kept', async () => {
    await withHost(async (port, server) => {
      // Arrange
      server.tamper('slate-abcd1234.mp4');

      // Act
      const got = await get(port, '/parts/slate-abcd1234.mp4');

      // Assert
      expect(got.status).toBe(200);
      expect(got.body).toHaveLength('slate bytes'.length);
      expect(got.body).not.toBe('slate bytes');
      expect(got.body.slice(1)).toBe('slate bytes'.slice(1));
    });
  });

  test('cuts the network once that many part bytes went out: the answer breaks off and nothing listens after', async () => {
    await withHost(async (port, server) => {
      // Arrange
      server.cutAfter(4);

      // Act
      const cut = await getRaw(port, '/parts/slate-abcd1234.mp4');
      await new Promise((r) => setTimeout(r, 200));
      const after = await connects(port);

      // Assert
      expect(cut.complete).toBe(false);
      expect(cut.body).toBe('slat');
      expect(after).toBe(false);
      expect(server.wasCut()).toBe(true);
    });
  });
});

describe('installWithExe', () => {
  test('runs the exe\'s install into the folder with the given environment added to the process\'s', async () => {
    // Arrange
    const calls = [];
    const runner = async (cmd, args, opts) => { calls.push({ cmd, args, opts }); return { status: 0, stdout: 'done', stderr: '' }; };
    // Act
    const r = await installWithExe('C:\\x\\streamloop.exe', 'C:\\target dir', { STREAMLOOP_TEST_RELEASES: 'f.json' }, { runner });
    // Assert
    expect(r).toMatchObject({ status: 0, stdout: 'done' });
    expect(calls[0].cmd).toBe('C:\\x\\streamloop.exe');
    expect(calls[0].args).toEqual(['install', '--dir', 'C:\\target dir']);
    expect(calls[0].opts.cwd).toBe(tmpdir());
    expect(calls[0].opts.timeout).toBe(600_000);
    expect(calls[0].opts.env.STREAMLOOP_TEST_RELEASES).toBe('f.json');
    expect(calls[0].opts.env.PATH).toBe(process.env.PATH);
  });

  test('installs without the autostart entry when asked to', async () => {
    // Arrange
    const calls = [];
    const runner = async (cmd, args) => { calls.push(args); return { status: 0, stdout: '', stderr: '' }; };

    // Act
    await installWithExe('C:\\x\\streamloop.exe', 'C:\\dir', {}, { runner, autostart: false });

    // Assert
    expect(calls[0]).toEqual(['install', '--dir', 'C:\\dir', '--no-autostart']);
  });
});

const proc = (pid, name, mode, path = 'C:\\inst\\streamloop.exe') => ({ ProcessId: pid, Name: name, mode, ExecutablePath: path, CommandLine: `"${path}" ${mode ?? ''}` });

describe('killAll', () => {
  test('killAll stops the app, then the keeper, then the control process', async () => {
    // Arrange
    const killed = [];
    const procs = [
      proc(1, 'ffmpeg.exe'), proc(2, 'streamloop.exe', 'supervisor'), proc(3, 'streamloop.exe', 'control'),
      proc(4, 'cmd.exe'), proc(5, 'streamloop.exe', 'keeper'), proc(6, 'streamloop.exe', 'ui'),
    ];
    // Act
    await killAll(procs, { kill: async (pid) => { killed.push(pid); } });
    // Assert
    expect(killed.slice(0, 4)).toEqual([6, 5, 4, 3]);
    expect(killed.indexOf(2)).toBeLessThan(killed.indexOf(1));
  });
});

describe('quickStop', () => {
  test('ends the keepers running from the install folders and no other, though no START.bat was started', async () => {
    // Arrange
    const killed = [];
    const listed = [proc(10, 'streamloop.exe', 'keeper'), proc(11, 'streamloop.exe', 'keeper', 'C:\\other\\streamloop.exe'), proc(12, 'streamloop.exe', 'control')];
    // Act
    const r = await quickStop([], ['C:\\inst'], { list: async () => listed, kill: async (pid) => { killed.push(pid); }, findListener: async () => null });
    // Assert
    expect(killed).toEqual([10]);
    expect(r.shutdown).toBe(false);
  });

  test('ends only a keeper whose exe is the install folder\'s own streamloop.exe, or its .old after an update', async () => {
    // Arrange: a keeper left on streamloop.exe.old, and two other programs whose command line names the install
    const killed = [];
    const listed = [
      proc(20, 'streamloop.exe.old', undefined, 'C:\\inst\\streamloop.exe.old'),
      { ProcessId: 21, Name: 'cmd.exe', ExecutablePath: 'C:\\Windows\\System32\\cmd.exe', CommandLine: 'cmd /c "C:\\inst\\streamloop.exe" keeper' },
      proc(22, 'streamloop.exe', 'keeper', 'C:\\inst\\tools\\streamloop.exe'),
    ];
    listed[0].CommandLine = '"C:\\inst\\streamloop.exe" keeper --root C:\\inst';
    // Act
    await quickStop([], ['C:\\inst'], { list: async () => listed, kill: async (pid) => { killed.push(pid); }, findListener: async () => null });
    // Assert
    expect(killed).toEqual([20]);
  });
});

describe('discordMessages', () => {
  test('splits a batch into its messages without their level emoji', () => {
    // Act
    const got = discordMessages('\u{1F6A8} Stream stopped unexpectedly\n\nℹ️ Supervisor answering again');

    // Assert
    expect(got).toEqual({ heldBack: false, messages: ['Stream stopped unexpectedly', 'Supervisor answering again'] });
  });

  test('reads each alert of a held-back summary without its emoji and time, leaving out the count of the rest', () => {
    // Arrange
    const summary = 'StreamLoop could not reach Discord from <t:1792929600:T> to <t:1792929630:T>, so it held back these alerts:\n'
      + '\u{1F6A8} <t:1792929600:T> Stream stopped unexpectedly\nℹ️ <t:1792929630:T> Supervisor answering again\n'
      + '…and 2 more. See the timeline in StreamLoop.';

    // Act
    const got = discordMessages(summary);

    // Assert
    expect(got).toEqual({ heldBack: true, messages: ['Stream stopped unexpectedly', 'Supervisor answering again'] });
  });
});

describe('grepTree', () => {
  test('skips a file that goes between the listing and the read, as a finished download part does', () => {
    // Arrange
    const dir = mkdtempSync(join(tmpdir(), 'sl-grep-'));
    writeFileSync(join(dir, 'config.json'), 'live_TESTKEY');
    writeFileSync(join(dir, 'video.mp4.ytdl'), 'part');
    const read = (p) => {
      if (p.endsWith('.ytdl')) throw Object.assign(new Error(`ENOENT: no such file or directory, open '${p}'`), { code: 'ENOENT' });
      return readFileSync(p);
    };

    // Act
    const g = grepTree(dir, 'live_TESTKEY', { read });
    rmSync(dir, { recursive: true, force: true });

    // Assert
    expect(g).toEqual({ files: 1, hits: ['config.json'] });
  });
});

describe('variantsAfter', () => {
  test('numbers the test builds above the release under test', () => {
    // Arrange
    const release = '3.1.1';

    // Act
    const v = variantsAfter(release);

    // Assert
    expect([v.n1, v.n2, v.n3, v.n4].map((b) => b.version)).toEqual(['3.1.2', '3.1.3', '3.1.4', '3.1.5']);
    expect(v['n1-supervisor-fails']).toEqual({ version: '3.1.2', feature: 'test-supervisor-fails', slate: true });
    expect(v['n1-control-fails']).toEqual({ version: '3.1.2', feature: 'test-control-fails', slate: true });
    expect(v.partChange).toEqual({ version: '3.1.2', slate: true, pinned: true });
    expect(v.n1.slate).toBeUndefined();
  });

  test('flags exactly partChange, n2, n3 and n4 as listing the pinned parts', () => {
    // Act
    const v = variantsAfter('3.3.0');

    // Assert
    expect(Object.keys(v).filter((id) => v[id].pinned === true).sort()).toEqual(['n2', 'n3', 'n4', 'partChange']);
    expect(Object.values(v).filter((b) => b.pinned !== undefined && b.pinned !== true)).toEqual([]);
  });

  test('counts a dev build from its release number', () => {
    // Act
    const v = variantsAfter('3.1.0-dev');

    // Assert
    expect(v.n1.version).toBe('3.1.1');
  });

  test('numbers the bridge a released 3.2.x lands as the next minor version, and the part change after it with a slate of its own', () => {
    // Act
    const v = variantsAfter('3.2.2');

    // Assert
    expect([v['next-minor'], v['next-minor-1']]).toEqual([{ version: '3.3.0' }, { version: '3.3.1', slate: true }]);
  });

  test('keeps the bridge at BRIDGE_VERSION and the part change at its patch + 1 whatever the release under test', () => {
    // Act
    const builds = ['3.2.2', BRIDGE_VERSION, '3.3.1', '3.4.0', '4.0.0'].map((release) => variantsAfter(release));

    // Assert
    const [major, minor, patch] = BRIDGE_VERSION.split('.').map(Number);
    for (const v of builds) {
      expect(v['next-minor']).toEqual({ version: BRIDGE_VERSION });
      expect(v['next-minor-1']).toEqual({ version: `${major}.${minor}.${patch + 1}`, slate: true });
    }
  });
});

describe('bridgeRole', () => {
  test('tells a release before the bridge, the bridge itself and one past it', () => {
    // Arrange
    const [major, minor] = BRIDGE_VERSION.split('.').map(Number);
    const cases = { '3.2.2': 'before', [`${BRIDGE_VERSION}-dev`]: 'before', [BRIDGE_VERSION]: 'is', [`${major}.${minor}.1`]: 'past', [`${major}.${minor + 7}.0`]: 'past', [`${major + 1}.0.0`]: 'past' };

    // Act
    const roles = Object.fromEntries(Object.keys(cases).map((version) => [version, bridgeRole(version)]));

    // Assert
    expect(roles).toEqual(cases);
  });
});

describe('checksumOf', () => {
  test('takes the hash from a release\'s .sha256, as the build writes it', () => {
    // Arrange
    const text = 'F8D0511E8049BB272B0055CDF243D5C21B3DD94CD8EEF77D8984FEDBF2395F0C  streamloop-v3.1.2.zip\r\n';

    // Act
    const hash = checksumOf(text);

    // Assert
    expect(hash).toBe('f8d0511e8049bb272b0055cdf243d5c21b3dd94cd8eef77d8984fedbf2395f0c');
  });

  test('answers null for a page that holds no hash', () => {
    // Act, assert
    for (const text of ['Not Found', '', 'f8d0511e  streamloop-v3.1.2.zip', undefined]) expect(checksumOf(text)).toBeNull();
  });
});

describe('wizard', () => {
  const answering = (answers, calls) => async (method, path, body) => {
    calls.push({ method, path, body });
    return answers[`${method} ${path}`] ?? { status: 200, json: null };
  };

  test('makes the first-run setup\'s calls in its order and saves only what the system check changed', async () => {
    // Arrange
    const calls = [];
    const call = answering({
      'GET /config': { status: 200, json: { supervisor: { encoder: 'h264_nvenc', cacheBudgetMb: 300 } } },
      'POST /setup-check/run': { status: 200, json: { encoder: { works: true, chosen: 'h264_nvenc' }, cache: { recommendedMb: 4096 }, dependencies: [{ name: 'ffmpeg', ok: true }] } },
    }, calls);
    const record = {};

    // Act
    await wizard(record, { webhook: 'http://127.0.0.1:8790/webhook/x', call });

    // Assert
    expect(calls).toEqual([
      { method: 'GET', path: '/config', body: undefined },
      { method: 'POST', path: '/setup-check/run', body: undefined },
      { method: 'POST', path: '/config', body: { supervisor: { cacheBudgetMb: 4096 } } },
      { method: 'POST', path: '/stream-key', body: { key: KEY, ingestUrl: INGEST } },
      { method: 'POST', path: '/config', body: { playlists: [{ id: PLAYLIST }], discord: { webhookUrl: 'http://127.0.0.1:8790/webhook/x' }, supervisor: { ingestUrl: INGEST } } },
    ]);
    expect(record).toEqual({
      setupCheck: { status: 200, encoder: { works: true, chosen: 'h264_nvenc' }, cacheMb: 4096, failedDeps: [] },
      setupSave: { patch: { cacheBudgetMb: 4096 }, status: 200 },
      keyStatus: 200,
      saveStatus: 200,
    });
  });

  test('saves extra settings with Finish but never lets them move the ingest off local MediaMTX', async () => {
    // Arrange
    const calls = [];
    const call = answering({}, calls);

    // Act
    await wizard({}, { webhook: 'http://127.0.0.1:8790/webhook/x', extra: { autoUpdateYtdlp: false, supervisor: { ingestUrl: 'rtmp://live.twitch.tv/app' } }, call });

    // Assert
    expect(calls.at(-1)).toEqual({
      method: 'POST',
      path: '/config',
      body: { autoUpdateYtdlp: false, playlists: [{ id: PLAYLIST }], discord: { webhookUrl: 'http://127.0.0.1:8790/webhook/x' }, supervisor: { ingestUrl: INGEST } },
    });
  });
});

describe('cmdLauncher', () => {
  test('sets each variable in a UTF-8 .cmd with CRLF line ends, clears the two start words, then runs its lines', () => {
    // Arrange
    const vars = { STREAMLOOP_TEST_RELEASES: 'C:\\Temp\\sl3 ui Ö\\releases.json', STREAMLOOP_TEST_RELEASE_KEY: 'ab+/cd==' };

    // Act
    const text = cmdLauncher(vars, ['start "" "%~dp0streamloop-v3.2.2.exe"']);

    // Assert
    expect(text.split('\r\n')).toEqual([
      '@echo off',
      'setlocal',
      'chcp 65001 >nul',
      'set "STREAMLOOP_START="',
      'set "STREAMLOOP_KEEPER="',
      'set "STREAMLOOP_TEST_RELEASES=C:\\Temp\\sl3 ui Ö\\releases.json"',
      'set "STREAMLOOP_TEST_RELEASE_KEY=ab+/cd=="',
      'start "" "%~dp0streamloop-v3.2.2.exe"',
      '',
    ]);
    expect(text.replaceAll('\r\n', '')).not.toMatch(/[\r\n]/);
    expect(text.charCodeAt(0)).not.toBe(0xfeff);
  });

  test('doubles a percent sign in a value, which a .cmd would otherwise read as a variable', () => {
    // Act
    const text = cmdLauncher({ STREAMLOOP_TEST_START_MENU_DIR: 'C:\\100%\\menu' }, []);

    // Assert
    expect(text).toContain('set "STREAMLOOP_TEST_START_MENU_DIR=C:\\100%%\\menu"\r\n');
  });

  test('refuses a value with a quote or a line break, and a name that is not one, which would break the set line', () => {
    // Act, assert
    for (const vars of [{ A: 'x"y' }, { A: 'x\ny' }, { A: 'x\ry' }, { 'A=B': 'x' }, { 'A B': 'x' }]) {
      expect(() => cmdLauncher(vars, [])).toThrow(/cannot be set in a \.cmd/);
    }
  });
});

describe('uninstallLauncherLines', () => {
  const script = (lines) => Buffer.from(lines[0].match(/-EncodedCommand (\S+)$/)[1], 'base64').toString('utf16le');

  test('reads the UninstallString in PowerShell, so no folder name reaches cmd to be parsed', () => {
    // Act
    const lines = uninstallLauncherLines('Software\\sl3-test\\Uninstall\\StreamLoop');

    // Assert
    expect(lines.join('\n')).not.toMatch(/UNINSTALL%|start ""/);
    expect(script(lines)).toContain("'HKCU:\\Software\\sl3-test\\Uninstall\\StreamLoop'");
    expect(script(lines)).toContain('Start-Process @a');
  });

  test('keeps a quote in the key name from ending the PowerShell string', () => {
    // Act
    const text = script(uninstallLauncherLines("Software\\it's"));

    // Assert
    expect(text).toContain("'HKCU:\\Software\\it''s'");
  });
});

describe('mayRemoveDefaultFolder', () => {
  const folder = 'C:\\Users\\a\\AppData\\Local\\Programs\\StreamLoop';

  test('removes it when the test entry points there, whatever the case or a trailing backslash', () => {
    expect(mayRemoveDefaultFolder({ folder, sandboxLocation: `${folder.toUpperCase()}\\`, realLocation: null, hasInstall: true })).toBe(true);
  });

  test('removes it when no install is there', () => {
    expect(mayRemoveDefaultFolder({ folder, sandboxLocation: null, realLocation: null, hasInstall: false })).toBe(true);
  });

  test('keeps it when the user\'s own entry points there, even if the test entry does too', () => {
    expect(mayRemoveDefaultFolder({ folder, sandboxLocation: folder, realLocation: `${folder}\\`, hasInstall: true })).toBe(false);
  });

  test('removes it when the test entry named it earlier and is gone now, with the settings an uninstall kept still there', () => {
    expect(mayRemoveDefaultFolder({ folder, sandboxLocation: null, realLocation: null, hasInstall: true, seenDuringSession: true })).toBe(true);
  });

  test('keeps it when the test entry named it earlier but the user\'s own entry names it now', () => {
    expect(mayRemoveDefaultFolder({ folder, sandboxLocation: null, realLocation: folder, hasInstall: true, seenDuringSession: true })).toBe(false);
  });

  test('keeps an install that neither entry names', () => {
    expect(mayRemoveDefaultFolder({ folder, sandboxLocation: 'C:\\elsewhere', realLocation: 'C:\\other', hasInstall: true })).toBe(false);
  });
});

describe('exesUnder', () => {
  test('matches only an exe inside the folder, not a command line that names it or a folder that shares its start', () => {
    // Arrange
    const procs = [
      { ProcessId: 1, ExecutablePath: 'C:\\Users\\anton\\sl\\streamloop.exe', CommandLine: '' },
      { ProcessId: 2, ExecutablePath: 'C:\\Users\\anton\\other\\streamloop.exe', CommandLine: 'C:\\Users\\anton\\sl' },
      { ProcessId: 3, ExecutablePath: 'C:\\Users\\anton\\sl2\\streamloop.exe', CommandLine: '' },
    ];

    // Act
    const found = exesUnder(procs, 'C:\\Users\\anton\\SL\\');

    // Assert
    expect(found.map((p) => p.ProcessId)).toEqual([1]);
  });
});
