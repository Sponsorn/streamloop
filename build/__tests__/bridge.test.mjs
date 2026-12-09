import { describe, expect, test } from 'vitest';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { join, relative } from 'node:path';
import { tmpdir } from 'node:os';
import { writeBridge } from '../prepare-release.js';
import { PART_PATHS } from '../release-layout.js';

const sha = (bytes) => createHash('sha256').update(bytes).digest('hex');

/** An output folder holding the exe, and a folder with every part at its install path. */
function fixture() {
  const dir = mkdtempSync(join(tmpdir(), 'sl-bridge-'));
  const outDir = join(dir, 'out');
  const files = join(dir, 'files');
  mkdirSync(outDir);
  writeFileSync(join(outDir, 'streamloop-v3.3.0.exe'), 'the 3.3.0 exe');
  for (const p of PART_PATHS) {
    mkdirSync(join(files, ...p.split('/').slice(0, -1)), { recursive: true });
    writeFileSync(join(files, ...p.split('/')), `part ${p}`);
  }
  return { dir, outDir, files };
}

/** A zip that records what it was handed to pack, as paths under the folder, and writes a stand-in archive. */
function fakeZip(packed) {
  return (zipPath, dir, name) => {
    const walk = (d) => readdirSync(d).flatMap((n) => {
      const p = join(d, n);
      return statSync(p).isDirectory() ? [`${relative(join(dir, name), p).replaceAll('\\', '/')}/`, ...walk(p)] : [relative(join(dir, name), p).replaceAll('\\', '/')];
    });
    packed.push(...walk(join(dir, name)));
    writeFileSync(zipPath, `zip of ${name}`);
  };
}

describe('writeBridge', () => {
  test('packs the exe, every part and empty app and data folders, and names both checksums\' files', async () => {
    // Arrange
    const { dir, outDir, files } = fixture();
    const packed = [];

    // Act
    await writeBridge(outDir, '3.3.0', 'streamloop-v3.3.0.exe', files, { zip: fakeZip(packed), wait: async () => {} });

    // Assert
    expect(packed).toEqual(expect.arrayContaining(['streamloop.exe', ...PART_PATHS, 'app/', 'data/']));
    expect(packed.filter((p) => p === 'app/' || p.startsWith('app/') || p.startsWith('data/'))).toEqual(['app/', 'data/']);
    const zipSum = readFileSync(join(outDir, 'streamloop-v3.3.0.sha256'), 'utf8');
    const exeSum = readFileSync(join(outDir, 'streamloop-v3.3.0.exe.sha256'), 'utf8');
    expect(zipSum).toBe(`${sha(readFileSync(join(outDir, 'streamloop-v3.3.0.zip')))}  streamloop-v3.3.0.zip\n`);
    expect(exeSum).toBe(`${sha('the 3.3.0 exe')}  streamloop-v3.3.0.exe\n`);
    expect(existsSync(join(outDir, 'streamloop'))).toBe(false);
    rmSync(dir, { recursive: true, force: true });
  });

  test('stops before packing anything when a part is missing, and leaves no folder behind', async () => {
    // Arrange
    const { dir, outDir, files } = fixture();
    rmSync(join(files, 'supervisor', 'slate.mp4'));
    const packed = [];

    // Act
    const written = writeBridge(outDir, '3.3.0', 'streamloop-v3.3.0.exe', files, { zip: fakeZip(packed), wait: async () => {} });

    // Assert
    await expect(written).rejects.toThrow('the bridge ZIP lacks supervisor/slate.mp4');
    expect(packed).toEqual([]);
    expect(existsSync(join(outDir, 'streamloop-v3.3.0.zip'))).toBe(false);
    expect(existsSync(join(outDir, 'streamloop'))).toBe(false);
    rmSync(dir, { recursive: true, force: true });
  });
});
