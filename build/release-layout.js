// The manifest's part paths, relative to the install root, with `/` separators.
// crates/streamloop/tests/release_layout.rs checks that this list plus streamloop.exe covers every path
// the Layout struct in crates/common/src/paths.rs names, except the ones made at run time: the config,
// the update and install files, the logs, and the legacy START.bat and README.txt that old installs hold.

/** @type {string[]} */
export const PART_PATHS = [
  'ffmpeg/ffmpeg.exe',
  'yt-dlp/deno.exe',
  'yt-dlp/yt-dlp.exe',
  'yt-dlp/plugins/bgutil-ytdlp-pot-provider.zip',
  'supervisor/streamloop-pot.exe',
  'supervisor/slate.mp4',
];

/** What the 3.3.0 bridge ZIP holds under `streamloop/`: the exe, every part, and empty `app` and `data` folders. */
export const BRIDGE_ZIP_LAYOUT = ['streamloop.exe', ...PART_PATHS, 'app', 'data'];

/**
 * The layout paths absent from a `tar -tf` listing; a path counts as a file or a folder.
 * @param {string[]} entries
 * @param {string[]} layout
 * @param {string} [top]
 * @returns {string[]}
 */
export function missingPaths(entries, layout, top = 'streamloop/') {
  const names = entries.map((e) => e.replace(/\\/g, '/'));
  return layout.filter((p) => !names.some((e) => e === top + p || e.startsWith(`${top}${p}/`)));
}
