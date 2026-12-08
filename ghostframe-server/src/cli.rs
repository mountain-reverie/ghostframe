// SPDX-License-Identifier: AGPL-3.0-or-later
//! The command line: `ghostframe-server <command>`.

#[derive(Debug, clap::Parser)]
#[command(
    name = "ghostframe-server",
    version,
    about = "Serve this user's X session to ghostframe clients over a Tailscale tailnet",
    after_help = "H.264: GHOSTFRAME_H264_BACKEND=auto|vaapi|openh264 picks the encoder \
        (auto: VA-API when the machine has it, else the OpenH264 library if installed; \
        vaapi never loads it). With neither, or past OpenH264's 1920x1080 at 30 fps with no \
        VA-API, the session stays on the lossless tile codec. OpenH264 Video Codec provided by Cisco Systems, Inc. \
        Cisco's patent grant covers only the binary Cisco distributes; a distribution-built \
        library carries none, and patent licensing is the operator's. See NOTICE."
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, PartialEq, Eq, clap::Subcommand)]
pub(crate) enum Command {
    /// Install this binary, its systemd user unit and an autostart entry
    /// for the current user, and remove what the old root installer left.
    Install {
        /// Replace a different ~/.local/bin/ghostframe-server.
        #[arg(long)]
        force: bool,
        /// Largest resolution a client may set, `WIDTHxHEIGHT`, or `none`.
        /// Without it a reinstall keeps the installed unit's setting; a first
        /// install uses 1920x1080.
        #[arg(long, value_name = "WxH|none", value_parser = parse_max_resolution)]
        max_resolution: Option<MaxResolution>,
        /// The X display the service captures, a local `:N` or `:N.S`.
        /// Without it `install` records this shell's DISPLAY (run it from
        /// your desktop session); failing that a reinstall keeps the
        /// installed unit's, and a first install uses :0.
        #[arg(long, value_name = ":N", value_parser = parse_display)]
        display: Option<String>,
    },
    /// Remove what `install` wrote. Keeps the tailnet state (see `logout`).
    Uninstall,
    /// Join the tailnet: print a sign-in URL and wait until the node is
    /// authorised. Open the URL in any browser, on any device. Auth keys are
    /// not accepted (TS_AUTHKEY is refused).
    Login {
        /// Node name to register (default: TS_HOSTNAME, else `<host>-ghostframe`).
        #[arg(long)]
        hostname: Option<String>,
        /// Control server URL, e.g. a headscale instance (default: TS_CONTROL_URL, else Tailscale).
        #[arg(long, value_name = "URL")]
        control_url: Option<String>,
    },
    /// Leave the tailnet and delete the node's state. Pass the same
    /// --hostname/--control-url that `login` was given.
    Logout {
        /// Node name it was registered under (default: TS_HOSTNAME, else `<host>-ghostframe`).
        #[arg(long)]
        hostname: Option<String>,
        /// Control server URL it was registered with (default: TS_CONTROL_URL, else Tailscale).
        #[arg(long, value_name = "URL")]
        control_url: Option<String>,
    },
    /// Run the server (what the systemd unit starts).
    Capture {
        /// Test hook: how long to wait for the X server, in milliseconds
        /// (default 30000, at least 100). The unit never passes it, and there
        /// is deliberately no environment variable for it.
        #[arg(long, hide = true, value_name = "MS")]
        x11_wait_ms: Option<u64>,
    },
}

/// The ceiling `install` writes into the unit as `GHOSTFRAME_MAX_RESOLUTION`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaxResolution {
    Limit(u16, u16),
    Unlimited,
}

/// `WIDTHxHEIGHT` (both non-zero) or `none`. Unlike the runtime parser in
/// `capture::x11::display`, which ignores a bad value rather than stop a
/// running service, `install` rejects one before writing anything.
pub(crate) fn parse_max_resolution(s: &str) -> Result<MaxResolution, String> {
    let t = s.trim();
    if t.eq_ignore_ascii_case("none") {
        return Ok(MaxResolution::Unlimited);
    }
    let bad = || format!("{s:?} is not WIDTHxHEIGHT or 'none'");
    let (w, h) = t.split_once(['x', 'X']).ok_or_else(bad)?;
    let w: u16 = w.trim().parse().map_err(|_| bad())?;
    let h: u16 = h.trim().parse().map_err(|_| bad())?;
    if w == 0 || h == 0 {
        return Err(bad());
    }
    Ok(MaxResolution::Limit(w, h))
}

/// A local X display, `:N` or `:N.S`. The value goes into the unit file, so
/// anything else (a host, whitespace, a newline) is refused here.
pub(crate) fn parse_display(s: &str) -> Result<String, String> {
    if crate::commands::install::is_local_display(s) {
        Ok(s.to_string())
    } else {
        Err(format!("{s:?} is not a local X display (`:N` or `:N.S`)"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<Command, clap::Error> {
        Cli::try_parse_from(std::iter::once("ghostframe-server").chain(args.iter().copied()))
            .map(|c| c.command)
    }

    #[test]
    fn parses_each_command() {
        assert_eq!(
            parse(&["capture"]).unwrap(),
            Command::Capture { x11_wait_ms: None }
        );
        assert_eq!(
            parse(&["logout"]).unwrap(),
            Command::Logout {
                hostname: None,
                control_url: None
            }
        );
        assert_eq!(
            parse(&["logout", "--hostname", "h", "--control-url", "http://hs"]).unwrap(),
            Command::Logout {
                hostname: Some("h".into()),
                control_url: Some("http://hs".into())
            }
        );
        assert_eq!(
            parse(&["login"]).unwrap(),
            Command::Login {
                hostname: None,
                control_url: None
            }
        );
        assert_eq!(
            parse(&["login", "--hostname", "h", "--control-url", "http://hs"]).unwrap(),
            Command::Login {
                hostname: Some("h".into()),
                control_url: Some("http://hs".into())
            }
        );
    }

    #[test]
    fn the_x11_wait_flag_parses_but_stays_out_of_the_help() {
        assert_eq!(
            parse(&["capture", "--x11-wait-ms", "500"]).unwrap(),
            Command::Capture {
                x11_wait_ms: Some(500)
            }
        );
        assert!(parse(&["capture", "--x11-wait-ms", "soon"]).is_err());
        // The flag is a test hook, not a setting: `capture --help` must not
        // offer it.
        let help = |args: &[&str]| match parse(args) {
            Err(e) => e.to_string(),
            Ok(c) => panic!("{args:?} parsed as {c:?}"),
        };
        assert!(!help(&["capture", "--help"]).contains("x11-wait"));
    }

    #[test]
    fn install_leaves_the_cap_unset_unless_given_and_takes_none() {
        // Absent means "keep the installed unit's, else 1920x1080": decided
        // at install time, not here.
        assert_eq!(
            parse(&["install"]).unwrap(),
            Command::Install {
                force: false,
                max_resolution: None,
                display: None
            }
        );
        assert_eq!(
            parse(&["install", "--force", "--max-resolution", "none"]).unwrap(),
            Command::Install {
                force: true,
                max_resolution: Some(MaxResolution::Unlimited),
                display: None
            }
        );
        assert_eq!(parse(&["uninstall"]).unwrap(), Command::Uninstall);
    }

    #[test]
    fn install_takes_a_local_display_and_refuses_anything_else() {
        assert_eq!(
            parse(&["install", "--display", ":1"]).unwrap(),
            Command::Install {
                force: false,
                max_resolution: None,
                display: Some(":1".into())
            }
        );
        assert_eq!(parse_display(":0.1"), Ok(":0.1".to_string()));
        // The value is written into the unit: a remote display, a space or a
        // newline (a second directive) must never get that far.
        for bad in [
            "",
            ":",
            "0",
            ":x",
            ":0.",
            "host:0",
            "localhost:10.0",
            ":0 ",
            " :0",
            ":0\nExecStart=/bin/sh",
            ":0\n",
            ":0;",
            ":0%h",
        ] {
            assert!(parse_display(bad).is_err(), "{bad:?} accepted");
            assert!(parse(&["install", "--display", bad]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn max_resolution_rejects_what_it_cannot_write() {
        assert_eq!(
            parse_max_resolution("2560X1440"),
            Ok(MaxResolution::Limit(2560, 1440))
        );
        for bad in [
            "",
            "1920",
            "1920x",
            "x1080",
            "0x1080",
            "1920x0",
            "abcxdef",
            "1920*1080",
        ] {
            assert!(parse_max_resolution(bad).is_err(), "{bad:?} accepted");
        }
        assert!(parse(&["install", "--max-resolution", "huge"]).is_err());
    }

    #[test]
    fn a_command_is_required_and_init_is_gone() {
        assert!(parse(&[]).is_err());
        assert!(parse(&["--init"]).is_err());
    }
}
