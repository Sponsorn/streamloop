const SECTION_RVA = 0x2000;
const RAW_AT = 0x400;

/**
 * A minimal PE image whose one section holds the DLL names, the delay-load descriptors for `delayed` and the import
 * descriptors for `dlls`, in that order. `bits` 64 makes a PE32+ image, 32 a PE32 one; a table with no DLLs gets no
 * directory entry. `endEntry: false` drops the import table's all-zero entry, so the section ends at its last
 * descriptor; `nameEnd: false` puts the names last and drops the last one's NUL, so the section ends inside it.
 */
export function fakePe(dlls, { bits = 64, delayed = [], endEntry = true, nameEnd = true } = {}) {
  const peAt = 0x80;
  const optionalSize = (bits === 64 ? 112 : 96) + 16 * 8;
  const sectionTableAt = peAt + 4 + 20 + optionalSize;
  const names = [...dlls, ...delayed].map((name) => Buffer.from(`${name}\0`, 'latin1'));
  if (!nameEnd) names[names.length - 1] = names.at(-1).subarray(0, -1);
  const namesSize = names.reduce((sum, n) => sum + n.length, 0);
  const delaySize = delayed.length ? 32 * (delayed.length + 1) : 0;
  const importSize = dlls.length ? 20 * (dlls.length + (endEntry ? 1 : 0)) : 0;
  const [namesAt, delayAt, importAt] = nameEnd
    ? [0, namesSize, namesSize + delaySize]
    : [importSize + delaySize, importSize, 0];
  const contentSize = namesSize + delaySize + importSize;
  const buf = Buffer.alloc(RAW_AT + contentSize);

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
    buf.writeUInt32LE(SECTION_RVA + importAt, directoriesAt + 1 * 8);
    buf.writeUInt32LE(importSize, directoriesAt + 1 * 8 + 4);
  }
  if (delayed.length) {
    buf.writeUInt32LE(SECTION_RVA + delayAt, directoriesAt + 13 * 8);
    buf.writeUInt32LE(delaySize, directoriesAt + 13 * 8 + 4);
  }

  buf.write('.idata', sectionTableAt, 'latin1');
  buf.writeUInt32LE(contentSize, sectionTableAt + 8);
  buf.writeUInt32LE(SECTION_RVA, sectionTableAt + 12);
  buf.writeUInt32LE(contentSize, sectionTableAt + 16);
  buf.writeUInt32LE(RAW_AT, sectionTableAt + 20);

  const nameRvas = [];
  let nameAt = namesAt;
  for (const name of names) {
    name.copy(buf, RAW_AT + nameAt);
    nameRvas.push(SECTION_RVA + nameAt);
    nameAt += name.length;
  }
  dlls.forEach((_, i) => {
    const descriptor = RAW_AT + importAt + i * 20;
    buf.writeUInt32LE(0x3000 + i * 0x10, descriptor);
    buf.writeUInt32LE(nameRvas[i], descriptor + 12);
    buf.writeUInt32LE(0x3800 + i * 0x10, descriptor + 16);
  });
  delayed.forEach((_, i) => {
    const descriptor = RAW_AT + delayAt + i * 32;
    buf.writeUInt32LE(1, descriptor);
    buf.writeUInt32LE(nameRvas[dlls.length + i], descriptor + 4);
    buf.writeUInt32LE(0x4000 + i * 8, descriptor + 8);
    buf.writeUInt32LE(0x4100 + i * 8, descriptor + 12);
    buf.writeUInt32LE(0x4200 + i * 8, descriptor + 16);
  });
  return buf;
}

/** Byte offsets of header fields in a 64-bit `fakePe` image, for tests that break them. */
export const AT_64 = {
  optionalSize: 0x80 + 4 + 16,
  directoryCount: 0x80 + 24 + 108,
  importRva: 0x80 + 24 + 112 + 1 * 8,
  delayRva: 0x80 + 24 + 112 + 13 * 8,
  sectionRawSize: 0x80 + 24 + 240 + 16,
};

/** The file offset of `rva` in a `fakePe` image. */
export const fileOffsetOf = (rva) => RAW_AT + rva - SECTION_RVA;
