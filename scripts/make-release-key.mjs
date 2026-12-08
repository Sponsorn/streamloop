// Makes StreamLoop's release signing key, or reports the public half of the one that exists.
// The private key goes to %USERPROFILE%\.streamloop\release-signing-key.pem and is never printed or overwritten.
import { createPrivateKey, createPublicKey, generateKeyPairSync } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join } from 'node:path';

const keyPath = join(process.env.USERPROFILE ?? homedir(), '.streamloop', 'release-signing-key.pem');

let privateKey;
if (existsSync(keyPath)) {
  privateKey = createPrivateKey(readFileSync(keyPath));
  console.log(`The key file already exists, so it was left as it is: ${keyPath}`);
} else {
  ({ privateKey } = generateKeyPairSync('ed25519'));
  mkdirSync(dirname(keyPath), { recursive: true });
  writeFileSync(keyPath, privateKey.export({ type: 'pkcs8', format: 'pem' }), { flag: 'wx' });
  console.log(`Wrote the private key: ${keyPath}`);
  console.log('Keep a second copy of it offline, for example in a password manager.');
}

const spki = createPublicKey(privateKey).export({ type: 'spki', format: 'der' });
const raw = spki.subarray(spki.length - 32);
console.log(`Public key (base64): ${raw.toString('base64')}`);
console.log(`Public key (Rust): [${[...raw].map((b) => `0x${b.toString(16).padStart(2, '0')}`).join(', ')}]`);
