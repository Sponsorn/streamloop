use std::env;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, INFINITE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\StreamLoopSpike";

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let code = match args.first().map(String::as_str) {
        Some("child") => child(arg("--exit").and_then(|v| v.parse().ok()).unwrap_or(0)),
        Some("sleep") => {
            std::thread::sleep(Duration::from_secs(args.get(1).and_then(|v| v.parse().ok()).unwrap_or(30)));
            0
        }
        Some("parent") => parent(arg("--exit").and_then(|v| v.parse().ok()).unwrap_or(0)),
        Some("watch") => {
            if let Some(p) = arg("--pid") {
                watch(p.parse().expect("pid"))
            } else if let Some(p) = arg("--after") {
                watch_after(p.parse().expect("pid"))
            } else {
                64
            }
        }
        Some("verify") => verify(&args[1..]),
        Some("register") => register(),
        Some("unregister") => unregister(),
        Some("remove-self") => remove_self(&args[1]),
        Some("finish") => finish(
            &arg("--finish").expect("--finish"),
            arg("--wait").and_then(|v| v.parse().ok()).expect("--wait"),
        ),
        _ => {
            eprintln!("modes: child|sleep|parent|watch|verify|register|unregister|remove-self");
            64
        }
    };
    std::process::exit(code);
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

// The pause gives `watch` time to open the child; the exit code stays readable through an open handle.
fn child(code: i32) -> i32 {
    std::thread::sleep(Duration::from_secs(2));
    code
}

fn parent(code: i32) -> i32 {
    let exe = env::current_exe().unwrap();
    let spawn = |flags: u32| {
        Command::new(&exe)
            .args(["child", "--exit", &code.to_string()])
            .creation_flags(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    };
    // Same fallback as `launch`: break out of the caller's job when it allows it, else stay inside.
    let c = spawn(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB)
        .or_else(|_| spawn(CREATE_NO_WINDOW))
        .expect("spawn child");
    println!("{}", c.id());
    0
}

struct Proc(HANDLE);
impl Drop for Proc {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn open(pid: u32) -> Result<Proc, i32> {
    let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        eprintln!("OpenProcess({pid}) failed: {}", std::io::Error::last_os_error());
        return Err(1);
    }
    Ok(Proc(h))
}

fn image_path(h: HANDLE) -> String {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return format!("<failed: {}>", std::io::Error::last_os_error());
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn wait_exit(p: &Proc) -> u32 {
    let w = unsafe { WaitForSingleObject(p.0, INFINITE) };
    assert_eq!(w, WAIT_OBJECT_0, "wait returned {w}");
    let mut code = 0u32;
    assert!(unsafe { GetExitCodeProcess(p.0, &mut code) } != 0);
    code
}

fn watch(pid: u32) -> i32 {
    let p = match open(pid) {
        Ok(p) => p,
        Err(c) => return c,
    };
    println!("image={}", image_path(p.0));
    println!("exit={}", wait_exit(&p));
    0
}

fn watch_after(pid: u32) -> i32 {
    let p = match open(pid) {
        Ok(p) => p,
        Err(c) => return c,
    };
    println!("waiting for {pid} ({})", image_path(p.0));
    println!("exit={}", wait_exit(&p));
    let c = Command::new(env::current_exe().unwrap())
        .args(["child", "--exit", "0"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    println!("started own child pid={}", c.id());
    0
}

fn verify(a: &[String]) -> i32 {
    use base64::Engine;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    let b64 = base64::engine::general_purpose::STANDARD;
    let (pubf, sigf, msgf) = (&a[0], &a[1], &a[2]);
    let pk: [u8; 32] = b64.decode(std::fs::read_to_string(pubf).unwrap().trim()).unwrap().try_into().unwrap();
    let sig: [u8; 64] = b64.decode(std::fs::read_to_string(sigf).unwrap().trim()).unwrap().try_into().unwrap();
    let msg = std::fs::read(msgf).unwrap();
    let key = VerifyingKey::from_bytes(&pk).unwrap();
    match key.verify(&msg, &Signature::from_bytes(&sig)) {
        Ok(()) => {
            println!("valid");
            0
        }
        Err(e) => {
            println!("invalid: {e}");
            1
        }
    }
}

fn start_menu_link() -> PathBuf {
    PathBuf::from(env::var_os("APPDATA").unwrap())
        .join(r"Microsoft\Windows\Start Menu\Programs\StreamLoopSpike.lnk")
}

type Hkey = windows_sys::Win32::System::Registry::HKEY;

fn reg_set_str(key: Hkey, name: &str, val: &str) {
    use windows_sys::Win32::System::Registry::{RegSetValueExW, REG_SZ};
    let n = wide(OsStr::new(name));
    let v = wide(OsStr::new(val));
    let r = unsafe { RegSetValueExW(key, n.as_ptr(), 0, REG_SZ, v.as_ptr() as *const u8, (v.len() * 2) as u32) };
    assert_eq!(r, 0, "RegSetValueExW {name}: {r}");
}

fn reg_set_dword(key: Hkey, name: &str, val: u32) {
    use windows_sys::Win32::System::Registry::{RegSetValueExW, REG_DWORD};
    let n = wide(OsStr::new(name));
    let r = unsafe { RegSetValueExW(key, n.as_ptr(), 0, REG_DWORD, &val as *const u32 as *const u8, 4) };
    assert_eq!(r, 0, "RegSetValueExW {name}: {r}");
}

fn register() -> i32 {
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE,
    };

    let exe = env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    let mut key: Hkey = std::ptr::null_mut();
    let k = wide(OsStr::new(UNINSTALL_KEY));
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if r != 0 {
        eprintln!("RegCreateKeyExW: {r}");
        return 1;
    }
    reg_set_str(key, "DisplayName", "StreamLoopSpike");
    reg_set_str(key, "DisplayVersion", "0.0.0");
    reg_set_str(key, "Publisher", "StreamLoop spike");
    reg_set_str(key, "InstallLocation", &dir.display().to_string());
    reg_set_str(key, "DisplayIcon", &exe.display().to_string());
    reg_set_str(key, "UninstallString", &format!("\"{}\" unregister", exe.display()));
    reg_set_dword(key, "NoModify", 1);
    reg_set_dword(key, "NoRepair", 1);
    unsafe { RegCloseKey(key) };
    println!("registry written");

    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().expect("CoInitializeEx");
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).expect("ShellLink");
        let exe_w = wide(exe.as_os_str());
        link.SetPath(PCWSTR(exe_w.as_ptr())).expect("SetPath");
        let dir_w = wide(dir.as_os_str());
        link.SetWorkingDirectory(PCWSTR(dir_w.as_ptr())).expect("SetWorkingDirectory");
        let desc = wide(OsStr::new("StreamLoopSpike"));
        link.SetDescription(PCWSTR(desc.as_ptr())).expect("SetDescription");
        let file: IPersistFile = link.cast().expect("IPersistFile");
        let lnk = wide(start_menu_link().as_os_str());
        file.Save(PCWSTR(lnk.as_ptr()), true).expect("Save");
    }
    println!("link written: {}", start_menu_link().display());
    0
}

fn unregister() -> i32 {
    use windows_sys::Win32::System::Registry::{RegDeleteKeyW, HKEY_CURRENT_USER};
    let k = wide(OsStr::new(UNINSTALL_KEY));
    let r = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, k.as_ptr()) };
    println!("RegDeleteKeyW: {r}");
    println!("remove link: {:?}", std::fs::remove_file(start_menu_link()));
    0
}

fn remove_self(dir: &str) -> i32 {
    let exe = env::current_exe().unwrap();
    let copy = env::temp_dir().join(format!("r5-remove-self-{}.exe", std::process::id()));
    std::fs::copy(&exe, &copy).expect("copy self");
    Command::new(&copy)
        .args(["finish", "--finish", dir, "--wait", &std::process::id().to_string()])
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn copy");
    0
}

// Logs to %TEMP% because a detached process has no console to report on.
fn finish(dir: &str, pid: u32) -> i32 {
    let log = env::temp_dir().join("r5-remove-self.log");
    let mut out = String::new();
    match open(pid) {
        Ok(p) => {
            wait_exit(&p);
            out += &format!("waited for {pid}\n");
        }
        Err(_) => out += &format!("pid {pid} already gone\n"),
    }
    out += &format!("remove_dir_all: {:?}\n", std::fs::remove_dir_all(Path::new(dir)));
    let me = env::current_exe().unwrap();
    let cmd = format!("ping -n 3 127.0.0.1 >nul & del \"{}\"", me.display());
    out += &format!(
        "spawn cleanup: {:?}\n",
        Command::new("cmd.exe")
            .raw_arg("/d /c")
            .raw_arg(format!("\"{cmd}\""))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|c| c.id())
    );
    let _ = std::fs::write(log, out);
    0
}
