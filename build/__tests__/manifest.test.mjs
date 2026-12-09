import { describe, expect, test } from 'vitest';
import { createPublicKey, verify } from 'node:crypto';
import {
  BRIDGE_VERSION,
  buildManifest,
  makeTestKeyPair,
  partAssetName,
  releaseOutputs,
  signManifest,
  uploadLines,
  publicKeyB64FromPem,
  sameKey,
  staleOutputs,
  reusedTokenServer,
  urlIsPlain,
  checkPreviousManifest,
  verifiedPreviousManifest,
  checkTokenServerVersion,
  tokenServerChanged,
  tokenServerVersion,
  withoutRustflags,
  RELEASE_DOWNLOAD_BASE,
} from '../manifest.mjs';
import { PART_PATHS } from '../release-layout.js';

const SHA = (c) => c.repeat(64);

function builtParts() {
  return [
    { path: 'ffmpeg/ffmpeg.exe', version: '8.0', sha256: SHA('a'), size: 100, update: true },
    { path: 'yt-dlp/deno.exe', version: '2.9.8', sha256: SHA('b'), size: 200, update: true },
    { path: 'yt-dlp/yt-dlp.exe', version: '2026.12.07.232651', sha256: SHA('c'), size: 300, update: false },
    { path: 'yt-dlp/plugins/bgutil-ytdlp-pot-provider.zip', version: '2.0.0', sha256: SHA('d'), size: 400, update: true },
    { path: 'supervisor/streamloop-pot.exe', version: '1.0.0', sha256: SHA('e'), size: 500, update: true },
    { path: 'supervisor/slate.mp4', version: SHA('f').slice(0, 8), sha256: SHA('f'), size: 600, update: true },
  ];
}
const exe = { name: 'streamloop-v3.3.0.exe', sha256: SHA('1'), size: 10 };

describe('buildManifest', () => {
  test('buildManifest lists every part with its path, version, url, sha256, size and update flag', () => {
    // Arrange
    const parts = builtParts();

    // Act
    const { manifest } = buildManifest({ version: '3.3.0', exe, parts, previous: null });

    // Assert
    expect(manifest.version).toBe('3.3.0');
    expect(manifest.exe).toEqual(exe);
    expect(manifest.parts.map((p) => p.path)).toEqual(PART_PATHS);
    const ffmpeg = manifest.parts.find((p) => p.path === 'ffmpeg/ffmpeg.exe');
    expect(ffmpeg).toEqual({
      path: 'ffmpeg/ffmpeg.exe',
      version: '8.0',
      url: 'https://github.com/Sponsorn/streamloop/releases/download/v3.3.0/ffmpeg-8.0.exe',
      sha256: SHA('a'),
      size: 100,
      update: true,
    });
    expect(manifest.parts.find((p) => p.path === 'supervisor/slate.mp4').url).toMatch(/\/slate-ffffffff\.mp4$/);
  });

  test('yt-dlp is install only', () => {
    // Arrange
    const parts = builtParts();

    // Act
    const { manifest } = buildManifest({ version: '3.3.0', exe, parts, previous: null });

    // Assert
    const flags = Object.fromEntries(manifest.parts.map((p) => [p.path, p.update]));
    expect(flags['yt-dlp/yt-dlp.exe']).toBe(false);
    expect(Object.entries(flags).filter(([, u]) => !u)).toHaveLength(1);
  });

  test('a part already hosted keeps its earlier release url and is not uploaded', () => {
    // Arrange
    const parts = builtParts();
    const first = buildManifest({ version: '3.3.0', exe, parts, previous: null }).manifest;
    const changed = parts.map((p) => (p.path === 'yt-dlp/deno.exe' ? { ...p, version: '2.9.9', sha256: SHA('9') } : p));

    // Act
    const next = buildManifest({ version: '3.3.1', exe: { ...exe, name: 'streamloop-v3.3.1.exe' }, parts: changed, previous: first });

    // Assert
    const ffmpeg = next.manifest.parts.find((p) => p.path === 'ffmpeg/ffmpeg.exe');
    expect(ffmpeg.url).toContain('/download/v3.3.0/ffmpeg-8.0.exe');
    expect(next.manifest.parts.find((p) => p.path === 'yt-dlp/deno.exe').url).toContain('/download/v3.3.1/deno-2.9.9.exe');
    expect(next.upload).toEqual(['deno-2.9.9.exe']);
  });

  test('with no previous manifest every part is uploaded', () => {
    // Act
    const { upload } = buildManifest({ version: '3.3.0', exe, parts: builtParts(), previous: null });

    // Assert
    expect(upload).toHaveLength(6);
    expect(upload).toContain(partAssetName('supervisor/streamloop-pot.exe', '1.0.0', SHA('e')));
  });
});

describe('releaseOutputs', () => {
  test('the bridge version also writes the ZIP and the exe checksum', () => {
    // Act
    const bridge = releaseOutputs(BRIDGE_VERSION);

    // Assert
    expect(BRIDGE_VERSION).toBe('3.3.0');
    expect(bridge.bridge).toEqual(['streamloop-v3.3.0.zip', 'streamloop-v3.3.0.sha256', 'streamloop-v3.3.0.exe.sha256']);
    expect(bridge.always).toEqual(['streamloop-v3.3.0.exe', 'streamloop-v3.3.0.json', 'streamloop-v3.3.0.json.sig']);
  });

  test('any other version writes neither', () => {
    // Act
    const other = releaseOutputs('3.3.1');

    // Assert
    expect(other.bridge).toEqual([]);
  });
});

describe('signManifest', () => {
  test('a throwaway key signs the exact bytes and its public key verifies them', () => {
    // Arrange
    const { privatePem, publicKeyB64 } = makeTestKeyPair();
    const bytes = Buffer.from('{"version":"3.3.0"}\n');

    // Act
    const sig = signManifest(bytes, privatePem);

    // Assert
    const raw = Buffer.from(publicKeyB64, 'base64');
    expect(raw).toHaveLength(32);
    const key = createPublicKey({ key: Buffer.concat([Buffer.from('302a300506032b6570032100', 'hex'), raw]), format: 'der', type: 'spki' });
    expect(verify(null, bytes, key, Buffer.from(sig, 'base64'))).toBe(true);
    expect(verify(null, Buffer.from('{"version":"3.3.1"}\n'), key, Buffer.from(sig, 'base64'))).toBe(false);
  });
});

describe('fix round 1', () => {
  test('a part url that is not a StreamLoop release asset is never carried over and the part counts as new', () => {
    // Arrange
    const first = buildManifest({ version: '3.3.0', exe, parts: builtParts(), previous: null }).manifest;
    const tampered = { ...first, parts: first.parts.map((p) => (p.path === 'ffmpeg/ffmpeg.exe' ? { ...p, url: 'https://evil.example/ffmpeg.exe' } : p)) };

    // Act
    const next = buildManifest({ version: '3.3.1', exe, parts: builtParts(), previous: tampered });

    // Assert
    expect(next.manifest.parts.find((p) => p.path === 'ffmpeg/ffmpeg.exe').url).toContain('/download/v3.3.1/ffmpeg-8.0.exe');
    expect(next.upload).toEqual(['ffmpeg-8.0.exe']);
  });

  test('the bridge version lists the ZIP and both checksum files for upload', () => {
    // Act
    const lines = uploadLines('3.3.0', ['ffmpeg-8.0.exe']);

    // Assert
    expect(lines).toEqual([
      'streamloop-v3.3.0.exe', 'streamloop-v3.3.0.json', 'streamloop-v3.3.0.json.sig',
      'streamloop-v3.3.0.zip', 'streamloop-v3.3.0.sha256', 'streamloop-v3.3.0.exe.sha256',
      'parts\\ffmpeg-8.0.exe',
    ]);
    expect(uploadLines('3.3.1', [])).toEqual(['streamloop-v3.3.1.exe', 'streamloop-v3.3.1.json', 'streamloop-v3.3.1.json.sig']);
  });

  test('a PEM public half equals its own key and differs from another', () => {
    // Arrange
    const a = makeTestKeyPair();
    const b = makeTestKeyPair();

    // Act + Assert
    expect(sameKey(publicKeyB64FromPem(a.privatePem), a.publicKeyB64)).toBe(true);
    expect(sameKey(publicKeyB64FromPem(a.privatePem), b.publicKeyB64)).toBe(false);
    expect(() => publicKeyB64FromPem('not a key')).toThrow();
  });
});

describe('staleOutputs', () => {
  test('a build clears every earlier release file, the bridge files and its own folders, and keeps what is not its own', () => {
    // Arrange
    const listing = [
      'streamloop-v3.2.2.exe', 'streamloop-v3.2.2.json', 'streamloop-v3.2.2.json.sig',
      'streamloop-v3.3.0.zip', 'streamloop-v3.3.0.sha256', 'streamloop-v3.3.0.exe.sha256',
      'streamloop-v3.3.0-rc.1.json', 'streamloop', 'parts', 'work', 'upload.txt', 'TEST-SIGNED', 'test-release-key.txt',
      'logs', 'pot-ts',
    ];

    // Act
    const stale = staleOutputs(listing);

    // Assert
    expect(stale).toEqual(listing.filter((n) => n !== 'logs' && n !== 'pot-ts'));
  });
});

describe('reusedTokenServer', () => {
  const POT = 'supervisor/streamloop-pot.exe';
  const previous = () => buildManifest({ version: '3.3.0', exe, parts: builtParts(), previous: null }).manifest;

  test('a token server rebuilt at the same version with other bytes takes the earlier release asset', () => {
    // Act
    const reuse = reusedTokenServer(previous(), { version: '1.0.0', sha256: SHA('7') });

    // Assert
    expect(reuse).toEqual({
      tag: 'v3.3.0',
      asset: 'streamloop-pot-1.0.0.exe',
      url: `${RELEASE_DOWNLOAD_BASE}/v3.3.0/streamloop-pot-1.0.0.exe`,
      sha256: SHA('e'),
      size: 500,
    });
  });

  test('a token server whose version moved ships the fresh build', () => {
    // Act
    const reuse = reusedTokenServer(previous(), { version: '1.0.1', sha256: SHA('7') });

    // Assert
    expect(reuse).toBeNull();
  });

  test('a token server with the bytes the earlier release lists needs nothing fetched', () => {
    // Act
    const reuse = reusedTokenServer(previous(), { version: '1.0.0', sha256: SHA('e') });

    // Assert
    expect(reuse).toBeNull();
  });

  test('with no earlier manifest, or one without the token server, the fresh build ships', () => {
    // Arrange
    const withoutPot = { ...previous(), parts: previous().parts.filter((p) => p.path !== POT) };

    // Act + Assert
    expect(reusedTokenServer(null, { version: '1.0.0', sha256: SHA('7') })).toBeNull();
    expect(reusedTokenServer(withoutPot, { version: '1.0.0', sha256: SHA('7') })).toBeNull();
  });

  test('an earlier token server url that is not a StreamLoop release asset is not reused', () => {
    // Arrange
    const other = previous();
    other.parts.find((p) => p.path === POT).url = 'https://github.com/someone/else/releases/download/v1/streamloop-pot-1.0.0.exe';

    // Act + Assert
    expect(reusedTokenServer(other, { version: '1.0.0', sha256: SHA('7') })).toBeNull();
  });

  test('a manifest built with the reused bytes keeps the earlier url and uploads no token server', () => {
    // Arrange
    const first = previous();
    const reuse = reusedTokenServer(first, { version: '1.0.0', sha256: SHA('7') });
    const parts = builtParts().map((p) => (p.path === POT ? { ...p, sha256: reuse.sha256, size: reuse.size } : p));

    // Act
    const next = buildManifest({ version: '3.3.1', exe, parts, previous: first });

    // Assert
    expect(next.manifest.parts.find((p) => p.path === POT).url).toBe(reuse.url);
    expect(next.upload).not.toContain('streamloop-pot-1.0.0.exe');
  });
});

describe('urlIsPlain', () => {
  test('a release asset on GitHub over https is plain', () => {
    expect(urlIsPlain(`${RELEASE_DOWNLOAD_BASE}/v3.3.0/ffmpeg-8.0.exe`)).toBe(true);
    expect(urlIsPlain('https://objects.githubusercontent.com/a/b')).toBe(true);
    expect(urlIsPlain('https://GitHub.com:443/a')).toBe(true);
  });

  test('every url an install refuses is not plain', () => {
    // Arrange
    const refused = [
      'http://github.com/a',
      'https://example.com/a',
      'https://github.com.evil.example/a',
      'https://github.com@evil.example/a',
      'https://evil.example\\@github.com/a',
      'https://api.github.com/a',
      'github.com/a',
      'https://github.com:8443/a',
      'https://github.com/a/b\\..\\c',
      'https://github.com/a/../b',
      'https://github.com/a/./b',
      'https://github.com/a/%2e%2E/b',
      'https://github.com/a/b c',
      'https://[::1]/a',
    ];

    // Act + Assert
    for (const url of refused) expect(urlIsPlain(url), url).toBe(false);
  });

  test('dots after the path do not count', () => {
    expect(urlIsPlain('https://github.com/a/b.exe?x=../y')).toBe(true);
  });
});

describe('checkPreviousManifest', () => {
  const manifest = () => buildManifest({ version: '3.3.0', exe, parts: builtParts(), previous: null }).manifest;

  test('a manifest whose part urls are all plain passes', () => {
    // Act + Assert
    expect(() => checkPreviousManifest(manifest(), 'streamloop-v3.3.0.json of v3.3.0')).not.toThrow();
  });

  test('a part url an install refuses stops the build and names the url and the release', () => {
    // Arrange
    const previous = manifest();
    const bad = `${RELEASE_DOWNLOAD_BASE}/v3.3.0/../v3.2.2/ffmpeg-8.0.exe`;
    previous.parts[0].url = bad;

    // Act
    const check = () => checkPreviousManifest(previous, 'streamloop-v3.3.0.json of v3.3.0');

    // Assert
    expect(check).toThrow(bad);
    expect(check).toThrow('streamloop-v3.3.0.json of v3.3.0');
  });

  test('a part with no url stops the build', () => {
    // Arrange
    const previous = manifest();
    delete previous.parts[2].url;

    // Act + Assert
    expect(() => checkPreviousManifest(previous, 'streamloop-v3.3.0.json of v3.3.0')).toThrow(previous.parts[2].path);
  });
});

describe('verifiedPreviousManifest', () => {
  const FOUND = { asset: 'streamloop-v3.3.0.json', tag: 'v3.3.0' };
  const signed = () => {
    const key = makeTestKeyPair();
    const manifest = buildManifest({ version: '3.3.0', exe, parts: builtParts(), previous: null }).manifest;
    const bytes = Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`);
    return { key, manifest, bytes, signature: signManifest(bytes, key.privatePem) };
  };

  test('a manifest signed by the release key is read', () => {
    // Arrange
    const { key, manifest, bytes, signature } = signed();

    // Act
    const read = verifiedPreviousManifest({ ...FOUND, bytes, signature: `${signature}\n`, publicKeyB64: key.publicKeyB64 });

    // Assert
    expect(read).toEqual(manifest);
  });

  test('a manifest signed by another key stops the build and names the release', () => {
    // Arrange
    const { bytes, signature } = signed();
    const other = makeTestKeyPair();

    // Act
    const read = () => verifiedPreviousManifest({ ...FOUND, bytes, signature, publicKeyB64: other.publicKeyB64 });

    // Assert
    expect(read).toThrow('streamloop-v3.3.0.json of v3.3.0');
    expect(read).toThrow("is not signed by StreamLoop's release key");
  });

  test('a manifest whose bytes changed after it was signed stops the build', () => {
    // Arrange
    const { key, manifest, signature } = signed();
    const changed = { ...manifest, parts: manifest.parts.map((p) => (p.path === 'supervisor/streamloop-pot.exe' ? { ...p, sha256: SHA('0') } : p)) };
    const bytes = Buffer.from(`${JSON.stringify(changed, null, 2)}\n`);

    // Act
    const read = () => verifiedPreviousManifest({ ...FOUND, bytes, signature, publicKeyB64: key.publicKeyB64 });

    // Assert
    expect(read).toThrow("is not signed by StreamLoop's release key");
  });

  test('a manifest with no signature beside it stops the build and names the missing file', () => {
    // Arrange
    const { key, bytes } = signed();

    // Act
    const read = () => verifiedPreviousManifest({ ...FOUND, bytes, signature: null, publicKeyB64: key.publicKeyB64 });

    // Assert
    expect(read).toThrow("is not signed by StreamLoop's release key");
    expect(read).toThrow('streamloop-v3.3.0.json.sig');
  });
});

describe('checkTokenServerVersion', () => {
  test('a token server changed since the previous release at the same version stops the build and asks for a bump', () => {
    // Act
    const check = () => checkTokenServerVersion({ tag: 'v3.3.0', changed: true, previousVersion: '1.0.0', version: '1.0.0' });

    // Assert
    expect(check).toThrow('v3.3.0');
    expect(check).toThrow("Bump the token server's version");
  });

  test('a token server changed with its version moved builds', () => {
    // Act + Assert
    expect(() => checkTokenServerVersion({ tag: 'v3.3.0', changed: true, previousVersion: '1.0.0', version: '1.0.1' })).not.toThrow();
  });

  test('a token server unchanged since the previous release builds at the same version', () => {
    // Act + Assert
    expect(() => checkTokenServerVersion({ tag: 'v3.3.0', changed: false, previousVersion: '1.0.0', version: '1.0.0' })).not.toThrow();
  });

  test('a token server with no version line at the previous release builds', () => {
    // Act + Assert
    expect(() => checkTokenServerVersion({ tag: 'v3.0.5', changed: true, previousVersion: null, version: '1.0.0' })).not.toThrow();
  });
});

/** A git that answers `diff` with `diffStatus` (0 for no change) and `ls-files` with `untracked`, recording each call. */
function fakeGit({ diffStatus = 0, untracked = '' } = {}) {
  const calls = [];
  const git = (args) => {
    calls.push(args);
    if (args[0] === 'diff' && diffStatus !== 0) throw Object.assign(new Error(`git exited ${diffStatus}`), { status: diffStatus });
    return args[0] === 'ls-files' ? untracked : '';
  };
  return { git, calls };
}

describe('tokenServerChanged', () => {
  test('compares the tag with the working tree, so a change to the token server counts whether it is committed or not', () => {
    // Arrange
    const { git, calls } = fakeGit({ diffStatus: 1 });

    // Act
    const changed = tokenServerChanged(git, 'v3.2.2');

    // Assert
    expect(changed).toBe(true);
    expect(calls[0]).toEqual(['diff', '--quiet', 'v3.2.2', '--', 'tokenserver', 'vendor/tiny_http']);
  });

  test('a new file git does not track yet counts as a change', () => {
    // Arrange
    const { git, calls } = fakeGit({ untracked: 'tokenserver/src/new.rs\n' });

    // Act
    const changed = tokenServerChanged(git, 'v3.2.2');

    // Assert
    expect(changed).toBe(true);
    expect(calls).toContainEqual(['ls-files', '--others', '--exclude-standard', '--', 'tokenserver', 'vendor/tiny_http']);
  });

  test('no difference from the tag and no new file is no change', () => {
    // Arrange
    const { git } = fakeGit();

    // Act
    const changed = tokenServerChanged(git, 'v3.2.2');

    // Assert
    expect(changed).toBe(false);
  });

  test('a git that fails some other way stops the build', () => {
    // Arrange
    const { git } = fakeGit({ diffStatus: 128 });

    // Act
    const check = () => tokenServerChanged(git, 'v3.2.2');

    // Assert
    expect(check).toThrow('git exited 128');
  });
});

describe('tokenServerVersion', () => {
  test("reads the package's version line and nothing else", () => {
    // Arrange
    const toml = '[package]\nname = "streamloop-pot"\nversion = "1.0.0"\n\n[dependencies.tiny_http]\nversion = "0.12.0"\n';

    // Act + Assert
    expect(tokenServerVersion(toml)).toBe('1.0.0');
    expect(tokenServerVersion('[package]\nname = "streamloop-pot"\n')).toBeNull();
  });
});

describe('withoutRustflags', () => {
  test('drops RUSTFLAGS and CARGO_ENCODED_RUSTFLAGS whatever their case and keeps every other variable', () => {
    // Arrange
    const env = { RUSTFLAGS: '-C a', RustFlags: '-C b', cargo_encoded_rustflags: '-C c', Path: 'C:/bin', STREAMLOOP_BUILD_VERSION: '3.3.1', CARGO_HOME: 'C:/cargo' };

    // Act
    const cleaned = withoutRustflags(env);

    // Assert
    expect(cleaned).toEqual({ Path: 'C:/bin', STREAMLOOP_BUILD_VERSION: '3.3.1', CARGO_HOME: 'C:/cargo' });
    expect(env.RustFlags).toBe('-C b');
  });
});
