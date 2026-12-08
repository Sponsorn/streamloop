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
