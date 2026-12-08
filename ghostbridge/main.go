// SPDX-License-Identifier: MIT OR Apache-2.0

package main

/*
#include <stdint.h>
#include <string.h>
typedef int32_t gbridge_status;
*/
import "C"

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"net/netip"
	"os"
	"regexp"
	"strings"
	"sync"
	"syscall"
	"time"
	"unsafe"

	"tailscale.com/envknob"
	"tailscale.com/ipn/ipnstate"
	"tailscale.com/net/netns"
	"tailscale.com/tsnet"
)

func init() {
	// TS_DEBUG_USE_DERP_HTTP=1 makes the tailscale DERP client connect to the
	// DERP relay server using HTTP instead of HTTPS. This is required when
	// using headscale's embedded DERP without TLS (http:// server_url) — i.e.
	// the e2e harness — but it breaks the public Tailscale network, whose
	// DERP relays only accept HTTPS. Forcing it on unconditionally caused
	// every production node to silently time out on all DERP regions,
	// leaving WireGuard with no relay path and browser HTTPS connections
	// stalling out as NS_ERROR_NET_INTERRUPT.
	//
	// Heuristic: an http:// TS_CONTROL_URL means the operator is pointing us
	// at a plain-HTTP control plane (headscale), whose embedded DERP has no
	// TLS either. An empty one means we're joining the public Tailscale
	// network and must use HTTPS DERP, and an https:// one is a TLS control
	// plane whose DERP is TLS too. A control URL handed to gbridge_new
	// instead (the CLI's saved login settings) is judged by the same rule,
	// in setControlURL.
	//
	// envknob.Setenv is required (not plain os.Setenv) because tailscale
	// packages register their env knobs at package-init time; the
	// already-registered pointer needs to be updated.
	if derpHTTPForControlURL(os.Getenv("TS_CONTROL_URL")) {
		optIntoDERPHTTP("init: TS_CONTROL_URL is an http:// URL")
	} else if os.Getenv("TS_CONTROL_URL") != "" {
		log.Printf("ghostbridge: init: TS_CONTROL_URL is set but not http://, leaving TS_DEBUG_USE_DERP_HTTP alone")
	} else if explicit := os.Getenv("TS_DEBUG_USE_DERP_HTTP"); explicit != "" {
		log.Printf("ghostbridge: init: TS_DEBUG_USE_DERP_HTTP already set to %q", explicit)
	} else {
		log.Printf("ghostbridge: init: production path (public Tailscale) — leaving TS_DEBUG_USE_DERP_HTTP unset for HTTPS DERP")
	}

	// netns socket protection (SO_MARK, or SO_BINDTODEVICE on the
	// default-route interface when marking needs a privilege we lack) keeps
	// this node's own sockets -- WireGuard, DERP, control -- out of the
	// host's tailnet routing.
	//
	// "A userspace tsnet node has no TUN, so this is unnecessary" is true of
	// this process and false of the machine. A host that also runs tailscaled
	// with --accept-routes (or an exit node) has policy routing (table 52)
	// that sends every unmarked packet for a routed prefix into its
	// tailscale0. With protection off, this node's "direct" WireGuard
	// packets to a peer on the LAN went into the host's tunnel via a subnet
	// router advertising that LAN: small TCP packets squeezed through, QUIC's
	// 1200-byte datagrams did not fit tailscale0's 1280-byte MTU, and the
	// native client sat on a black window. Unprivileged, SO_MARK fails and
	// netns falls back to SO_BINDTODEVICE, which Linux allows without
	// privilege since 5.7 (and whose failure netns ignores for non-root, so
	// an older kernel is no worse off than with protection disabled).
	//
	// Off on the headscale path only: there, DERP sits behind Docker port
	// mapping and binding to the default-route interface selects the wrong
	// one. tsnet's own test suite disables netns for the same reason.
	//
	// A control URL passed to gbridge_new counts too; see
	// disableNetnsForCustomControl.
	if os.Getenv("TS_CONTROL_URL") != "" {
		disableNetnsForCustomControl("TS_CONTROL_URL is set")
	} else {
		log.Printf("ghostbridge: init: netns socket protection enabled (production path)")
	}
}

// derpHTTPForControlURL reports whether a node that joins controlURL should
// reach its DERP relays over plain HTTP: a plain-HTTP control plane is a
// headscale (the e2e harness, a lab) whose embedded DERP has no TLS either.
// An https control URL keeps TLS DERP. init() applies this to TS_CONTROL_URL
// and setControlURL to a URL handed to gbridge_new: one rule for both.
func derpHTTPForControlURL(controlURL string) bool {
	return strings.HasPrefix(strings.ToLower(controlURL), "http://")
}

// optIntoDERPHTTP sets TS_DEBUG_USE_DERP_HTTP=1 unless the operator set the
// variable themselves (to anything, 0 included). envknob.Setenv, not
// os.Setenv: tailscale packages registered their knobs at package-init time.
func optIntoDERPHTTP(why string) {
	if explicit := os.Getenv("TS_DEBUG_USE_DERP_HTTP"); explicit != "" {
		if explicit != "1" {
			log.Printf("ghostbridge: TS_DEBUG_USE_DERP_HTTP already set to %q, leaving it", explicit)
		}
		return
	}
	log.Printf("ghostbridge: %s, opting into TS_DEBUG_USE_DERP_HTTP=1 (headscale path)", why)
	envknob.Setenv("TS_DEBUG_USE_DERP_HTTP", "1")
}

// setControlURL points the node at controlURL, a value the caller handed over
// (the CLI's saved login settings, the e2e harness) rather than the
// TS_CONTROL_URL environment variable that init() keys on. The DERP choice
// init() makes from the environment is made here from the URL, so the saved
// URL is the one source of truth: without it a saved http:// control URL left
// DERP on TLS, which a headscale without TLS never answers, and every dial to
// a peer hung.
//
// The DERP knob is process-wide and is never cleared (netns protection is
// sticky in the same way): a host process that joins an http:// control plane
// and later builds a node for another keeps plain-HTTP DERP. The daemon and
// the CLI each join one control plane per process.
func setControlURL(s *tsnet.Server, controlURL string) {
	s.ControlURL = controlURL
	if derpHTTPForControlURL(controlURL) {
		optIntoDERPHTTP("control URL passed to gbridge_new")
	}
}

// applyControlURL is what gbridge_new does with the URL it was given: nothing
// for an empty one (tsnet resolves TS_CONTROL_URL or its default itself),
// otherwise point the node at it, choose DERP from it, and turn netns socket
// protection off (see init()). Separate from gbridge_new, which cgo keeps out
// of tests, so the wiring is tested.
func applyControlURL(s *tsnet.Server, controlURL string) {
	if controlURL == "" {
		return
	}
	setControlURL(s, controlURL)
	// A control URL handed over by the caller, rather than through
	// TS_CONTROL_URL, is the same headscale path that init() keys on:
	// the e2e harness's in-process test node joins this way, and with
	// netns protection on it bound its sockets to the default-route
	// interface, could not reach the Docker-mapped DERP on loopback,
	// and every dial to a peer timed out.
	disableNetnsForCustomControl("control URL passed to gbridge_new")
}

var netnsDisabledOnce sync.Once

// disableNetnsForCustomControl turns netns socket protection off for the
// process (it is a process-wide switch) when a node joins a custom control
// plane, i.e. headscale: see init() for why that path needs it off.
func disableNetnsForCustomControl(why string) {
	netnsDisabledOnce.Do(func() {
		netns.SetEnabled(false)
		log.Printf("ghostbridge: netns socket protection disabled (headscale path: %s)", why)
	})
}

var (
	servers    = make(map[int32]*serverHandle)
	serversMu  sync.Mutex
	nextHandle int32 = 1
)

type serverHandle struct {
	server *tsnet.Server
	// certHashes is what /config.json publishes; Rust updates it on rotation.
	certHashes *certHashStore
	// authz is the peer access check the web server applies to every
	// request; Rust registers it via gbridge_set_peer_authorizer. Empty
	// means refuse everyone.
	authz authorizerSlot
	// nonInteractive: gbridge_up fails with gbridgeUpStatusNeedsLogin instead
	// of waiting for a person (see upNonInteractive).
	nonInteractive bool
}

// setNonblock sets O_NONBLOCK on a raw fd. The Rust side wraps this fd in
// tokio::net::UnixStream, which requires non-blocking mode.
func setNonblock(fd int) error {
	return syscall.SetNonblock(fd, true)
}

// discardLogf drops tsnet log output (see gbridge_new's quiet argument).
func discardLogf(string, ...any) {}

// implicitAuthEnv names the environment variables through which tsnet takes a
// credential the caller did not hand it. tsnet.Server.getAuthKey falls back to
// TS_AUTHKEY, then TS_AUTH_KEY, whenever Server.AuthKey is empty (so setting
// AuthKey to "" does NOT turn that off), and this build links
// feature/condregister/oauthkey, which exchanges TS_CLIENT_SECRET for an auth
// key; the workload-identity variables are the same kind of door.
var implicitAuthEnv = []string{
	"TS_AUTHKEY", "TS_AUTH_KEY", "TS_CLIENT_SECRET",
	"TS_CLIENT_ID", "TS_ID_TOKEN", "TS_AUDIENCE",
}

// newTsnetServer builds the tsnet server for gbridge_new. With no explicit
// auth key it clears every implicit credential from the process environment
// first, so a key left in the environment (ghostframe-server refuses one
// itself, but this library must not depend on its caller) can never register
// a node nobody signed in. An explicit key, which only a client may pass, is
// used as given.
//
// Unsetenv races with a concurrent getenv in another thread of the process.
// That cannot happen in ghostframe-server (it refuses the variable before
// any thread could matter); a C API embedder that sets these variables while
// other threads read the environment can hit it, and should not set them.
func newTsnetServer(hostname, authkey, stateDir string) *tsnet.Server {
	if authkey == "" {
		for _, k := range implicitAuthEnv {
			os.Unsetenv(k)
		}
	}
	return &tsnet.Server{
		Hostname: hostname,
		AuthKey:  authkey,
		Dir:      stateDir,
		// Route tsnet's internal logger to log.Printf so cert-provisioning
		// failures (ACME DNS-01 errors, LocalAPI cert-fetch timeouts, etc.)
		// surface in the daemon's journal instead of being swallowed.
		// Without this, an SSL handshake failure on :443 is silent from the
		// operator's perspective and looks like a daemon bug rather than a
		// tailnet/cert provisioning issue.
		Logf: log.Printf,
	}
}

//export gbridge_new
func gbridge_new(cHostname, cAuthkey, cStateDir, cControlURL *C.char, quiet, nonInteractive, redactAuthURLs C.int32_t, sdOut *C.int32_t) C.gbridge_status {
	hostname := C.GoString(cHostname)
	authkey := C.GoString(cAuthkey)
	stateDir := C.GoString(cStateDir)
	controlURL := C.GoString(cControlURL)

	s := newTsnetServer(hostname, authkey, stateDir)
	// quiet: an interactive command (login, logout) owns the terminal. tsnet's
	// backend log and its repeated "go to: <url>" would bury the one line the
	// person must act on, which the caller prints itself.
	if quiet != 0 {
		s.Logf = discardLogf
		s.UserLogf = discardLogf
	}
	// redactAuthURLs: a daemon must never put a sign-in URL in its journal,
	// with or without an auth key (a key can expire, a node can be removed).
	// UserLogf is kept (its diagnostics are useful) but redacted too, and so
	// is the stdlib logger.
	if redactAuthURLs != 0 && quiet == 0 {
		s.Logf = redactingLogf(log.Printf)
		s.UserLogf = redactingLogf(log.Printf)
		redactStdlibLog(os.Stderr)
	}
	applyControlURL(s, controlURL)

	serversMu.Lock()
	id := nextHandle
	nextHandle++
	servers[id] = &serverHandle{server: s, certHashes: newCertHashStore(), nonInteractive: nonInteractive != 0}
	serversMu.Unlock()

	*sdOut = C.int32_t(id)
	return 0
}

//export gbridge_up
func gbridge_up(sd C.int32_t) C.gbridge_status {
	h := lookup(int32(sd))
	if h == nil {
		return -1
	}
	log.Printf("ghostbridge: gbridge_up: calling server.Up()")
	if h.nonInteractive {
		lc, err := h.server.LocalClient()
		if err != nil {
			log.Printf("ghostbridge: gbridge_up: LocalClient: %v", err)
			return -2
		}
		err = upNonInteractive(func(ctx context.Context) error {
			_, err := h.server.Up(ctx)
			return err
		}, lc, upPollInterval, needsLoginGrace, func() {
			log.Printf("ghostbridge: gbridge_up: waiting for device approval: approve this node in the admin console")
		})
		if errors.Is(err, errNeedsLogin) {
			log.Printf("ghostbridge: gbridge_up: node needs login (key expired or node removed)")
			return gbridgeUpStatusNeedsLogin
		}
		if err != nil {
			log.Printf("ghostbridge: gbridge_up: server.Up() error: %v", err)
			return -2
		}
		log.Printf("ghostbridge: gbridge_up: server.Up() done")
		return 0
	}
	st, err := h.server.Up(context.Background())
	if err != nil {
		log.Printf("ghostbridge: gbridge_up: server.Up() error: %v", err)
		return -2
	}
	ips := st.TailscaleIPs
	log.Printf("ghostbridge: gbridge_up: server.Up() done, state=%s ips=%v", st.BackendState, ips)
	return 0
}

//export gbridge_listen_udp
func gbridge_listen_udp(sd C.int32_t, cAddr *C.char, fdOut *C.int32_t) C.gbridge_status {
	h := lookup(int32(sd))
	if h == nil {
		return -1
	}
	addr := C.GoString(cAddr)
	conn, err := h.server.ListenPacket("udp", addr)
	if err != nil {
		log.Printf("ghostbridge: ListenPacket(udp, %q) failed: %v", addr, err)
		return -3
	}
	goFd, cFd, err := makeSocketpair()
	if err != nil {
		conn.Close()
		return -4
	}
	spawnPacketBridge(conn, goFd)
	*fdOut = C.int32_t(cFd)
	return 0
}

//export gbridge_dial_udp
func gbridge_dial_udp(sd C.int32_t, cRemote *C.char, fdOut *C.int32_t) C.gbridge_status {
	h := lookup(int32(sd))
	if h == nil {
		return -1
	}
	remote := C.GoString(cRemote)
	// tsnet.Server.Dial returns a net.Conn; for UDP it wraps the packet conn.
	netConn, err := h.dialPeer("udp", remote)
	if err != nil {
		return -3
	}
	// Wrap as PacketConn-like: reads come from this one peer, writes go to it.
	pc := &dialedPacketConn{Conn: netConn}
	goFd, cFd, err := makeSocketpair()
	if err != nil {
		netConn.Close()
		return -4
	}
	spawnPacketBridge(pc, goFd)
	*fdOut = C.int32_t(cFd)
	return 0
}

//export gbridge_dial_tcp
func gbridge_dial_tcp(sd C.int32_t, cRemote *C.char, fdOut *C.int32_t) C.gbridge_status {
	h := lookup(int32(sd))
	if h == nil {
		return -1
	}
	remote := C.GoString(cRemote)
	netConn, err := h.dialPeer("tcp", remote)
	if err != nil {
		return -3
	}
	goFd, cFd, err := makeSocketpair()
	if err != nil {
		netConn.Close()
		return -4
	}
	spawnTcpBridge(netConn, goFd)
	*fdOut = C.int32_t(cFd)
	return 0
}

// spawnTcpBridge copies bytes bidirectionally between a tsnet TCP
// connection and the Go-side socketpair fd. Mirrors spawnPacketBridge
// but without the per-packet framing — TCP is a byte stream.
//
// Both directions defer closing BOTH endpoints. Closing one half of a
// socketpair (or the tsnet net.Conn) unblocks the other goroutine's
// blocking io.Copy with EOF / EPIPE, so the surviving goroutine exits
// promptly and runs its own defers (idempotent Close()). Without
// symmetric closes, a remote-initiated close on conn would leave goFile
// open and the Rust-side forwarder would hang on read forever.
func spawnTcpBridge(conn net.Conn, goFd int) {
	goFile := os.NewFile(uintptr(goFd), "gbridge-tcp-goside")
	go func() {
		defer goFile.Close()
		defer conn.Close()
		_, _ = io.Copy(conn, goFile)
	}()
	go func() {
		defer goFile.Close()
		defer conn.Close()
		_, _ = io.Copy(goFile, conn)
	}()
}

//export gbridge_close
func gbridge_close(sd C.int32_t) C.gbridge_status {
	serversMu.Lock()
	h, ok := servers[int32(sd)]
	if ok {
		delete(servers, int32(sd))
	}
	serversMu.Unlock()
	if !ok {
		return -1
	}
	h.server.Close()
	return 0
}

// errUnknownHandle is returned by the *ForHandle helpers when sd does not
// resolve via lookup(). Kept distinct from other failures so the cgo
// wrappers can map it to the same -1 "invalid handle" code every other
// export uses.
var errUnknownHandle = errors.New("ghostbridge: unknown session handle")

// errLoginTimeout is returned by loginURL when neither an AuthURL nor a
// Running backend state showed up within the deadline.
var errLoginTimeout = errors.New("ghostbridge: timed out waiting for auth URL or running state")

// loginPollInterval and loginPollTimeout bound gbridge_login_url. tsnet's
// Server.Up blocks until Running and never surfaces the auth URL itself
// (see loginURL's doc comment), so we have to poll LocalClient status
// instead. The interval is tsnet's own printAuthURLLoop cadence (5s) cut
// down to 250ms so a human watching a CLI doesn't wait up to 5s to see a
// URL control has already published; the timeout is generous because control
// plane round trips over a slow link are legitimately multi-second.
// Status codes for the login/logout exports. Named rather than inline so
// `ghostframe-tsnet` can pin them the way web_status_codes_are_distinct
// already pins the web-server codes -- a silent renumbering across the FFI
// boundary is otherwise only found by a confused caller.
const (
	gbridgeLoginStatusBufferTooSmall = -5
	gbridgeLoginStatusTimeout        = -6
	// gbridge_login_url: the node authenticated but an admin must approve it.
	gbridgeLoginStatusMachineAuth = -8
	// gbridge_up in non-interactive mode: the node needs a person to log in.
	gbridgeUpStatusNeedsLogin = -7
)

// errNeedsLogin: see upNonInteractive. errMachineAuth: see loginURL.
var (
	errNeedsLogin  = errors.New("ghostbridge: node needs login")
	errMachineAuth = errors.New("ghostbridge: node needs device approval")
)

const (
	upPollInterval = 500 * time.Millisecond
	// needsLoginGrace is how long NeedsLogin may persist without an auth URL
	// before a non-interactive Up gives up. tsnet briefly reports NeedsLogin
	// even with a valid key (see tsnet.Up's TODO).
	needsLoginGrace = 15 * time.Second
)

// authURLRe matches an interactive sign-in URL by shape: Tailscale's
// /a/<id> and headscale's /register/<id> on any host. Matching the URL, not
// the words around it, means a release that rewords the line or passes the
// URL through "%s" still cannot leak it.
var authURLRe = regexp.MustCompile(`https?://\S+/(a|register)/\S+`)

// redactWriter applies authURLRe to everything written through it.
type redactWriter struct{ w io.Writer }

func (r redactWriter) Write(p []byte) (int, error) {
	if _, err := r.w.Write(authURLRe.ReplaceAll(p, []byte("[sign-in URL redacted]"))); err != nil {
		return 0, err
	}
	return len(p), nil
}

// redactStdlibLog routes the process-wide stdlib logger through authURLRe.
// tailscale calls log.Printf directly in places (controlclient/direct.go
// under TS_DEBUG_MAP), which Logf redaction cannot see.
func redactStdlibLog(w io.Writer) { log.SetOutput(redactWriter{w}) }

// redactingLogf formats first, then replaces any sign-in URL in the result.
// A daemon's journal is readable by more people than the node's owner, and
// whoever opens the URL first claims the node.
func redactingLogf(next func(string, ...any)) func(string, ...any) {
	return func(format string, args ...any) {
		line := authURLRe.ReplaceAllString(fmt.Sprintf(format, args...), "[sign-in URL redacted]")
		// tsnet's own advice is to restart with TS_AUTHKEY set; ghostframe
		// accepts no auth key.
		line = strings.ReplaceAll(line, "restart with TS_AUTHKEY set, or go to:", "sign in with `ghostframe-server login`, or go to:")
		next("%s", line)
	}
}

// upNonInteractive runs up and fails with errNeedsLogin if the backend asks
// for an interactive login: an auth URL appears, or NeedsLogin persists for
// grace. tsnet.Up itself waits for Running forever (its own TODO), which in
// a daemon without an auth key means logging a claimable URL until someone
// answers it.
func upNonInteractive(up func(context.Context) error, lc statusPoller, interval, grace time.Duration, onMachineAuth func()) error {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() { done <- up(ctx) }()
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	var since time.Time
	hinted := false
	for {
		select {
		case err := <-done:
			return err
		case <-ticker.C:
		}
		st, err := lc.StatusWithoutPeers(ctx)
		if err != nil {
			continue
		}
		if st.AuthURL != "" {
			return errNeedsLogin
		}
		if st.BackendState == "NeedsMachineAuth" && !hinted && onMachineAuth != nil {
			// Up would otherwise wait for the approval in silence.
			hinted = true
			onMachineAuth()
		}
		if st.BackendState == "NeedsLogin" {
			if since.IsZero() {
				since = time.Now()
			} else if time.Since(since) >= grace {
				return errNeedsLogin
			}
		} else {
			since = time.Time{}
		}
	}
}

const (
	loginPollInterval = 250 * time.Millisecond
	loginPollTimeout  = 60 * time.Second

	// logoutTimeout bounds gbridge_logout's single LocalAPI call. Much
	// shorter than loginPollTimeout because this is one request-response,
	// not a poll loop waiting on human action or a control-plane round
	// trip for authorisation.
	logoutTimeout = 10 * time.Second
)

// loginURLForHandle resolves sd and delegates to loginURL. Factored out so
// tests can exercise the unknown-handle path without cgo types (see
// main_test.go).
func loginURLForHandle(sd int32, timeout time.Duration) (string, error) {
	h := lookup(sd)
	if h == nil {
		return "", errUnknownHandle
	}
	lc, err := h.server.LocalClient()
	if err != nil {
		return "", fmt.Errorf("ghostbridge: loginURL: LocalClient: %w", err)
	}
	return loginURL(lc, timeout)
}

// loginURL returns the URL a user must visit to authorise this node, or an
// empty string if the node is already authorised.
//
// tsnet's Server.Up(ctx) blocks until the backend reaches Running and does
// NOT return the auth URL — calling Up() alone here would block forever
// waiting for an authorisation the caller never saw a URL for. The URL
// lives on ipnstate.Status.AuthURL, reachable via
// LocalClient().StatusWithoutPeers(ctx); tsnet's own internal
// printAuthURLLoop reads exactly this field to log it, and so do we, just
// programmatically instead of to a log line.
//
// An already-authorised node returns ("", nil), NOT an error: a caller with
// seeded state (e.g. a prior successful login persisted to StateDir) must
// not be forced through an interactive path it does not need.
// statusPoller is the one method loginURL needs from *local.Client.
//
// Narrowed to an interface so the three outcomes -- URL published, already
// authorised, timed out -- are testable without a tailnet. The
// already-authorised path in particular is what Rust's
// GhostbridgeHandle::login_url turns into Option::None, and a refactor that
// silently turned it into a 60s hang would be invisible otherwise.
type statusPoller interface {
	StatusWithoutPeers(ctx context.Context) (*ipnstate.Status, error)
}

func loginURL(lc statusPoller, timeout time.Duration) (string, error) {
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()

	ticker := time.NewTicker(loginPollInterval)
	defer ticker.Stop()

	for {
		st, err := lc.StatusWithoutPeers(ctx)
		if err != nil {
			// The deadline can expire *inside* the call, not only between
			// calls: StatusWithoutPeers uses NewRequestWithContext, so an
			// expired ctx surfaces as a context error here rather than at
			// the select below. Without this check a timeout reports the
			// generic code and the caller cannot tell it apart.
			if ctx.Err() != nil {
				return "", errLoginTimeout
			}
			return "", fmt.Errorf("ghostbridge: loginURL: StatusWithoutPeers: %w", err)
		}
		if st.AuthURL != "" {
			return st.AuthURL, nil
		}
		if st.BackendState == "Running" {
			return "", nil
		}
		if st.BackendState == "NeedsMachineAuth" {
			return "", errMachineAuth
		}
		select {
		case <-ticker.C:
		case <-ctx.Done():
			return "", errLoginTimeout
		}
	}
}

// logoutForHandle resolves sd and delegates to logout. Factored out so
// tests can exercise the unknown-handle path without cgo types.
func logoutForHandle(sd int32, timeout time.Duration) error {
	h := lookup(sd)
	if h == nil {
		return errUnknownHandle
	}
	return logout(h.server, timeout)
}

// logout logs this node out of the tailnet.
//
// This is NOT the same as deleting the state directory: that leaves the
// node registered and visible in the tailnet's device list with no way to
// reach it. Callers must log out BEFORE removing local state, because the
// credentials logout needs -- the node key and its current control session
// -- live in that state.
func logout(s *tsnet.Server, timeout time.Duration) error {
	lc, err := s.LocalClient()
	if err != nil {
		return fmt.Errorf("ghostbridge: logout: LocalClient: %w", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	if err := lc.Logout(ctx); err != nil {
		return fmt.Errorf("ghostbridge: logout: %w", err)
	}
	return nil
}

// Return the URL a user must visit to authorise this node, or an empty
// string if it is already authorised.
//
// tsnet's Up() blocks until Running and never surfaces this URL; tsnet's own
// printAuthURLLoop reads it from StatusWithoutPeers().AuthURL, and so do we.
//
// An already-authorised node yields an empty string and success, NOT an
// error: a caller with seeded state must not be forced through an
// interactive path it does not need.
//
//export gbridge_login_url
func gbridge_login_url(sd C.int32_t, cBuf *C.char, cBufLen C.size_t) C.gbridge_status {
	url, err := loginURLForHandle(int32(sd), loginPollTimeout)
	if err != nil {
		switch {
		case errors.Is(err, errUnknownHandle):
			return -1
		case errors.Is(err, errMachineAuth):
			return gbridgeLoginStatusMachineAuth
		case errors.Is(err, errLoginTimeout):
			log.Printf("ghostbridge: gbridge_login_url: timed out waiting for auth URL or running state")
			return -6
		default:
			log.Printf("ghostbridge: gbridge_login_url: %v", err)
			return -2
		}
	}
	if C.size_t(len(url)+1) > cBufLen {
		return gbridgeLoginStatusBufferTooSmall
	}
	dst := unsafe.Slice((*byte)(unsafe.Pointer(cBuf)), int(cBufLen))
	copy(dst, url)
	dst[len(url)] = 0
	return 0
}

// Log this node out of the tailnet.
//
// NOT the same as deleting the state directory: that leaves the node
// registered and visible in the tailnet's device list with no way to reach
// it. Callers must log out BEFORE removing local state, because the
// credentials needed to log out live there.
//
//export gbridge_logout
func gbridge_logout(sd C.int32_t) C.gbridge_status {
	err := logoutForHandle(int32(sd), logoutTimeout)
	if err != nil {
		switch {
		case errors.Is(err, errUnknownHandle):
			return -1
		default:
			log.Printf("ghostbridge: gbridge_logout: %v", err)
			return -2
		}
	}
	return 0
}

// Status codes for the web server start path. Negative-numbered to match
// the existing convention used by gbridge_new / gbridge_up / etc.
const (
	gbridgeWebStatusOK                 = 0
	gbridgeWebStatusInvalidHandle      = -1
	gbridgeWebStatusInvalidArg         = -20
	gbridgeWebStatusHTTPSCertsDisabled = -21
	gbridgeWebStatusListenFailed       = -22
)

// gbridge_set_cert_hashes replaces the hashes published at /config.json with
// a comma-separated list (current first). Called whenever the server rotates
// its certificate.
//
//export gbridge_set_cert_hashes
func gbridge_set_cert_hashes(sd C.int32_t, cCertHashes *C.char) C.gbridge_status {
	h := lookup(int32(sd))
	if h == nil {
		return gbridgeWebStatusInvalidHandle
	}
	hashList, err := parseCertHashList(C.GoString(cCertHashes))
	if err != nil {
		log.Printf("ghostbridge: gbridge_set_cert_hashes: %v", err)
		return gbridgeWebStatusInvalidArg
	}
	h.certHashes.set(hashList)
	return gbridgeWebStatusOK
}

//export gbridge_start_web_server
func gbridge_start_web_server(sd C.int32_t, cCertHashHex *C.char) C.gbridge_status {
	h := lookup(int32(sd))
	if h == nil {
		return gbridgeWebStatusInvalidHandle
	}
	hashList, err := parseCertHashList(C.GoString(cCertHashHex))
	if err != nil {
		log.Printf("ghostbridge: gbridge_start_web_server: %v", err)
		return gbridgeWebStatusInvalidArg
	}
	h.certHashes.set(hashList)

	staticCert, err := loadStaticCertFromEnv()
	if err != nil {
		log.Printf("ghostbridge: gbridge_start_web_server: static cert env vars set but invalid: %v", err)
		return gbridgeWebStatusInvalidArg
	}

	if staticCert == nil {
		// Production: HTTPS Certs must be enabled in the tailnet.
		domains := h.server.CertDomains()
		if len(domains) == 0 {
			log.Printf("ghostbridge: gbridge_start_web_server: tailnet has no HTTPS-eligible domains")
			log.Printf("ghostbridge:   enable HTTPS at https://login.tailscale.com/admin/dns")
			return gbridgeWebStatusHTTPSCertsDisabled
		}
		// Log the exact FQDN(s) tsnet thinks it can serve via LE so the operator
		// can compare with whatever URL the browser is hitting. A mismatch (e.g.
		// browser uses a stale tailnet domain) presents as 'internal_error' from
		// the TLS server because GetCertificate has nothing to return for that SNI.
		log.Printf("ghostbridge: HTTPS-eligible cert domains: %v", domains)
	}

	lc, err := h.server.LocalClient()
	if err != nil {
		log.Printf("ghostbridge: gbridge_start_web_server: LocalClient: %v", err)
		return gbridgeWebStatusListenFailed
	}
	if err := startWebListeners(context.Background(), h.server, h.certHashes, staticCert, lc, &h.authz); err != nil {
		log.Printf("ghostbridge: gbridge_start_web_server: listener bind failed: %v", err)
		return gbridgeWebStatusListenFailed
	}
	return gbridgeWebStatusOK
}

//export gbridge_getips
func gbridge_getips(sd C.int32_t, cBuf *C.char, cBufLen C.size_t) C.gbridge_status {
	h := lookup(int32(sd))
	if h == nil {
		return -1
	}
	// tsnet.Server.TailscaleIPs() returns (ip4, ip6 netip.Addr), not a slice,
	// and does not return an error. Either may be zero/invalid.
	ip4, ip6 := h.server.TailscaleIPs()
	parts := make([]string, 0, 2)
	if ip4.IsValid() {
		parts = append(parts, ip4.String())
	}
	if ip6.IsValid() {
		parts = append(parts, ip6.String())
	}
	s := strings.Join(parts, ",")
	if C.size_t(len(s)+1) > cBufLen {
		return -5
	}
	// Copy bytes directly into the caller's buffer (no intermediate C.CString).
	dst := unsafe.Slice((*byte)(unsafe.Pointer(cBuf)), int(cBufLen))
	copy(dst, s)
	dst[len(s)] = 0
	return 0
}

// dialPeer dials remote through this node once the destination is a known
// tailnet peer, by its tailnet IP. See awaitPeerAddr for why a plain
// h.server.Dial right after Up is not enough. Logs the outcome either way.
func (h *serverHandle) dialPeer(network, remote string) (net.Conn, error) {
	log.Printf("ghostbridge: dialing %s %q", network, remote)
	lc, err := h.server.LocalClient()
	if err != nil {
		log.Printf("ghostbridge: dial %s %q failed: %v", network, remote, err)
		return nil, err
	}
	start := time.Now()
	addr, err := awaitPeerAddr(context.Background(), lc.Status, remote, peerWaitTimeout, peerPollInterval)
	if err != nil {
		log.Printf("ghostbridge: dial %s %q failed: %v", network, remote, err)
		return nil, err
	}
	conn, err := h.server.Dial(context.Background(), network, addr)
	if err != nil {
		log.Printf("ghostbridge: dial %s %q (%s) failed: %v", network, remote, addr, err)
		return nil, err
	}
	log.Printf("ghostbridge: dial %s %q succeeded, remote=%s local=%s peer_wait=%v",
		network, remote, conn.RemoteAddr(), conn.LocalAddr(), time.Since(start).Round(time.Millisecond))
	v4, v6 := h.server.TailscaleIPs()
	if !isLocalTailnetAddr(conn.LocalAddr(), []netip.Addr{v4, v6}) {
		log.Printf("ghostbridge: WARNING: dial %s %q left through the host network (local=%s), not this tailnet node", network, remote, conn.LocalAddr())
	}
	return conn, nil
}

func lookup(sd int32) *serverHandle {
	serversMu.Lock()
	defer serversMu.Unlock()
	return servers[sd]
}

func makeSocketpair() (goFd, cFd int, err error) {
	fds, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err != nil {
		return 0, 0, err
	}
	// Only the C side needs O_NONBLOCK (tokio AsyncFd expects it).
	// The Go side stays blocking for simple goroutine loops.
	if err := setNonblock(fds[1]); err != nil {
		syscall.Close(fds[0])
		syscall.Close(fds[1])
		return 0, 0, err
	}
	return fds[0], fds[1], nil
}

// dialedPacketConn adapts a connected net.Conn to a PacketConn-ish interface
// used by the packet bridge. Source address on reads is always the dialed peer.
type dialedPacketConn struct {
	net.Conn
}

func (d *dialedPacketConn) ReadFrom(p []byte) (int, net.Addr, error) {
	n, err := d.Conn.Read(p)
	return n, d.Conn.RemoteAddr(), err
}

func (d *dialedPacketConn) WriteTo(p []byte, _ net.Addr) (int, error) {
	return d.Conn.Write(p)
}

type readFromWriter interface {
	ReadFrom(p []byte) (int, net.Addr, error)
	WriteTo(p []byte, addr net.Addr) (int, error)
	Close() error
}

// spawnPacketBridge runs two goroutines that copy framed packets between a
// PacketConn (tsnet side) and a blocking socketpair fd (Rust side). The frame
// layout and the allocation-free framing are in packetframe.go.
func spawnPacketBridge(conn readFromWriter, goFd int) {
	// tsnet -> socketpair
	go func() {
		defer syscall.Close(goFd)
		out := newOutFramer()
		pktCount := 0
		for {
			n, srcAddr, err := conn.ReadFrom(out.payloadBuf())
			if err != nil {
				log.Printf("ghostbridge: tsnet->rust ReadFrom error after %d pkts: %v", pktCount, err)
				return
			}
			pktCount++
			if pktCount <= 5 {
				log.Printf("ghostbridge: tsnet->rust pkt #%d %d bytes from %s", pktCount, n, srcAddr)
			}
			frame, ok := out.frame(n, srcAddr)
			if !ok {
				continue
			}
			if _, err := writeAll(goFd, frame); err != nil {
				return
			}
		}
	}()

	// socketpair -> tsnet
	go func() {
		defer conn.Close()
		header := make([]byte, 8)
		var in inFramer
		pktCount := 0
		for {
			if _, err := readFull(goFd, header); err != nil {
				log.Printf("ghostbridge: rust->tsnet readFull error after %d pkts: %v", pktCount, err)
				return
			}
			pktCount++
			if pktCount <= 5 {
				log.Printf("ghostbridge: rust->tsnet pkt #%d", pktCount)
			}
			totalLen := binary.BigEndian.Uint32(header[0:4])
			payloadLen := binary.BigEndian.Uint32(header[4:8])
			// Promote to uint64 so the minimum-frame-size check cannot wrap
			// if a malformed peer sends a huge payloadLen.
			if uint64(totalLen) < uint64(payloadLen)+11 {
				return // malformed
			}
			body := in.bodyBuf(totalLen)
			if _, err := readFull(goFd, body); err != nil {
				return
			}
			payload, dst, ok := in.parse(body, payloadLen)
			if !ok {
				continue
			}
			conn.WriteTo(payload, dst)
		}
	}()
}

// readFull reads exactly len(p) bytes from fd, retrying on short reads.
// The Go side of the socketpair is blocking, so io.EOF means the peer closed.
func readFull(fd int, p []byte) (int, error) {
	total := 0
	for total < len(p) {
		n, err := syscall.Read(fd, p[total:])
		if err != nil {
			return total, err
		}
		if n == 0 {
			return total, io.EOF
		}
		total += n
	}
	return total, nil
}

func writeAll(fd int, p []byte) (int, error) {
	total := 0
	for total < len(p) {
		n, err := syscall.Write(fd, p[total:])
		if err != nil {
			return total, err
		}
		total += n
	}
	return total, nil
}

func main() {} // Required for c-archive build mode
