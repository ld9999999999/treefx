package server

import (
	"net/http"
	"net/http/httptest"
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
}
