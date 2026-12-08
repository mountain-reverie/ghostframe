// SPDX-License-Identifier: AGPL-3.0-or-later
//! `gf_login`: the interactive sign-in that puts a joined node into a state
//! directory, so that `gf_server_new*` can start from it without an auth key.
//!
//! The sequence is `ghostframe-server login`'s `join`: the state directory is
//! created private, the state lock is held for the whole call, and the
//! `.joined` marker is written once the node is authorised. The marker is
//! not read by `gf_server_new*` (it relies on a non-interactive `up`), but
//! `ghostframe-server capture` refuses a directory without it, so writing it
//! keeps one state directory usable by both.

use std::convert::Infallible;
use std::ffi::{CStr, CString, c_char, c_void};
use std::io::Write;
use std::path::Path;

use ghostframe_lib::state_dir::{LockError, StateLock, ensure_private_dir, mark_joined};
use ghostframe_lib::{
    EnrollError, GhostbridgeConfig, GhostbridgeError, GhostbridgeHandle, LOGIN_URL_MACHINE_AUTH_RC,
    LOGIN_URL_TIMEOUT_RC, Tailnet, enroll,
};

use super::guarded;

// The negative codes are written `0 - n` so that cbindgen emits them in
// parentheses: a bare `#define X -1` breaks `a-X` in C.

/// `gf_login` result: the node is joined (signed in, or it already was) and
/// the state directory is ready for `gf_server_new*`.
pub const GF_LOGIN_OK: i32 = 0;
/// `gf_login` result: `options` is null, `struct_size` is too small, a string
/// is not UTF-8, `hostname` or `state_dir` is null or empty, or `on_url` is
/// NULL while `authkey` is empty. Nothing was touched.
pub const GF_LOGIN_INVALID_ARGUMENT: i32 = 0 - 1;
/// `gf_login` result: another process holds the state directory, such as
/// `ghostframe-server` running on it, or another `gf_login`. Retry once it is
/// gone. A server started with `gf_server_new*` does not take this lock today
/// (see `gf_login`).
pub const GF_LOGIN_STATE_IN_USE: i32 = 0 - 2;
/// `gf_login` result: the control server gave no sign-in URL within its
/// timeout (about 60 s). Check the network and `control_url`; `on_url` was
/// not called.
pub const GF_LOGIN_NO_SIGN_IN_URL: i32 = 0 - 3;
/// `gf_login` result: this node signed in during an earlier call (one that
/// was killed after the sign-in, say) and is still waiting for an
/// administrator to approve the device. Approve it in the admin console, then
/// call `gf_login` again. A first sign-in never returns this: the call waits
/// for the approval instead.
pub const GF_LOGIN_NEEDS_DEVICE_APPROVAL: i32 = 0 - 4;
/// `gf_login` result: the state directory cannot be used: it cannot be
/// created or locked, is not a directory, is not owned by the caller, or is
/// accessible to group or others. A directory made by `gf_login` is private.
pub const GF_LOGIN_STATE_DIR_UNUSABLE: i32 = 0 - 5;
/// `gf_login` result: any other failure. The likeliest causes are an
/// invalid, expired or already used auth key, and a failed write of the
/// `.joined` marker (the node is joined; calling again repairs it). The
/// details went to the log callback or to stderr.
pub const GF_LOGIN_FAILED: i32 = 0 - 6;

/// Receives the sign-in URL. `url` is a NUL-terminated string valid only
/// during the call.
pub type GfLoginUrlCallback =
    Option<unsafe extern "C" fn(user_data: *mut c_void, url: *const c_char)>;

/// Everything `gf_login` takes.
///
/// The struct grows by appending fields, as `GfServerOptions` does: set
/// `struct_size` to `sizeof(GfLoginOptions)` of the header you were built
/// against. A `struct_size` below the first version's size (the end of
/// `user_data`) is refused.
#[repr(C)]
pub struct GfLoginOptions {
    /// `sizeof(GfLoginOptions)` of the caller's header.
    pub struct_size: u32,
    /// The node name; UTF-8, non-null and non-empty. Use the one
    /// `gf_server_new*` will get.
    pub hostname: *const c_char,
    /// NULL or empty, to sign in interactively through `on_url` (recommended).
    /// A Tailscale auth key is discouraged and kept only for ABI
    /// compatibility: a reusable key can be replayed to register a device
    /// that the access rule admits as the owner's.
    pub authkey: *const c_char,
    /// The state directory; UTF-8, non-null and non-empty. Created, with its
    /// missing parents, with mode 0700 when missing. Use the one
    /// `gf_server_new*` will get.
    pub state_dir: *const c_char,
    /// The control server's URL (UTF-8), or NULL or empty for the default
    /// one, which is also what the `TS_CONTROL_URL` environment decides.
    /// `gf_server_new*` must get the same value, an empty one included, in
    /// the same environment.
    pub control_url: *const c_char,
    /// Required when `authkey` is empty.
    pub on_url: GfLoginUrlCallback,
    /// Passed back as the first argument of `on_url`.
    pub user_data: *mut c_void,
}

/// The size of `GfLoginOptions` in its first version: up to and including
/// `user_data`. Keep it fixed when a field is appended, and read the later
/// fields only when `struct_size` covers them.
const GF_LOGIN_OPTIONS_V1_SIZE: usize =
    std::mem::offset_of!(GfLoginOptions, user_data) + size_of::<*mut c_void>();

// Appending a field breaks this on purpose: change `==` to `<=` here, and
// read the new field only when `struct_size` reaches past it.
const _: () = assert!(GF_LOGIN_OPTIONS_V1_SIZE == size_of::<GfLoginOptions>());

type LoginUrlFn = unsafe extern "C" fn(*mut c_void, *const c_char);

/// `GfLoginOptions`, validated and copied.
struct LoginRequest {
    hostname: String,
    authkey: String,
    state_dir: String,
    control_url: String,
    on_url: Option<LoginUrlFn>,
    user_data: *mut c_void,
}

/// The string behind `p`, or `None` for null or invalid UTF-8.
///
/// # Safety
/// `p` must be null or a valid, NUL-terminated C string.
unsafe fn read_utf8(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: `p` is non-null, and the caller promised a valid C string.
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

/// As [`read_utf8`], but null reads as the empty string.
///
/// # Safety
/// As for [`read_utf8`].
unsafe fn read_utf8_or_empty(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return Some(String::new());
    }
    // SAFETY: `p` is non-null, and the caller promised a valid C string.
    unsafe { read_utf8(p) }
}

/// Validate and copy the caller's options; `None` when they are unusable.
/// Reads field by field through raw pointers, as `parse_options` does, since
/// the caller's struct may be shorter than this library's.
///
/// # Safety
/// `options` must be non-null and readable for its own `struct_size` bytes;
/// its string pointers must be null or valid C strings.
unsafe fn parse_login_options(options: *const GfLoginOptions) -> Option<LoginRequest> {
    // SAFETY: the caller promised `options` is non-null, aligned and readable
    // for `struct_size` bytes; `struct_size` is the first field, at offset 0.
    let struct_size = unsafe { std::ptr::addr_of!((*options).struct_size).read() };
    if usize::try_from(struct_size).map_or(true, |n| n < GF_LOGIN_OPTIONS_V1_SIZE) {
        return None;
    }
    // SAFETY: `struct_size` covers the first version of the struct, so every
    // field lies within the readable bytes. The caller promised the string
    // pointers are null or valid C strings; each is copied before returning.
    let (hostname, authkey, state_dir, control_url, on_url, user_data) = unsafe {
        (
            read_utf8(std::ptr::addr_of!((*options).hostname).read()),
            read_utf8_or_empty(std::ptr::addr_of!((*options).authkey).read()),
            read_utf8(std::ptr::addr_of!((*options).state_dir).read()),
            read_utf8_or_empty(std::ptr::addr_of!((*options).control_url).read()),
            std::ptr::addr_of!((*options).on_url).read(),
            std::ptr::addr_of!((*options).user_data).read(),
        )
    };
    let hostname = hostname.filter(|s| !s.is_empty())?;
    let state_dir = state_dir.filter(|s| !s.is_empty())?;
    let authkey = authkey?;
    let control_url = control_url?;
    if authkey.is_empty() && on_url.is_none() {
        return None;
    }
    Some(LoginRequest {
        hostname,
        authkey,
        state_dir,
        control_url,
        on_url,
        user_data,
    })
}

/// The `GF_LOGIN_*` code for a failed tailnet call.
fn tailnet_code(e: &GhostbridgeError) -> i32 {
    match e {
        GhostbridgeError::Ffi("gbridge_login_url", LOGIN_URL_TIMEOUT_RC) => GF_LOGIN_NO_SIGN_IN_URL,
        GhostbridgeError::Ffi("gbridge_login_url", LOGIN_URL_MACHINE_AUTH_RC) => {
            GF_LOGIN_NEEDS_DEVICE_APPROVAL
        }
        _ => GF_LOGIN_FAILED,
    }
}

/// Report a failure to the log callback and, as `start_server` does, to
/// stderr: an embedder may have installed no callback. Neither `detail` nor
/// the message may carry the sign-in URL or the auth key.
fn report(what: &str, detail: &dyn std::fmt::Display) {
    tracing::error!(error = %detail, "gf_login: {what}");
    // Not `eprintln!`, which panics on a closed stderr.
    let _ = writeln!(std::io::stderr(), "gf_login: {what}: {detail}");
}

/// The tsnet configuration of `gf_login`.
///
/// The Go side keeps logging to stderr (`quiet: false`): it is where the
/// reason a join failed is printed (a bad, expired or used auth key, a broken
/// state file), and a setup tool's user needs it. `redact_auth_urls` keeps the
/// sign-in URL, and anything shaped like one, out of that log: only `on_url`
/// sees it, the node gets it from tsnet's status, not from the log. The
/// redaction also routes the process-wide Go logger through the same filter,
/// and nothing undoes it.
fn login_config(req: &LoginRequest) -> GhostbridgeConfig {
    GhostbridgeConfig {
        hostname: req.hostname.clone(),
        authkey: req.authkey.clone(),
        state_dir: req.state_dir.clone(),
        control_url: req.control_url.clone(),
        quiet: false,
        non_interactive: false,
        redact_auth_urls: true,
    }
}

/// Hand the sign-in URL to the embedder's callback.
///
/// # Safety
/// `on_url` must be callable with `user_data` and a C string.
unsafe fn deliver_url(on_url: LoginUrlFn, user_data: *mut c_void, url: &str) {
    let Ok(url) = CString::new(url) else {
        unreachable!("the URL was read from a C string, so it has no NUL");
    };
    // SAFETY: the caller promised `on_url` is callable with `user_data` and a
    // C string; `url` is NUL-terminated and lives past the call.
    unsafe { on_url(user_data, url.as_ptr()) };
}

/// The join sequence of `gf_login`. `on_url` gets the sign-in URL.
fn login_with<T: Tailnet>(
    req: &LoginRequest,
    connect: impl FnOnce(&GhostbridgeConfig) -> Result<T, GhostbridgeError>,
    on_url: impl FnOnce(&str),
) -> i32 {
    let dir = Path::new(&req.state_dir);
    if let Err(e) = ensure_private_dir(dir) {
        report("state directory unusable", &e);
        return GF_LOGIN_STATE_DIR_UNUSABLE;
    }
    let _lock = match StateLock::acquire(dir) {
        Ok(lock) => lock,
        Err(e @ LockError::Busy { .. }) => {
            report("state directory in use", &e);
            return GF_LOGIN_STATE_IN_USE;
        }
        Err(e @ LockError::Io(_)) => {
            report("state directory unusable", &e);
            return GF_LOGIN_STATE_DIR_UNUSABLE;
        }
    };
    let config = login_config(req);
    let bridge = match connect(&config) {
        Ok(bridge) => bridge,
        Err(e) => {
            report("cannot start the tailnet node", &e);
            return GF_LOGIN_FAILED;
        }
    };
    match enroll(&bridge, !req.authkey.is_empty(), |url| {
        on_url(url);
        Ok::<(), Infallible>(())
    }) {
        Ok(_) => {}
        Err(EnrollError::Tailnet(e)) => {
            report("the node did not join", &e);
            return tailnet_code(&e);
        }
        Err(EnrollError::Url(never)) => match never {},
    }
    if let Err(e) = mark_joined(dir) {
        report("cannot record the join", &e);
        return GF_LOGIN_FAILED;
    }
    GF_LOGIN_OK
}

/// Sign this node in to the tailnet, so that `gf_server_new*` can start from
/// `state_dir` without an auth key. Returns `GF_LOGIN_OK` (0) once the node is
/// joined, including when it already was, or a negative `GF_LOGIN_*` code.
/// The details of a failure go to the log callback (`gf_log_set_callback`)
/// and, when none is installed, to stderr; the tailnet library's own
/// diagnostics, which hold the reason a join failed, go to stderr. Neither the
/// sign-in URL nor the auth key is ever logged.
///
/// It creates `state_dir`, with its missing parents, with mode 0700 if
/// missing, takes the state lock for the whole call, and writes the `.joined`
/// marker that `ghostframe-server` needs, so one directory serves both.
/// `hostname`, `state_dir` and `control_url` must be UTF-8.
///
/// Sign in interactively: leave `authkey` NULL or empty and the control
/// server is asked for a sign-in URL. (A non-empty `authkey` authorises the
/// node without a person; that is discouraged, see `GfLoginOptions.authkey`.) When there is one, `on_url` is
/// called exactly once with it, on the calling thread and before `gf_login`
/// returns, and the call then waits until a person has signed in at it. When
/// there is none the node is already authorised and `on_url` is not called.
/// The URL is valid only during the callback: show it, do not keep the
/// pointer. The callback must return promptly (the wait comes after it), must
/// not call back into this library, and must not unwind.
///
/// This call BLOCKS, for minutes when a person has to sign in, and the wait
/// includes an administrator's device approval, which has no time limit. Do
/// not call it on a thread that must stay responsive.
///
/// Use it from a separate setup process, one call at a time. It cannot be
/// cancelled: killing the process is the supported way, and is safe. The
/// kernel releases the lock, the state file is written atomically, and the
/// `.joined` marker is not written, so a later `gf_server_new*` fails until
/// `gf_login` has run again. Calling it in a process that runs, or will run,
/// a `gf_server_new*` server is unsupported: a second tsnet node in one
/// process does not get a working datapath, and the node settings are
/// process-wide.
///
/// Pass the same `hostname`, `state_dir` and `control_url` to
/// `gf_server_new*` afterwards, an empty `control_url` included (the same
/// `TS_CONTROL_URL` environment then applies to both). The state lock is
/// shared with `ghostframe-server`, so while one runs on `state_dir` the
/// other fails with `GF_LOGIN_STATE_IN_USE`. `gf_server_new*` does not take
/// that lock today.
///
/// `options->struct_size` must be the `sizeof(GfLoginOptions)` of the header
/// the caller was built against, as for `gf_server_new_with_options`. The
/// struct and its strings are copied during the call.
///
/// # Safety
/// `options` must be null or point to memory readable for
/// `options->struct_size` bytes, properly aligned and not written by another
/// thread during the call, whose string pointers are null or valid,
/// NUL-terminated C strings. `on_url`, when set, must be safe to call with
/// `user_data` and a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_login(options: *const GfLoginOptions) -> i32 {
    if options.is_null() {
        return GF_LOGIN_INVALID_ARGUMENT;
    }
    guarded(GF_LOGIN_FAILED, || {
        // SAFETY: `options` was checked non-null above, and the caller
        // promised the rest, which is `parse_login_options`'s requirement.
        let Some(req) = (unsafe { parse_login_options(options) }) else {
            return GF_LOGIN_INVALID_ARGUMENT;
        };
        login_with(&req, GhostbridgeHandle::connect, |url| {
            let Some(on_url) = req.on_url else {
                unreachable!("parse_login_options requires on_url without an auth key");
            };
            // SAFETY: the caller promised `on_url` is callable with
            // `user_data` and a C string.
            unsafe { deliver_url(on_url, req.user_data, url) };
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh directory name under the system temp dir, not yet created.
    fn scratch(label: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "gf-login-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    fn request(state_dir: &Path, authkey: &str) -> LoginRequest {
        LoginRequest {
            hostname: "host".into(),
            authkey: authkey.into(),
            state_dir: state_dir.to_string_lossy().into_owned(),
            control_url: String::new(),
            on_url: None,
            user_data: std::ptr::null_mut(),
        }
    }

    #[derive(Default)]
    struct Fake {
        dir: PathBuf,
        url: Option<String>,
        url_rc: Option<i32>,
        up_rc: Option<i32>,
        panic_in_up: bool,
        events: RefCell<Vec<&'static str>>,
        up_saw_lock_busy: RefCell<bool>,
    }

    impl Tailnet for &Fake {
        fn up(&self) -> Result<(), GhostbridgeError> {
            self.events.borrow_mut().push("up");
            *self.up_saw_lock_busy.borrow_mut() =
                matches!(StateLock::acquire(&self.dir), Err(LockError::Busy { .. }));
            assert!(!self.panic_in_up, "injected");
            match self.up_rc {
                Some(rc) => Err(GhostbridgeError::Ffi("gbridge_up", rc)),
                None => Ok(()),
            }
        }
        fn login_url(&self) -> Result<Option<String>, GhostbridgeError> {
            self.events.borrow_mut().push("login_url");
            match self.url_rc {
                Some(rc) => Err(GhostbridgeError::Ffi("gbridge_login_url", rc)),
                None => Ok(self.url.clone()),
            }
        }
        fn logout(&self) -> Result<(), GhostbridgeError> {
            unreachable!("gf_login never logs out")
        }
    }

    struct Run {
        code: i32,
        urls: Vec<String>,
        config: Option<(String, String, bool, bool, bool)>,
    }

    fn run(dir: &Path, authkey: &str, f: &Fake) -> Run {
        let urls = RefCell::new(Vec::new());
        let config = RefCell::new(None);
        let code = login_with(
            &request(dir, authkey),
            |c: &GhostbridgeConfig| {
                *config.borrow_mut() = Some((
                    c.hostname.clone(),
                    c.authkey.clone(),
                    c.quiet,
                    c.non_interactive,
                    c.redact_auth_urls,
                ));
                Ok(f)
            },
            |url| {
                f.events.borrow_mut().push("on_url");
                urls.borrow_mut().push(url.to_owned());
            },
        );
        Run {
            code,
            urls: urls.into_inner(),
            config: config.into_inner(),
        }
    }

    fn fake(dir: &Path) -> Fake {
        Fake {
            dir: dir.to_path_buf(),
            ..Fake::default()
        }
    }

    fn joined(dir: &Path) -> bool {
        dir.join(ghostframe_lib::state_dir::JOINED_FILE).exists()
    }

    fn lock_is_free(dir: &Path) -> bool {
        StateLock::acquire(dir).is_ok()
    }

    #[test]
    fn an_auth_key_only_brings_the_node_up() {
        let dir = scratch("key");
        let f = fake(&dir);
        let r = run(&dir, "tskey-x", &f);
        assert_eq!(r.code, GF_LOGIN_OK);
        assert_eq!(*f.events.borrow(), ["up"]);
        assert!(r.urls.is_empty());
        let (hostname, authkey, quiet, non_interactive, redact) = r.config.unwrap();
        assert_eq!((hostname.as_str(), authkey.as_str()), ("host", "tskey-x"));
        // The Go log stays on stderr for the reason of a failed join, and
        // the sign-in URL stays out of it.
        assert!(!quiet && !non_interactive && redact);
        assert!(joined(&dir));
        assert!(lock_is_free(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_url_reaches_the_callback_once_before_up_with_the_lock_held() {
        let dir = scratch("url");
        let f = Fake {
            url: Some("https://login.example/a/1".into()),
            ..fake(&dir)
        };
        let r = run(&dir, "", &f);
        assert_eq!(r.code, GF_LOGIN_OK);
        assert_eq!(r.urls, ["https://login.example/a/1"]);
        assert_eq!(*f.events.borrow(), ["login_url", "on_url", "up"]);
        assert!(*f.up_saw_lock_busy.borrow(), "the lock must be held in up");
        assert!(joined(&dir));
        assert!(lock_is_free(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_already_authorised_node_gets_no_callback() {
        let dir = scratch("already");
        let f = fake(&dir);
        let r = run(&dir, "", &f);
        assert_eq!(r.code, GF_LOGIN_OK);
        assert!(r.urls.is_empty());
        assert_eq!(*f.events.borrow(), ["login_url"]);
        assert!(joined(&dir));
        assert!(lock_is_free(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_state_dir_is_created_private() {
        let dir = scratch("private").join("a/b");
        let r = run(&dir, "tskey-x", &fake(&dir));
        assert_eq!(r.code, GF_LOGIN_OK);
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "{mode:o}");
        assert_eq!(mode & 0o700, 0o700, "{mode:o}");
        std::fs::remove_dir_all(dir.parent().unwrap().parent().unwrap()).ok();
    }

    #[test]
    fn a_held_lock_fails_before_the_node_starts() {
        let dir = scratch("busy");
        ensure_private_dir(&dir).unwrap();
        let held = StateLock::acquire(&dir).unwrap();
        let f = fake(&dir);
        let r = run(&dir, "tskey-x", &f);
        assert_eq!(r.code, GF_LOGIN_STATE_IN_USE);
        assert!(r.config.is_none(), "connect must not run");
        assert!(!joined(&dir));
        drop(held);
        assert!(lock_is_free(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_loose_state_dir_is_unusable() {
        let dir = scratch("loose");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = run(&dir, "tskey-x", &fake(&dir));
        assert_eq!(r.code, GF_LOGIN_STATE_DIR_UNUSABLE);
        assert!(r.config.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tailnet_failures_have_their_own_codes_and_leave_nothing_joined() {
        for (url_rc, up_rc, want) in [
            (Some(-6), None, GF_LOGIN_NO_SIGN_IN_URL),
            (Some(-8), None, GF_LOGIN_NEEDS_DEVICE_APPROVAL),
            (Some(-2), None, GF_LOGIN_FAILED),
            (None, Some(-3), GF_LOGIN_FAILED),
        ] {
            let dir = scratch("fail");
            let f = Fake {
                url: Some("https://login.example/a".into()),
                url_rc,
                up_rc,
                ..fake(&dir)
            };
            let r = run(&dir, "", &f);
            assert_eq!(r.code, want, "{url_rc:?} {up_rc:?}");
            assert!(!joined(&dir));
            assert!(lock_is_free(&dir));
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn a_failed_connect_is_a_failure_and_leaves_nothing_joined() {
        let dir = scratch("connect");
        let code = login_with(
            &request(&dir, "tskey-x"),
            |_: &GhostbridgeConfig| -> Result<&Fake, _> {
                Err(GhostbridgeError::Ffi("gbridge_new", -1))
            },
            |_| {},
        );
        assert_eq!(code, GF_LOGIN_FAILED);
        assert!(lock_is_free(&dir));
        assert!(!joined(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_marker_that_cannot_be_written_is_a_failure() {
        let dir = scratch("marker");
        ensure_private_dir(&dir).unwrap();
        let marker = dir.join(ghostframe_lib::state_dir::JOINED_FILE);
        std::fs::create_dir(&marker).unwrap();
        let f = fake(&dir);
        let r = run(&dir, "tskey-x", &f);
        assert_eq!(r.code, GF_LOGIN_FAILED);
        assert!(marker.is_dir());
        assert!(lock_is_free(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// What `recording_callback` saw: the `user_data` and the string.
    type Seen = std::sync::Mutex<Vec<(usize, String)>>;

    unsafe extern "C" fn recording_callback(user_data: *mut c_void, url: *const c_char) {
        // SAFETY: the tests pass a `&Seen` as `user_data`, and `deliver_url`
        // passes a NUL-terminated string valid during the call.
        let (seen, url) = unsafe { (&*user_data.cast::<Seen>(), CStr::from_ptr(url)) };
        seen.lock()
            .unwrap()
            .push((user_data as usize, url.to_str().unwrap().to_owned()));
    }

    #[test]
    fn the_url_reaches_the_c_callback_with_the_user_data() {
        let seen = Seen::default();
        let user_data = std::ptr::from_ref(&seen).cast_mut().cast::<c_void>();
        // SAFETY: `recording_callback` accepts any `user_data` that is a
        // `&Seen`, which this is.
        unsafe { deliver_url(recording_callback, user_data, "https://login.example/a/1") };
        assert_eq!(
            *seen.lock().unwrap(),
            [(user_data as usize, "https://login.example/a/1".to_owned())]
        );
    }

    #[test]
    fn a_panic_is_caught_at_the_boundary_and_releases_the_lock() {
        let dir = scratch("panic");
        let f = Fake {
            panic_in_up: true,
            ..fake(&dir)
        };
        let code = guarded(GF_LOGIN_FAILED, || run(&dir, "tskey-x", &f).code);
        assert_eq!(code, GF_LOGIN_FAILED);
        assert!(lock_is_free(&dir));
        assert!(!joined(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    unsafe extern "C" fn no_url(_: *mut c_void, _: *const c_char) {}

    fn options(
        hostname: *const c_char,
        authkey: *const c_char,
        state_dir: *const c_char,
        on_url: GfLoginUrlCallback,
    ) -> GfLoginOptions {
        GfLoginOptions {
            struct_size: size_of::<GfLoginOptions>() as u32,
            hostname,
            authkey,
            state_dir,
            control_url: std::ptr::null(),
            on_url,
            user_data: std::ptr::null_mut(),
        }
    }

    fn call(o: &GfLoginOptions) -> i32 {
        // SAFETY: `o` is a complete, aligned `GfLoginOptions` whose string
        // pointers are null or C string literals, as `gf_login` requires.
        unsafe { gf_login(o) }
    }

    #[test]
    fn the_entry_point_refuses_unusable_arguments_before_touching_anything() {
        // SAFETY: a null `options` is the documented invalid argument.
        let null_code = unsafe { gf_login(std::ptr::null()) };
        assert_eq!(null_code, GF_LOGIN_INVALID_ARGUMENT);

        let dir = scratch("args");
        let dir_c = CString::new(dir.to_string_lossy().into_owned()).unwrap();
        let host = c"host".as_ptr();
        let none: GfLoginUrlCallback = None;
        let some: GfLoginUrlCallback = Some(no_url);
        let bad_utf8 = c"\xff".as_ptr();

        let mut small = options(host, c"".as_ptr(), dir_c.as_ptr(), some);
        small.struct_size = (GF_LOGIN_OPTIONS_V1_SIZE - 1) as u32;
        let cases = [
            small,
            options(std::ptr::null(), c"k".as_ptr(), dir_c.as_ptr(), some),
            options(c"".as_ptr(), c"k".as_ptr(), dir_c.as_ptr(), some),
            options(host, c"k".as_ptr(), std::ptr::null(), some),
            options(host, c"k".as_ptr(), c"".as_ptr(), some),
            options(bad_utf8, c"k".as_ptr(), dir_c.as_ptr(), some),
            options(host, bad_utf8, dir_c.as_ptr(), some),
            options(host, c"k".as_ptr(), bad_utf8, some),
            options(host, std::ptr::null(), dir_c.as_ptr(), none),
            options(host, c"".as_ptr(), dir_c.as_ptr(), none),
        ];
        for (i, o) in cases.iter().enumerate() {
            assert_eq!(call(o), GF_LOGIN_INVALID_ARGUMENT, "case {i}");
        }
        assert!(
            !dir.exists(),
            "invalid arguments must not create the state dir"
        );
    }

    #[test]
    fn the_entry_point_reports_a_busy_state_dir_without_starting_a_node() {
        let dir = scratch("entry-busy");
        ensure_private_dir(&dir).unwrap();
        let _held = StateLock::acquire(&dir).unwrap();
        let dir_c = CString::new(dir.to_string_lossy().into_owned()).unwrap();
        let o = options(c"host".as_ptr(), c"tskey-x".as_ptr(), dir_c.as_ptr(), None);
        assert_eq!(call(&o), GF_LOGIN_STATE_IN_USE);
        drop(_held);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_larger_struct_than_this_library_knows_is_accepted() {
        let dir = scratch("larger");
        let dir_c = CString::new(dir.to_string_lossy().into_owned()).unwrap();
        let mut o = options(c"host".as_ptr(), c"".as_ptr(), dir_c.as_ptr(), Some(no_url));
        o.struct_size += 8;
        // SAFETY: `o` outlives the call and its strings are valid.
        let req = unsafe { parse_login_options(&o) };
        assert!(req.is_some());
    }
}
