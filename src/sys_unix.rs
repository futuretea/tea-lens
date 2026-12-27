//! Single audited OS FFI boundary for process security and detachment primitives
//! (`geteuid`, `setsid`, `umask` on Unix; `SetHandleInformation` + process-group detachment on Windows).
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

/// Clear `HANDLE_FLAG_INHERIT` on the current process's standard I/O handles and detach the child
/// process group on Windows before spawning the background daemon.
///
/// Rust's `std::process::Command` invokes `CreateProcessW` with `bInheritHandles = TRUE` without
/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, so a detached daemon otherwise inherits the CLI's parent
/// `stdout`/`stderr` pipes and prevents callers capturing CLI output from observing EOF.
#[cfg(windows)]
pub fn configure_detached_windows(cmd: &mut std::process::Command) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;

    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(h_object: *mut c_void, dw_mask: u32, dw_flags: u32) -> i32;
    }

    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            // SAFETY: `handle` is a live standard I/O handle borrowed from `std::io`, verified
            // non-null and not `INVALID_HANDLE_VALUE`. Clearing `HANDLE_FLAG_INHERIT` does not
            // close or invalidate the handle.
            unsafe {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }

    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
}
