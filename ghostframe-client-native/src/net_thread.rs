// SPDX-License-Identifier: MIT OR Apache-2.0
//! The net thread: an epoll loop over the framed tsnet UDP fd, a timerfd
//! armed from `ClientNet::poll_timeout`, and a wake eventfd for shutdown
//! and outbound input.
//!
//! This owns `ClientNet` and therefore every bit of ACK/NACK timing. It is
//! a separate thread from the renderer so a GPU stall on that side (the
//! `poll(wait_indefinitely)` inside `ExportRing::publish` when it has to wait,
//! or a slow flush) can never delay
//! a transport deadline -- see the module doc on `render_thread` for the
//! other half of that argument.
//!
//! There is no raw-socket path here: the only fd this thread ever touches
//! is the one `GhostbridgeHandle::dial_udp` handed back, and every packet
//! that crosses it is framed exactly as `ghostframe_tsnet::encode_frame` /
//! `parse_frame_rest` describe. Treating it as a plain UDP socket -- e.g.
//! skipping the 8-byte header -- silently delivers garbage; see the type
//! doc on `FrameReader` for how reads are kept correct across a
//! non-blocking fd that may hand back a frame in more than one piece.

use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use ghostframe_client_net::{ClientNet, ClientNetEvent};
use ghostframe_tsnet::MAX_FRAME_LEN;

use crate::backlog::{BACKLOG_CEILING_BYTES, CountedTx};
use crate::event::ClientEvent;
use crate::supervise::{Role, SessionCtl, ThreadFailure};

/// Commands the owning `Client` sends to the net thread through the wake
/// eventfd + this channel pair.
pub(crate) enum NetCommand {
    /// An encoded input event (see `crate::input`), to be written onto the
    /// feedback stream via `ClientNet::send_input`.
    SendInput(Vec<u8>),
    /// Ask the server to switch to this display mode -- see
    /// `Client::request_display_mode`.
    RequestDisplayMode {
        width: u16,
        height: u16,
    },
    /// Diagnostic: snapshot `ClientNet`'s CDF 5/3 coverage state and reply
    /// with it. Mirrors `RenderMsg::DebugMapFrame`'s round-trip shape -- see
    /// `Client::cdf53_coverage`.
    Cdf53Coverage(std::sync::mpsc::Sender<crate::Cdf53Coverage>),
    /// What the decoder did with an H.264 access unit the core handed out:
    /// feeds the reference gate and the frame ack (datagram 0x05), and on a
    /// decode error the IDR request (feedback stream 0x09).
    H264Result {
        frame_seq: u32,
        outcome: ghostframe_client_core::H264Outcome,
    },
    /// Enable or disable the core's trace capture / `TRACE_SUBSCRIBE` path.
    SetTraceCapture {
        on: bool,
    },
    /// Clear the authoritative server trace ring in the core without changing
    /// the capture flag.
    ClearServerTraceRecords,
    Shutdown,
}

/// Accumulates bytes read from the non-blocking tsnet fd across however
/// many `read(2)` calls it takes, and peels off complete frames.
///
/// A single frame can be up to `MAX_FRAME_LEN` (72 KiB); nothing guarantees
/// the AF_UNIX socketpair buffers that much before this thread's next
/// `epoll_wait` wakes it; and Reads on a stream never respect the writer's
/// message boundaries. So a naive "read exactly 8 bytes, then read exactly
/// `total_len - 8` more" would stall on the second read if only part of a
/// large frame has arrived. This type keeps whatever partial tail is left
/// over between calls instead of assuming a whole frame is always ready.
struct FrameReader {
    buf: Vec<u8>,
}

impl FrameReader {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Drain everything currently available (non-blocking) off `fd`, then
    /// pass the payload of every complete frame the accumulated buffer now
    /// contains to `on_payload`, in order. Nothing pulled off the fd
    /// (`WouldBlock` on the very first read) is the normal "nothing to do"
    /// case.
    ///
    /// Payloads are borrowed from the buffer: every datagram of a session
    /// crosses here, and a `Vec` per packet plus the frame's address
    /// formatted and re-parsed was measurable on a slow client. The address
    /// is not decoded at all -- the loop attributes every datagram to
    /// `peer_addr` (see `NetThreadArgs::peer_addr`).
    fn poll(&mut self, fd: RawFd, mut on_payload: impl FnMut(&[u8])) -> std::io::Result<()> {
        const READ_CHUNK: usize = 65536;
        loop {
            self.buf.reserve(READ_CHUNK);
            let spare = self.buf.spare_capacity_mut();
            // SAFETY: `fd` is a valid, open, non-blocking fd for the
            // lifetime of this call; `spare` is writable for its length, and
            // `read` initializes the first `n` bytes it reports.
            let n = unsafe { libc::read(fd, spare.as_mut_ptr() as *mut libc::c_void, spare.len()) };
            if n > 0 {
                // SAFETY: the kernel wrote `n` bytes into the spare capacity.
                unsafe { self.buf.set_len(self.buf.len() + n as usize) };
                continue;
            }
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "tsnet udp fd closed",
                ));
            }
            let e = std::io::Error::last_os_error();
            match e.kind() {
                std::io::ErrorKind::WouldBlock => break,
                std::io::ErrorKind::Interrupted => continue,
                _ => return Err(e),
            }
        }

        // Walk the buffer with a cursor and drain the consumed prefix once,
        // so a burst of N frames costs one memmove, not N.
        let mut pos = 0usize;
        loop {
            let avail = &self.buf[pos..];
            if avail.len() < 8 {
                break;
            }
            let total_len = u32::from_be_bytes(avail[0..4].try_into().unwrap()) as usize;
            let payload_len = u32::from_be_bytes(avail[4..8].try_into().unwrap()) as usize;
            if !(8..=MAX_FRAME_LEN).contains(&total_len) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("frame total_len {total_len} out of range"),
                ));
            }
            if avail.len() < total_len {
                break; // rest of the frame hasn't arrived yet
            }
            // Minimum rest is payload + 2 (port) + 1 (the host's NUL), as
            // `parse_frame_rest` checks.
            if total_len - 8 < payload_len.saturating_add(3) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "frame rest shorter than declared payload",
                ));
            }
            on_payload(&avail[8..8 + payload_len]);
            pos += total_len;
        }
        self.buf.drain(..pos);
        Ok(())
    }
}

/// `write(2)` to the tsnet socketpair without `SIGPIPE`.
///
/// The peer (ghostbridge) can close its end while this thread is still
/// writing, notably on the flush that follows a failure. A plain `write` then
/// raises `SIGPIPE`, whose default action kills the whole embedding process;
/// `MSG_NOSIGNAL` turns it into an `EPIPE` error this thread handles.
fn send_nosignal(fd: RawFd, bytes: &[u8]) -> isize {
    // SAFETY: `fd` is valid and open; the slice is valid for its length.
    unsafe {
        libc::send(
            fd,
            bytes.as_ptr().cast::<libc::c_void>(),
            bytes.len(),
            libc::MSG_NOSIGNAL,
        )
    }
}

/// Write one framed packet to the tsnet fd, looping past `WouldBlock` with
/// a blocking `poll(2)` for `POLLOUT`. `dial_udp`'s destination is fixed at
/// dial time and ghostbridge ignores the address on every write (see
/// `dialedPacketConn::WriteTo` in `ghostbridge/main.go`), but `encode_frame`
/// still needs *a* `SocketAddr` to serialize -- passing the real
/// destination costs nothing and keeps this call site honest about what
/// it's sending to.
fn write_frame(
    fd: RawFd,
    frame: &mut Vec<u8>,
    payload: &[u8],
    destination: &SocketAddr,
) -> std::io::Result<()> {
    ghostframe_tsnet::encode_frame_into(frame, payload, destination);
    let mut off = 0;
    while off < frame.len() {
        let n = send_nosignal(fd, &frame[off..]);
        if n > 0 {
            off += n as usize;
            continue;
        }
        let e = std::io::Error::last_os_error();
        match e.kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock => {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // SAFETY: single-element array, valid for the call.
                unsafe {
                    libc::poll(&mut pfd, 1, -1);
                }
                continue;
            }
            _ => return Err(e),
        }
    }
    Ok(())
}

fn epoll_add(epfd: RawFd, fd: RawFd) -> std::io::Result<()> {
    let mut ev = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: fd as u64,
    };
    // SAFETY: epfd/fd are valid open fds; `ev` is a valid pointer for the
    // duration of the call.
    let rc = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, fd, &mut ev) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// (Re)arm `timer_fd` for `deadline_us` (microseconds since `base`), or
/// disarm it (all-zero `itimerspec`) when `None`. A deadline already in the
/// past is armed for the smallest representable non-zero delay rather than
/// zero, since an all-zero `it_value` is how `timerfd_settime` spells
/// "disarmed" -- passing an overdue deadline through unmodified would
/// silently cancel the timer instead of firing it immediately.
fn arm_timer(timer_fd: RawFd, deadline_us: Option<u64>, base: Instant) {
    let it_value = match deadline_us {
        None => libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        Some(deadline_us) => {
            let now = Instant::now().duration_since(base);
            let deadline = Duration::from_micros(deadline_us);
            let mut remaining = deadline.saturating_sub(now);
            if remaining.is_zero() {
                remaining = Duration::from_nanos(1);
            }
            libc::timespec {
                tv_sec: remaining.as_secs() as libc::time_t,
                tv_nsec: remaining.subsec_nanos() as i64,
            }
        }
    };
    let new_value = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value,
    };
    // SAFETY: `timer_fd` is a valid open timerfd; `new_value` is a valid
    // pointer, `NULL` for the unused old-value out-param is documented as
    // acceptable by `timerfd_settime(2)`.
    unsafe {
        libc::timerfd_settime(timer_fd, 0, &new_value, std::ptr::null_mut());
    }
}

/// Core events that the host embedder needs to see, as `ClientEvent`s.
/// `None` for events that only concern the render thread.
///
/// Extracted from the thread loop so it can be tested directly: the loop
/// itself needs a live network client and a render thread to run at all.
///
/// Variants are enumerated explicitly rather than via a `_ =>` catch-all.
/// `ghostframe-client-core` does not itself enable
/// `clippy::wildcard_enum_match_arm` for consumers, but this repo lost
/// three months to a load-bearing wildcard arm once (see
/// `feedback_load_bearing_catch_all.md`); listing every variant here means
/// adding a new one to `Event` is a compile error at this site too, forcing
/// a deliberate decision about whether the host needs to see it.
pub(crate) fn host_event_for(core_ev: &ghostframe_client_core::Event) -> Option<ClientEvent> {
    use ghostframe_client_core::Event;
    match core_ev {
        Event::FrameDimensions { width, height } => Some(ClientEvent::Resized {
            width: *width,
            height: *height,
        }),
        // `ClientEvent::Disconnected` already exists and already carries a
        // reason string; eviction is a disconnect with a known cause, not a
        // new kind of host event. `expected: true` -- the server ended this
        // session deliberately, unlike a `ConnectionLost` (below), which is
        // always a transport failure.
        Event::Evicted { reason } => Some(ClientEvent::Disconnected {
            reason: format!("{reason:?}"),
            expected: true,
        }),
        Event::TileReady { .. }
        | Event::NeedsH264 { .. }
        | Event::DecodeError { .. }
        | Event::TilePayload { .. }
        | Event::PaletteUpdated { .. }
        // For the render thread's `EchoTracker`; the host reads the result
        // from the frame it acquires.
        | Event::InputEcho(_) => None,
    }
}

/// The host-visible event for a `ClientNetEvent::ConnectionLost`. Always
/// `expected: false` -- this is quinn's own connection-loss signal (idle
/// timeout, reset, TLS failure, ...), never the server explaining itself;
/// that path is `Event::Evicted`, handled above by `host_event_for`.
/// Extracted for the same reason `host_event_for` is: testable without a
/// live network client.
pub(crate) fn host_event_for_connection_lost(reason: String) -> ClientEvent {
    ClientEvent::Disconnected {
        reason,
        expected: false,
    }
}

/// Arguments bundled to keep `run`'s signature from growing every time a
/// new piece of shared state is needed.
pub(crate) struct NetThreadArgs {
    pub client_net: ClientNet,
    pub udp_fd: OwnedFd,
    /// The session's shared state: its wake fd (the one this thread waits on
    /// for commands, shutdown and another thread's failure), the host queue
    /// and the once-only terminal event.
    pub ctl: Arc<SessionCtl>,
    pub cmd_rx: Receiver<NetCommand>,
    /// Core events, tiles still undecoded, for the decode thread (see
    /// `decode_thread`).
    pub decode_tx: CountedTx<ghostframe_client_core::Event>,
    pub base: Instant,
    /// The single peer address quinn-proto was told about in
    /// `ClientNet::connect`. Every inbound datagram is attributed to this,
    /// NOT to the address ghostbridge reports per frame: the socketpair is
    /// point-to-point and ghostbridge's dialedPacketConn ignores the
    /// destination on send, so the address is a label. Feeding quinn a
    /// different source than it was told to expect reads as path migration.
    pub(crate) peer_addr: SocketAddr,
    /// Shared native diagnostics state: mirrors received server trace
    /// records and core stats without the client/control threads borrowing it.
    pub(crate) diagnostics: crate::DiagnosticsHandle,
}

/// Hand what `ClientNet` produced to the host and to the decode thread.
///
/// `Break` means this thread cannot go on: the decode thread's channel is
/// closed. Acknowledgements are produced here, on receipt and before decode,
/// so a net thread that kept running would keep telling the server that
/// tiles arrived while nothing was drawing them. (The old code warned once
/// per event and carried on.)
///
/// The session's terminal events (a transport loss, an eviction) go through
/// [`SessionCtl::end`], so a session that ends in one of those and then
/// loses a thread is still reported once.
///
/// Extracted from the thread loop so it can be tested without a network.
pub(crate) fn route_net_events(
    events: impl IntoIterator<Item = ClientNetEvent>,
    decode_tx: &CountedTx<ghostframe_client_core::Event>,
    ctl: &SessionCtl,
) -> ControlFlow<ThreadFailure> {
    for ev in events {
        match ev {
            ClientNetEvent::Connected => {
                // QUIC handshake done, but the WebTransport session is
                // not yet accepted -- nothing host-visible yet.
            }
            ClientNetEvent::SessionReady => {
                ctl.queue().push(ClientEvent::Connected);
            }
            ClientNetEvent::ConnectionLost { reason } => {
                push_host_event(ctl, host_event_for_connection_lost(reason));
            }
            ClientNetEvent::Core(core_ev) => {
                if let Some(host_ev) = host_event_for(&core_ev) {
                    push_host_event(ctl, host_ev);
                }
                if decode_tx.send(core_ev).is_err() {
                    return ControlFlow::Break(ThreadFailure::DecodeGone);
                }
                // Tiles queued here were acknowledged on receipt and cannot be
                // dropped, so a decode thread that falls this far behind is
                // ended loudly instead of growing until the OOM killer picks.
                let queued = decode_tx.backlog().bytes();
                if queued > BACKLOG_CEILING_BYTES {
                    return ControlFlow::Break(ThreadFailure::Net(format!(
                        "decode backlog exceeded {} MiB ({} MiB queued): the client cannot \
                         decode as fast as the server sends",
                        BACKLOG_CEILING_BYTES >> 20,
                        queued >> 20,
                    )));
                }
            }
        }
    }
    ControlFlow::Continue(())
}

/// A host event from the transport; the terminal one is sent at most once.
fn push_host_event(ctl: &SessionCtl, ev: ClientEvent) {
    match ev {
        ClientEvent::Disconnected { reason, expected } => {
            ctl.end(reason, expected);
        }
        other => ctl.queue().push(other),
    }
}

/// Why the loop ended abnormally.
struct NetExit {
    failure: ThreadFailure,
    /// The tsnet socket itself failed, so a closing packet cannot be sent
    /// (and would only raise `EPIPE`).
    socket_dead: bool,
}

impl NetExit {
    fn syscall(what: &str) -> Self {
        Self {
            failure: ThreadFailure::Net(format!(
                "{what} failed: {}",
                std::io::Error::last_os_error()
            )),
            socket_dead: false,
        }
    }
}

/// What [`run_loop`] works on, bundled to keep its signature short.
struct Loop<'a> {
    client_net: &'a mut ClientNet,
    udp_raw: RawFd,
    ctl: &'a SessionCtl,
    cmd_rx: &'a Receiver<NetCommand>,
    decode_tx: &'a CountedTx<ghostframe_client_core::Event>,
    base: Instant,
    peer_addr: SocketAddr,
    frame_buf: &'a mut Vec<u8>,
    diagnostics: &'a crate::DiagnosticsHandle,
    capture_flag: &'a AtomicBool,
}

fn mirror_server_trace_records(
    client_net: &mut ClientNet,
    diagnostics: &crate::DiagnosticsHandle,
    capture_flag: &AtomicBool,
    seen_epoch: &mut u64,
) {
    // Fast path for the normal idle/off state: neither capture nor the clear
    // epoch changed since the last pass.
    if !capture_flag.load(AtomicOrdering::Acquire)
        && diagnostics.server_trace_epoch() == *seen_epoch
    {
        return;
    }
    let mut changed = false;
    {
        let mut state = diagnostics
            .state()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.server_trace_epoch != *seen_epoch {
            *seen_epoch = state.server_trace_epoch;
            // The shared server ring was cleared or a new capture window
            // started; move the author core ring to the new generation so
            // old records drop while records received after the clear stay.
            client_net.set_server_trace_generation(state.server_trace_epoch);
        }
        if !state.trace_capture {
            if !state.server_trace_records.is_empty() {
                state.server_trace_records.clear();
                changed = true;
            }
        } else {
            let records = client_net.server_trace_records();
            if state.server_trace_records.as_slice() != records {
                state.server_trace_records.clear();
                state.server_trace_records.extend_from_slice(records);
                changed = true;
            }
        }
    }
    if changed {
        diagnostics.bump_revision();
    }
}

fn mirror_client_trace_marks_from(
    client_net: &mut ClientNet,
    diagnostics: &crate::DiagnosticsHandle,
    capture_flag: &AtomicBool,
    seen_epoch: &mut u64,
) {
    if !capture_flag.load(AtomicOrdering::Acquire) && diagnostics.trace_epoch() == *seen_epoch {
        return;
    }
    let mut changed = false;
    {
        let mut state = diagnostics
            .state()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.trace_epoch != *seen_epoch {
            *seen_epoch = state.trace_epoch;
            // The shared marks were cleared or a new capture window started.
            // Move the core's authoritative table to the new generation:
            // marks from the old window are dropped, marks recorded after
            // the clear are kept.
            client_net.set_trace_mark_generation(state.trace_epoch);
        }
        if state.trace_capture {
            if state.trace_marks.merge_from(client_net.trace_marks()) {
                changed = true;
            }
        } else if !state.trace_marks.is_empty() {
            state.trace_marks.clear();
            changed = true;
        }
    }
    if changed {
        diagnostics.bump_revision();
    }
}

pub(crate) fn run(args: NetThreadArgs) -> Result<(), ThreadFailure> {
    let NetThreadArgs {
        mut client_net,
        udp_fd,
        ctl,
        cmd_rx,
        decode_tx,
        base,
        peer_addr,
        diagnostics,
    } = args;
    let capture_flag = diagnostics.capture_flag();
    if capture_flag.load(AtomicOrdering::Acquire) {
        client_net.set_trace_capture(true, 0);
    }
    let udp_raw = udp_fd.as_raw_fd();
    let mut frame_buf: Vec<u8> = Vec::new();

    let outcome = run_loop(Loop {
        client_net: &mut client_net,
        udp_raw,
        ctl: &ctl,
        cmd_rx: &cmd_rx,
        decode_tx: &decode_tx,
        base,
        peer_addr,
        frame_buf: &mut frame_buf,
        diagnostics: &diagnostics,
        capture_flag: &capture_flag,
    });

    // Tell the server we are leaving, however we are: it then forgets the
    // session at once instead of at its idle timeout. The reason names the
    // thread that failed, when one did, so the server's log says why. Not
    // when the socket itself failed: there is nobody to tell.
    let (own_failure, socket_dead) = match &outcome {
        Err(exit) => (Some(exit.failure.culprit(Role::Net)), exit.socket_dead),
        Ok(()) => (None, false),
    };
    if !socket_dead {
        let reason = ctl.close_reason(own_failure);
        close_and_flush(
            &mut client_net,
            udp_raw,
            &mut frame_buf,
            base,
            CLOSE_FLUSH_BUDGET,
            reason,
        );
    }
    outcome.map_err(|exit| exit.failure)
}

/// The epoll loop. `Ok` is an ordinary end (told to shut down, or another
/// thread failed and this one was asked to close the connection); `Err` is
/// this thread failing.
fn run_loop(l: Loop<'_>) -> Result<(), NetExit> {
    let Loop {
        client_net,
        udp_raw,
        ctl,
        cmd_rx,
        decode_tx,
        base,
        peer_addr,
        frame_buf,
        diagnostics,
        capture_flag,
    } = l;
    let wake_raw = ctl.wake().as_raw_fd();
    let mut last_core_stats = (0u64, 0u64);
    let mut seen_server_trace_epoch = diagnostics.server_trace_epoch();
    let mut seen_client_trace_epoch = diagnostics.trace_epoch();

    // SAFETY: epoll_create1 with no flags beyond CLOEXEC is a documented,
    // checked call.
    let epfd_raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epfd_raw < 0 {
        return Err(NetExit::syscall("epoll_create1"));
    }
    // SAFETY: epfd_raw was just created and is owned by nothing else.
    let epfd = unsafe { OwnedFd::from_raw_fd(epfd_raw) };

    // SAFETY: timerfd_create with a documented clock id and flag set.
    let timer_raw = unsafe {
        libc::timerfd_create(
            libc::CLOCK_MONOTONIC,
            libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
        )
    };
    if timer_raw < 0 {
        return Err(NetExit::syscall("timerfd_create"));
    }
    // SAFETY: timer_raw was just created and is owned by nothing else.
    let timer_fd = unsafe { OwnedFd::from_raw_fd(timer_raw) };

    for fd in [udp_raw, wake_raw, timer_fd.as_raw_fd()] {
        if epoll_add(epfd.as_raw_fd(), fd).is_err() {
            return Err(NetExit::syscall("epoll_ctl(ADD)"));
        }
    }

    arm_timer(timer_fd.as_raw_fd(), client_net.poll_timeout(), base);

    let mut reader = FrameReader::new();
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 8];
    // The records the receiver skipped, logged when the counts move and at
    // most every `SKIP_LOG_EVERY`, so a stream of them is observable.
    let mut skips_logged = (0u64, 0u64, 0u64);
    let mut skips_at = Instant::now();

    // No separate check for a thread that failed before this one started: the
    // wake fd is level-triggered and `SessionCtl::fail` signals it after
    // recording, so the first `epoll_wait` returns at once and the wake branch
    // below sees it.

    loop {
        // SAFETY: `events` is a valid buffer of the given capacity;
        // `epfd` is a valid open epoll fd. A wait timeout of -1 is
        // documented as "block until an event or a signal".
        let n = unsafe {
            libc::epoll_wait(
                epfd.as_raw_fd(),
                events.as_mut_ptr(),
                events.len() as i32,
                -1,
            )
        };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(NetExit::syscall("epoll_wait"));
        }

        for ev in &events[..n as usize] {
            let fd = ev.u64 as RawFd;
            if fd == udp_raw {
                let polled = reader.poll(udp_raw, |payload| {
                    let now_us = Instant::now().duration_since(base).as_micros() as u64;
                    // Deliberately `peer_addr`, not the frame's address -- see the field doc.
                    client_net.handle_udp(payload, peer_addr, now_us);
                });
                if let Err(e) = polled {
                    return Err(NetExit {
                        failure: ThreadFailure::Net(format!("tsnet udp fd read failed: {e}")),
                        // Bad framing leaves the socket writable, so the
                        // server can still be told; EOF and errno cannot.
                        socket_dead: e.kind() != std::io::ErrorKind::InvalidData,
                    });
                }
            } else if fd == timer_fd.as_raw_fd() {
                let mut buf: u64 = 0;
                // SAFETY: valid open timerfd; buf is 8 valid writable bytes.
                unsafe {
                    let _ = libc::read(fd, &mut buf as *mut u64 as *mut libc::c_void, 8);
                }
                let now_us = Instant::now().duration_since(base).as_micros() as u64;
                client_net.on_timeout(now_us);
                let skips = client_net.record_skip_counts();
                if skips != skips_logged
                    && Instant::now().saturating_duration_since(skips_at) >= SKIP_LOG_EVERY
                {
                    skips_logged = skips;
                    skips_at = Instant::now();
                    tracing::info!(
                        reserved = skips.0,
                        unknown = skips.1,
                        malformed = skips.2,
                        "net thread: records skipped (reserved kind, unknown kind, malformed)"
                    );
                }
            } else if fd == wake_raw {
                ctl.wake().drain();
                // Another thread failed: leave, and close the connection.
                if ctl.fatal_pending() {
                    return Ok(());
                }
                loop {
                    match cmd_rx.try_recv() {
                        Ok(NetCommand::SendInput(bytes)) => {
                            let now_us = Instant::now().duration_since(base).as_micros() as u64;
                            client_net.send_input(bytes, now_us);
                        }
                        Ok(NetCommand::RequestDisplayMode { width, height }) => {
                            let now_us = Instant::now().duration_since(base).as_micros() as u64;
                            client_net.request_display_mode(width, height, now_us);
                        }
                        Ok(NetCommand::H264Result { frame_seq, outcome }) => {
                            let now_us = Instant::now().duration_since(base).as_micros() as u64;
                            client_net.h264_result(frame_seq, outcome, now_us);
                        }
                        Ok(NetCommand::Cdf53Coverage(reply_tx)) => {
                            let summary = client_net.cdf53_coverage_summary();
                            let incomplete = client_net
                                .cdf53_incomplete_tiles(crate::CDF53_INCOMPLETE_TILES_LIMIT);
                            let _ = reply_tx.send(crate::Cdf53Coverage {
                                summary,
                                incomplete,
                            });
                        }
                        Ok(NetCommand::SetTraceCapture { on }) => {
                            let now_us = Instant::now().duration_since(base).as_micros() as u64;
                            if on {
                                // Discard anything that arrived while capture
                                // was off before starting to accept records.
                                let bytes = client_net.read_feedback_return(now_us);
                                if !bytes.is_empty() {
                                    client_net.handle_server_stream(&bytes, now_us);
                                }
                            }
                            client_net.set_trace_capture(on, now_us);
                            mirror_server_trace_records(
                                client_net,
                                diagnostics,
                                capture_flag,
                                &mut seen_server_trace_epoch,
                            );
                            mirror_client_trace_marks_from(
                                client_net,
                                diagnostics,
                                capture_flag,
                                &mut seen_client_trace_epoch,
                            );
                        }
                        Ok(NetCommand::ClearServerTraceRecords) => {
                            // The shared ring and epoch were already updated
                            // by `DiagnosticsHandle::clear_server_trace_records`.
                            // Align the core to that generation instead of
                            // clearing unconditionally, so a record received
                            // after the clear is not dropped here.
                            client_net
                                .set_server_trace_generation(diagnostics.server_trace_epoch());
                            mirror_server_trace_records(
                                client_net,
                                diagnostics,
                                capture_flag,
                                &mut seen_server_trace_epoch,
                            );
                        }
                        Ok(NetCommand::Shutdown) => return Ok(()),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return Ok(()),
                    }
                }
            }
        }

        mirror_server_trace_records(
            client_net,
            diagnostics,
            capture_flag,
            &mut seen_server_trace_epoch,
        );
        mirror_client_trace_marks_from(
            client_net,
            diagnostics,
            capture_flag,
            &mut seen_client_trace_epoch,
        );
        if let ControlFlow::Break(failure) =
            route_net_events(client_net.take_events(), decode_tx, ctl)
        {
            return Err(NetExit {
                failure,
                socket_dead: false,
            });
        }

        while let Some(out) = client_net.poll_transmit() {
            if let Err(e) = write_frame(udp_raw, frame_buf, &out.payload, &out.destination) {
                tracing::warn!(error = %e, "udp frame write failed");
                diagnostics.note_warning(&format!("udp frame write failed: {e}"));
            }
        }

        // Always drain the return half: stats and partial frames keep
        // flowing while capture is off, and trace records drained before a
        // capture transition are ignored by the core's off accept guard.
        let now_us = Instant::now().duration_since(base).as_micros() as u64;
        let bytes = client_net.read_feedback_return(now_us);
        if !bytes.is_empty() {
            client_net.handle_server_stream(&bytes, now_us);
        }
        mirror_server_trace_records(
            client_net,
            diagnostics,
            capture_flag,
            &mut seen_server_trace_epoch,
        );
        let core_stats = client_net.stats_counts();
        if core_stats != last_core_stats {
            last_core_stats = core_stats;
            diagnostics.set_core_stats(core_stats.0, core_stats.1);
        }

        arm_timer(timer_fd.as_raw_fd(), client_net.poll_timeout(), base);
    }
}

/// The shortest gap between two `records skipped` log lines.
const SKIP_LOG_EVERY: Duration = Duration::from_secs(5);

/// Total time the closing packet may spend waiting for the tsnet socket.
const CLOSE_FLUSH_BUDGET: Duration = Duration::from_millis(100);

/// Leaving on purpose (duration, Ctrl-C/SIGTERM through the CLI's quit flag,
/// window close): tell the server, so it forgets the session now instead of
/// at its idle timeout. One best-effort CONNECTION_CLOSE is sent and never
/// retransmitted; if it is lost, the server's idle timeout covers it. The
/// write gives up silently after `budget`, because `disconnect()` joins this
/// thread before it drops the bridge, and a stalled reader must not hang it.
fn close_and_flush(
    client_net: &mut ClientNet,
    fd: RawFd,
    frame: &mut Vec<u8>,
    base: Instant,
    budget: Duration,
    reason: &'static [u8],
) {
    client_net.close(
        ghostframe_client_net::CLOSE_CODE_CLIENT_GONE,
        reason,
        Instant::now().duration_since(base).as_micros() as u64,
    );
    let give_up = Instant::now() + budget;
    while let Some(out) = client_net.poll_transmit() {
        ghostframe_tsnet::encode_frame_into(frame, &out.payload, &out.destination);
        if !write_all_until(fd, frame, give_up) {
            tracing::debug!("close flush abandoned: tsnet socket not writable in time");
            break;
        }
    }
}

/// Write all of `buf` to a non-blocking `fd`, waiting for `POLLOUT` only
/// until `give_up`. False if it could not finish.
fn write_all_until(fd: RawFd, buf: &[u8], give_up: Instant) -> bool {
    let mut off = 0;
    while off < buf.len() {
        let n = send_nosignal(fd, &buf[off..]);
        if n > 0 {
            off += n as usize;
            continue;
        }
        match std::io::Error::last_os_error().kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock => {
                let left = give_up.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return false;
                }
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // SAFETY: single-element array, valid for the call.
                unsafe {
                    libc::poll(&mut pfd, 1, left.as_millis().max(1) as i32);
                }
            }
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervise::CLOSE_REASON_NORMAL;
    use ghostframe_client_core::Event;
    use ghostframe_protocol::eviction::EvictionReason;

    /// A burst of frames plus a partial tail: every complete frame comes out
    /// in order, the tail is kept, and completing it later yields exactly one
    /// more packet (the single end-of-burst drain must keep the tail intact).
    #[test]
    fn frame_reader_handles_a_burst_and_keeps_the_partial_tail() {
        let mut fds = [0i32; 2];
        // SAFETY: valid 2-element array.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK,
                0,
                fds.as_mut_ptr(),
            )
        };
        assert_eq!(rc, 0);
        let (rd, wr) = (fds[0], fds[1]);
        let addr: SocketAddr = "100.64.0.1:443".parse().unwrap();
        let mut stream = Vec::new();
        for i in 0u8..5 {
            stream.extend(ghostframe_tsnet::encode_frame(
                &vec![i; 10 + i as usize],
                &addr,
            ));
        }
        let cut = stream.len() - 7; // inside the 5th frame
        let put = |bytes: &[u8]| {
            // SAFETY: `bytes` is a live slice of `bytes.len()` readable bytes and
            // `wr` is the open write end of the socketpair made above.
            let n = unsafe { libc::write(wr, bytes.as_ptr() as *const libc::c_void, bytes.len()) };
            assert_eq!(n as usize, bytes.len());
        };
        put(&stream[..cut]);
        let mut r = FrameReader::new();
        let mut first = Vec::new();
        r.poll(rd, |p| first.push(p.to_vec())).unwrap();
        assert_eq!(first.len(), 4);
        for (i, p) in first.iter().enumerate() {
            assert_eq!(*p, vec![i as u8; 10 + i]);
        }
        put(&stream[cut..]);
        let mut second = Vec::new();
        r.poll(rd, |p| second.push(p.to_vec())).unwrap();
        assert_eq!(second, vec![vec![4u8; 14]]);
        assert!(r.buf.is_empty());
        // SAFETY: both fds come from the socketpair above and are closed once.
        unsafe {
            libc::close(rd);
            libc::close(wr);
        }
    }

    /// A payload_len that runs past the frame's own end is corrupt framing,
    /// not a packet: no payload may be handed out for it.
    #[test]
    fn frame_reader_rejects_a_payload_longer_than_its_frame() {
        let mut fds = [0i32; 2];
        // SAFETY: valid 2-element array.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK,
                0,
                fds.as_mut_ptr(),
            )
        };
        assert_eq!(rc, 0);
        let (rd, wr) = (fds[0], fds[1]);
        let addr: SocketAddr = "100.64.0.1:443".parse().unwrap();
        let mut frame = ghostframe_tsnet::encode_frame(&[1u8; 10], &addr);
        let too_long = frame.len() as u32;
        frame[4..8].copy_from_slice(&too_long.to_be_bytes());
        // SAFETY: `frame` is a live buffer of `frame.len()` readable bytes and
        // `wr` is the open write end of the socketpair made above.
        let n = unsafe { libc::write(wr, frame.as_ptr() as *const libc::c_void, frame.len()) };
        assert_eq!(n as usize, frame.len());
        let mut seen = 0;
        let err = FrameReader::new().poll(rd, |_| seen += 1).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(seen, 0);
        // SAFETY: both fds come from the socketpair above and are closed once.
        unsafe {
            libc::close(rd);
            libc::close(wr);
        }
    }

    #[test]
    fn eviction_becomes_a_disconnect_naming_the_cause() {
        let ev = host_event_for(&Event::Evicted {
            reason: EvictionReason::DisplacedByNewSession,
        });
        match ev {
            Some(ClientEvent::Disconnected { reason, expected }) => {
                assert!(
                    reason.contains("DisplacedByNewSession"),
                    "the reason must name the cause so an embedder can tell \
                     displacement from a network failure, got {reason:?}"
                );
                assert!(
                    expected,
                    "eviction is a deliberate, expected disconnect -- a \
                     host must be able to exit cleanly on it"
                );
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }
    }

    #[test]
    fn connection_loss_is_not_an_expected_disconnect() {
        // Distinct from eviction: this is quinn's own `ConnectionLost`
        // (idle timeout, reset, TLS failure, ...), not the server
        // explaining itself. A host must not exit 0 on it.
        match host_event_for_connection_lost("timed out".to_string()) {
            ClientEvent::Disconnected { reason, expected } => {
                assert_eq!(reason, "timed out");
                assert!(
                    !expected,
                    "a transport failure must not report as an expected \
                     disconnect, or a real crash would exit 0"
                );
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }
    }

    #[test]
    fn frame_dimensions_still_maps_to_resized() {
        // Regression guard on the extraction itself.
        assert_eq!(
            host_event_for(&Event::FrameDimensions {
                width: 800,
                height: 600
            }),
            Some(ClientEvent::Resized {
                width: 800,
                height: 600
            })
        );
    }

    #[test]
    fn unknown_eviction_reason_still_names_the_byte() {
        // `EvictionReason::Unknown` carries the raw byte so an
        // operator debugging a version skew gets the number, not just
        // "unknown" -- confirm that byte actually reaches the embedder's
        // disconnect reason string.
        let ev = host_event_for(&Event::Evicted {
            reason: EvictionReason::Unknown(0x7A),
        });
        match ev {
            Some(ClientEvent::Disconnected { reason, expected }) => {
                assert!(
                    reason.contains("122") || reason.contains("7A") || reason.contains("7a"),
                    "expected the raw byte to be visible in the reason, got {reason:?}"
                );
                assert!(expected, "an unrecognized reason is still an eviction");
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }
    }

    fn socketpair() -> (RawFd, RawFd) {
        let mut fds = [0i32; 2];
        // SAFETY: valid 2-element array.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK,
                0,
                fds.as_mut_ptr(),
            )
        };
        assert_eq!(rc, 0);
        (fds[0], fds[1])
    }

    fn connecting_client() -> (ClientNet, Instant) {
        let cfg = ghostframe_client_net::ClientNetConfig {
            server_name: "localhost".into(),
            server_cert_sha256: [0; 32],
            supports_h264: false,
            display: None,
        };
        let mut c = ClientNet::new(cfg, 0).unwrap();
        c.connect("[::1]:443".parse().unwrap(), 0).unwrap();
        (c, Instant::now())
    }

    #[test]
    fn close_and_flush_writes_a_frame_to_the_socket() {
        let (rd, wr) = socketpair();
        let (mut c, base) = connecting_client();
        // Drop the Initial so only what close_and_flush emits is counted.
        while c.poll_transmit().is_some() {}
        let mut buf = Vec::new();
        close_and_flush(
            &mut c,
            wr,
            &mut buf,
            base,
            Duration::from_millis(100),
            CLOSE_REASON_NORMAL,
        );
        let mut got = [0u8; 8];
        // SAFETY: valid fd and buffer.
        let n = unsafe { libc::read(rd, got.as_mut_ptr().cast(), got.len()) };
        assert!(n > 0, "a close frame must reach the socket");
        // SAFETY: fds from socketpair.
        unsafe {
            libc::close(rd);
            libc::close(wr);
        }
    }

    #[test]
    fn close_and_flush_gives_up_when_the_socket_is_full() {
        let (rd, wr) = socketpair();
        // Fill the buffer; the peer never reads.
        let junk = [0u8; 4096];
        loop {
            // SAFETY: valid fd and buffer.
            let n = unsafe { libc::write(wr, junk.as_ptr().cast(), junk.len()) };
            if n < 0 {
                break;
            }
        }
        let (mut c, base) = connecting_client();
        let mut buf = Vec::new();
        let t = Instant::now();
        close_and_flush(
            &mut c,
            wr,
            &mut buf,
            base,
            Duration::from_millis(100),
            CLOSE_REASON_NORMAL,
        );
        assert!(
            Instant::now().duration_since(t) < Duration::from_millis(500),
            "{:?}",
            Instant::now().duration_since(t)
        );
        // SAFETY: fds from socketpair.
        unsafe {
            libc::close(rd);
            libc::close(wr);
        }
    }

    // ---- supervision ----------------------------------------------------

    const WAIT: Duration = Duration::from_secs(5);

    fn session() -> (Arc<crate::event::EventQueue>, Arc<SessionCtl>) {
        let queue = Arc::new(crate::event::EventQueue::new().expect("queue"));
        let ctl = SessionCtl::new(Arc::clone(&queue)).expect("ctl");
        (queue, ctl)
    }

    fn popped(queue: &crate::event::EventQueue) -> Vec<ClientEvent> {
        std::iter::from_fn(|| queue.pop()).collect()
    }

    fn dims(width: u32) -> ClientNetEvent {
        ClientNetEvent::Core(Event::FrameDimensions { width, height: 8 })
    }

    /// The decode thread's channel closing is fatal to the net thread: it
    /// acknowledges on receipt, so carrying on would keep telling the server
    /// tiles arrived while nothing draws them.
    #[test]
    fn closed_decode_channel_is_fatal() {
        let (queue, ctl) = session();
        let (decode_tx, decode_rx) = crate::backlog::counted();
        drop(decode_rx);
        let flow = route_net_events([dims(640)], &decode_tx, &ctl);
        assert!(
            matches!(flow, ControlFlow::Break(ThreadFailure::DecodeGone)),
            "{flow:?}"
        );
        // The host still learned of the resize before the thread gave up.
        assert_eq!(
            popped(&queue),
            vec![ClientEvent::Resized {
                width: 640,
                height: 8
            }]
        );
    }

    fn a_tile(len: usize) -> ClientNetEvent {
        ClientNetEvent::Core(Event::TileReady {
            frame_seq: 0,
            tile_x: 0,
            tile_y: 0,
            rgba: vec![0; len],
        })
    }

    /// Tiles queued for decode were acknowledged on receipt and cannot be
    /// dropped, so a backlog past the ceiling ends the net thread with a
    /// message that says so, instead of growing until the process is killed.
    #[test]
    fn backlog_ceiling_is_fatal() {
        let (_queue, ctl) = session();
        let (decode_tx, _decode_rx) = crate::backlog::counted();

        // One tile's weight, so that the first of two lands on the right side
        // of the ceiling and the second on the wrong one.
        let one = crate::backlog::Weigh::weight(&Event::TileReady {
            frame_seq: 0,
            tile_x: 0,
            tile_y: 0,
            rgba: vec![0; 64],
        })
        .unwrap();
        // Premise: a backlog under the ceiling is not fatal.
        decode_tx
            .backlog()
            .sent(BACKLOG_CEILING_BYTES - 2 * one + 1);
        assert!(matches!(
            route_net_events([a_tile(64)], &decode_tx, &ctl),
            ControlFlow::Continue(())
        ));

        // The tile that tips it over is.
        match route_net_events([a_tile(64), a_tile(64)], &decode_tx, &ctl) {
            ControlFlow::Break(ThreadFailure::Net(why)) => {
                assert!(why.contains("decode backlog exceeded"), "{why}");
            }
            other => panic!("expected the backlog to be fatal, got {other:?}"),
        }
    }

    #[test]
    fn a_live_decode_channel_receives_every_core_event_in_order() {
        let (_queue, ctl) = session();
        let (decode_tx, decode_rx) = crate::backlog::counted();
        let flow = route_net_events([dims(1), dims(2), dims(3)], &decode_tx, &ctl);
        assert!(matches!(flow, ControlFlow::Continue(())));
        let got: Vec<u32> = decode_rx
            .try_iter()
            .map(|e| match e {
                Event::FrameDimensions { width, .. } => width,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(got, [1, 2, 3]);
    }

    /// An eviction is followed by the transport closing: the host must see one
    /// terminal event, and it is the eviction (the cause, `expected`).
    #[test]
    fn eviction_then_connection_lost_is_one_disconnect() {
        let (queue, ctl) = session();
        let (decode_tx, _decode_rx) = crate::backlog::counted();
        let events = [
            ClientNetEvent::Core(Event::Evicted {
                reason: EvictionReason::DisplacedByNewSession,
            }),
            ClientNetEvent::ConnectionLost {
                reason: "closed by peer".into(),
            },
        ];
        assert!(matches!(
            route_net_events(events, &decode_tx, &ctl),
            ControlFlow::Continue(())
        ));
        let evs = popped(&queue);
        assert_eq!(evs.len(), 1, "{evs:?}");
        assert!(
            matches!(&evs[0], ClientEvent::Disconnected { expected: true, reason }
                if reason.contains("DisplacedByNewSession")),
            "{evs:?}"
        );
    }

    /// Spawn `run` under the supervisor on a socketpair; the other end is
    /// returned. The session is live.
    #[allow(
        clippy::type_complexity,
        reason = "a test helper's return tuple, unpacked at each call site"
    )]
    fn spawn_net(
        peer_open: bool,
        before_spawn: impl FnOnce(&SessionCtl),
    ) -> (
        Arc<crate::event::EventQueue>,
        Arc<SessionCtl>,
        std::thread::JoinHandle<()>,
        std::sync::mpsc::Sender<NetCommand>,
        RawFd,
    ) {
        use std::os::fd::FromRawFd;
        let (queue, ctl) = session();
        before_spawn(&ctl);
        ctl.go_live();
        let (ours, theirs) = socketpair();
        let (mut client_net, base) = connecting_client();
        // Only what the thread itself sends is of interest.
        while client_net.poll_transmit().is_some() {}
        let (decode_tx, decode_rx) = crate::backlog::counted();
        // Keep the decode side alive for the whole test.
        #[expect(
            clippy::mem_forget,
            reason = "leaking the receiver keeps the decode side alive for the whole test, with no owner to drop it"
        )]
        std::mem::forget(decode_rx);
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        if !peer_open {
            // SAFETY: fd from socketpair, closed once.
            unsafe { libc::close(theirs) };
        }
        let args = NetThreadArgs {
            client_net,
            // SAFETY: `ours` is a fresh fd this thread now owns.
            udp_fd: unsafe { OwnedFd::from_raw_fd(ours) },
            ctl: Arc::clone(&ctl),
            cmd_rx,
            decode_tx,
            base,
            peer_addr: "[::1]:443".parse().unwrap(),
            diagnostics: crate::DiagnosticsHandle::default(),
        };
        let h = crate::supervise::spawn_supervised(Role::Net, Arc::clone(&ctl), move || run(args))
            .expect("spawn");
        (queue, ctl, h, cmd_tx, theirs)
    }

    fn join_within(h: std::thread::JoinHandle<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(h.join());
        });
        rx.recv_timeout(WAIT)
            .expect("the net thread did not end")
            .expect("no unwind past the supervisor");
    }

    /// The tsnet socket's peer going away is the net thread failing, and the
    /// host is told, instead of a logged line and a thread that just ended.
    #[test]
    fn udp_eof_is_a_net_failure_the_host_hears_about() {
        let (queue, _ctl, h, _cmd_tx, _theirs) = spawn_net(false, |_| {});
        join_within(h);
        let evs = popped(&queue);
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert!(
            matches!(&evs[0], ClientEvent::Error { message } if message.contains("gf-net")),
            "{evs:?}"
        );
        assert!(
            matches!(
                &evs[1],
                ClientEvent::Disconnected {
                    expected: false,
                    ..
                }
            ),
            "{evs:?}"
        );
    }

    /// Another thread failing wakes the net thread, which leaves its loop
    /// (and closes the connection) rather than carrying on acknowledging.
    #[test]
    fn a_failure_elsewhere_ends_the_net_thread() {
        let (queue, ctl, h, _cmd_tx, theirs) = spawn_net(true, |_| {});
        // Long enough for the thread to be blocked in `epoll_wait`: only the
        // wake-up can end it now.
        std::thread::sleep(Duration::from_millis(150));
        ctl.fail(Role::Render, &ThreadFailure::Panic("gpu".into()));
        join_within(h);
        let evs = popped(&queue);
        // Exactly the one report from the failing thread, none from this one.
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert!(matches!(&evs[0], ClientEvent::Error { message } if message.contains("gf-render")));
        // The close frame reached the socket. (The Initial was drained in
        // `spawn_net`, so these bytes can only be the CONNECTION_CLOSE.)
        let mut got = [0u8; 8];
        // SAFETY: valid fd and buffer.
        let n = unsafe { libc::read(theirs, got.as_mut_ptr().cast(), got.len()) };
        assert!(n > 0, "the connection must be closed toward the server");
        // SAFETY: fd from socketpair.
        unsafe { libc::close(theirs) };
    }

    /// A thread that failed while `connect` was still starting the net thread
    /// is not forgotten: the wake it signalled is still pending when the net
    /// thread first waits.
    #[test]
    fn a_failure_before_the_net_thread_started_still_ends_it() {
        let (queue, _ctl, h, _cmd_tx, theirs) = spawn_net(true, |ctl| {
            ctl.fail(Role::Render, &ThreadFailure::Panic("early".into()));
        });
        join_within(h);
        let evs = popped(&queue);
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert!(matches!(&evs[0], ClientEvent::Error { message } if message.contains("early")));
        // SAFETY: fd from socketpair.
        unsafe { libc::close(theirs) };
    }

    /// Bad framing on the tsnet socket fails the thread, but the socket still
    /// works, so the server is still told: a close goes out.
    #[test]
    fn a_framing_error_fails_the_thread_and_still_closes_the_connection() {
        let (queue, _ctl, h, _cmd_tx, theirs) = spawn_net(true, |_| {});
        // A total_len far beyond MAX_FRAME_LEN.
        let bad = [0xffu8; 8];
        // SAFETY: valid fd and buffer.
        let w = unsafe { libc::write(theirs, bad.as_ptr().cast(), bad.len()) };
        assert_eq!(w, 8);
        join_within(h);
        let evs = popped(&queue);
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert!(
            matches!(&evs[0], ClientEvent::Error { message } if message.contains("out of range")),
            "{evs:?}"
        );
        let mut got = [0u8; 8];
        // SAFETY: valid fd and buffer.
        let n = unsafe { libc::read(theirs, got.as_mut_ptr().cast(), got.len()) };
        assert!(n > 0, "the server must still be told the client is leaving");
        // SAFETY: fd from socketpair.
        unsafe { libc::close(theirs) };
    }

    /// A deliberate shutdown ends the thread and reports nothing.
    #[test]
    fn a_shutdown_command_ends_the_net_thread_quietly() {
        let (queue, ctl, h, cmd_tx, theirs) = spawn_net(true, |_| {});
        ctl.begin_shutdown();
        cmd_tx.send(NetCommand::Shutdown).unwrap();
        ctl.wake().signal();
        join_within(h);
        assert!(popped(&queue).is_empty());
        // SAFETY: fd from socketpair.
        unsafe { libc::close(theirs) };
    }

    static SIGPIPES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    extern "C" fn count_sigpipe(_: libc::c_int) {
        SIGPIPES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Writing the closing packet to a peer that has gone must not raise
    /// SIGPIPE, whose default action kills the embedding process. A handler
    /// that counts, not the default disposition, so a regression fails this
    /// test instead of killing the whole test binary (and any test beside it).
    #[test]
    fn writing_to_a_closed_peer_is_an_error_not_a_signal() {
        let (rd, wr) = socketpair();
        // SAFETY: fd from socketpair.
        unsafe { libc::close(rd) };
        // SAFETY: installing a handler that only touches an atomic.
        let old = unsafe {
            libc::signal(
                libc::SIGPIPE,
                count_sigpipe as *const () as libc::sighandler_t,
            )
        };
        let before = SIGPIPES.load(std::sync::atomic::Ordering::SeqCst);
        let n = send_nosignal(wr, b"x");
        let after = SIGPIPES.load(std::sync::atomic::Ordering::SeqCst);
        // SAFETY: restore what was there; fd from socketpair.
        unsafe {
            libc::signal(libc::SIGPIPE, old);
            libc::close(wr);
        }
        assert!(n < 0, "the write must fail with EPIPE");
        assert_eq!(before, after, "the write raised SIGPIPE");
    }

    #[test]
    fn mirror_server_trace_records_does_not_restore_stale_records_after_disable() {
        use ghostframe_client_core::trace::ServerTraceEntry;
        use ghostframe_protocol::trace::{ServerTraceRecord, TraceRecordWire};

        let (mut client_net, _base) = connecting_client();
        let record = ServerTraceRecord {
            frame_seq: 17,
            input_echo: 900,
            echo_source: 1,
            capture_us: 5,
            stages: [10, 20],
            ..Default::default()
        };
        let frame = TraceRecordWire::from_record(&record).encode_frame();
        client_net.set_trace_capture(true, 0);
        client_net.handle_server_stream(&frame, 0);
        assert_eq!(
            client_net.server_trace_records(),
            &[ServerTraceEntry::new(record)]
        );

        let handle = crate::DiagnosticsHandle::default();
        let flag = handle.capture_flag();
        let mut seen_epoch = handle.server_trace_epoch();
        handle.set_trace_capture(true);
        // The record was received before this capture transition: the epoch
        // change must clear it from the authoritative core ring as well.
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert!(client_net.server_trace_records().is_empty());
        assert!(
            handle
                .state()
                .lock()
                .unwrap()
                .server_trace_records
                .is_empty(),
            "mirror must not import records received before re-enable"
        );

        // A record received after capture is enabled is mirrored normally.
        client_net.handle_server_stream(&frame, 0);
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records,
            vec![ServerTraceEntry::new(record)]
        );

        // Disable clears the state under its lock while the fast-path atomic
        // flag is still stale-true, as in the disable/net-thread interleaving.
        handle.set_trace_capture(false);
        assert!(
            handle
                .state()
                .lock()
                .unwrap()
                .server_trace_records
                .is_empty()
        );
        flag.store(true, AtomicOrdering::Relaxed);
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert!(client_net.server_trace_records().is_empty());
        assert!(
            handle
                .state()
                .lock()
                .unwrap()
                .server_trace_records
                .is_empty(),
            "mirror must not restore stale records while trace_capture is off"
        );

        // A stale record already in state while capture is off is cleared,
        // never kept or restored from the core's old ring.
        handle
            .state()
            .lock()
            .unwrap()
            .server_trace_records
            .push(ServerTraceEntry::new(record));
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert!(
            handle
                .state()
                .lock()
                .unwrap()
                .server_trace_records
                .is_empty()
        );

        // An explicit clear bumps the epoch, so mirror cannot restore the core
        // ring's records from before the clear.
        flag.store(false, AtomicOrdering::Relaxed);
        handle.set_trace_capture(true);
        // Apply the new capture epoch first, as the net loop does before the
        // new window's records arrive.
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        client_net.set_trace_capture(true, 0);
        client_net.handle_server_stream(&frame, 0);
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records,
            vec![ServerTraceEntry::new(record)]
        );
        handle.clear_server_trace_records();
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert!(client_net.server_trace_records().is_empty());
        assert!(
            handle
                .state()
                .lock()
                .unwrap()
                .server_trace_records
                .is_empty(),
            "mirror must not restore records present before clear"
        );
    }

    #[test]
    fn events_survive_mirror_and_clear_with_capture_off() {
        use ghostframe_client_core::trace::ServerTraceEntry;
        use ghostframe_protocol::trace::{
            ServerTraceEvent, ServerTraceRecord, TraceEventKind, TraceEventWire, TraceRecordWire,
        };

        let (mut client_net, _base) = connecting_client();
        let record = ServerTraceRecord {
            frame_seq: 21,
            input_echo: 900,
            echo_source: 1,
            capture_us: 5,
            stages: [10, 20],
            ..Default::default()
        };
        let event = ServerTraceEvent {
            kind: TraceEventKind::Loss,
            offset_us: 55,
            bundle_seq: Some(3),
            reason: Some(1),
            ..Default::default()
        };
        let entry = ServerTraceEntry {
            record,
            events: vec![event],
        };
        let record_frame = TraceRecordWire::from_record(&entry.record).encode_frame();
        let event_frame = TraceEventWire::from_event(entry.record.frame_seq, &event).encode_frame();

        let handle = crate::DiagnosticsHandle::default();
        let flag = handle.capture_flag();
        handle.set_trace_capture(true);
        let mut seen_epoch = handle.server_trace_epoch();
        // Sync the new capture epoch before the net core receives frames.
        client_net.set_trace_capture(true, 0);
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);

        client_net.handle_server_stream(&record_frame, 0);
        client_net.handle_server_stream(&event_frame, 0);
        assert_eq!(
            client_net.server_trace_records(),
            std::slice::from_ref(&entry)
        );
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records,
            vec![entry.clone()],
            "events survive the mirror"
        );

        // Clearing through the shared handle clears both the mirrored state
        // and the net core's authoritative ring, events included.
        handle.clear_server_trace_records();
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert!(client_net.server_trace_records().is_empty());
        assert!(
            handle
                .state()
                .lock()
                .unwrap()
                .server_trace_records
                .is_empty()
        );

        // Receive the same entry again, then disable capture: turning capture
        // off clears the core ring and the mirrored snapshot.
        client_net.handle_server_stream(&record_frame, 0);
        client_net.handle_server_stream(&event_frame, 0);
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records,
            vec![entry]
        );

        handle.set_trace_capture(false);
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert!(client_net.server_trace_records().is_empty());
        assert!(
            handle
                .state()
                .lock()
                .unwrap()
                .server_trace_records
                .is_empty()
        );
    }

    #[test]
    fn post_clear_marks_survive_the_lazy_mirror_sync() {
        use ghostframe_client_core::trace::{TraceDecoder, TracePhase};

        let (mut client_net, _base) = connecting_client();
        let handle = crate::DiagnosticsHandle::default();
        let flag = handle.capture_flag();
        handle.set_trace_capture(true);
        let mut seen_epoch = handle.trace_epoch();
        client_net.set_trace_capture(true, 0);
        client_net
            .set_trace_epoch_sources(handle.trace_epoch_arc(), handle.server_trace_epoch_arc());
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_epoch);
        client_net.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 9,
                decoder: TraceDecoder::CpuTile,
            },
            50,
        );
        client_net.apply_trace_phase(
            TracePhase::DecodeEnd {
                frame_seq: 9,
                decoder: TraceDecoder::CpuTile,
            },
            70,
        );
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(handle.trace_stages_for(9).decode_us, Some(20));

        handle.clear_trace_marks();
        // Marks recorded after the clear, before the next mirror pass, belong
        // to the new capture window and must survive the epoch sync.
        handle.apply_trace_phase(TracePhase::RenderStart { frame_seq: 8 }, 200);
        client_net.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            100,
        );
        client_net.apply_trace_phase(
            TracePhase::DecodeEnd {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            180,
        );
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(
            handle.trace_stages_for(7).decode_us,
            Some(80),
            "core marks applied after clear survive the mirror"
        );
        assert_eq!(handle.trace_mark_count(), 2, "old frame 9 stays cleared");
        assert_eq!(
            handle.trace_stages_for(9).decode_us,
            None,
            "pre-clear marks are not restored"
        );
    }

    #[test]
    fn server_records_received_after_clear_survive_the_lazy_mirror_sync() {
        use ghostframe_client_core::trace::ServerTraceEntry;
        use ghostframe_protocol::trace::{ServerTraceRecord, TraceRecordWire};

        let (mut client_net, _base) = connecting_client();
        let handle = crate::DiagnosticsHandle::default();
        let flag = handle.capture_flag();
        handle.set_trace_capture(true);
        let mut seen_epoch = handle.server_trace_epoch();
        client_net.set_trace_capture(true, 0);
        client_net
            .set_trace_epoch_sources(handle.trace_epoch_arc(), handle.server_trace_epoch_arc());
        let record = |frame_seq| ServerTraceRecord {
            frame_seq,
            input_echo: 900,
            echo_source: 1,
            capture_us: 5,
            stages: [10, 20],
            ..Default::default()
        };
        let first = record(17);
        client_net.handle_server_stream(&TraceRecordWire::from_record(&first).encode_frame(), 0);
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records,
            vec![ServerTraceEntry::new(first)]
        );

        handle.clear_server_trace_records();
        let second = record(18);
        client_net.handle_server_stream(&TraceRecordWire::from_record(&second).encode_frame(), 0);
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records,
            vec![ServerTraceEntry::new(second)],
            "a record received after clear survives the epoch sync"
        );
    }

    #[test]
    fn server_only_clear_preserves_core_client_marks_and_new_marks_still_sync() {
        use ghostframe_client_core::trace::{TraceDecoder, TracePhase};

        let (mut client_net, _base) = connecting_client();
        let handle = crate::DiagnosticsHandle::default();
        let flag = handle.capture_flag();
        handle.set_trace_capture(true);
        let mut seen_client_epoch = handle.trace_epoch();
        let mut seen_server_epoch = handle.server_trace_epoch();
        client_net.set_trace_capture(true, 0);
        client_net
            .set_trace_epoch_sources(handle.trace_epoch_arc(), handle.server_trace_epoch_arc());
        client_net.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            100,
        );
        client_net.apply_trace_phase(
            TracePhase::DecodeEnd {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            180,
        );
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_client_epoch);
        assert_eq!(handle.trace_stages_for(7).decode_us, Some(80));

        handle.clear_server_trace_records();
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_server_epoch);
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_client_epoch);
        assert_eq!(
            handle.trace_stages_for(7).decode_us,
            Some(80),
            "server-only clear keeps core client marks"
        );
        assert_eq!(handle.trace_mark_count(), 1);

        // The client window's generation is unchanged, so later marks still
        // land in the current window.
        client_net.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 8,
                decoder: TraceDecoder::CpuTile,
            },
            200,
        );
        client_net.apply_trace_phase(
            TracePhase::DecodeEnd {
                frame_seq: 8,
                decoder: TraceDecoder::CpuTile,
            },
            260,
        );
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_client_epoch);
        assert_eq!(handle.trace_stages_for(8).decode_us, Some(60));
        assert_eq!(handle.trace_mark_count(), 2);
    }

    #[test]
    fn mirror_client_trace_marks_copies_only_while_capturing_and_clears_on_epoch() {
        use ghostframe_client_core::trace::{TraceDecoder, TracePhase};

        let (mut client_net, _base) = connecting_client();
        assert!(client_net.trace_marks().is_empty());
        let handle = crate::DiagnosticsHandle::default();
        let flag = handle.capture_flag();
        let mut seen_epoch = handle.trace_epoch();
        client_net.set_trace_capture(true, 0);
        client_net.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            100,
        );

        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(handle.trace_mark_count(), 0, "off path ignores marks");

        handle.set_trace_capture(true);
        assert!(flag.load(AtomicOrdering::Acquire));
        // The enable bumps the capture epoch; that first transition clears the
        // stale mirrors, and the next pass imports marks received after enable.
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(handle.trace_mark_count(), 0);
        assert!(client_net.trace_marks().is_empty());
        client_net.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            100,
        );
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(handle.trace_mark_count(), 1);

        client_net.apply_trace_phase(
            TracePhase::DecodeEnd {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            180,
        );
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(handle.trace_stages_for(7).decode_us, Some(80));

        // A reset epoch clears the mirrored marks and the core's authoritative
        // marks, so a later pass cannot restore marks from before the reset.
        handle.reset_trace_rings();
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(handle.trace_mark_count(), 0);
        assert!(client_net.trace_marks().is_empty());
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(handle.trace_mark_count(), 0);

        handle.set_trace_capture(false);
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_epoch);
        assert_eq!(handle.trace_mark_count(), 0);
    }

    #[test]
    fn clearing_trace_samples_or_marks_clears_core_marks_and_preserves_server_records() {
        use ghostframe_client_core::trace::ServerTraceEntry;
        use ghostframe_client_core::trace::{TraceDecoder, TracePhase};
        use ghostframe_protocol::trace::{ServerTraceRecord, TraceRecordWire};

        let (mut client_net, _base) = connecting_client();
        let handle = crate::DiagnosticsHandle::default();
        let flag = handle.capture_flag();
        handle.set_trace_capture(true);
        let mut seen_client_epoch = handle.trace_epoch();
        let mut seen_server_epoch = handle.server_trace_epoch();
        client_net.set_trace_capture(true, 0);

        let record = ServerTraceRecord {
            frame_seq: 17,
            input_echo: 900,
            echo_source: 1,
            capture_us: 5,
            stages: [10, 20],
            ..Default::default()
        };
        let frame = TraceRecordWire::from_record(&record).encode_frame();
        client_net.handle_server_stream(&frame, 0);
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_server_epoch);
        let entry = ServerTraceEntry::new(record);
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records,
            vec![entry.clone()]
        );

        let apply_mark = |client_net: &mut ClientNet, frame_seq, decoder, at_us| {
            client_net.apply_trace_phase(TracePhase::DecodeStart { frame_seq, decoder }, at_us);
            client_net.apply_trace_phase(TracePhase::DecodeEnd { frame_seq, decoder }, at_us + 80);
        };
        apply_mark(&mut client_net, 7, TraceDecoder::CpuTile, 100);
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_client_epoch);
        assert_eq!(handle.trace_stages_for(7).decode_us, Some(80));

        // Clearing marks clears both the snapshot and the core's authoritative
        // marks, and repeated mirror passes cannot bring them back.
        handle.clear_trace_marks();
        assert_eq!(handle.trace_mark_count(), 0);
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_client_epoch);
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_client_epoch);
        assert_eq!(handle.trace_mark_count(), 0);
        assert!(client_net.trace_marks().is_empty());
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_server_epoch);
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records,
            vec![entry.clone()],
            "clearing client marks leaves server trace records alone"
        );

        // Clearing samples drops samples and marks, and likewise cannot be
        // undone by the mirror; server trace records still survive.
        apply_mark(&mut client_net, 8, TraceDecoder::CpuTile, 200);
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_client_epoch);
        assert_eq!(handle.trace_stages_for(8).decode_us, Some(80));
        handle.clear_trace_samples();
        assert_eq!(handle.trace_mark_count(), 0);
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_client_epoch);
        mirror_client_trace_marks_from(&mut client_net, &handle, &flag, &mut seen_client_epoch);
        assert_eq!(handle.trace_mark_count(), 0);
        assert!(client_net.trace_marks().is_empty());
        mirror_server_trace_records(&mut client_net, &handle, &flag, &mut seen_server_epoch);
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records,
            vec![entry],
            "clearing samples leaves server trace records alone"
        );
    }
}
