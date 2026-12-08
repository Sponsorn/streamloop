// Pure helpers for the release manifest: no network, no files, so tests call them directly.
import { createPrivateKey, createPublicKey, generateKeyPairSync, sign } from 'node:crypto';
import { PART_PATHS } from './release-layout.js';

export const BRIDGE_VERSION = '3.3.0';
export const RELEASE_DOWNLOAD_BASE = 'https://github.com/Sponsorn/streamloop/releases/download';

/** The asset a part is uploaded as, named after its version (the slate after the start of its SHA-256). */
export function partAssetName(path, version, sha256) {
  switch (path) {
    case 'ffmpeg/ffmpeg.exe': return `ffmpeg-${version}.exe`;
    case 'yt-dlp/deno.exe': return `deno-${version}.exe`;
    case 'yt-dlp/yt-dlp.exe': return `yt-dlp-${version}.exe`;
    case 'yt-dlp/plugins/bgutil-ytdlp-pot-provider.zip': return `bgutil-ytdlp-pot-provider-${version}.zip`;
    case 'supervisor/streamloop-pot.exe': return `streamloop-pot-${version}.exe`;
    case 'supervisor/slate.mp4': return `slate-${sha256.slice(0, 8)}.mp4`;
    default: throw new Error(`no asset name for the part ${path}`);
  }
}

/**
 * The manifest for a release and the asset names it needs uploaded.
 * `parts` come in any order as `{ path, version, sha256, size, update }`; the manifest lists them in PART_PATHS order.
 * A part whose path and SHA-256 the previous manifest already lists keeps that url and is not uploaded;
 * every other part's url is an asset of this release.
 * @param {{ version: string, exe: { name: string, sha256: string, size: number }, parts: object[], previous: object | null }} input
 */
export function buildManifest({ version, exe, parts, previous }) {
  const upload = [];
  const listed = PART_PATHS.map((path) => {
    const part = parts.find((p) => p.path === path);
    if (!part) throw new Error(`the build made no part for ${path}`);
    const hosted = previous?.parts?.find((p) => p.path === part.path && p.sha256 === part.sha256);
    // The previous manifest was downloaded unverified, so only a StreamLoop release asset url is carried over.
    let url = typeof hosted?.url === 'string' && hosted.url.startsWith(`${RELEASE_DOWNLOAD_BASE}/v`) ? hosted.url : undefined;
    if (!url) {
      const asset = partAssetName(part.path, part.version, part.sha256);
      url = `${RELEASE_DOWNLOAD_BASE}/v${version}/${asset}`;
      upload.push(asset);
    }
    return { path: part.path, version: part.version, url, sha256: part.sha256, size: part.size, update: part.update };
  });
  return { manifest: { version, exe: { name: exe.name, sha256: exe.sha256, size: exe.size }, parts: listed }, upload };
}

/** The file names a release of this version writes into dist; the bridge ones only for 3.3.0, whose ZIP 3.2.x's updater requires. */
export function releaseOutputs(version) {
  const base = `streamloop-v${version}`;
  return {
    always: [`${base}.exe`, `${base}.json`, `${base}.json.sig`],
    bridge: version === BRIDGE_VERSION ? [`${base}.zip`, `${base}.sha256`, `${base}.exe.sha256`] : [],
  };
}

/** Base64 Ed25519 signature over the exact bytes, with a PEM private key. */
export function signManifest(bytes, privatePem) {
  return sign(null, bytes, createPrivateKey(privatePem)).toString('base64');
}

/** A throwaway pair for builds without the real key: the PEM and the public key as base64 of its 32 raw bytes. */
export function makeTestKeyPair() {
  const { publicKey, privateKey } = generateKeyPairSync('ed25519');
  const spki = publicKey.export({ type: 'spki', format: 'der' });
  return {
    privatePem: privateKey.export({ type: 'pkcs8', format: 'pem' }),
    publicKeyB64: spki.subarray(spki.length - 32).toString('base64'),
  };
}

/** The lines of upload.txt: the release's own files (the bridge ZIP and checksums too), then the new part assets. */
export function uploadLines(version, upload) {
  const { always, bridge } = releaseOutputs(version);
  return [...always, ...bridge, ...upload.map((asset) => `parts\\${asset}`)];
}

/** The public key of a PEM private key, as base64 of its 32 raw bytes. Throws when the PEM does not parse. */
export function publicKeyB64FromPem(privatePem) {
  const spki = createPublicKey(createPrivateKey(privatePem)).export({ type: 'spki', format: 'der' });
  return spki.subarray(spki.length - 32).toString('base64');
}

/** Whether two base64 public keys are the same 32 bytes. */
export function sameKey(a, b) {
  return Buffer.from(a.trim(), 'base64').equals(Buffer.from(b.trim(), 'base64'));
}
