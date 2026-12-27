//! Single audited Unix FFI boundary for process security primitives (`geteuid`, `setsid`, `umask`).
//! Every other file under `src/` enforces zero `unsafe` via `tea-guard.yaml` (`safety/no-unsafe`).

#[cfg(unix)]
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
type PosixModeT = u16;

#[cfg(unix)]
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
type PosixModeT = u32;

/// Return the effective UID of the current process.
#[cfg(unix)]
pub fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

/// Restrict process umask to `0o077` so sockets, PID, lock, and log files are created owner-only.
#[cfg(unix)]
pub fn restrict_process_umask() {
    unsafe extern "C" {
        fn umask(mask: PosixModeT) -> PosixModeT;
    }
    unsafe {
        umask(0o077);
    }
}

/// Detach a child process into a new session so terminal SIGHUP/SIGINT never kills the shared daemon.
#[cfg(unix)]
pub fn configure_detached_session(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe {
        cmd.pre_exec(|| {
            let _ = setsid();
            Ok(())
        });
    }
}
