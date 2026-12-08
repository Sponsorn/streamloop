// Usage: node sign.mjs OUTDIR
// Writes OUTDIR/{manifest.json,manifest.sig,pub.b64,other-pub.b64,tampered.json} for the Rust `verify` mode.
import { generateKeyPairSync, sign } from 'node:crypto';
import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const out = process.argv[2];
if (!out) { console.error('usage: node sign.mjs OUTDIR'); process.exit(64); }
mkdirSync(out, { recursive: true });

// The last 32 bytes of an Ed25519 SPKI DER are the raw public key.
const rawPub = (key) => key.export({ format: 'der', type: 'spki' }).subarray(-32);

const a = generateKeyPairSync('ed25519');
const b = generateKeyPairSync('ed25519');
const manifest = Buffer.from(JSON.stringify({ version: '9.9.9', exe: 'streamloop.exe', sha256: '00'.repeat(32) }));
const sig = sign(null, manifest, a.privateKey);
const tampered = Buffer.from(manifest);
tampered[tampered.length - 5] ^= 1;

writeFileSync(join(out, 'manifest.json'), manifest);
writeFileSync(join(out, 'manifest.sig'), sig.toString('base64'));
writeFileSync(join(out, 'pub.b64'), rawPub(a.publicKey).toString('base64'));
writeFileSync(join(out, 'other-pub.b64'), rawPub(b.publicKey).toString('base64'));
writeFileSync(join(out, 'tampered.json'), tampered);
console.log('wrote', out);
