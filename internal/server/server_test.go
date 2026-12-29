package server

import (
	"crypto/tls"
	"crypto/x509"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ld9999999999/treefx/internal/core"
	"github.com/ld9999999999/treefx/internal/tfx"
)

func TestGuardRefusesCrossOrigin(t *testing.T) {
	h := Handler(core.New(tfx.New("http://127.0.0.1:1")), nil)

	req := httptest.NewRequest("GET", "http://127.0.0.1:7480/", nil)
	req.Host = "127.0.0.1:7480"
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("index: %d", rec.Code)
	}

	req = httptest.NewRequest("GET", "http://127.0.0.1:7480/api/repos", nil)
	req.Host = "127.0.0.1:7480"
	req.Header.Set("Origin", "http://evil.example")
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusForbidden {
		t.Fatalf("cross-origin request got %d, want 403", rec.Code)
	}

	req = httptest.NewRequest("GET", "http://127.0.0.1:7480/api/repos", nil)
	req.Host = "127.0.0.1:7480"
	req.Header.Set("Origin", "http://127.0.0.1:7480")
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code == http.StatusForbidden {
		t.Fatal("same-origin request must not be refused")
	}

	// Cross-site top-level navigation to the webapp UI is allowed, while API/iframe/POST stay blocked.
	req = httptest.NewRequest("GET", "https://192.168.1.10:7480/", nil)
	req.Host = "192.168.1.10:7480"
	req.Header.Set("Sec-Fetch-Site", "cross-site")
	req.Header.Set("Sec-Fetch-Mode", "navigate")
	req.Header.Set("Sec-Fetch-Dest", "document")
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("cross-site top-level UI navigation got %d, want 200", rec.Code)
	}

	for _, tc := range []struct {
		method, path, mode, dest string
	}{
		{"GET", "/api/repos", "cors", "empty"},
		{"GET", "/api/repos", "navigate", "document"},
		{"GET", "/", "navigate", "iframe"},
		{"POST", "/", "navigate", "document"},
	} {
		req = httptest.NewRequest(tc.method, "https://192.168.1.10:7480"+tc.path, nil)
		req.Host = "192.168.1.10:7480"
		req.Header.Set("Sec-Fetch-Site", "cross-site")
		req.Header.Set("Sec-Fetch-Mode", tc.mode)
		req.Header.Set("Sec-Fetch-Dest", tc.dest)
		rec = httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		if rec.Code != http.StatusForbidden {
			t.Fatalf("%s %s (mode=%s dest=%s) got %d, want 403", tc.method, tc.path, tc.mode, tc.dest, rec.Code)
		}
	}
}

func TestPasswordAuth(t *testing.T) {
	h := HandlerWithOptions(core.New(tfx.New("http://127.0.0.1:1")), NewStatus(PhaseReady, ""), Options{Password: "s3cr3t"})

	for _, path := range []string{"/", "/api/status"} {
		req := httptest.NewRequest("GET", "https://127.0.0.1:7480"+path, nil)
		req.Host = "127.0.0.1:7480"
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		if rec.Code != http.StatusUnauthorized {
			t.Fatalf("%s without auth got %d, want 401", path, rec.Code)
		}
		if !strings.Contains(rec.Header().Get("WWW-Authenticate"), "Basic") {
			t.Fatalf("%s missing Basic WWW-Authenticate header: %q", path, rec.Header().Get("WWW-Authenticate"))
		}
	}

	req := httptest.NewRequest("GET", "https://127.0.0.1:7480/api/status", nil)
	req.Host = "127.0.0.1:7480"
	req.SetBasicAuth("anyone", "wrong")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("wrong password got %d, want 401", rec.Code)
	}

	for _, user := range []string{"", "remote"} {
		req = httptest.NewRequest("GET", "https://127.0.0.1:7480/api/status", nil)
		req.Host = "127.0.0.1:7480"
		req.SetBasicAuth(user, "s3cr3t")
		rec = httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		if rec.Code != http.StatusOK {
			t.Fatalf("user %q with valid password got %d, want 200", user, rec.Code)
		}
	}
}

func TestSelfSignedTLSAndHTTPSServer(t *testing.T) {
	t.Setenv("XDG_CACHE_HOME", t.TempDir())

	if _, _, err := loadOrCreateTLS("127.0.0.1:7480", Options{CertFile: "only-cert.pem"}); err == nil {
		t.Fatal("expected error when only CertFile is set")
	}

	cert, fp1, err := loadOrCreateTLS("0.0.0.0:7480", Options{HTTPS: true})
	if err != nil {
		t.Fatalf("loadOrCreateTLS: %v", err)
	}
	if fp1 == "" {
		t.Fatal("expected non-empty SHA-256 fingerprint")
	}
	// Calling again reuses the cached certificate.
	_, fp2, err := loadOrCreateTLS("0.0.0.0:7480", Options{HTTPS: true})
	if err != nil {
		t.Fatalf("loadOrCreateTLS reuse: %v", err)
	}
	if fp1 != fp2 {
		t.Fatalf("cached cert changed fingerprint: %s != %s", fp1, fp2)
	}

	keyInfo, err := os.Stat(filepath.Join(tlsCacheDir(), "key.pem"))
	if err != nil {
		t.Fatalf("stat key.pem: %v", err)
	}
	if perm := keyInfo.Mode().Perm(); perm != 0o600 {
		t.Fatalf("key.pem mode = %o, want 0600", perm)
	}

	// Custom cert/key pair loading works too.
	_, fpCustom, err := loadOrCreateTLS("127.0.0.1:7480", Options{
		CertFile: filepath.Join(tlsCacheDir(), "cert.pem"),
		KeyFile:  filepath.Join(tlsCacheDir(), "key.pem"),
	})
	if err != nil || fpCustom != fp1 {
		t.Fatalf("explicit cert/key load: fp=%q err=%v", fpCustom, err)
	}

	// Serve over HTTPS with the generated certificate and password auth.
	leaf, err := x509.ParseCertificate(cert.Certificate[0])
	if err != nil {
		t.Fatal(err)
	}
	pool := x509.NewCertPool()
	pool.AddCert(leaf)

	srv := httptest.NewUnstartedServer(HandlerWithOptions(core.New(tfx.New("http://127.0.0.1:1")), NewStatus(PhaseReady, ""), Options{Password: "lan-pass"}))
	srv.TLS = &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS12}
	srv.StartTLS()
	defer srv.Close()

	client := &http.Client{Transport: &http.Transport{TLSClientConfig: &tls.Config{RootCAs: pool}}}
	resp, err := client.Get(srv.URL + "/api/status")
	if err != nil {
		t.Fatalf("HTTPS GET: %v", err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("HTTPS unauth got %d, want 401", resp.StatusCode)
	}

	// HTTPS rejects http:// Origin downgrade, accepts https:// same-origin with password.
	req, _ := http.NewRequest("GET", srv.URL+"/api/status", nil)
	req.SetBasicAuth("", "lan-pass")
	req.Header.Set("Origin", strings.Replace(srv.URL, "https://", "http://", 1))
	resp, err = client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("HTTP Origin on HTTPS server got %d, want 403", resp.StatusCode)
	}

	req, _ = http.NewRequest("GET", srv.URL+"/api/status", nil)
	req.SetBasicAuth("", "lan-pass")
	req.Header.Set("Origin", srv.URL)
	resp, err = client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("authenticated HTTPS request got %d, want 200", resp.StatusCode)
	}
}
