# R5 keeper spike

Throwaway Cargo project (not a workspace member, excluded in the root `Cargo.toml`) that proves the Windows mechanics R5 relies on. Nothing in `crates/` or `supervisor/` imports from it. Run on Windows 11 (10.0.26300), Rust 1.98.1 MSVC, Node 24, 2026-12-08.

```
cargo build --release          # in this folder
node sign.mjs OUTDIR           # Ed25519 test material for `verify`
```

Modes: `parent --exit N`, `child --exit N`, `sleep S`, `watch --pid P`, `watch --after P`, `verify PUB SIG MSG`, `register`, `unregister`, `remove-self DIR`.

## Results

Verdict: **Go** (checks 1 to 3 pass; 4 and 5 pass too).

1. **Adopting a process: pass.** A parent started `child --exit N`, printed the PID and exited; `watch --pid P` then opened the orphaned child with `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION`, read its image path with `QueryFullProcessImageNameW`, waited and read `GetExitCodeProcess`: N=0 gave 0, N=2 gave 2, N=75 gave 75, and a child ended by `taskkill /F` gave 1. `watch --after P` waited 2.0 s for P (exit 75), then started its own child, which ran.
2. **Renaming a running exe: pass.** `a.exe sleep` was renamed to `a.exe.old` while running (no error), a different build copied to `a.exe` and started; both ran at once. Deleting `a.exe.old` was refused (access denied) until the old process exited, then succeeded. `QueryFullProcessImageNameW` on the running old process returns the renamed path (`...\a.exe.old`), so an adopter that compares image paths must expect that name after an update.
3. **Ed25519: pass.** `sign.mjs` (Node `crypto` only) writes a 32-byte raw public key and a 64-byte signature as base64; `verify` with `ed25519-dalek` 2 returned valid (exit 0). One flipped byte in the manifest, and a different key, both returned `Verification equation was not satisfied` (exit 1).
4. **Registration: pass.** `register` wrote `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\StreamLoopSpike` (DisplayName, DisplayVersion, Publisher, InstallLocation, DisplayIcon, UninstallString, NoModify, NoRepair) and `StreamLoopSpike.lnk` in the user's Start menu Programs folder through `IShellLinkW` and `IPersistFile`. Read back from the registry, the link's target and working folder matched, and `Get-StartApps | Where-Object Name -like 'StreamLoopSpike*'` listed it 3 s after the write. `unregister` removed both; the key and link were gone at once and `Get-StartApps` stopped listing it about 1 s later. Settings, Apps was not looked at (no screen access): it lists the same per-user Uninstall entries, which the registry read confirms.
5. **Deleting its own folder: pass.** `remove-self DIR` run from an exe inside DIR copied itself to `%TEMP%\r5-remove-self-PID.exe`, started the copy detached, and exited. The copy waited on the PID, `remove_dir_all` removed DIR (0.1 s after the start), and `cmd.exe /d /c "ping -n 3 127.0.0.1 >nul & del <copy>"` deleted the copy about 1 s later. No process or file was left.

## Notes for the real code

- From the harness's PowerShell tool, a child started by `parent` run directly (`& exe parent`) was gone at once, while the same run through `Start-Process` kept it alive. The child ran to its exit code when its parent waited for it. This looks like the tool tearing down what a command leaves behind, not Windows behaviour; `launch` already breaks away from the caller's job, and `parent` does the same (`CREATE_BREAKAWAY_FROM_JOB`, with the fallback `launch` uses). The checks were run through `Start-Process`.
- Registry values written for check 4 are a guess at the usual set: the brief's "Global Constraints" list of values was not in the material given.
