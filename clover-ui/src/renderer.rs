//! Choose one renderer per process. Winit forbids a second event loop. A failed
//! first native presentation may retry Glow once, only after this process exits.
use std::{path::Path, process::Command};

use windows::Win32::{
    Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, WaitForSingleObject,
    },
};

const MODE: &str = "CLOVER_UI_RENDERER";
const PARENT: &str = "CLOVER_INTERNAL_GLOW_PARENT";
const RESTART_PARENT: &str = "CLOVER_INTERNAL_RESTART_PARENT";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    Auto,
    Native,
    Glow,
}
impl Mode {
    fn parse(value: Option<&str>) -> Self {
        match value {
            None | Some("" | "auto") => Self::Auto,
            Some("native") => Self::Native,
            // Preserve the old fallback for unrecognised values and both GL spellings.
            Some(_) => Self::Glow,
        }
    }
    pub(super) fn current() -> Self {
        Self::parse(std::env::var(MODE).ok().as_deref())
    }
}

#[derive(Debug)]
pub(super) enum NativeError {
    Startup(String),
    Running(String),
}
#[derive(PartialEq, Eq, Debug)]
pub(super) enum Next {
    Exit,
    RetryGlow(String),
}

pub(super) fn run(
    mode: Mode,
    native: impl FnOnce() -> Result<(), NativeError>,
    glow: impl FnOnce() -> Result<(), String>,
) -> Result<Next, String> {
    if mode == Mode::Glow {
        return glow().map(|()| Next::Exit);
    }
    match native() {
        Ok(()) => Ok(Next::Exit),
        Err(NativeError::Startup(e)) if mode == Mode::Auto => Ok(Next::RetryGlow(e)),
        Err(NativeError::Startup(e) | NativeError::Running(e)) => Err(e),
    }
}

fn created(process: HANDLE) -> Result<u64, String> {
    let (mut birth, mut end, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe { GetProcessTimes(process, &mut birth, &mut end, &mut kernel, &mut user) }
        .map_err(|e| e.to_string())?;
    Ok((u64::from(birth.dwHighDateTime) << 32) | u64::from(birth.dwLowDateTime))
}

fn recovery_command(
    exe: &Path,
    args: impl Iterator<Item = std::ffi::OsString>,
    identity: &str,
) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(args).env(MODE, "gl").env(PARENT, identity);
    cmd
}

pub(super) fn retry_glow() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let identity = format!(
        "{}:{}",
        std::process::id(),
        created(unsafe { GetCurrentProcess() })?
    );
    // Dropping Child does not wait: the child waits for *us*. Do not use a shell.
    recovery_command(&exe, std::env::args_os().skip(1), &identity)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// After an in-place update, launch the freshly installed build and let this
/// process exit. The child waits for our PID to disappear before it opens the
/// loopback port, so it starts the new engine right away.
#[cfg(all(feature = "portable", target_arch = "x86_64"))]
pub(super) fn restart_after_update() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let identity = format!(
        "{}:{}",
        std::process::id(),
        created(unsafe { GetCurrentProcess() })?
    );
    Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env_remove(PARENT)
        .env(RESTART_PARENT, identity)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub(super) fn wait_for_previous(mode: Mode) -> Result<(), String> {
    if let Some(key) = std::env::var_os(RESTART_PARENT) {
        return wait_for_parent(&key);
    }
    let Some(key) = std::env::var_os(PARENT) else {
        return Ok(());
    };
    if mode != Mode::Glow {
        return Err("Invalid Clover renderer recovery mode".into());
    }
    wait_for_parent(&key)
}

fn wait_for_parent(key: &std::ffi::OsStr) -> Result<(), String> {
    let (pid, birth) = key
        .to_str()
        .and_then(|v| v.split_once(':'))
        .and_then(|(p, b)| Some((p.parse::<u32>().ok()?, b.parse::<u64>().ok()?)))
        .ok_or("Invalid Clover renderer recovery identity")?;
    if pid == 0 || pid == std::process::id() {
        return Err("Invalid Clover renderer recovery parent".into());
    }
    let handle = match unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    } {
        Ok(h) => h,
        Err(e) if e.code() == windows::core::HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) => {
            return Ok(());
        } // already exited
        Err(e) => return Err(e.to_string()),
    };
    let result = created(handle).and_then(|actual| {
        if actual != birth {
            return Ok(());
        } // PID was reused: our parent is gone.
        match unsafe { WaitForSingleObject(handle, 15_000) } {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => {
                Err("Clover recovery parent did not exit; not starting a second engine".into())
            }
            _ => Err(std::io::Error::last_os_error().to_string()),
        }
    });
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_child_waits_for_the_original_loopback_owner() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("clover-renderer-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "renderer::tests::loopback_recovery_fixture",
                "--nocapture",
            ])
            .env_remove(MODE)
            .env_remove(PARENT)
            .env("CLOVER_QA_RECOVERY_DIR", &dir)
            .output()
            .unwrap();
        // The parent returning does not itself mean the recovery process has
        // finished, regardless of how the test runner inherited stdout.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while child.status.success()
            && !dir.join("ready").exists()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let result = std::fs::read_to_string(dir.join("ready"));
        for name in ["port", "started", "ready"] {
            let _ = std::fs::remove_file(dir.join(name));
        }
        let _ = std::fs::remove_dir(&dir);
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert_eq!(result.unwrap(), "gl owns the same port");
    }

    #[test]
    #[ignore = "subprocess fixture: isolated loopback, no personal config or UI"]
    fn loopback_recovery_fixture() {
        let Some(dir) = std::env::var_os("CLOVER_QA_RECOVERY_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        match Mode::current() {
            Mode::Auto => {
                let listener =
                    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
                std::fs::write(dir.join("port"), listener.local_addr().unwrap().to_string())
                    .unwrap();
                assert!(matches!(
                    run(
                        Mode::Auto,
                        || Err(NativeError::Startup("injected before first frame".into())),
                        || panic!()
                    ),
                    Ok(Next::RetryGlow(_))
                ));
                retry_glow().unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
                while !dir.join("started").exists() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                assert!(
                    dir.join("started").exists(),
                    "recovery process did not start"
                );
                // The child has started, but we are still holding its port.
                std::thread::sleep(std::time::Duration::from_millis(130));
                assert!(!dir.join("ready").exists());
                drop(listener);
            }
            Mode::Glow => {
                std::fs::write(dir.join("started"), b"child").unwrap();
                wait_for_previous(Mode::Glow).unwrap();
                let endpoint = std::fs::read_to_string(dir.join("port")).unwrap();
                let _listener = std::net::TcpListener::bind(endpoint).unwrap();
                std::fs::write(dir.join("ready"), b"gl owns the same port").unwrap();
            }
            Mode::Native => panic!("recursive native retry"),
        }
    }

    #[test]
    fn normal_launch_is_native_and_gl_is_explicit() {
        for value in [None, Some(""), Some("auto"), Some("native")] {
            assert_eq!(
                run(Mode::parse(value), || Ok(()), || panic!("unexpected GL")).unwrap(),
                Next::Exit
            );
        }
        for value in ["gl", "glow", "unknown"] {
            assert_eq!(
                run(
                    Mode::parse(Some(value)),
                    || panic!("unexpected native"),
                    || Ok(())
                )
                .unwrap(),
                Next::Exit
            );
        }
    }
    #[test]
    fn only_a_first_native_startup_failure_can_restart() {
        let error = || Err(NativeError::Startup("first frame".into()));
        assert_eq!(
            run(Mode::Auto, error, || panic!()).unwrap(),
            Next::RetryGlow("first frame".into())
        );
        assert!(run(Mode::Native, error, || panic!()).is_err());
        assert!(
            run(
                Mode::Auto,
                || Err(NativeError::Running("later".into())),
                || panic!()
            )
            .is_err()
        );
        assert!(
            run(
                Mode::Glow,
                || panic!("recursive fallback"),
                || Err("GL also failed".into())
            )
            .is_err()
        );
        let cmd = recovery_command(
            Path::new("clover.exe"),
            [std::ffi::OsString::from("--existing-arg")].into_iter(),
            "123:456",
        );
        let vars = cmd.get_envs().collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            vars[std::ffi::OsStr::new(MODE)],
            Some(std::ffi::OsStr::new("gl"))
        );
        assert_eq!(
            vars[std::ffi::OsStr::new(PARENT)],
            Some(std::ffi::OsStr::new("123:456"))
        );
        assert_eq!(
            cmd.get_args().next(),
            Some(std::ffi::OsStr::new("--existing-arg"))
        );
    }
}
