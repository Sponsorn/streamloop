import { mkdtempSync, writeFileSync, rmSync, readFileSync, mkdirSync } from 'node:fs';
import { createHash, createPublicKey, verify } from 'node:crypto';
import http from 'node:http';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { describe, expect, test } from 'vitest';
import {
  variantsAfter, grepTree, checksumOf, guardVerdict, discordMessages, makeTestKey, writeReleaseList, buildSlates, assetHost, installWithExe,
  killAll, quickStop, VARIANTS, ASSET_PORT, exeName,
} from './install-kit.mjs';
import { partAssetName } from '../../build/manifest.mjs';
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
    const ids = ['n1', 'partChange'];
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
    // Act
    writeReleaseList(join(serve, 'releases.json'), ids, makeTestKey(), { serve, base, builds, slates });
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
  const withHost = async (fn) => {
    const serve = mkdtempSync(join(tmpdir(), 'sl-kit-host-'));
    mkdirSync(join(serve, 'n1'));
    mkdirSync(join(serve, 'parts'));
    writeFileSync(join(serve, 'n1', 'file.txt'), 'exe bytes');
    writeFileSync(join(serve, 'parts', 'slate-abcd1234.mp4'), 'slate bytes');
    writeFileSync(join(serve, 'secret.txt'), 'outside');
    const server = assetHost(serve, []);
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    try { await fn(server.address().port); } finally { server.close(); rmSync(serve, { recursive: true, force: true }); }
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
    expect(v.partChange).toEqual({ version: '3.1.2', slate: true });
    expect(v.n1.slate).toBeUndefined();
  });

  test('counts a dev build from its release number', () => {
    // Act
    const v = variantsAfter('3.1.0-dev');

    // Assert
    expect(v.n1.version).toBe('3.1.1');
  });

  test('numbers the builds that a released 3.1.x lands as the next minor version', () => {
    // Act
    const v = variantsAfter('3.1.2');

    // Assert
    expect([v['next-minor'], v['next-minor-1']]).toEqual([{ version: '3.2.0' }, { version: '3.2.1' }]);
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

describe('guardVerdict', () => {
  test('reads 2.x\'s stream guard from the line it prints, after any warning', () => {
    // Arrange
    const streaming = '(node:1234) ExperimentalWarning: something\n{"streaming":true}\n';
    const not = '{"streaming":false}\r\n';

    // Act, assert
    expect(guardVerdict(streaming)).toBe(true);
    expect(guardVerdict(not)).toBe(false);
  });

  test('answers null when the guard printed no verdict', () => {
    // Act, assert
    for (const text of ['', 'Error: Cannot find module', '{"streaming":"yes"}', undefined]) expect(guardVerdict(text)).toBeNull();
  });
});
