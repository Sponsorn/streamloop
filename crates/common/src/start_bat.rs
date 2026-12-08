//! Whether a `START.bat` of an install runs: a 3.2.x `START.bat` restarts StreamLoop by itself, so nothing else
//! may start it beside one, even while that `START.bat` waits out its 10 s after a crash.

use std::{ffi::OsStr, path::Path};

use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// A cmd.exe whose command line names ROOT\START.bat, compared case-insensitively.
pub fn running(root: &Path) -> bool {
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, ProcessRefreshKind::new());
    let cmds: Vec<_> = system
        .processes()
        .iter()
        .filter(|(_, p)| p.name().eq_ignore_ascii_case("cmd.exe"))
        .map(|(pid, _)| *pid)
        .collect();
    if cmds.is_empty() {
        return false;
    }
    let with_command_line = ProcessRefreshKind::new().with_cmd(UpdateKind::Always);
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&cmds), with_command_line);
    cmds.iter()
        .filter_map(|pid| system.process(*pid))
        .any(|p| names_start_bat(p.cmd(), root))
}

/// sysinfo splits command lines as `CommandLineToArgvW` does, cutting cmd's `/c ""PATH""` at its spaces,
/// so both sides lose their quotes and fold whitespace; the batch's name must end an argument.
fn names_start_bat<S: AsRef<OsStr>>(args: &[S], root: &Path) -> bool {
    let fold = |s: &str| {
        s.replace('"', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let line: Vec<String> = args.iter().map(|a| a.as_ref().to_string_lossy().into_owned()).collect();
    let line = fold(&line.join(" "));
    let bat = fold(&root.join("START.bat").to_string_lossy());
    line.match_indices(&bat)
        .any(|(at, _)| line[at + bat.len()..].chars().next().is_none_or(|c| c == ' '))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_a_start_bat_command_line_however_cmd_splits_it() {
        // Arrange
        let root = Path::new(r"C:\Temp\sl4 Ö (x)");
        let detach = [r"C:\WINDOWS\system32\cmd.exe", "/d", "/s", "/c", r"C:\Temp\sl4", "Ö", r"(x)\START.bat"];
        let explorer = [r"C:\WINDOWS\system32\cmd.exe", "/c", r"C:\Temp\sl4 Ö (x)\START.bat", " "];
        let quoted = ["cmd.exe", "/c", r#""c:\temp\SL4 ö (X)\start.BAT""#];
        let other_install = ["cmd.exe", "/c", r"C:\Temp\sl4 Ö (y)\START.bat"];
        let other_file = ["cmd.exe", "/c", r"C:\Temp\sl4 Ö (x)\START.bat.new"];
        let a_prompt = [r"C:\WINDOWS\system32\cmd.exe"];

        // Act
        let seen = [&detach[..], &explorer, &quoted, &other_install, &other_file, &a_prompt]
            .map(|args| names_start_bat(args, root));

        // Assert
        assert_eq!(seen, [true, true, true, false, false, false]);
    }

    #[cfg(windows)]
    #[test]
    fn sees_a_cmd_running_this_installs_start_bat() {
        use std::os::windows::process::CommandExt;
        // Arrange: cmd started the way the old `detach start-bat` started it, on a batch that waits
        let root = std::env::temp_dir().join(format!("sl4 Ö (x) common-start-bat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("START.bat"), "@ping -n 30 127.0.0.1 >nul\r\n").unwrap();
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let mut cmd = crate::procs::command(system.join("cmd.exe"));
        cmd.raw_arg(format!("/d /s /c \"\"{}\"\"", root.join("START.bat").display()))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let before = running(&root);
        let mut child = cmd.spawn().unwrap();
        let upper = std::path::PathBuf::from(root.to_string_lossy().to_uppercase());

        // Act
        let seen = running(&root);
        let seen_upper = running(&upper);
        let elsewhere = running(&root.with_file_name("sl4 elsewhere"));
        crate::procs::kill_tree(child.id());
        let _ = child.wait();

        // Assert
        let _ = std::fs::remove_dir_all(&root);
        assert!(!before);
        assert!(seen);
        assert!(seen_upper);
        assert!(!elsewhere);
    }
}
