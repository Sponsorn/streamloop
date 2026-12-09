// Pure helpers for the release manifest: no network, no files, so tests call them directly.
import { createPrivateKey, createPublicKey, generateKeyPairSync, sign, verify } from 'node:crypto';
import { PART_PATHS } from './release-layout.js';

/** The DER header of an Ed25519 public key in SPKI form, before its 32 raw bytes. */
const ED25519_SPKI_PREFIX = Buffer.from('302a300506032b6570032100', 'hex');

export const BRIDGE_VERSION = '3.3.0';
export const RELEASE_DOWNLOAD_BASE = 'https://github.com/Sponsorn/streamloop/releases/download';
/** The hosts an install downloads from: `ALLOWED_DOWNLOAD_HOSTS` in crates/common/src/github.rs. */
const ALLOWED_DOWNLOAD_HOSTS = ['github.com', 'objects.githubusercontent.com'];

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
    // Only a StreamLoop release asset url is carried over, whatever else the previous manifest lists.
    let url = isReleaseAsset(hosted?.url) ? hosted.url : undefined;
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

/**
 * Whether an install would download from this url: `url_is_plain` in crates/common/src/github.rs, without its
 * test switch. https on github.com or objects.githubusercontent.com at the default port, no backslash anywhere, no
 * `@`, bracket, space or control character, and no `.` or `..` path segment, percent-encoded or not.
 */
export function urlIsPlain(url) {
  if (typeof url !== 'string' || url.includes('\\') || /[\s\p{Cc}]/u.test(url)) return false;
  const split = url.indexOf('://');
  if (split < 0) return false;
  const scheme = url.slice(0, split).toLowerCase();
  const rest = url.slice(split + 3);
  const authority = rest.split(/[/?#]/)[0];
  if (!authority || /[@[\]]/.test(authority)) return false;
  const colon = authority.lastIndexOf(':');
  const host = (colon < 0 ? authority : authority.slice(0, colon)).toLowerCase();
  const port = colon < 0 ? null : authority.slice(colon + 1);
  if (scheme !== 'https' || (port !== null && port !== '443') || !ALLOWED_DOWNLOAD_HOSTS.includes(host)) return false;
  const path = rest.slice(authority.length).split(/[?#]/)[0];
  return !path.split('/').some((segment) => ['.', '..', '%2e', '%2e.', '.%2e', '%2e%2e'].includes(segment.toLowerCase()));
}

/** Whether a url is a plain asset of a StreamLoop release, the only kind a build carries over. */
function isReleaseAsset(url) {
  return urlIsPlain(url) && url.startsWith(`${RELEASE_DOWNLOAD_BASE}/v`);
}

/**
 * Throws, naming the release and the url, when a part of the previous manifest has a url an install would refuse,
 * since a url carried over from it is signed into this release.
 */
export function checkPreviousManifest(previous, where) {
  for (const part of previous?.parts ?? []) {
    if (!urlIsPlain(part?.url)) {
      throw new Error(`The previous release's manifest (${where}) lists ${JSON.stringify(part?.url ?? null)} for ${part?.path}, a url installs refuse. The build stops, because carrying it over would make this release one that no install takes. Fix or replace that release's manifest first.`);
    }
  }
}

/** Whether a base64 Ed25519 signature over the exact bytes matches a base64 public key of 32 raw bytes. */
export function signatureMatches(bytes, signatureB64, publicKeyB64) {
  if (typeof signatureB64 !== 'string') return false;
  try {
    const raw = Buffer.from(publicKeyB64.trim(), 'base64');
    const signature = Buffer.from(signatureB64.trim(), 'base64');
    if (raw.length !== 32 || signature.length !== 64) return false;
    const key = createPublicKey({ key: Buffer.concat([ED25519_SPKI_PREFIX, raw]), format: 'der', type: 'spki' });
    return verify(null, bytes, key, signature);
  } catch {
    return false;
  }
}

/**
 * The previous release's manifest, parsed only once its signature matches the release key, since its checksums and
 * urls are signed into the new release. Throws, naming the release, when the signature is missing or does not match.
 * @param {{ asset: string, tag: string, bytes: Buffer, signature: string | null, publicKeyB64: string }} found
 * @returns {object}
 */
export function verifiedPreviousManifest({ asset, tag, bytes, signature, publicKeyB64 }) {
  if (!signatureMatches(bytes, signature, publicKeyB64)) {
    const why = signature === null ? `the release has no ${asset}.sig` : 'its signature does not match';
    throw new Error(`The previous release's manifest (${asset} of ${tag}) is not signed by StreamLoop's release key: ${why}. The build stops and uses nothing from it. Check that release's manifest and signature on GitHub before building again.`);
  }
  return JSON.parse(bytes.toString('utf-8'));
}

/**
 * The previous release's token server, to ship again in place of a fresh build of the same version with other bytes
 * (MSVC never links the same bytes twice), or null when the fresh build ships.
 * @param {object | null} previous the previous release's manifest
 * @param {{ version: string, sha256: string }} built the token server this build made
 * @returns {{ tag: string, asset: string, url: string, sha256: string, size: number } | null}
 */
export function reusedTokenServer(previous, built) {
  const listed = previous?.parts?.find((p) => p.path === 'supervisor/streamloop-pot.exe');
  if (!listed || listed.version !== built.version || listed.sha256 === built.sha256 || !isReleaseAsset(listed.url)) return null;
  const match = listed.url.slice(RELEASE_DOWNLOAD_BASE.length).match(/^\/(v[^/]+)\/([^/?#]+)$/);
  if (!match) return null;
  return { tag: match[1], asset: decodeURIComponent(match[2]), url: listed.url, sha256: listed.sha256, size: listed.size };
}

/** The version line of a tokenserver/Cargo.toml's package, or null when it has none. */
export function tokenServerVersion(cargoToml) {
  return cargoToml.match(/^version = "(\d+\.\d+\.\d+)"/m)?.[1] ?? null;
}

const TOKEN_SERVER_SOURCES = ['tokenserver', 'vendor/tiny_http'];

/**
 * Whether tokenserver/ or vendor/tiny_http/ changed since `tag`, committed or not: the diff runs against the working
 * tree, and a new file the diff leaves out because git does not track it yet counts too.
 * @param {(args: string[]) => string} git runs git with `args` and returns its output; throws with `status` on a non-zero exit
 * @param {string} tag
 * @returns {boolean}
 */
export function tokenServerChanged(git, tag) {
  try {
    git(['diff', '--quiet', tag, '--', ...TOKEN_SERVER_SOURCES]);
  } catch (err) {
    if (err?.status !== 1) throw err;
    return true;
  }
  return git(['ls-files', '--others', '--exclude-standard', '--', ...TOKEN_SERVER_SOURCES]).trim() !== '';
}

/**
 * Throws when tokenserver/ or vendor/tiny_http/ changed since the previous release while the token server's version
 * did not, since the build would then ship that release's token server again in place of the change.
 * @param {{ tag: string, changed: boolean, previousVersion: string | null, version: string }} since
 */
export function checkTokenServerVersion({ tag, changed, previousVersion, version }) {
  if (changed && previousVersion === version) {
    throw new Error(`The token server's code (tokenserver/ or vendor/tiny_http/) changed since ${tag}, but its version in tokenserver/Cargo.toml is still ${version}. Bump the token server's version there and run cargo build in tokenserver/ so its Cargo.lock follows, then build again.`);
  }
}

/** What a build removes from dist before it starts: every release file (`streamloop-v*`, the bridge's ZIP and
 *  checksums among them) whatever its version, its own folders and marks. Anything else in dist stays. */
export function staleOutputs(names) {
  const own = ['streamloop', 'parts', 'work', 'upload.txt', 'TEST-SIGNED', 'test-release-key.txt'];
  return names.filter((n) => n.startsWith('streamloop-v') || own.includes(n));
}

/** `env` without RUSTFLAGS and CARGO_ENCODED_RUSTFLAGS in any case (Windows reads variable names without regard to
 *  case): either would override the .cargo/config.toml files and drop +crt-static. */
export function withoutRustflags(env) {
  const dropped = ['RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS'];
  return Object.fromEntries(Object.entries(env).filter(([name]) => !dropped.includes(name.toUpperCase())));
}
