/**
 * A minimal PE image whose one section holds the import descriptors and the DLL names. `bits` 64 makes a PE32+ image,
 * 32 a PE32 one; with no DLLs the import directory stays empty.
 */
export function fakePe(dlls, { bits = 64 } = {}) {
  const peAt = 0x80;
  const optionalSize = (bits === 64 ? 112 : 96) + 16 * 8;
  const sectionTableAt = peAt + 4 + 20 + optionalSize;
  const rawAt = 0x400;
  const sectionRva = 0x2000;
  const descriptorsSize = 20 * (dlls.length + 1);
  const names = dlls.map((name) => Buffer.from(`${name}\0`, 'latin1'));
  const contentSize = descriptorsSize + names.reduce((sum, n) => sum + n.length, 0);
  const rawSize = Math.ceil(contentSize / 0x200) * 0x200;
  const buf = Buffer.alloc(rawAt + rawSize);

  buf.write('MZ', 0, 'latin1');
  buf.writeUInt32LE(peAt, 0x3c);
  buf.write('PE\0\0', peAt, 'latin1');
  const coff = peAt + 4;
  buf.writeUInt16LE(bits === 64 ? 0x8664 : 0x14c, coff);
  buf.writeUInt16LE(1, coff + 2);
  buf.writeUInt16LE(optionalSize, coff + 16);
  const optional = coff + 20;
  buf.writeUInt16LE(bits === 64 ? 0x20b : 0x10b, optional);
  const directoriesAt = optional + (bits === 64 ? 112 : 96);
  buf.writeUInt32LE(16, directoriesAt - 4);
  if (dlls.length) {
    buf.writeUInt32LE(sectionRva, directoriesAt + 8);
    buf.writeUInt32LE(descriptorsSize, directoriesAt + 12);
  }

  buf.write('.idata', sectionTableAt, 'latin1');
  buf.writeUInt32LE(contentSize, sectionTableAt + 8);
  buf.writeUInt32LE(sectionRva, sectionTableAt + 12);
  buf.writeUInt32LE(rawSize, sectionTableAt + 16);
  buf.writeUInt32LE(rawAt, sectionTableAt + 20);

  let nameRva = sectionRva + descriptorsSize;
  names.forEach((name, i) => {
    const descriptor = rawAt + i * 20;
    buf.writeUInt32LE(0x3000 + i * 0x10, descriptor);
    buf.writeUInt32LE(nameRva, descriptor + 12);
    buf.writeUInt32LE(0x3800 + i * 0x10, descriptor + 16);
    name.copy(buf, rawAt + (nameRva - sectionRva));
    nameRva += name.length;
  });
  return buf;
}

/** Where `fakePe` puts a 64-bit image's import directory RVA, for a test that breaks it. */
export const IMPORT_RVA_AT_64 = 0x80 + 4 + 20 + 112 + 8;
