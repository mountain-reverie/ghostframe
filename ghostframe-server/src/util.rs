// SPDX-License-Identifier: AGPL-3.0-or-later
//! Small helpers shared by the capture backends and `main`.

/// Read CLOCK_MONOTONIC and return the value as nanoseconds.
///
/// Stamps capture completion for the bench telemetry; both capture backends
/// must use the same clock for the numbers to be comparable.
pub(crate) fn monotonic_now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime is async-signal-safe and writes only to the
    // caller-owned timespec. CLOCK_MONOTONIC is always available on Linux.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
}

/// This machine's host name, for the default tsnet node name.
pub(crate) fn system_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `buf.len()` bytes into `buf`.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// The effective user's passwd entry: login name and home directory.
pub(crate) struct Passwd {
    pub name: String,
    pub home: String,
}

/// The effective user's passwd entry. Used to check `HOME` and to name the
/// user; never to derive a path to write under.
pub(crate) fn current_passwd() -> Option<Passwd> {
    // SAFETY: getpwuid returns NULL or a pointer to static storage that stays
    // valid until the next getpw* call; both strings are copied out before any.
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        if pw.is_null() || (*pw).pw_name.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        let s = |p: *const libc::c_char| std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned();
        Some(Passwd {
            name: s((*pw).pw_name),
            home: s((*pw).pw_dir),
        })
    }
}

/// Ignore SIGHUP for the rest of the process: `install` may stop the very
/// session it was started from.
pub(crate) fn ignore_sighup() {
    // SAFETY: installing SIG_IGN for a standard signal has no preconditions.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

/// The effective uid.
pub(crate) fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Create (mode 0700) or validate the tsnet state directory. Lives in
/// `ghostframe-tsnet` so the native client's CLI applies the same check.
pub(crate) use ghostframe_tsnet::state_dir::ensure_private_dir;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_username_is_the_owner_of_this_process() {
        let id = std::process::Command::new("id")
            .arg("-un")
            .output()
            .unwrap();
        let want = String::from_utf8(id.stdout).unwrap();
        assert_eq!(
            current_passwd().map(|p| p.name).as_deref(),
            Some(want.trim())
        );
    }

    #[test]
    fn system_hostname_matches_the_kernel() {
        let kernel = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        assert_eq!(system_hostname().as_deref(), Some(kernel.trim()));
    }

    #[test]
    fn monotonic_clock_is_nonzero_and_nondecreasing() {
        let a = monotonic_now_ns();
        let b = monotonic_now_ns();
        assert!(a > 0);
        assert!(b >= a);
    }
}
