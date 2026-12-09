import { describe, expect, test } from 'vitest';
import { importedDlls, vcRuntimeDlls } from '../pe-imports.mjs';
import { IMPORT_RVA_AT_64, fakePe } from './fake-pe.mjs';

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
    image.writeUInt32LE(0x90000, IMPORT_RVA_AT_64);

    // Act
    const read = () => importedDlls(image);

    // Assert
    expect(read).toThrow('the import table (RVA 0x90000) lies in no section');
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
});
