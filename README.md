# StreamLoop

Streams a YouTube playlist to Twitch around the clock from one Windows PC. StreamLoop 3 needs no OBS and no mpv: one program, `streamloop.exe`, downloads the videos with yt-dlp, plays them through ffmpeg and sends the stream to Twitch itself. It retries or skips a video that fails, restarts the encoder when it stops, sends alerts to Discord, and checks that Twitch really shows a moving picture.

> **Windows only.** StreamLoop uses Windows' DPAPI to store the stream key, a Windows Job Object to keep its ffmpeg processes together, and a Run entry in the registry for autostart.

## How it works

```
YouTube ──yt-dlp──> download cache ──> feeder ffmpeg ──> encoder ffmpeg ──RTMP──> Twitch
                                         (one video     (one connection
                                          at a time)     for the whole stream)
                         ▲
        streamloop.exe supervisor: plays the playlist, retries, skips, restarts
                         ▲  local HTTP
        streamloop.exe control: the API, Discord alerts, Twitch checks, updates
                         ▲  local HTTP
        streamloop.exe ui: the window and the tray icon
```

`streamloop.exe` runs as three processes. The supervisor keeps the pipeline going: one long-lived encoder holds the Twitch connection while a feeder per video hands over to the next, so a new video never drops the stream. The control process serves the API on `127.0.0.1:7654`, starts the supervisor, and starts it again if it stops. The app is the window and the tray icon, and talks to the control process over that API. The supervisor does not depend on the control process, and neither depends on the app: the stream keeps running while the control process restarts and while the window is closed.

## Features

- **No gaps between videos**: the Twitch connection stays up from one video to the next, and from the end of one playlist to the start of the next
- **Automatic recovery** from a video that fails, stalls or freezes (retried, then skipped), an encoder that stops (restarted) and a supervisor that stops (started again, resuming where it was)
- **Download cache** with a size limit, and a standby slate while nothing is ready
- **Hardware encoding** on NVIDIA, AMD or Intel, with software encoding as the last resort; the first-run check finds the one that works
- **Now-playing overlay** drawn into the stream
- **A Windows app** for status, the event timeline, Stop and Start, skip and jump, playlists, settings and logs, with a tray icon whose colour shows the stream's state
- **Discord webhook alerts** with a template per event
- **Twitch checks** that the channel is live and that its own stream shows a moving picture
- **Windows autostart** for unattended operation: StreamLoop starts in the tray at logon
- **Updates from the app**: a new version replaces `streamloop.exe` and the tools that changed just before Twitch's 48-hour cut, or at once with Update Now, and the previous version comes back if the new one does not start

## Quick start

> [!WARNING]
> **Windows' Smart App Control can block part of 3.3.1.** When it is On, Windows may block the YouTube token server (`streamloop-pot.exe`), and videos may then not download. To check, open Windows Security, App & browser control, Smart App Control. Off is fine. Evaluation blocks nothing either, but Windows can switch it to On by itself. If it is On, use [3.3.0](https://github.com/Sponsorn/streamloop/releases/tag/v3.3.0) for now, whose token server Windows let run in our test. To keep 3.3.0 from updating, quit StreamLoop, set `autoUpdateCheck` to `false` in `app\config.json` in its folder (normally `%LOCALAPPDATA%\Programs\StreamLoop`), and start it again.

1. Download `streamloop-vX.Y.Z.exe` from the [latest release](https://github.com/Sponsorn/streamloop/releases/latest) and open it. StreamLoop is not signed by a paid certificate, so Edge may hold the download because it "isn't commonly downloaded": in the download's ... menu choose Keep, then Keep anyway under the arrow beside Delete. If Windows says it protected your PC when you open the file, press More info, then Run anyway.
2. StreamLoop shows where it will install and whether it starts when you sign in to Windows. Press Install.

StreamLoop downloads what it needs (ffmpeg, yt-dlp, deno and the YouTube token server), adds itself to the Start menu and to Settings, Apps, and opens. Its window walks you through the playlist, your Twitch stream key (stored encrypted for your Windows user), Discord, and a system check that picks the encoder and the cache size.

Closing the window does not stop the stream: StreamLoop stays in the tray, and a click on its icon opens the window again. Quit StreamLoop, in the tray icon's menu or under Settings, stops the stream and closes StreamLoop. When StreamLoop does not start, its window says so after 30 seconds, and Show what happened opens the log that says why.

Updates install themselves, and they bring ffmpeg, deno and the token server along with StreamLoop when those change. An install unpacked from a 3.2 ZIP moves over by itself at its next update: StreamLoop then shows in Settings, Apps and the Start menu, and `START.bat` is gone.

Removing it: Settings, Apps, StreamLoop, Uninstall. Your settings and sign-ins stay unless you tick "Also remove my settings and sign-ins".

StreamLoop 2.x (mpv and OBS) lives on the `2.x` branch, and 3.0 on the `3.0` branch.

## Development setup (from source)

Requires Rust stable (MSVC toolchain) and Node.js 22 or later, for the tests and the build scripts.

```bash
cargo build --release   # target\release\streamloop.exe
(cd tokenserver && cargo build --release)   # tokenserver\target\release\streamloop-pot.exe
cargo test --workspace  # the Rust tests
npm install
npm test                # the repo guards and the test harness's tests (vitest)
```

`streamloop.exe` needs an install folder around it (ffmpeg, yt-dlp, the token server and `app\config.json`). `node supervisor/scripts/dev-root.mjs` builds one from local copies of the tools; [CLAUDE.md](CLAUDE.md) has the details, and [ARCHITECTURE.md](ARCHITECTURE.md) how the parts fit.

## Configuration

`app\config.json` is created with the defaults on first start and edited in the app. Most settings apply live; a new ingest, key, encoder, or freeze or silence time needs a stream restart, and the app says so when you save. Key fields:

| Field | Default | Description |
|-------|---------|-------------|
| `playlists` | — | YouTube playlists as `{ id, name? }`, at least one, in play order |
| `port` | `7654` | The API's port, which the app reads too |
| `supervisor.ingestUrl` | `rtmp://live.twitch.tv/app` | Twitch ingest |
| `supervisor.streamKeyProtected` | `""` | The stream key, encrypted; set it in the app |
| `supervisor.encoder` | `h264_nvenc` | `h264_nvenc`, `h264_amf`, `h264_qsv` or `libx264`; the system check picks one |
| `supervisor.cacheBudgetMb` | `300` | Disk space for downloaded videos |
| `supervisor.overlay` | `true` | Draw the now-playing overlay into the stream |
| `supervisor.freezeSeconds` / `silenceSeconds` | `20` / `30` | How long a frozen picture or silence lasts before StreamLoop acts or reports it |
| `discord.webhookUrl` | `""` | Discord webhook for alerts (per-event toggles and templates under `discord`) |
| `twitchLivenessEnabled` | `false` | Check that the channel is live (needs `twitchClientId`, `twitchClientSecret`, `twitchChannel`) |
| `autoUpdateCheck` | `true` | Check GitHub Releases for updates and install them at the planned break |
| `autoUpdateYtdlp` | `true` | Update yt-dlp each time StreamLoop starts |
| `autoStartStream` | `true` | Start the stream when StreamLoop starts; when off, it waits for Start |
| `ytdlCookiesFromBrowser` | `""` | Browser to take YouTube cookies from (for age- or region-gated videos) |

## Windows release build

```bash
npm run build:release
```

It builds `streamloop.exe` and, in `tokenserver\`, `streamloop-pot.exe` with cargo, and writes, in `dist\`, `streamloop-vX.Y.Z.exe` (the download, which installs itself, and what the updater fetches), the release's signed list of files (`streamloop-vX.Y.Z.json` and its `.sig`), each part under `parts\`, and `upload.txt` naming the ones no earlier release hosts, then checks them with `build/verify-release.mjs`. [CLAUDE.md](CLAUDE.md)'s release checklist has the steps, the signing key among them.

## License

GPL-3.0-only
