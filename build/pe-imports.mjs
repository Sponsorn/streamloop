// The DLLs a Windows exe imports or delay-loads, read from its PE import tables, and which of them come from the
// Visual C++ runtime.

/**
 * DLLs that come with the Visual C++ redistributable, not with Windows. The UCRT (`ucrtbase.dll` and the
 * `api-ms-win-crt-*` sets) is part of Windows 10 and later, and `msvcrt.dll` is Windows' own.
 */
const VC_RUNTIME_DLL = /^(?:vcruntime|msvcp|concrt)[^\\/]*\.dll$/i;

/** The Visual C++ runtime DLLs among `dlls`, each once (by its first spelling) in their order. */
export function vcRuntimeDlls(dlls) {
  const seen = new Set();
  return dlls.filter((dll) => {
    if (!VC_RUNTIME_DLL.test(dll) || seen.has(dll.toLowerCase())) return false;
    seen.add(dll.toLowerCase());
    return true;
  });
}

const hex = (n) => `0x${n.toString(16)}`;

/** Import descriptors: 20 bytes, the DLL name's RVA at +12. Delay-load descriptors: 32 bytes, the name's RVA at +4. */
const TABLES = [
  { directory: 1, what: 'the import table', entrySize: 20, nameAt: 12 },
  { directory: 13, what: 'the delay-load table', entrySize: 32, nameAt: 4, delayLoad: true },
];

/**
 * The DLL names in the import table of the PE image in `bytes`, then those in its delay-load table, each in table
 * order. Throws on bytes that are no PE image or whose tables cannot be read, so a damaged file never passes as one
 * with no imports.
 */
export function importedDlls(bytes) {
  const need = (offset, length, what) => {
    if (offset < 0 || offset + length > bytes.length) throw new Error(`not a PE image: the file ends inside ${what}`);
  };
  const u16 = (offset, what) => { need(offset, 2, what); return bytes.readUInt16LE(offset); };
  const u32 = (offset, what) => { need(offset, 4, what); return bytes.readUInt32LE(offset); };

  if (bytes.length < 2 || bytes.toString('latin1', 0, 2) !== 'MZ') throw new Error('not a PE image: it does not start with MZ');
  const peAt = u32(0x3c, 'the DOS header');
  need(peAt, 4, 'the PE signature');
  if (bytes.toString('latin1', peAt, peAt + 4) !== 'PE\0\0') throw new Error(`not a PE image: no PE signature at ${hex(peAt)}`);

  const coff = peAt + 4;
  const sectionCount = u16(coff + 2, 'the COFF header');
  const optionalSize = u16(coff + 16, 'the COFF header');
  const optional = coff + 20;
  const magic = u16(optional, 'the optional header');
  if (magic !== 0x10b && magic !== 0x20b) throw new Error(`not a PE image: the optional header's magic is ${hex(magic)}`);
  const directoriesAt = optional + (magic === 0x20b ? 112 : 96);
  const directoryCount = u32(directoriesAt - 4, 'the optional header');
  /** The RVA in data directory `index`; 0 when the header declares fewer directories. */
  const directoryRva = (index, what) => {
    if (directoryCount <= index) return 0;
    const at = directoriesAt + index * 8;
    if (at + 8 > optional + optionalSize) {
      throw new Error(`not a PE image: its optional header (${optionalSize} bytes) declares ${directoryCount} data directories but ends before the ${what.replace(/^the /, '')} entry`);
    }
    return u32(at, 'the data directories');
  };
  const tables = TABLES.map((t) => ({ ...t, rva: directoryRva(t.directory, t.what) })).filter((t) => t.rva !== 0);
  if (!tables.length) return [];

  const sectionTable = optional + optionalSize;
  need(sectionTable, sectionCount * 40, 'the section table');
  const sections = Array.from({ length: sectionCount }, (_, i) => {
    const at = sectionTable + i * 40;
    return {
      rva: bytes.readUInt32LE(at + 12),
      virtualSize: bytes.readUInt32LE(at + 8),
      rawSize: bytes.readUInt32LE(at + 16),
      rawAt: bytes.readUInt32LE(at + 20),
    };
  });
  /** The file offset of `rva` and where its section's bytes end in the file. */
  const locate = (rva, what) => {
    const section = sections.find((s) => rva >= s.rva && rva < s.rva + Math.max(s.virtualSize, s.rawSize));
    if (!section) throw new Error(`${what} (RVA ${hex(rva)}) lies in no section`);
    const delta = rva - section.rva;
    if (delta >= section.rawSize) throw new Error(`${what} (RVA ${hex(rva)}) lies past its section's bytes in the file`);
    const end = section.rawAt + section.rawSize;
    need(section.rawAt, section.rawSize, `the section that holds ${what}`);
    return { offset: section.rawAt + delta, end };
  };

  const dlls = [];
  for (const { rva, what, entrySize, nameAt, delayLoad } of tables) {
    const table = locate(rva, what);
    for (let at = table.offset, entry = 1; ; at += entrySize, entry += 1) {
      if (at + entrySize > table.end) throw new Error(`${what} (RVA ${hex(rva)}) runs off its section with no empty entry at its end`);
      if (bytes.subarray(at, at + entrySize).every((b) => b === 0)) break;
      // Bit 0 of a delay-load entry's attributes marks RVAs; without it (Visual C++ 6) the fields are addresses.
      if (delayLoad && (bytes.readUInt32LE(at) & 1) === 0) throw new Error(`entry ${entry} of ${what} names its DLL by address, not by RVA`);
      const nameRva = bytes.readUInt32LE(at + nameAt);
      const name = locate(nameRva, `the name in entry ${entry} of ${what}`);
      const nul = bytes.indexOf(0, name.offset);
      if (nul === -1 || nul >= name.end) throw new Error(`the name in entry ${entry} of ${what} (RVA ${hex(nameRva)}) has no end`);
      dlls.push(bytes.toString('latin1', name.offset, nul));
    }
  }
  return dlls;
}
