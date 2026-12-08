import { spawnSync } from 'node:child_process';
import { existsSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, test } from 'vitest';
import { autostartSandbox, testKeyDeleteArgs, testKeyName, testValueAddArgs, uninstallKeyOf } from './lib.mjs';

const PREFIX = String.raw`Software\StreamLoopTest-`;

describe('the autostart test key', () => {
  test('is named under Software\\StreamLoopTest-', () => {
    // Arrange, act
    const key = testKeyName();
    // Assert
    expect(key.startsWith(PREFIX)).toBe(true);
    expect(key).toMatch(/^Software\\StreamLoopTest-[0-9a-f]{12}$/);
  });

  test('is deleted only through a command that names HKCU\\Software\\StreamLoopTest-', () => {
    // Arrange
    const key = testKeyName();
    // Act
    const args = testKeyDeleteArgs(key);
    // Assert
    expect(args).toEqual(['delete', `HKCU\\${key}`, '/f']);
    expect(args[1].startsWith(String.raw`HKCU\Software\StreamLoopTest-`)).toBe(true);
  });

  test('is never deleted for any other name', () => {
    // Arrange
    const others = [
      'SoftwareStreamLoopTest-0123456789ab',
      String.raw`Software\Microsoft\Windows\CurrentVersion\Run`,
      String.raw`Software\StreamLoopTest-`,
      String.raw`Software\StreamLoopTest-xyz`,
      String.raw`Software\StreamLoopTest-0123456789ab\..\Run`,
      String.raw`HKCU\Software\StreamLoopTest-0123456789ab`,
      '',
      undefined,
    ];
    // Act, assert
    for (const key of others) expect(testKeyDeleteArgs(key)).toBeNull();
  });

  test('takes a REG_BINARY value only under a test key', () => {
    // Arrange
    const key = testKeyName();
    // Act
    const args = testValueAddArgs(key, String.raw`StartupApproved\Run`, 'StreamLoop', '030000001032547698badc01');
    // Assert
    expect(args).toEqual(['add', `HKCU\\${key}\\StartupApproved\\Run`, '/v', 'StreamLoop', '/t', 'REG_BINARY', '/d', '030000001032547698badc01', '/f']);
  });

  test('never writes a value outside a test key, above it or with bytes that are not hex', () => {
    // Arrange
    const key = testKeyName();
    const bad = [
      [String.raw`Software\Microsoft\Windows\CurrentVersion\Explorer`, 'StartupApproved\\Run', 'StreamLoop', '03'],
      [key, String.raw`..\..\Microsoft\Windows\CurrentVersion\Run`, 'StreamLoop', '03'],
      [key, String.raw`\StartupApproved\Run`, 'StreamLoop', '03'],
      [key, 'StartupApproved/Run', 'StreamLoop', '03'],
      [key, String.raw`StartupApproved\Run`, '', '03'],
      [key, String.raw`StartupApproved\Run`, 'StreamLoop', '0x03'],
      [key, String.raw`StartupApproved\Run`, 'StreamLoop', '030'],
    ];
    // Act, assert
    for (const [k, sub, name, hex] of bad) expect(testValueAddArgs(k, sub, name, hex)).toBeNull();
  });

  test('is removed from the registry when the sandbox cleans up', () => {
    // Arrange
    const box = autostartSandbox();
    const add = spawnSync('reg.exe', ['add', `HKCU\\${box.key}\\Run`, '/v', 'StreamLoop', '/d', 'x', '/f'], { windowsHide: true });
    const before = spawnSync('reg.exe', ['query', `HKCU\\${box.key}`], { windowsHide: true }).status;
    // Act
    box.cleanup();
    const after = spawnSync('reg.exe', ['query', `HKCU\\${box.key}`], { windowsHide: true }).status;
    // Assert
    expect(add.status).toBe(0);
    expect(before).toBe(0);
    expect(after).not.toBe(0);
    expect(process.env.STREAMLOOP_TEST_AUTOSTART_KEY).toBe(box.key);
  });

  test('keeps the Uninstall entry under the test key and the Start menu links in a temp folder', () => {
    // Arrange, act
    const box = autostartSandbox();
    // Assert
    expect(process.env.STREAMLOOP_TEST_UNINSTALL_KEY).toBe(`${box.key}\\Uninstall\\StreamLoop`);
    expect(process.env.STREAMLOOP_TEST_UNINSTALL_KEY).toBe(uninstallKeyOf(box.key));
    expect(process.env.STREAMLOOP_TEST_UNINSTALL_KEY.startsWith(PREFIX)).toBe(true);
    expect(process.env.STREAMLOOP_TEST_START_MENU_DIR).toBe(box.startMenuDir);
    expect(existsSync(box.startMenuDir)).toBe(true);
    box.cleanup();
  });

  test('removes the Uninstall entry and the Start menu folder when the sandbox cleans up', () => {
    // Arrange
    const box = autostartSandbox();
    const add = spawnSync('reg.exe', ['add', `HKCU\\${box.uninstallKey}`, '/v', 'DisplayName', '/d', 'x', '/f'], { windowsHide: true });
    writeFileSync(join(box.startMenuDir, 'StreamLoop.lnk'), 'link');
    const before = spawnSync('reg.exe', ['query', `HKCU\\${box.uninstallKey}`], { windowsHide: true }).status;
    // Act
    box.cleanup();
    const after = spawnSync('reg.exe', ['query', `HKCU\\${box.uninstallKey}`], { windowsHide: true }).status;
    // Assert
    expect(add.status).toBe(0);
    expect(before).toBe(0);
    expect(after).not.toBe(0);
    expect(existsSync(box.startMenuDir)).toBe(false);
  });
});
