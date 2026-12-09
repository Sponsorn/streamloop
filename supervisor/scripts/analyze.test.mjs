import { describe, it, expect } from 'vitest';
import {
  epochAt, effectiveSeams, viewAt, readerReach, riseAt, lagSpikes, slateEdge, resumeErrorSec, deletionOk,
  firstEventAfter, leaks, splitCsv, median, dailyFiles, EVENTS, redact, cpuRows, watchdogPlace, wallAtMedia, exeMode, withModes,
} from './lib.mjs';

describe('epochAt', () => {
  it('counts encoder starts, so a relaunched supervisor whose generations restart at 0 is a new epoch', () => {
    // Arrange: process 1 has generations 0 and 1, process 2 starts over at generation 0
    const starts = [1000, 5000, 9000];

    // Act + Assert
    expect(epochAt(starts, 500)).toBe(-1);
    expect(epochAt(starts, 1000)).toBe(0);
    expect(epochAt(starts, 6000)).toBe(1);
    expect(epochAt(starts, 12_000)).toBe(2);
  });
});

describe('effectiveSeams', () => {
  it('drops seams a later flush cut away, like push_seam', () => {
    // Arrange: A plays, B was queued at 50, a control flushes back to 32 and starts C there
    const a = { name: 'A', offset: 10 };
    const b = { name: 'B', offset: 50 };
    const c = { name: 'C', offset: 32 };

    // Act
    const table = effectiveSeams([a, b, c]);

    // Assert
    expect(table.map((s) => s.name)).toEqual(['A', 'C']);
  });

  it('replaces a retry that started at the same offset without delivering anything', () => {
    const table = effectiveSeams([{ name: 'A', offset: 10 }, { name: 'A-403', offset: 40 }, { name: 'A-ok', offset: 40 }]);
    expect(table.map((s) => s.name)).toEqual(['A', 'A-ok']);
  });
});

describe('viewAt', () => {
  it('maps a timeline offset back to the video position the viewer saw', () => {
    // Arrange
    const table = [{ offset: 10, startPos: 0, source: 'slate' }, { offset: 20, startPos: 100, source: 'url' }];

    // Act
    const v = viewAt(table, 25.5);

    // Assert
    expect(v.pos).toBeCloseTo(105.5, 6);
  });

  it('holds the slate at its start position', () => {
    expect(viewAt([{ offset: 10, startPos: 42, source: 'slate' }], 15).pos).toBe(42);
  });

  it('returns null before the first seam', () => {
    expect(viewAt([{ offset: 10, startPos: 0, source: 'file' }], 5)).toBeNull();
  });
});

describe('readerReach', () => {
  it('finds the first reader packet whose dts reaches the mapped offset, not the first after a wall time', () => {
    // Arrange: the feeder started long before its first frame reached the reader
    const rows = [{ wallMs: 1000, dts: 5 }, { wallMs: 1500, dts: 9.9 }, { wallMs: 2000, dts: 10.1 }];

    // Act + Assert
    expect(readerReach(rows, 10).wallMs).toBe(2000);
    expect(readerReach(rows, 50)).toBeNull();
  });
});

describe('riseAt', () => {
  it('is the peak lag after t minus the median lag of the minute before', () => {
    // Arrange: flat 100 ms lag, then a 700 ms bump right at t = 70
    const points = Array.from({ length: 800 }, (_, i) => ({ t: i / 10, lag: i === 701 ? 700 : 100 }));

    // Act + Assert
    expect(riseAt(points, 70)).toBe(600);
  });

  it('returns null without a baseline', () => {
    expect(riseAt([{ t: 0, lag: 1 }], 0)).toBeNull();
  });
});

describe('lagSpikes', () => {
  it('reports off-seam rises and merges adjacent seconds, ignoring rises at a seam', () => {
    // Arrange: bumps at 120-121 s (off seam) and 200 s (seam at 199)
    const points = Array.from({ length: 3000 }, (_, i) => {
      const t = i / 10;
      const bump = (t >= 120 && t < 122) || (t >= 200 && t < 201);
      return { t, lag: bump ? 600 : 100 };
    });

    // Act
    const spikes = lagSpikes(points, [199]);

    // Assert
    expect(spikes).toHaveLength(1);
    expect(spikes[0]).toMatchObject({ t: 120, lastT: 121, riseMs: 500 });
  });
});

describe('slateEdge', () => {
  const slate = ['S1', 'S2'];
  const frames = (from, to, edge, slateFirst) => {
    const out = [];
    for (let t = from; t < to; t += 1 / 30) {
      const onSlate = slateFirst ? t < edge : t >= edge;
      out.push({ t, y: onSlate ? slate[out.length % 2] : `V${out.length}` });
    }
    return out;
  };

  it('finds the first video frame after the slate', () => {
    const f = frames(9, 11.5, 10.05, true);
    expect(slateEdge(f, 10, false)).toBeCloseTo(f.find((x) => x.t >= 10.05).t, 6);
  });

  it('finds the first slate frame after a cut to the slate', () => {
    const f = frames(9, 11.5, 9.98, false);
    expect(slateEdge(f, 10, true)).toBeCloseTo(f.find((x) => x.t >= 9.98).t, 6);
  });

  it('gives up when the side it learns from is not a still', () => {
    const f = Array.from({ length: 60 }, (_, i) => ({ t: 9 + i / 30, y: `V${i}` }));
    expect(slateEdge(f, 10, false)).toBeNull();
  });
});

describe('resumeErrorSec', () => {
  it('is the absolute gap regardless of which side is larger', () => {
    expect(resumeErrorSec(40, 42)).toBeCloseTo(2, 6);
    expect(resumeErrorSec(42, 40)).toBeCloseTo(2, 6);
  });
});

describe('deletionOk', () => {
  it('passes when P_view has reached the end of the deleted file', () => {
    expect(deletionOk({ id: 'a', pView: '120', fileEndTimeline: '118' })).toBe(true);
  });

  it('fails when a file is deleted before P_view caught up to its end', () => {
    expect(deletionOk({ id: 'a', pView: '100', fileEndTimeline: '118' })).toBe(false);
  });

  it('passes a file that never aired, unless it is the one on air (a blank end means either)', () => {
    expect(deletionOk({ id: 'a', pView: '50', fileEndTimeline: '' }, 'b')).toBe(true);
    expect(deletionOk({ id: 'a', pView: '50', fileEndTimeline: '' }, 'a')).toBe(false);
  });

  it('passes a deletion that is not playout, even of the video on air', () => {
    expect(deletionOk({ id: 'a', pView: '50', fileEndTimeline: '', reason: 'unreadable' }, 'a')).toBe(true);
    expect(deletionOk({ id: 'a', pView: '50', fileEndTimeline: '', reason: 'not-in-playlist' }, 'a')).toBe(true);
  });

  it('still judges a deletion by playout against the end of the file', () => {
    expect(deletionOk({ id: 'a', pView: '100', fileEndTimeline: '118', reason: 'played' })).toBe(false);
    expect(deletionOk({ id: 'a', pView: '50', fileEndTimeline: '', reason: 'outside-look-ahead' }, 'a')).toBe(false);
  });
});

describe('firstEventAfter', () => {
  it('matches events.jsonl kinds at or after the wall time', () => {
    const events = [{ kind: 'retry', wallMs: 5 }, { kind: 'fault', wallMs: 10 }, { kind: 'retry', wallMs: 12 }];
    expect(firstEventAfter(events, 10, ['retry', 'skip'])).toEqual({ kind: 'retry', wallMs: 12 });
  });
});

describe('leaks', () => {
  it('flags supervisor children and an owned token server, not the session recorder or the external token server', () => {
    // Arrange
    const ps = [
      { Name: 'ffmpeg.exe', CommandLine: 'ffmpeg -i rtmp://127.0.0.1:1935/live/spike -c copy -copyts rec.mkv' },
      { Name: 'ffmpeg.exe', CommandLine: 'ffmpeg -f mpegts -i pipe:0 -f flv rtmp://x' },
      { Name: 'yt-dlp.exe', CommandLine: 'yt-dlp -j x' },
      { Name: 'node.exe', CommandLine: 'node C:/bgutil/server/build/main.js' },
      { Name: 'streamloop-pot.exe', CommandLine: 'R:/sl/supervisor/streamloop-pot.exe server --host 127.0.0.1 --port 4416 --data R:/sl/data/pot' },
    ];

    // Act
    const found = leaks(ps).map((p) => p.CommandLine);

    // Assert
    expect(found).toEqual([ps[1].CommandLine, ps[2].CommandLine, ps[4].CommandLine]);
  });
});

describe('splitCsv', () => {
  it('keeps commas inside the last column intact', () => {
    expect(splitCsv('1000,next,{"a":1,"b":2}', ['wallMs', 'cmd', 'payload']).payload).toBe('{"a":1,"b":2}');
  });
});

describe('median', () => {
  it('averages the two middle values of an even-length list', () => {
    expect(median([1, 2, 3, 4])).toBe(2.5);
  });
});

describe('dailyFiles', () => {
  it('reads both days of a run across midnight and leaves out the per-process encoder logs', () => {
    // Arrange
    const names = ['encoder-2026-10-24.csv', 'encoder-20261023-235900-000001.log', 'encoder-2026-10-23.csv', 'events-2026-10-23.jsonl', 'encoder.csv'];

    // Act
    const files = dailyFiles(names, 'encoder', 'csv');

    // Assert
    expect(files).toEqual(['encoder-2026-10-23.csv', 'encoder-2026-10-24.csv']);
  });

  it('reads the supervisor events files in date order and no file under the name before 3.0.5', () => {
    // Arrange
    const names = ['supervisor-events-2026-10-31.jsonl', 'supervisor-events-2026-10-30.jsonl', 'events-2026-10-29.jsonl', 'nodeevents-2026-10-30.jsonl'];

    // Act
    const files = dailyFiles(names, EVENTS, 'jsonl');

    // Assert
    expect(files).toEqual(['supervisor-events-2026-10-30.jsonl', 'supervisor-events-2026-10-31.jsonl']);
  });
});

describe('leaks with a dev root', () => {
  it('flags an ffmpeg started from the root even without a pipe argument', () => {
    const ps = [
      { Name: 'ffmpeg.exe', CommandLine: '"C:\\Temp\\streamloop-devroot\\ffmpeg\\ffmpeg.exe" -i x out.mkv' },
      { Name: 'ffmpeg.exe', CommandLine: 'C:/ProgramData/chocolatey/lib/ffmpeg/tools/ffmpeg/bin/ffmpeg.exe -i rtmp://x -c copy rec.mkv' },
    ];
    expect(leaks(ps, 'C:/Temp/streamloop-devroot')).toEqual([ps[0]]);
  });

  it('flags a streamloop.exe of the root in any mode and leaves another install\'s alone', () => {
    // Arrange
    const ps = [
      { Name: 'streamloop.exe', CommandLine: '"C:\\Temp\\streamloop-devroot\\streamloop.exe"' },
      { Name: 'streamloop.exe', CommandLine: '"C:\\Temp\\streamloop-devroot\\streamloop.exe" supervisor --root C:\\Temp\\streamloop-devroot --debug-faults' },
      { Name: 'streamloop.exe', CommandLine: 'C:\\repo\\target\\release\\streamloop.exe supervisor --root C:\\Temp\\streamloop-devroot' },
      { Name: 'streamloop.exe', CommandLine: '"C:\\Temp\\sl3 ui\\streamloop\\streamloop.exe"' },
    ];

    // Act
    const found = leaks(ps, 'C:/Temp/streamloop-devroot');

    // Assert
    expect(found).toEqual([ps[0], ps[1], ps[2]]);
  });
});

describe('exeMode', () => {
  it('reads the supervisor and launch modes from the word after the exe, quoted or not', () => {
    // Arrange
    const core = '"C:\\Temp\\dev root\\streamloop.exe" supervisor --root "C:\\Temp\\dev root" --debug-faults';
    const intermediate = 'C:\\Temp\\devroot\\streamloop.exe launch --root C:\\Temp\\devroot';

    // Act + Assert
    expect(exeMode(core)).toBe('supervisor');
    expect(exeMode(intermediate)).toBe('launch');
  });

  it('reads the control, ui and detach words, whoever the parent is', () => {
    // Arrange
    const bat = 'C:\\WINDOWS\\system32\\cmd.exe /d /s /c ""C:\\sl3\\streamloop\\START.bat""';

    // Act + Assert
    expect(exeMode('"C:\\Temp\\devroot\\streamloop.exe" control --root C:\\Temp\\devroot')).toBe('control');
    expect(exeMode('"C:\\sl3\\streamloop\\streamloop.exe" ui --tray', bat)).toBe('ui');
    expect(exeMode('"C:\\sl3\\streamloop\\streamloop.exe" detach keeper')).toBe('detach');
  });

  it('takes a command line with no mode word under START.bat or launch.bat for the control process', () => {
    // Arrange: what cmd shows for a double-clicked START.bat, the harness's START.bat and node-session's launch.bat
    const clicked = 'C:\\WINDOWS\\system32\\cmd.exe /c ""C:\\sl3 Ö (x)\\streamloop\\START.bat" "';
    const harness = 'cmd.exe /d /s /c ""C:\\Temp\\sl3 install Ö\\streamloop\\START.bat""';
    const launchBat = 'cmd.exe /d /c "C:\\Temp\\dev root\\launch.bat"';

    // Act + Assert
    expect(exeMode('"C:\\sl3 Ö (x)\\streamloop\\streamloop.exe"', clicked)).toBe('control');
    expect(exeMode('"C:\\Temp\\sl3 install Ö\\streamloop\\streamloop.exe"  ', harness)).toBe('control');
    expect(exeMode('"C:\\Temp\\dev root\\streamloop.exe" --root C:\\Temp\\devroot', launchBat)).toBe('control');
    expect(exeMode('C:\\Temp\\devroot\\streamloop.exe constructor', launchBat)).toBe('control');
  });

  it('takes a command line with no mode word anywhere else for the app', () => {
    // Act + Assert: a double-click (Explorer), a dead parent, another batch file
    expect(exeMode('"C:\\sl3\\streamloop\\streamloop.exe"', 'C:\\WINDOWS\\Explorer.EXE')).toBe('ui');
    expect(exeMode('"C:\\sl3\\streamloop\\streamloop.exe" --root C:\\sl3\\streamloop')).toBe('ui');
    expect(exeMode('C:\\sl3\\streamloop\\streamloop.exe constructor', 'cmd.exe /c C:\\tools\\restart.bat')).toBe('ui');
  });
});

describe('withModes', () => {
  it('gives each streamloop.exe the mode its parent in the same census implies', () => {
    // Arrange
    const ps = [
      { ProcessId: 10, ParentProcessId: 1, Name: 'cmd.exe', CommandLine: 'cmd.exe /d /s /c ""C:\\sl3\\START.bat""', created: 100 },
      { ProcessId: 11, ParentProcessId: 10, Name: 'streamloop.exe', CommandLine: '"C:\\sl3\\streamloop.exe"', created: 200 },
      { ProcessId: 12, ParentProcessId: 99, Name: 'streamloop.exe', CommandLine: '"C:\\sl3\\streamloop.exe" supervisor --root C:\\sl3', created: 300 },
      { ProcessId: 13, ParentProcessId: 2, Name: 'streamloop.exe', CommandLine: '"C:\\sl3\\streamloop.exe"', created: 400 },
    ];

    // Act
    const modes = withModes(ps).map((p) => p.mode);

    // Assert
    expect(modes).toEqual([undefined, 'control', 'supervisor', 'ui']);
  });

  it('does not take a cmd that started after the exe for its parent', () => {
    // Arrange: the START.bat cmd that started the exe is gone and a new one has its PID
    const ps = [
      { ProcessId: 10, ParentProcessId: 1, Name: 'cmd.exe', CommandLine: 'cmd.exe /d /s /c ""C:\\other\\START.bat""', created: 500 },
      { ProcessId: 11, ParentProcessId: 10, Name: 'streamloop.exe', CommandLine: '"C:\\sl3\\streamloop.exe"', created: 200 },
    ];

    // Act
    const [, exe] = withModes(ps);

    // Assert
    expect(exe.mode).toBe('ui');
  });
});

describe('redact', () => {
  it('replaces every occurrence of the secret and leaves text alone without one', () => {
    expect(redact('a KEY b KEY', 'KEY')).toBe('a *** b ***');
    expect(redact('a KEY', null)).toBe('a KEY');
  });
});

describe('cpuRows', () => {
  it('keeps only the 10 s rows, the ones with column 5 filled', () => {
    const rows = [
      { wallMs: '1', speedNum: '', encoderCpu: '', feederCpu: '', systemCpu: '' },
      { wallMs: '2', speedNum: '1.001', encoderCpu: '12.5', feederCpu: '30', systemCpu: '40' },
    ];
    expect(cpuRows(rows)).toEqual([{ wallMs: 2, speed: 1.001, encoderCpu: 12.5, feederCpu: 30, systemCpu: 40 }]);
  });
});

describe('watchdogPlace', () => {
  it('places a stretch on the seam on air at since + BASE and says how far in it began', () => {
    // Arrange: slate at timeline 10, a video from 30
    const table = [{ name: 'slate', offset: 10, startPos: 0, source: 'slate' }, { name: 'v', offset: 30, startPos: 0, source: 'url' }];

    // Act
    const onVideo = watchdogPlace(table, 27); // timeline 37
    const onSlate = watchdogPlace(table, 5); // timeline 15

    // Assert
    expect(onVideo).toMatchObject({ intoSeamSec: 7, onSlate: false });
    expect(onVideo.seam.name).toBe('v');
    expect(onSlate.onSlate).toBe(true);
  });
});

describe('wallAtMedia', () => {
  it('is the wall time of the first encoder point at or past the media time', () => {
    const points = [{ t: 1, wallMs: 100 }, { t: 2, wallMs: 200 }, { t: 3, wallMs: 300 }];
    expect(wallAtMedia(points, 1.5)).toBe(200);
    expect(wallAtMedia(points, 9)).toBeNull();
  });
});
