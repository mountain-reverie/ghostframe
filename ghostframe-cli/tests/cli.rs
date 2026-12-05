// SPDX-License-Identifier: MIT OR Apache-2.0
use clap::Parser;
use ghostframe_cli::chord::Prefix;
use ghostframe_cli::cli::{Cli, Command, parse_prefix};

#[test]
fn connect_defaults_to_443_and_the_safe_prefix() {
    let c = Cli::parse_from(["ghostframe", "connect", "host"]);
    match c.cmd {
        Command::Connect {
            port, chord_prefix, ..
        } => {
            assert_eq!(port, 443);
            assert_eq!(chord_prefix, "ctrl-alt-b");
        }
        _ => panic!("wrong subcommand"),
    }
}

#[test]
fn both_prefixes_parse() {
    assert_eq!(parse_prefix("ctrl-alt-b").unwrap(), Prefix::CtrlAltB);
    assert_eq!(parse_prefix("super-b").unwrap(), Prefix::SuperB);
}

#[test]
fn an_unknown_chord_prefix_is_rejected_at_parse_time() {
    // Better a clear error than a window whose chord silently never fires.
    let err = parse_prefix("meta-q").expect_err("must reject");
    assert!(
        err.contains("meta-q"),
        "error should name the bad value: {err}"
    );
}

#[test]
fn login_takes_a_custom_control_plane_and_key_file() {
    let c = Cli::parse_from([
        "ghostframe",
        "login",
        "--authkey-file",
        "/run/key",
        "--login-server",
        "http://headscale:8080",
    ]);
    match c.cmd {
        Command::Login {
            authkey_stdin,
            authkey_file,
            login_server,
            ..
        } => {
            assert!(!authkey_stdin);
            assert_eq!(
                authkey_file.as_deref(),
                Some(std::path::Path::new("/run/key"))
            );
            assert_eq!(login_server.as_deref(), Some("http://headscale:8080"));
        }
        _ => panic!("wrong subcommand"),
    }
}

/// The secret must never be accepted on argv, where /proc exposes it.
#[test]
fn login_rejects_an_authkey_on_argv() {
    assert!(Cli::try_parse_from(["ghostframe", "login", "--authkey", "tskey-abc"]).is_err());
    assert!(Cli::try_parse_from(["ghostframe", "login", "--authkey=tskey-abc"]).is_err());
}

#[test]
fn stdin_and_file_are_mutually_exclusive() {
    assert!(
        Cli::try_parse_from([
            "ghostframe",
            "login",
            "--authkey-stdin",
            "--authkey-file",
            "/k"
        ])
        .is_err()
    );
}

#[test]
fn authkey_line_is_trimmed_and_empty_is_an_error() {
    use ghostframe_cli::cli::read_authkey_line;
    assert_eq!(
        read_authkey_line(&mut "  tskey-abc \nsecond\n".as_bytes()).unwrap(),
        "tskey-abc"
    );
    assert!(read_authkey_line(&mut "".as_bytes()).is_err());
    assert!(read_authkey_line(&mut "  \n".as_bytes()).is_err());
}

#[test]
fn authkey_file_must_be_private() {
    use ghostframe_cli::cli::read_authkey_file;
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("gf-authkey-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("key");
    std::fs::write(&p, "tskey-file\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_authkey_file(&p).unwrap_err().contains("chmod 600"));
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(read_authkey_file(&p).unwrap(), "tskey-file");
    assert!(read_authkey_file(&dir.join("missing")).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn connect_requires_a_host() {
    // A bare `connect` must fail at parse time, not dial an empty host.
    assert!(Cli::try_parse_from(["ghostframe", "connect"]).is_err());
}

#[test]
fn input_script_needs_headless() {
    let c = Cli::parse_from([
        "ghostframe",
        "connect",
        "host",
        "--headless",
        "--input-script",
        "/tmp/script",
    ]);
    match c.cmd {
        Command::Connect { input_script, .. } => {
            assert_eq!(
                input_script.as_deref(),
                Some(std::path::Path::new("/tmp/script"))
            );
        }
        _ => panic!("wrong subcommand"),
    }
    // A script with a window open has no defined meaning: refuse it.
    assert!(
        Cli::try_parse_from([
            "ghostframe",
            "connect",
            "host",
            "--input-script",
            "/tmp/script"
        ])
        .is_err()
    );
}

/// `login --authkey-stdin` turns echo off for the prompt. A Ctrl-C used to kill
/// the process before the terminal was restored, leaving the user's shell
/// typing blind. Runs the real binary on a pseudo-terminal, interrupts it at
/// the prompt, and reads the terminal's flags back.
#[test]
fn termios_restored_on_sigint() {
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty writes two fds; every call below is on fds owned here.
    unsafe {
        assert_eq!(
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null()
            ),
            0,
            "openpty"
        );
    }
    let echo_on = |fd: i32| -> bool {
        // SAFETY: termios is plain data; `fd` is the pty master, open here.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(fd, &mut t), 0, "tcgetattr");
            t.c_lflag & libc::ECHO != 0
        }
    };
    assert!(echo_on(master), "a fresh pty echoes");

    let state = std::env::temp_dir().join(format!("gf-cli-pty-{}", std::process::id()));
    std::fs::create_dir_all(&state).unwrap();
    // The child gets its own copy of the slave; ours keeps the terminal alive
    // after the child is gone, so its flags can still be read.
    // SAFETY: `dup` of an fd opened above; the new fd is owned by the `File`.
    let child_stdin = unsafe { std::fs::File::from_raw_fd(libc::dup(slave)) };
    let mut child = Command::new(env!("CARGO_BIN_EXE_ghostframe"))
        .args(["login", "--authkey-stdin"])
        .env("XDG_STATE_HOME", &state)
        .stdin(Stdio::from(child_stdin))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ghostframe");

    // Echo going off is the proof that the prompt is up and the signal
    // handlers are in place: signalling earlier would test nothing.
    let deadline = Instant::now() + Duration::from_secs(20);
    while echo_on(master) {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the prompt never turned echo off");
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // SAFETY: signalling the child spawned above.
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let status = child.wait().expect("wait");
    assert_eq!(
        status.signal(),
        Some(libc::SIGINT),
        "the interrupt must still end the process, by the signal: {status:?}"
    );
    assert!(echo_on(master), "echo was left off after Ctrl-C");

    // SAFETY: closing the fds opened above.
    unsafe {
        libc::close(master);
        libc::close(slave);
    }
    std::fs::remove_dir_all(&state).ok();
}
