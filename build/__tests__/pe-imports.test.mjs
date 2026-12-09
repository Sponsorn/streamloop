import { describe, expect, test } from 'vitest';
import { importedDlls, vcRuntimeDlls } from '../pe-imports.mjs';
import { AT_64, fakePe, fileOffsetOf } from './fake-pe.mjs';

describe('importedDlls', () => {
  test('lists every DLL a 64-bit image imports, in table order', () => {
    // Arrange
    const image = fakePe(['VCRUNTIME140.dll', 'KERNEL32.dll', 'api-ms-win-crt-runtime-l1-1-0.dll']);

    // Act
    const dlls = importedDlls(image);

    // Assert
    expect(dlls).toEqual(['VCRUNTIME140.dll', 'KERNEL32.dll', 'api-ms-win-crt-runtime-l1-1-0.dll']);
  });

  test('reads the import table of a 32-bit image too', () => {
    // Arrange
    const image = fakePe(['KERNEL32.dll', 'USER32.dll'], { bits: 32 });

    // Act
    const dlls = importedDlls(image);

    // Assert
    expect(dlls).toEqual(['KERNEL32.dll', 'USER32.dll']);
  });

  test('finds no DLL in an image with no import directory', () => {
    // Arrange
    const image = fakePe([]);

    // Act
    const dlls = importedDlls(image);

    // Assert
    expect(dlls).toEqual([]);
  });

  test('refuses a file that does not start with a DOS header', () => {
    // Arrange
    const notAnImage = Buffer.from('#!/bin/sh\necho this is no exe\n'.padEnd(256, ' '));

    // Act
    const read = () => importedDlls(notAnImage);

    // Assert
    expect(read).toThrow('not a PE image: it does not start with MZ');
  });

  test('refuses an image cut off inside its headers rather than reading past its end', () => {
    // Arrange
    const cut = fakePe(['KERNEL32.dll']).subarray(0, 0x100);

    // Act
    const read = () => importedDlls(cut);

    // Assert
    expect(read).toThrow('not a PE image: the file ends inside');
  });

  test('refuses an image whose import table lies in no section', () => {
    // Arrange
    const image = fakePe(['VCRUNTIME140.dll']);
    image.writeUInt32LE(0x90000, AT_64.importRva);

    // Act
    const read = () => importedDlls(image);

    // Assert
    expect(read).toThrow('the import table (RVA 0x90000) lies in no section');
  });

  test("refuses an image whose import table lies past its section's bytes in the file", () => {
    // Arrange
    const image = fakePe(['KERNEL32.dll']);
    image.writeUInt32LE(0, AT_64.sectionRawSize);

    // Act
    const read = () => importedDlls(image);

    // Assert
    expect(read).toThrow(/^the import table \(RVA 0x[0-9a-f]+\) lies past its section's bytes in the file$/);
  });

  test('refuses an import table that runs off its section with no empty entry at its end', () => {
    // Arrange
    const image = fakePe(['KERNEL32.dll', 'USER32.dll'], { endEntry: false });

    // Act
    const read = () => importedDlls(image);

    // Assert
    expect(read).toThrow(/^the import table \(RVA 0x[0-9a-f]+\) runs off its section with no empty entry at its end$/);
  });

  test('refuses a DLL name that has no NUL before its section ends', () => {
    // Arrange
    const image = fakePe(['KERNEL32.dll', 'VCRUNTIME140.dll'], { nameEnd: false });

    // Act
    const read = () => importedDlls(image);

    // Assert
    expect(read).toThrow(/^the name in entry 2 of the import table \(RVA 0x[0-9a-f]+\) has no end$/);
  });

  test('finds no DLL when the header declares fewer than two data directories', () => {
    // Arrange
    const image = fakePe(['VCRUNTIME140.dll']);
    image.writeUInt32LE(1, AT_64.directoryCount);

    // Act
    const dlls = importedDlls(image);

    // Assert
    expect(dlls).toEqual([]);
  });

  test('refuses a header that declares the import directory but is too short to hold it', () => {
    // Arrange
    const image = fakePe(['VCRUNTIME140.dll']);
    image.writeUInt16LE(112 + 8, AT_64.optionalSize);

    // Act
    const read = () => importedDlls(image);

    // Assert
    expect(read).toThrow('not a PE image: its optional header (120 bytes) declares 16 data directories but ends before the import table entry');
  });

  test('lists the DLLs an image delay-loads after the ones it imports', () => {
    // Arrange
    const image = fakePe(['KERNEL32.dll'], { delayed: ['VCRUNTIME140.dll', 'USER32.dll'] });

    // Act
    const dlls = importedDlls(image);

    // Assert
    expect(dlls).toEqual(['KERNEL32.dll', 'VCRUNTIME140.dll', 'USER32.dll']);
  });

  test('reads the delay-load table of a 32-bit image that imports nothing else', () => {
    // Arrange
    const image = fakePe([], { bits: 32, delayed: ['VCRUNTIME140.dll'] });

    // Act
    const dlls = importedDlls(image);

    // Assert
    expect(dlls).toEqual(['VCRUNTIME140.dll']);
  });

  test('refuses a delay-load entry that names its DLL by address rather than by RVA', () => {
    // Arrange
    const image = fakePe(['KERNEL32.dll'], { delayed: ['VCRUNTIME140.dll'] });
    image.writeUInt32LE(0, fileOffsetOf(image.readUInt32LE(AT_64.delayRva)));

    // Act
    const read = () => importedDlls(image);

    // Assert
    expect(read).toThrow('entry 1 of the delay-load table names its DLL by address, not by RVA');
  });
});

describe('vcRuntimeDlls', () => {
  test('picks the Visual C++ runtime DLLs whatever their case', () => {
    // Arrange
    const dlls = ['VCRUNTIME140.dll', 'vcruntime140_1.dll', 'MSVCP140.dll', 'concrt140.DLL', 'KERNEL32.dll'];

    // Act
    const runtime = vcRuntimeDlls(dlls);

    // Assert
    expect(runtime).toEqual(['VCRUNTIME140.dll', 'vcruntime140_1.dll', 'MSVCP140.dll', 'concrt140.DLL']);
  });

  test("leaves Windows' own DLLs, the UCRT sets and msvcrt.dll among them", () => {
    // Arrange
    const dlls = ['KERNEL32.dll', 'api-ms-win-crt-runtime-l1-1-0.dll', 'ucrtbase.dll', 'msvcrt.dll', 'ntdll.dll'];

    // Act
    const runtime = vcRuntimeDlls(dlls);

    // Assert
    expect(runtime).toEqual([]);
  });

  test('finds none in an image that imports only KERNEL32.dll', () => {
    // Arrange
    const image = fakePe(['KERNEL32.dll']);

    // Act
    const runtime = vcRuntimeDlls(importedDlls(image));

    // Assert
    expect(runtime).toEqual([]);
  });

  test('finds VCRUNTIME140.dll in an image that imports it', () => {
    // Arrange
    const image = fakePe(['KERNEL32.dll', 'VCRUNTIME140.dll']);

    // Act
    const runtime = vcRuntimeDlls(importedDlls(image));

    // Assert
    expect(runtime).toEqual(['VCRUNTIME140.dll']);
  });

  test('finds VCRUNTIME140.dll in an image that only delay-loads it', () => {
    // Arrange
    const image = fakePe(['KERNEL32.dll'], { delayed: ['VCRUNTIME140.dll'] });

    // Act
    const runtime = vcRuntimeDlls(importedDlls(image));

    // Assert
    expect(runtime).toEqual(['VCRUNTIME140.dll']);
  });

  test('names a runtime DLL once when an image both imports and delay-loads it', () => {
    // Arrange
    const image = fakePe(['VCRUNTIME140.dll'], { delayed: ['vcruntime140.dll'] });

    // Act
    const runtime = vcRuntimeDlls(importedDlls(image));

    // Assert
    expect(runtime).toEqual(['VCRUNTIME140.dll']);
  });
});
