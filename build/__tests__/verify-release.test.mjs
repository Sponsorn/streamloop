import { afterEach, describe, expect, test } from 'vitest';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { checkOwnCRuntime, checkPartFiles, checkUploads, pickManifest } from '../verify-release.mjs';
import { buildManifest, partAssetName, uploadLines } from '../manifest.mjs';
import { PART_PATHS } from '../release-layout.js';
import { fakePe } from './fake-pe.mjs';

const sha = (bytes) => createHash('sha256').update(bytes).digest('hex');
const made = [];
afterEach(() => {
  for (const dir of made.splice(0)) rmSync(dir, { recursive: true, force: true });
});

/** A dist as the build leaves it for `version`: the exe, manifest and signature, every part under parts\ by its
 *  asset name and upload.txt. `previous`, when given, is the earlier manifest whose hosted parts this one keeps. */
function dist(version = '3.3.1', { previous = null } = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'sl-verify-'));
  made.push(dir);
  mkdirSync(join(dir, 'parts'));
  const parts = PART_PATHS.map((path) => {
    const bytes = `part ${path}`;
    return { path, version: '1.0', sha256: sha(bytes), size: Buffer.byteLength(bytes), update: path !== 'yt-dlp/yt-dlp.exe', bytes };
  });
  const exe = { name: `streamloop-v${version}.exe`, sha256: sha('exe'), size: 3 };
  const { manifest, upload } = buildManifest({ version, exe, parts, previous });
  for (const p of parts) writeFileSync(join(dir, 'parts', partAssetName(p.path, p.version, p.sha256)), p.bytes);
  for (const f of [`streamloop-v${version}.exe`, `streamloop-v${version}.json`, `streamloop-v${version}.json.sig`]) writeFileSync(join(dir, f), 'x');
  writeFileSync(join(dir, 'upload.txt'), `${uploadLines(version, upload).join('\r\n')}\r\n`);
  return { dir, manifest, upload };
}

describe('pickManifest', () => {
  test('takes the manifest of the version package.json names', () => {
    // Arrange
    const { dir } = dist('3.3.1');

    // Act
    const name = pickManifest(dir, '3.3.1');

    // Assert
    expect(name).toBe('streamloop-v3.3.1.json');
  });

  test('refuses a dist that also holds the manifest of an earlier build, naming both', () => {
    // Arrange
    const { dir } = dist('3.3.1');
    writeFileSync(join(dir, 'streamloop-v3.2.2.json'), '{}');

    // Act
    const pick = () => pickManifest(dir, '3.3.1');

    // Assert
    expect(pick).toThrow('more than one manifest');
    expect(pick).toThrow('streamloop-v3.2.2.json');
    expect(pick).toThrow('streamloop-v3.3.1.json');
  });

  test('refuses a dist whose only manifest is of another version', () => {
    // Arrange
    const { dir } = dist('3.2.2');

    // Act
    const pick = () => pickManifest(dir, '3.3.1');

    // Assert
    expect(pick).toThrow('no streamloop-v3.3.1.json');
    expect(pick).toThrow('streamloop-v3.2.2.json');
  });

  test('refuses a dist with no manifest at all', () => {
    // Arrange
    const dir = mkdtempSync(join(tmpdir(), 'sl-verify-'));
    made.push(dir);

    // Act + Assert
    expect(() => pickManifest(dir, '3.3.1')).toThrow('no streamloop-v3.3.1.json');
  });

  test('an rc manifest beside the release it precedes counts as a second manifest', () => {
    // Arrange
    const { dir } = dist('3.3.0');
    writeFileSync(join(dir, 'streamloop-v3.3.0-rc.1.json'), '{}');

    // Act + Assert
    expect(() => pickManifest(dir, '3.3.0')).toThrow('more than one manifest');
  });
});

describe('checkUploads', () => {
  test('passes an upload.txt that lists exactly what this release uploads', () => {
    // Arrange
    const { dir, manifest } = dist('3.3.1');

    // Act + Assert
    expect(() => checkUploads(dir, '3.3.1', manifest)).not.toThrow();
  });

  test('refuses an upload.txt that lists a file dist does not hold', () => {
    // Arrange
    const { dir, manifest } = dist('3.3.1');
    rmSync(join(dir, 'parts', partAssetName('yt-dlp/deno.exe', '1.0', sha('part yt-dlp/deno.exe'))));

    // Act + Assert
    expect(() => checkUploads(dir, '3.3.1', manifest)).toThrow('upload.txt lists parts\\deno-1.0.exe, which is not in');
  });

  test('refuses an upload.txt that leaves out a file this release must upload', () => {
    // Arrange
    const { dir, manifest, upload } = dist('3.3.1');
    const lines = uploadLines('3.3.1', upload).filter((l) => l !== 'parts\\ffmpeg-1.0.exe');
    writeFileSync(join(dir, 'upload.txt'), `${lines.join('\r\n')}\r\n`);

    // Act + Assert
    expect(() => checkUploads(dir, '3.3.1', manifest)).toThrow('upload.txt does not list: parts\\ffmpeg-1.0.exe');
  });

  test('refuses a dist with no upload.txt', () => {
    // Arrange
    const { dir, manifest } = dist('3.3.1');
    rmSync(join(dir, 'upload.txt'));

    // Act + Assert
    expect(() => checkUploads(dir, '3.3.1', manifest)).toThrow('upload.txt is missing');
  });

  test('asks the bridge release for its ZIP and both checksum files', () => {
    // Arrange
    const { dir, manifest, upload } = dist('3.3.0');
    const lines = uploadLines('3.3.0', upload);
    for (const f of ['streamloop-v3.3.0.zip', 'streamloop-v3.3.0.sha256']) writeFileSync(join(dir, f), 'x');
    writeFileSync(join(dir, 'upload.txt'), `${lines.filter((l) => l !== 'streamloop-v3.3.0.exe.sha256').join('\r\n')}\r\n`);

    // Act + Assert
    expect(() => checkUploads(dir, '3.3.0', manifest)).toThrow('upload.txt does not list: streamloop-v3.3.0.exe.sha256');
  });
});

describe('checkPartFiles', () => {
  test('finds every part of this release in dist\\parts with its checksum and size', () => {
    // Arrange
    const { dir, manifest } = dist('3.3.1');

    // Act
    const { hosted, notes } = checkPartFiles(dir, '3.3.1', manifest);

    // Assert
    expect([...hosted.keys()]).toEqual(PART_PATHS);
    expect(notes).toEqual([]);
  });

  test('refuses a part of this release that has no file in dist\\parts', () => {
    // Arrange
    const { dir, manifest } = dist('3.3.1');
    rmSync(join(dir, 'parts', partAssetName('supervisor/slate.mp4', '1.0', sha('part supervisor/slate.mp4'))));

    // Act + Assert
    expect(() => checkPartFiles(dir, '3.3.1', manifest)).toThrow('supervisor/slate.mp4: the manifest names slate-');
  });

  test('notes a part an earlier release hosts when dist\\parts has no file for it', () => {
    // Arrange
    const earlier = dist('3.3.0').manifest;
    const { dir, manifest } = dist('3.3.1', { previous: earlier });
    rmSync(join(dir, 'parts', partAssetName('ffmpeg/ffmpeg.exe', '1.0', sha('part ffmpeg/ffmpeg.exe'))));

    // Act
    const { hosted, notes } = checkPartFiles(dir, '3.3.1', manifest);

    // Assert
    expect(hosted.has('ffmpeg/ffmpeg.exe')).toBe(false);
    expect(notes).toContain('ffmpeg/ffmpeg.exe is hosted by an earlier release');
  });

  test('refuses a part file whose bytes differ from the manifest', () => {
    // Arrange
    const { dir, manifest } = dist('3.3.1');
    writeFileSync(join(dir, 'parts', partAssetName('yt-dlp/deno.exe', '1.0', sha('part yt-dlp/deno.exe'))), 'part yt-dlp/deno.exE');

    // Act + Assert
    expect(() => checkPartFiles(dir, '3.3.1', manifest)).toThrow("deno-1.0.exe differs from the manifest's checksum or size");
  });

  test('refuses a part url that is not a StreamLoop release asset', () => {
    // Arrange
    const { dir, manifest } = dist('3.3.1');
    manifest.parts[0].url = 'https://example.com/ffmpeg-1.0.exe';

    // Act + Assert
    expect(() => checkPartFiles(dir, '3.3.1', manifest)).toThrow('is not a StreamLoop release asset');
  });
});

describe('checkOwnCRuntime', () => {
  /** `bytes` written as a file in a fresh folder; its path. */
  function exeFile(name, bytes) {
    const dir = mkdtempSync(join(tmpdir(), 'sl-verify-'));
    made.push(dir);
    writeFileSync(join(dir, name), bytes);
    return join(dir, name);
  }

  test('refuses an exe that imports VCRUNTIME140.dll, naming the file and the DLL', () => {
    // Arrange
    const exe = exeFile('streamloop-v3.3.1.exe', fakePe(['KERNEL32.dll', 'VCRUNTIME140.dll', 'api-ms-win-crt-runtime-l1-1-0.dll']));

    // Act
    const check = () => checkOwnCRuntime(exe);

    // Assert
    expect(check).toThrow('streamloop-v3.3.1.exe imports VCRUNTIME140.dll,');
    expect(check).toThrow('The build must carry its own C runtime');
  });

  test('names every Visual C++ runtime DLL the token server imports, under the name the caller gives it', () => {
    // Arrange
    const exe = exeFile('streamloop-pot-1.0.0.exe', fakePe(['MSVCP140.dll', 'KERNEL32.dll', 'vcruntime140_1.dll']));

    // Act
    const check = () => checkOwnCRuntime(exe, 'parts\\streamloop-pot-1.0.0.exe (supervisor\\streamloop-pot.exe)');

    // Assert
    expect(check).toThrow('parts\\streamloop-pot-1.0.0.exe (supervisor\\streamloop-pot.exe) imports MSVCP140.dll and vcruntime140_1.dll,');
  });

  test('refuses an exe that only delay-loads VCRUNTIME140.dll', () => {
    // Arrange
    const exe = exeFile('streamloop-v3.3.1.exe', fakePe(['KERNEL32.dll'], { delayed: ['VCRUNTIME140.dll'] }));

    // Act
    const check = () => checkOwnCRuntime(exe);

    // Assert
    expect(check).toThrow('streamloop-v3.3.1.exe imports VCRUNTIME140.dll,');
  });

  test('passes an exe that imports only Windows DLLs', () => {
    // Arrange
    const exe = exeFile('streamloop-v3.3.1.exe', fakePe(['KERNEL32.dll', 'USER32.dll', 'ntdll.dll']));

    // Act
    const check = () => checkOwnCRuntime(exe);

    // Assert
    expect(check).not.toThrow();
  });

  test('refuses a file that is no PE image rather than passing it, naming the file', () => {
    // Arrange
    const exe = exeFile('streamloop-v3.3.1.exe', 'exe');

    // Act
    const check = () => checkOwnCRuntime(exe);

    // Assert
    expect(check).toThrow('streamloop-v3.3.1.exe: not a PE image');
  });
});
