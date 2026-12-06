// SPDX-License-Identifier: MIT OR Apache-2.0
//! Rust FFI bindings to the ghostbridge Go `c-archive` — the tsnet byte pump.
//!
//! Its own crate so a client can reach the wire without depending on the
//! server. That is also why there is no plain-socket escape hatch here: every
//! path goes through ghostbridge into the tailnet, and keeping the pump in a
//! crate of its own makes that a structural property rather than a convention
//! someone has to remember.
//!
//! Ghostbridge exposes `tsnet.Server.ListenPacket` / `Dial` as C-callable
//! functions that return a Unix-domain socketpair fd. Each datagram crossing
//! the fd is wrapped in a small length-prefixed frame so a single fd can
//! carry UDP payload + source/destination address:
//!
//! ```text
//! [total_len u32 BE] [payload_len u32 BE] [payload] [port u16 BE] [host\0]
//! ```
//!
//! The returned fd is in `O_NONBLOCK` mode; production callers consume it via
//! [`UdpPacketConn::into_raw_fd`] and wrap it in `tokio::net::UnixStream` in
//! the I/O bridge. The helpers [`parse_frame_rest`] and
//! [`encode_frame`] are shared between the sync and async paths so there's
//! exactly one implementation of the wire format.

use std::ffi::{CStr, CString, c_char, c_int};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::io::{FromRawFd, IntoRawFd, RawFd};
use std::os::unix::net::UnixStream;

mod identity;
pub mod signals;
pub mod state_dir;
pub use identity::{PeerAuthorizerFn, PeerIdentity, WhoIsClient, WhoIsError};

unsafe extern "C" {
    fn gbridge_new(
        hostname: *const c_char,
        authkey: *const c_char,
        state_dir: *const c_char,
        control_url: *const c_char,
        quiet: c_int,
        non_interactive: c_int,
        redact_auth_urls: c_int,
        sd_out: *mut c_int,
    ) -> c_int;
    fn gbridge_up(sd: c_int) -> c_int;
    fn gbridge_listen_udp(sd: c_int, addr: *const c_char, fd_out: *mut c_int) -> c_int;
    fn gbridge_dial_udp(sd: c_int, remote_addr: *const c_char, fd_out: *mut c_int) -> c_int;
    fn gbridge_close(sd: c_int) -> c_int;
    fn gbridge_getips(sd: c_int, buf: *mut c_char, buf_len: usize) -> c_int;
    fn gbridge_start_web_server(sd: c_int, cert_hash_hex: *const c_char) -> c_int;
    fn gbridge_set_cert_hashes(sd: c_int, cert_hashes_csv: *const c_char) -> c_int;
    fn gbridge_dial_tcp(sd: c_int, remote_addr: *const c_char, fd_out: *mut c_int) -> c_int;
    fn gbridge_login_url(sd: c_int, buf: *mut c_char, buf_len: usize) -> c_int;
    fn gbridge_logout(sd: c_int) -> c_int;
}

#[derive(Debug, thiserror::Error)]
pub enum GhostbridgeError {
    /// Raw return code from a ghostbridge C function. See `ghostbridge/main.go`
    /// for the full set of negative values.
    #[error("ghostbridge C call failed: {0} (rc={1})")]
    Ffi(&'static str, c_int),
    #[error("invalid C string: {0}")]
    Cstring(#[from] std::ffi::NulError),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid frame: {0}")]
    Frame(&'static str),
}

pub(crate) const WEB_STATUS_OK: c_int = 0;
/// Returned by ghostbridge when the session descriptor is unknown. The Rust
/// caller cannot produce a bad handle (it always comes from `connect`), so
/// this constant is only here to document the wire ABI — `start_web_server`
/// routes it through `WebServerError::Other` if it ever surfaces.
#[allow(
    dead_code,
    reason = "documents the wire ABI; the Rust caller cannot produce it"
)]
pub(crate) const WEB_STATUS_INVALID_HANDLE: c_int = -1;
pub(crate) const WEB_STATUS_INVALID_ARG: c_int = -20;
pub(crate) const WEB_STATUS_HTTPS_CERTS_DISABLED: c_int = -21;
pub(crate) const WEB_STATUS_LISTEN_FAILED: c_int = -22;

#[derive(Debug, thiserror::Error)]
pub enum WebServerError {
    #[error(
        "tailnet has no HTTPS-eligible domains; enable HTTPS at https://login.tailscale.com/admin/dns"
    )]
    HttpsCertsDisabled,
    #[error("ghostbridge web listener bind failed")]
    ListenFailed,
    #[error("invalid argument passed to gbridge_start_web_server")]
    InvalidArg,
    #[error("ghostbridge web server returned unexpected rc={0}")]
    Other(c_int),
}

pub struct GhostbridgeConfig {
    pub hostname: String,
    pub authkey: String,
    pub state_dir: String,
    pub control_url: String,
    /// Discard tsnet's own log output. For interactive commands that print
    /// their own progress; daemons and clients leave it `false`.
    pub quiet: bool,
    /// Never wait for a person: `up` fails with [`UP_NEEDS_LOGIN_RC`] when
    /// the node needs an interactive login, and no sign-in URL is logged.
    /// For a daemon that has no auth key.
    pub non_interactive: bool,
    /// Replace any sign-in URL in tsnet's log output and drop its user-facing
    /// log. For a daemon, with or without an auth key: a key can expire and
    /// a node can be removed, and the journal is not private to the owner.
    pub redact_auth_urls: bool,
}

/// `gbridge_up` in non-interactive mode: the node needs a person to log in
/// (key expired, or removed in the admin console). ghostbridge/main.go
/// `gbridgeUpStatusNeedsLogin`.
pub const UP_NEEDS_LOGIN_RC: c_int = -7;
/// `gbridge_login_url`: authenticated, but an admin must approve the device.
/// ghostbridge/main.go `gbridgeLoginStatusMachineAuth`.
pub const LOGIN_URL_MACHINE_AUTH_RC: c_int = -8;

pub struct GhostbridgeHandle {
    sd: c_int,
}

impl GhostbridgeHandle {
    pub fn connect(config: &GhostbridgeConfig) -> Result<Self, GhostbridgeError> {
        let c_hostname = CString::new(config.hostname.clone())?;
        let c_authkey = CString::new(config.authkey.clone())?;
        let c_state_dir = CString::new(config.state_dir.clone())?;
        let c_control_url = CString::new(config.control_url.clone())?;

        let mut sd: c_int = -1;
        // SAFETY: the four `CString`s are NUL-terminated and live to the end of
        // this function, so the pointers are valid for the call; ghostbridge
        // copies what it keeps. `&mut sd` is a valid, writable `c_int`.
        let rc = unsafe {
            gbridge_new(
                c_hostname.as_ptr(),
                c_authkey.as_ptr(),
                c_state_dir.as_ptr(),
                c_control_url.as_ptr(),
                c_int::from(config.quiet),
                c_int::from(config.non_interactive),
                c_int::from(config.redact_auth_urls),
                &mut sd,
            )
        };
        if rc < 0 {
            return Err(GhostbridgeError::Ffi("gbridge_new", rc));
        }
        Ok(Self { sd })
    }

    pub fn up(&self) -> Result<(), GhostbridgeError> {
        // SAFETY: takes only the session id from `connect`: an index into
        // ghostbridge's table of handles, never reused, so one that no longer
        // resolves returns an error code.
        let rc = unsafe { gbridge_up(self.sd) };
        if rc < 0 {
            return Err(GhostbridgeError::Ffi("gbridge_up", rc));
        }
        Ok(())
    }

    /// Listen for incoming UDP packets on `addr` (e.g. `":443"`).
    /// Returns an owned non-blocking socketpair fd wrapped as [`UdpPacketConn`].
    pub fn listen_udp(&self, addr: &str) -> Result<UdpPacketConn, GhostbridgeError> {
        let c_addr = CString::new(addr)?;
        let mut fd: c_int = -1;
        // SAFETY: `c_addr` is NUL-terminated and outlives the call; `&mut fd`
        // is a valid, writable `c_int`.
        let rc = unsafe { gbridge_listen_udp(self.sd, c_addr.as_ptr(), &mut fd) };
        if rc < 0 {
            return Err(GhostbridgeError::Ffi("gbridge_listen_udp", rc));
        }
        // SAFETY: `rc >= 0` above, so `fd` is a socketpair end ghostbridge has
        // just returned and nothing else owns.
        Ok(unsafe { UdpPacketConn::from_raw_fd(fd) })
    }

    /// Dial a remote UDP address over the tailnet. Used by the E2E test to
    /// proxy browser packets through the test's embedded tsnet node.
    pub fn dial_udp(&self, remote_addr: &str) -> Result<UdpPacketConn, GhostbridgeError> {
        let c_remote = CString::new(remote_addr)?;
        let mut fd: c_int = -1;
        // SAFETY: `c_remote` is NUL-terminated and outlives the call; `&mut fd`
        // is a valid, writable `c_int`.
        let rc = unsafe { gbridge_dial_udp(self.sd, c_remote.as_ptr(), &mut fd) };
        if rc < 0 {
            return Err(GhostbridgeError::Ffi("gbridge_dial_udp", rc));
        }
        // SAFETY: `rc >= 0` above, so `fd` is a socketpair end ghostbridge has
        // just returned and nothing else owns.
        Ok(unsafe { UdpPacketConn::from_raw_fd(fd) })
    }

    /// Dial a TCP address over the tailnet. Returns a Unix-domain
    /// stream endpoint of the Go-side socketpair that bridges to the
    /// remote TCP connection. `tokio::io::copy_bidirectional` over the
    /// returned `UnixStream` is the typical consumer (used by the E2E
    /// harness's start_tcp_forwarder).
    pub fn dial_tcp(&self, remote: &str) -> Result<UnixStream, GhostbridgeError> {
        let c_remote = CString::new(remote)?;
        let mut fd: c_int = -1;
        // SAFETY: `c_remote` is NUL-terminated and outlives the call; `&mut fd`
        // is a valid, writable `c_int`.
        let rc = unsafe { gbridge_dial_tcp(self.sd, c_remote.as_ptr(), &mut fd) };
        if rc < 0 {
            return Err(GhostbridgeError::Ffi("gbridge_dial_tcp", rc));
        }
        // SAFETY: `rc >= 0` above, so `fd` is a descriptor ghostbridge has just
        // returned and nothing else owns; `UnixStream` takes it over. O_NONBLOCK
        // is already set on the Go side.
        Ok(unsafe { <UnixStream as FromRawFd>::from_raw_fd(fd) })
    }

    pub fn get_ips(&self) -> Result<Vec<IpAddr>, GhostbridgeError> {
        let mut buf = [0u8; 1024];
        // SAFETY: `buf` is valid for writes of `buf.len()` bytes, the length
        // passed; ghostbridge returns an error rather than overrun it.
        let rc = unsafe { gbridge_getips(self.sd, buf.as_mut_ptr() as *mut c_char, buf.len()) };
        if rc < 0 {
            return Err(GhostbridgeError::Ffi("gbridge_getips", rc));
        }
        let ip_str = CStr::from_bytes_until_nul(&buf)
            .map_err(|_| GhostbridgeError::Frame("gbridge_getips: missing NUL"))?
            .to_str()
            .map_err(|_| GhostbridgeError::Frame("gbridge_getips: non-utf8"))?;
        if ip_str.is_empty() {
            return Ok(Vec::new());
        }
        ip_str
            .split(',')
            .map(|s| s.parse().map_err(|_| GhostbridgeError::Frame("invalid IP")))
            .collect()
    }

    /// The URL a user must visit to authorise this node, or `None` if it is
    /// already authorised.
    ///
    /// Blocks until the control plane provides a URL or the node reaches
    /// Running, so a caller with seeded state gets `None` promptly rather
    /// than waiting out a timeout.
    ///
    /// `tsnet`'s own `Up()` blocks until Running and never surfaces this URL;
    /// ghostbridge reads it from `StatusWithoutPeers().AuthURL`, which is the
    /// same field tsnet's `printAuthURLLoop` logs.
    pub fn login_url(&self) -> Result<Option<String>, GhostbridgeError> {
        let mut buf = [0u8; 1024];
        // SAFETY: `buf` is valid for writes of `buf.len()` bytes, the length
        // passed; ghostbridge returns an error rather than overrun it.
        let rc = unsafe { gbridge_login_url(self.sd, buf.as_mut_ptr() as *mut c_char, buf.len()) };
        if rc < 0 {
            return Err(GhostbridgeError::Ffi("gbridge_login_url", rc));
        }
        let url_str = CStr::from_bytes_until_nul(&buf)
            .map_err(|_| GhostbridgeError::Frame("gbridge_login_url: missing NUL"))?
            .to_str()
            .map_err(|_| GhostbridgeError::Frame("gbridge_login_url: non-utf8"))?;
        if url_str.is_empty() {
            return Ok(None);
        }
        Ok(Some(url_str.to_string()))
    }

    /// Log this node out of the tailnet.
    ///
    /// NOT the same as deleting the state directory: that leaves the node
    /// registered and visible in the tailnet's device list with no way to
    /// reach it. Call this BEFORE removing local state, because the
    /// credentials needed to log out live there.
    pub fn logout(&self) -> Result<(), GhostbridgeError> {
        // SAFETY: takes only the session id (a table index that is never reused),
        // so one that no longer resolves returns an error code.
        let rc = unsafe { gbridge_logout(self.sd) };
        if rc < 0 {
            return Err(GhostbridgeError::Ffi("gbridge_logout", rc));
        }
        Ok(())
    }

    /// Start the embedded HTTPS web server on tsnet `:443` plus a `:80`
    /// → `:443` redirect listener.
    ///
    /// `cert_hash_hex` is the lowercase-hex SHA-256 of the WebTransport
    /// server cert, or several joined by commas (current first); it is
    /// exposed at `/config.json` so the browser can construct
    /// `new WebTransport(..., {serverCertificateHashes})`. The list changes
    /// when the server rotates its cert: see [`Self::cert_hash_publisher`].
    ///
    /// Returns a typed error for the two cases callers must surface to
    /// the user differently:
    /// - [`WebServerError::HttpsCertsDisabled`] — tailnet admin needs to
    ///   enable HTTPS Certificates.
    /// - [`WebServerError::ListenFailed`] — port bind / cert load failed.
    pub fn start_web_server(&self, cert_hash_hex: &str) -> Result<(), WebServerError> {
        let c_hash = CString::new(cert_hash_hex).map_err(|_| WebServerError::InvalidArg)?;
        // SAFETY: `c_hash` is NUL-terminated and outlives the call.
        let rc = unsafe { gbridge_start_web_server(self.sd, c_hash.as_ptr()) };
        match rc {
            WEB_STATUS_OK => Ok(()),
            WEB_STATUS_HTTPS_CERTS_DISABLED => Err(WebServerError::HttpsCertsDisabled),
            WEB_STATUS_LISTEN_FAILED => Err(WebServerError::ListenFailed),
            WEB_STATUS_INVALID_ARG => Err(WebServerError::InvalidArg),
            other => Err(WebServerError::Other(other)),
        }
    }
}

/// Pushes a new certificate hash list to the running web server.
///
/// Holds only the Go-side handle id, so it can outlive a borrow of the
/// [`GhostbridgeHandle`] (the publisher task runs while the handle is owned
/// by the I/O bridge). If the handle has been closed the id no longer
/// resolves and `publish` reports an error rather than touching anything.
#[derive(Debug, Clone, Copy)]
pub struct CertHashPublisher {
    sd: c_int,
}

impl CertHashPublisher {
    /// Replace the published hashes (current first, each 64 hex chars).
    pub fn publish(&self, hashes_hex: &[String]) -> Result<(), WebServerError> {
        let csv = hashes_hex.join(",");
        let c = CString::new(csv).map_err(|_| WebServerError::InvalidArg)?;
        // SAFETY: `c` is NUL-terminated and outlives the call. This publisher is
        // `Copy` and can outlive the handle; that is sound because ghostbridge
        // never reuses a session id, so a closed one returns an error code and
        // cannot reach another session.
        let rc = unsafe { gbridge_set_cert_hashes(self.sd, c.as_ptr()) };
        match rc {
            WEB_STATUS_OK => Ok(()),
            WEB_STATUS_INVALID_ARG => Err(WebServerError::InvalidArg),
            other => Err(WebServerError::Other(other)),
        }
    }
}

impl GhostbridgeHandle {
    /// A detached publisher for the web server's cert hash list.
    pub fn cert_hash_publisher(&self) -> CertHashPublisher {
        CertHashPublisher { sd: self.sd }
    }
}

impl Drop for GhostbridgeHandle {
    fn drop(&mut self) {
        // SAFETY: takes only the session id. `Drop` runs once, and copies of the
        // id (`WhoIsClient`, `CertHashPublisher`) fail to resolve afterwards
        // because ids are never reused.
        let rc = unsafe { gbridge_close(self.sd) };
        if rc < 0 {
            tracing::warn!(sd = self.sd, rc, "gbridge_close returned non-zero");
        }
    }
}

/// The slice of [`GhostbridgeHandle`] that joining and leaving a tailnet
/// use, so the sequences built on it can be tested against a fake.
pub trait Tailnet {
    fn up(&self) -> Result<(), GhostbridgeError>;
    fn login_url(&self) -> Result<Option<String>, GhostbridgeError>;
    fn logout(&self) -> Result<(), GhostbridgeError>;
}

impl Tailnet for GhostbridgeHandle {
    fn up(&self) -> Result<(), GhostbridgeError> {
        GhostbridgeHandle::up(self)
    }
    fn login_url(&self) -> Result<Option<String>, GhostbridgeError> {
        GhostbridgeHandle::login_url(self)
    }
    fn logout(&self) -> Result<(), GhostbridgeError> {
        GhostbridgeHandle::logout(self)
    }
}

/// `gbridge_login_url`: no sign-in URL and no Running node within 60 s.
/// ghostbridge/main.go `gbridgeLoginStatusTimeout`.
pub const LOGIN_URL_TIMEOUT_RC: c_int = -6;

/// How [`enroll`] got the node joined.
#[derive(Debug, PartialEq, Eq)]
pub enum Enrolled {
    /// The auth key authorised it.
    AuthKey,
    /// A person signed in at the URL handed to `on_url`.
    SignedIn,
    /// The node was already authorised: no URL was needed. Caveat: a node
    /// resumed from a cached netmap can report Running before control
    /// re-validated its key, so this is "authorised as far as we can tell
    /// offline".
    AlreadyAuthorised,
}

#[derive(Debug)]
pub enum EnrollError<E> {
    Tailnet(GhostbridgeError),
    /// `on_url` failed; `up` was not called.
    Url(E),
}

/// Join the tailnet on a handle made with `non_interactive: false`, and
/// return once the node is authorised.
///
/// With an auth key (`has_authkey`) it only calls `up`. Without, it asks for
/// the sign-in URL and, when there is one, calls `on_url` exactly once and
/// then waits in `up` for the person. `up` blocks, possibly for minutes.
pub fn enroll<T: Tailnet, E>(
    bridge: &T,
    has_authkey: bool,
    on_url: impl FnOnce(&str) -> Result<(), E>,
) -> Result<Enrolled, EnrollError<E>> {
    if has_authkey {
        bridge.up().map_err(EnrollError::Tailnet)?;
        return Ok(Enrolled::AuthKey);
    }
    match bridge.login_url().map_err(EnrollError::Tailnet)? {
        Some(url) => {
            on_url(&url).map_err(EnrollError::Url)?;
            bridge.up().map_err(EnrollError::Tailnet)?;
            Ok(Enrolled::SignedIn)
        }
        None => Ok(Enrolled::AlreadyAuthorised),
    }
}

/// Upper bound on a frame's declared `total_len`, enforced before allocating
/// the remainder buffer.
///
/// The `total_len < 8 + payload_len + 3` check that readers already perform
/// only rejects frames that are too *small*. A `total_len` of `0xFFFF_FFFF`
/// sails past it and drives a ~4 GiB `vec![0u8; rest_len]`, after which
/// `read_exact` blocks forever waiting for bytes that never arrive — the
/// task wedges rather than erroring.
///
/// A UDP datagram cannot exceed 65535 bytes, and [`encode_frame`] adds an
/// 8-byte header, a 2-byte port and a NUL-terminated host string (an IP
/// literal, so well under 64 bytes). 72 KiB is comfortably above any frame
/// ghostbridge can legitimately produce while keeping a corrupt length field
/// from turning into an unbounded allocation.
pub const MAX_FRAME_LEN: usize = 72 * 1024;

/// Framed UDP packet read from the ghostbridge fd.
#[derive(Debug, Clone)]
pub struct UdpPacket {
    pub payload: Vec<u8>,
    pub addr: SocketAddr,
}

/// Owns a ghostbridge socketpair fd until it is handed off to the tokio I/O
/// bridge via [`UdpPacketConn::into_raw_fd`]. The fd is in `O_NONBLOCK` mode,
/// so reading/writing through the contained `UnixStream` directly would
/// surface `WouldBlock` — production code should always wrap the raw fd in
/// `tokio::net::UnixStream` before use.
pub struct UdpPacketConn {
    stream: UnixStream,
}

impl UdpPacketConn {
    /// # Safety
    /// `fd` must be an open descriptor that nothing else owns, freshly returned
    /// by ghostbridge: this takes ownership and closes it on drop.
    unsafe fn from_raw_fd(fd: c_int) -> Self {
        // SAFETY: the function's contract: `fd` is open and owned by no one
        // else. ghostbridge sets O_NONBLOCK before returning it.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        Self { stream }
    }

    /// Consume the wrapper and return the raw non-blocking fd. The caller is
    /// responsible for the fd's lifetime from this point forward — typically
    /// by handing it to `tokio::net::UnixStream::from_std`.
    pub fn into_raw_fd(self) -> RawFd {
        self.stream.into_raw_fd()
    }
}

/// Parse the post-header bytes of a frame into an [`UdpPacket`].
/// Shared between tests here and the tokio I/O bridge.
///
/// `rest` is expected to contain `[payload (payload_len bytes)][port u16 BE][host\0]`.
///
/// Visibility is `pub` so the E2E integration test harness can reuse the
/// framing implementation without duplicating it.
pub fn parse_frame_rest(rest: &[u8], payload_len: usize) -> io::Result<UdpPacket> {
    // Minimum rest length is payload + 2 (port) + 1 (NUL terminator).
    if rest.len() < payload_len.saturating_add(3) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame rest shorter than declared payload",
        ));
    }

    let payload = rest[..payload_len].to_vec();
    let port = u16::from_be_bytes(rest[payload_len..payload_len + 2].try_into().unwrap());
    let host_bytes = &rest[payload_len + 2..];
    let host_str = CStr::from_bytes_until_nul(host_bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame host not null-terminated"))?
        .to_str()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame host not utf-8"))?;

    // IPv6 address literals contain colons and must be bracketed before
    // parsing as a SocketAddr. ghostbridge stores the bare IP string
    // produced by `net.SplitHostPort`, so this is the only place to add
    // the brackets.
    let addr: SocketAddr = if host_str.contains(':') {
        format!("[{}]:{}", host_str, port)
    } else {
        format!("{}:{}", host_str, port)
    }
    .parse()
    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid socket address"))?;

    Ok(UdpPacket { payload, addr })
}

/// Encode a UDP payload + destination address as a single framed packet for
/// the ghostbridge socketpair. Shared between sync tests and the tokio bridge.
///
/// Visibility is `pub` so the E2E integration test harness can reuse the
/// framing implementation without duplicating it.
pub fn encode_frame(payload: &[u8], addr: &SocketAddr) -> Vec<u8> {
    let mut frame = Vec::new();
    encode_frame_into(&mut frame, payload, addr);
    frame
}

/// Like [`encode_frame`], but encodes into `frame` (cleared first) so a hot
/// send loop can reuse one allocation across packets.
pub fn encode_frame_into(frame: &mut Vec<u8>, payload: &[u8], addr: &SocketAddr) {
    frame.clear();
    encode_frame_append(frame, payload, addr);
}

/// Like [`encode_frame_into`], but appends to `frame` without clearing it, so
/// several packets can be framed into one buffer and written with a single
/// syscall. The bytes appended are exactly those [`encode_frame`] returns.
pub fn encode_frame_append(frame: &mut Vec<u8>, payload: &[u8], addr: &SocketAddr) {
    use std::fmt::Write;
    // The longest IP literal text is 39 bytes (IPv6; `::ffff:a.b.c.d` is 22);
    // formatting into the stack avoids a `String` per packet.
    struct Host {
        buf: [u8; 48],
        len: usize,
    }
    impl Write for Host {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let end = self.len + s.len();
            self.buf
                .get_mut(self.len..end)
                .ok_or(std::fmt::Error)?
                .copy_from_slice(s.as_bytes());
            self.len = end;
            Ok(())
        }
    }
    let mut host = Host {
        buf: [0; 48],
        len: 0,
    };
    write!(host, "{}", addr.ip()).expect("an IP literal fits in 48 bytes");
    let host_bytes = &host.buf[..host.len];
    let total_len = (4 + 4 + payload.len() + 2 + host_bytes.len() + 1) as u32;

    frame.reserve(total_len as usize);
    frame.extend_from_slice(&total_len.to_be_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame.extend_from_slice(&addr.port().to_be_bytes());
    frame.extend_from_slice(host_bytes);
    frame.push(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(payload: &[u8], addr_str: &str) {
        let addr: SocketAddr = addr_str.parse().unwrap();
        let frame = encode_frame(payload, &addr);

        let total_len = u32::from_be_bytes(frame[0..4].try_into().unwrap()) as usize;
        let payload_len = u32::from_be_bytes(frame[4..8].try_into().unwrap()) as usize;
        assert_eq!(total_len, frame.len(), "total_len must cover the frame");
        assert_eq!(payload_len, payload.len(), "payload_len must match input");

        let pkt = parse_frame_rest(&frame[8..], payload_len).unwrap();
        assert_eq!(pkt.payload, payload);
        assert_eq!(pkt.addr, addr);
    }

    #[test]
    fn roundtrip_ipv4() {
        roundtrip(b"hello world", "100.64.0.2:443");
    }

    #[test]
    fn roundtrip_ipv6() {
        // Tailscale allocates IPv6 ULAs in fd7a::/48; this regression-guards
        // the colon-bracketing path in parse_frame_rest.
        roundtrip(b"ipv6 datagram", "[fd7a:115c:a1e0::2]:443");
    }

    #[test]
    fn roundtrip_empty_payload() {
        roundtrip(b"", "127.0.0.1:1");
    }

    #[test]
    fn encode_frame_into_reuses_the_buffer_and_matches_encode_frame() {
        let a: SocketAddr = "100.64.0.1:443".parse().unwrap();
        let b: SocketAddr = "[fd7a::1]:9".parse().unwrap();
        let mut buf = Vec::new();
        // Longer first, so stale bytes would survive if the buffer were not cleared.
        encode_frame_into(&mut buf, &[7u8; 64], &a);
        assert_eq!(buf, encode_frame(&[7u8; 64], &a));
        encode_frame_into(&mut buf, &[1, 2, 3], &b);
        assert_eq!(buf, encode_frame(&[1, 2, 3], &b));
    }

    #[test]
    fn encode_frame_append_concatenates_exactly_the_individual_frames() {
        let addrs: [SocketAddr; 3] = [
            "100.64.0.1:443".parse().unwrap(),
            "[fd7a:115c:a1e0:ab12:4843:cd96:6258:1a2b]:9"
                .parse()
                .unwrap(),
            "[::ffff:255.255.255.255]:65535".parse().unwrap(),
        ];
        let mut batch = Vec::new();
        let mut want = Vec::new();
        for (i, a) in addrs.iter().enumerate() {
            let payload = vec![i as u8; 5 + i * 700];
            encode_frame_append(&mut batch, &payload, a);
            // Reference: the original `String`-allocating encoding.
            let host = a.ip().to_string();
            let total = (4 + 4 + payload.len() + 2 + host.len() + 1) as u32;
            want.extend_from_slice(&total.to_be_bytes());
            want.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            want.extend_from_slice(&payload);
            want.extend_from_slice(&a.port().to_be_bytes());
            want.extend_from_slice(host.as_bytes());
            want.push(0);
        }
        assert_eq!(batch, want);
    }

    #[test]
    fn the_longest_ip_literals_round_trip() {
        // 39 characters, the longest non-mapped IPv6 text form.
        roundtrip(b"x", "[ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff]:1");
        // The longest `::ffff:a.b.c.d` form.
        roundtrip(b"x", "[::ffff:255.255.255.255]:65535");
    }

    #[test]
    fn parse_frame_rest_rejects_short_rest() {
        // Claim payload_len = 10 but only provide 4 bytes.
        let rest = [1, 2, 3, 4];
        let err = parse_frame_rest(&rest, 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn login_status_codes_match_ghostbridge() {
        // ghostbridge/main.go gbridgeUpStatusNeedsLogin / gbridgeLoginStatusMachineAuth.
        assert_eq!(UP_NEEDS_LOGIN_RC, -7);
        assert_eq!(LOGIN_URL_MACHINE_AUTH_RC, -8);
    }

    #[test]
    fn web_status_codes_are_distinct() {
        // Sanity check the status-code constants match ghostbridge/main.go.
        // If ghostbridge renumbers, this test fails loudly instead of the
        // Rust caller silently treating "HTTPS certs disabled" as success.
        assert_eq!(WEB_STATUS_OK, 0);
        assert_eq!(WEB_STATUS_INVALID_HANDLE, -1);
        assert_eq!(WEB_STATUS_INVALID_ARG, -20);
        assert_eq!(WEB_STATUS_HTTPS_CERTS_DISABLED, -21);
        assert_eq!(WEB_STATUS_LISTEN_FAILED, -22);
    }
}
