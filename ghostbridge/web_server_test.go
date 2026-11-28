// SPDX-License-Identifier: MIT OR Apache-2.0

package main

// The two tests that need the embedded SPA live in web_dist_test.go,
// behind the same `!noweb` tag as the embed itself. Everything here holds
// under both tags.

import (
	"bytes"
	"crypto/tls"
	"io"
	"log"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"

	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"math/big"
	"time"
)

func TestRedirectHandler(t *testing.T) {
	h := newRedirectHandler(newCertHashStore("deadbeef"))
	srv := httptest.NewServer(h)
	defer srv.Close()

	client := &http.Client{
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}
	resp, err := client.Get(srv.URL + "/some/path?q=1")
	if err != nil {
		t.Fatalf("GET: %v", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != 301 {
		t.Fatalf("status %d, want 301", resp.StatusCode)
	}
	loc := resp.Header.Get("Location")
	if !strings.HasPrefix(loc, "https://") {
		t.Fatalf("Location %q does not start with https://", loc)
	}
	if !strings.HasSuffix(loc, "/some/path?q=1") {
		t.Fatalf("Location %q does not preserve path+query", loc)
	}
}

// selfSignedPEM generates a throwaway ECDSA self-signed cert/key pair for tests.
func selfSignedPEM(t *testing.T) (certPEM, keyPEM string) {
	t.Helper()
	priv, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatalf("ecdsa.GenerateKey: %v", err)
	}
	tmpl := &x509.Certificate{
		SerialNumber: big.NewInt(1),
		Subject:      pkix.Name{CommonName: "test"},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(time.Hour),
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &priv.PublicKey, priv)
	if err != nil {
		t.Fatalf("x509.CreateCertificate: %v", err)
	}
	certPEM = string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}))
	keyDER, err := x509.MarshalECPrivateKey(priv)
	if err != nil {
		t.Fatalf("MarshalECPrivateKey: %v", err)
	}
	keyPEM = string(pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: keyDER}))
	return certPEM, keyPEM
}

func TestLoadStaticCertFromEnv_NeitherSet(t *testing.T) {
	t.Setenv("GHOSTFRAME_WEB_TLS_CERT_PEM", "")
	t.Setenv("GHOSTFRAME_WEB_TLS_KEY_PEM", "")
	cert, err := loadStaticCertFromEnv()
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if cert != nil {
		t.Fatal("expected nil cert when env vars are unset")
	}
}

func TestLoadStaticCertFromEnv_ExactlyOneSet(t *testing.T) {
	certPEM, _ := selfSignedPEM(t)
	t.Setenv("GHOSTFRAME_WEB_TLS_CERT_PEM", certPEM)
	t.Setenv("GHOSTFRAME_WEB_TLS_KEY_PEM", "")
	_, err := loadStaticCertFromEnv()
	if err == nil {
		t.Fatal("expected error when only CERT_PEM is set")
	}
}

func TestLoadStaticCertFromEnv_BothSet(t *testing.T) {
	certPEM, keyPEM := selfSignedPEM(t)
	t.Setenv("GHOSTFRAME_WEB_TLS_CERT_PEM", certPEM)
	t.Setenv("GHOSTFRAME_WEB_TLS_KEY_PEM", keyPEM)
	cert, err := loadStaticCertFromEnv()
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if cert == nil {
		t.Fatal("expected non-nil cert when both env vars are set")
	}
}

// The :80 listener must serve /config.json directly rather than redirecting
// it. A native client needs the cert hash before it can open a WebTransport
// session and has no reason to speak TLS to fetch it; a redirect would send
// it to :443, where a plaintext GET blocks forever waiting for a response
// while the server waits for a ClientHello.
func TestRedirectHandlerServesConfigJSONPlain(t *testing.T) {
	const hash = "deadbeefcafebabe1234567890abcdef0011223344556677889900aabbccddeeff"
	srv := httptest.NewServer(newRedirectHandler(newCertHashStore(hash)))
	defer srv.Close()

	client := &http.Client{
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}
	resp, err := client.Get(srv.URL + "/config.json")
	if err != nil {
		t.Fatalf("GET /config.json: %v", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != 200 {
		t.Fatalf("status %d, want 200 (a redirect here hangs a plaintext client)", resp.StatusCode)
	}
	body, _ := io.ReadAll(resp.Body)
	want := `{"certHash":"` + hash + `","certHashes":["` + hash + `"]}`
	if strings.TrimSpace(string(body)) != want {
		t.Fatalf("body %q, want %q", string(body), want)
	}
}

// The hash list must follow rotation: a /config.json fetched after the
// server swapped certificates has to carry the new hashes, and must never be
// cacheable. A handler that captured the startup string would fail this.
func TestConfigJSONFollowsRotation(t *testing.T) {
	a := strings.Repeat("a", 64)
	b := strings.Repeat("b", 64)
	c := strings.Repeat("c", 64)
	store := newCertHashStore(a, b)
	srv := httptest.NewServer(newRedirectHandler(store))
	defer srv.Close()

	get := func() (string, string) {
		resp, err := http.Get(srv.URL + "/config.json")
		if err != nil {
			t.Fatalf("GET: %v", err)
		}
		defer resp.Body.Close()
		body, _ := io.ReadAll(resp.Body)
		return strings.TrimSpace(string(body)), resp.Header.Get("Cache-Control")
	}
	body, cc := get()
	if want := `{"certHash":"` + a + `","certHashes":["` + a + `","` + b + `"]}`; body != want {
		t.Fatalf("before rotation: %q, want %q", body, want)
	}
	if cc != "no-store" {
		t.Fatalf("Cache-Control %q, want no-store", cc)
	}
	store.set([]string{b, c})
	body, _ = get()
	if want := `{"certHash":"` + b + `","certHashes":["` + b + `","` + c + `"]}`; body != want {
		t.Fatalf("after rotation: %q, want %q", body, want)
	}
}

func TestParseCertHashList(t *testing.T) {
	a := strings.Repeat("a", 64)
	if got, err := parseCertHashList(a + "," + a); err != nil || len(got) != 2 {
		t.Fatalf("two hashes: %v %v", got, err)
	}
	for _, bad := range []string{"", "abc", a + ",", a + ",short", strings.Repeat("g", 64), strings.Repeat("A", 64)} {
		if _, err := parseCertHashList(bad); err == nil {
			t.Fatalf("%q accepted", bad)
		}
	}
}

// pipeListener hands out one net.Pipe end per Accept, forever.
type pipeListener struct{ peers []net.Conn }

func (p *pipeListener) Accept() (net.Conn, error) {
	a, b := net.Pipe()
	p.peers = append(p.peers, b)
	return a, nil
}
func (p *pipeListener) Close() error   { return nil }
func (p *pipeListener) Addr() net.Addr { return pipeAddr{} }

type pipeAddr struct{}

func (pipeAddr) Network() string { return "pipe" }
func (pipeAddr) String() string  { return "pipe" }

// captureLog redirects the standard logger into a buffer for one test.
func captureLog(t *testing.T) *bytes.Buffer {
	t.Helper()
	var buf bytes.Buffer
	prev := log.Writer()
	log.SetOutput(&buf)
	t.Cleanup(func() { log.SetOutput(prev) })
	return &buf
}

// Any tailnet node reaches Accept before the TLS handshake and the access
// check, so the line it writes must not scale with its connect rate.
func TestLoggingListenerRateLimitsAccepts(t *testing.T) {
	buf := captureLog(t)
	ln := newLoggingListener(&pipeListener{}, ":443")
	for i := 0; i < 100; i++ {
		c, err := ln.Accept()
		if err != nil {
			t.Fatal(err)
		}
		c.Close()
	}
	if got := strings.Count(buf.String(), "accept from"); got != 1 {
		t.Fatalf("%d accept lines for 100 accepts, want 1:\n%s", got, buf.String())
	}
	if !strings.Contains(buf.String(), ":443 accept from") {
		t.Fatalf("the surviving line lost its label:\n%s", buf.String())
	}
	if ln.lim.suppressed != 99 {
		t.Fatalf("suppressed = %d, want 99", ln.lim.suppressed)
	}
}

// The two listeners must not share a window: a flood on :443 must not hide
// the first :80 accept.
func TestLoggingListenersHaveSeparateLimiters(t *testing.T) {
	buf := captureLog(t)
	a := newLoggingListener(&pipeListener{}, ":443")
	b := newLoggingListener(&pipeListener{}, ":80")
	for _, ln := range []*loggingListener{a, a, b, b} {
		c, err := ln.Accept()
		if err != nil {
			t.Fatal(err)
		}
		c.Close()
	}
	out := buf.String()
	if strings.Count(out, ":443 accept from") != 1 || strings.Count(out, ":80 accept from") != 1 {
		t.Fatalf("want one line per listener:\n%s", out)
	}
}

func TestRateLimitedWriterSuppressesAndReports(t *testing.T) {
	var out bytes.Buffer
	lim := &rateLimitedLog{interval: time.Hour}
	l := log.New(&rateLimitedWriter{lim: lim, w: &out}, "p: ", 0)

	l.Print("first")
	l.Print("second")
	if got := out.String(); got != "p: first\n" {
		t.Fatalf("inside the interval: %q, want only the first line", got)
	}
	lim.last = time.Now().Add(-2 * time.Hour)
	l.Print("third")
	want := "p: first\np: third (1 similar suppressed)\n"
	if got := out.String(); got != want {
		t.Fatalf("after the interval: %q, want %q", got, want)
	}
	// The count resets once reported.
	lim.last = time.Now().Add(-2 * time.Hour)
	l.Print("fourth")
	if got := out.String(); !strings.HasSuffix(got, "p: fourth\n") {
		t.Fatalf("stale suppressed count: %q", got)
	}
}

// A dropped line must still look written, or log.Logger would see a short
// write for every suppressed handshake error.
func TestRateLimitedWriterReportsFullWrites(t *testing.T) {
	w := &rateLimitedWriter{lim: &rateLimitedLog{interval: time.Hour}, w: io.Discard}
	for i := 0; i < 3; i++ {
		n, err := w.Write([]byte("line\n"))
		if n != 5 || err != nil {
			t.Fatalf("write %d: n=%d err=%v, want 5, nil", i, n, err)
		}
	}
}

// printf shares allow() with the writer; the refactor must keep its report.
func TestRateLimitedLogPrintfReportsSuppressed(t *testing.T) {
	buf := captureLog(t)
	lim := &rateLimitedLog{interval: time.Hour}
	lim.printf("a %d", 1)
	lim.printf("a %d", 2)
	lim.printf("a %d", 3)
	lim.last = time.Now().Add(-2 * time.Hour)
	lim.printf("a %d", 4)
	out := buf.String()
	if strings.Count(out, "a 1") != 1 || !strings.Contains(out, "a 4 (2 similar suppressed)") {
		t.Fatalf("log output:\n%s", out)
	}
	if lim.suppressed != 0 {
		t.Fatalf("suppressed not reset: %d", lim.suppressed)
	}
}

type syncBuf struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (s *syncBuf) Write(p []byte) (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.Write(p)
}

func (s *syncBuf) String() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.String()
}

// The :443 server's ErrorLog, driven by real failed handshakes and a real
// handler panic: a handshake flood is cut to one line, and the panic (with
// its stack) is not eaten by that window.
func TestTLSErrorLogThrottlesHandshakeErrorsOnly(t *testing.T) {
	certPEM, keyPEM := selfSignedPEM(t)
	cert, err := tls.X509KeyPair([]byte(certPEM), []byte(keyPEM))
	if err != nil {
		t.Fatal(err)
	}
	raw, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	var out syncBuf
	srv := &http.Server{
		ErrorLog: newTLSErrorLog(&out),
		Handler: http.HandlerFunc(func(http.ResponseWriter, *http.Request) {
			panic("boom")
		}),
	}
	ln := tls.NewListener(raw, &tls.Config{Certificates: []tls.Certificate{cert}})
	go srv.Serve(ln)
	t.Cleanup(func() { srv.Close() })

	// Five plain-text connections to the TLS port: five handshake errors.
	// The server logs before it closes, so EOF on the client means logged.
	for i := 0; i < 5; i++ {
		c, err := net.Dial("tcp", raw.Addr().String())
		if err != nil {
			t.Fatal(err)
		}
		c.Write([]byte("GET / HTTP/1.1\r\nHost: x\r\n\r\n"))
		io.Copy(io.Discard, c)
		c.Close()
	}
	// One real request whose handler panics.
	client := &http.Client{Transport: &http.Transport{
		TLSClientConfig: &tls.Config{InsecureSkipVerify: true},
	}}
	if resp, err := client.Get("https://" + raw.Addr().String() + "/"); err == nil {
		resp.Body.Close()
	}

	got := out.String()
	if n := strings.Count(got, "TLS handshake error"); n != 1 {
		t.Fatalf("%d handshake-error lines for 5 failed handshakes, want 1:\n%s", n, got)
	}
	if !strings.Contains(got, "http: panic serving") || !strings.Contains(got, "boom") {
		t.Fatalf("the handler panic was throttled or lost:\n%s", got)
	}
	if !strings.Contains(got, "ghostbridge: :443 http: ") {
		t.Fatalf("prefix lost:\n%s", got)
	}
}

// An unconfigured limiter lets the line through; it must not panic the
// accept loop of a listener built without newLoggingListener.
func TestLoggingListenerWithoutLimiterDoesNotPanic(t *testing.T) {
	captureLog(t)
	ln := &loggingListener{Listener: &pipeListener{}, label: ":80"}
	c, err := ln.Accept()
	if err != nil {
		t.Fatal(err)
	}
	c.Close()
}
