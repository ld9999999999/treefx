// Package server exposes treefx's JSON API and the embedded web UI.
package server

import (
	"context"
	"crypto/sha256"
	"crypto/subtle"
	"crypto/tls"
	"embed"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"log"
	"net"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/ld9999999999/treefx/internal/core"
	"github.com/ld9999999999/treefx/internal/tfx"
)

//go:embed web
var webFS embed.FS

// Options configures TLS and remote authentication for the web server.
type Options struct {
	HTTPS    bool
	CertFile string
	KeyFile  string
	Password string
}

// Server wires HTTP routes to the core service.
type Server struct {
	svc    *core.Service
	tfx    *tfx.Client
	status *Status
}

// Handler builds the HTTP handler (API under /api, UI at /).
func Handler(svc *core.Service, st *Status) http.Handler {
	return HandlerWithOptions(svc, st, Options{})
}

// HandlerWithOptions builds the HTTP handler with optional password protection.
func HandlerWithOptions(svc *core.Service, st *Status, opts Options) http.Handler {
	s := &Server{svc: svc, tfx: svc.T, status: st}
	mux := http.NewServeMux()
	mux.HandleFunc("/api/health", s.health)
	mux.HandleFunc("/api/status", s.statusHandler)
	mux.HandleFunc("/api/repos", s.repos)
	mux.HandleFunc("/api/files", s.files)
	mux.HandleFunc("/api/file", s.file)
	mux.HandleFunc("/api/line", s.line)
	mux.HandleFunc("/api/site", s.site)
	mux.HandleFunc("/api/search", s.search)
	mux.HandleFunc("/api/graph", s.graph)
	mux.HandleFunc("/api/usages", s.usages)
	mux.HandleFunc("/api/allocations", s.allocations)
	mux.HandleFunc("/api/implementations", s.implementations)
	mux.HandleFunc("/api/locate", s.locate)
	mux.HandleFunc("/api/events", s.events)
	mux.HandleFunc("/api/open", s.open)
	mux.HandleFunc("/api/enrich", s.enrich)
	mux.HandleFunc("/api/hover", s.hover)
	sub, err := fs.Sub(webFS, "web")
	if err != nil {
		panic(err)
	}
	mux.Handle("/", http.FileServer(http.FS(sub)))
	return guard(mux, opts.Password)
}

// guard blocks cross-origin browser requests and enforces optional password auth.
func guard(next http.Handler, password string) http.Handler {
	var wantHash [32]byte
	hasPassword := password != ""
	if hasPassword {
		wantHash = sha256.Sum256([]byte(password))
	}
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		scheme := "http"
		if r.TLS != nil {
			scheme = "https"
		}
		if o := r.Header.Get("Origin"); o != "" && o != scheme+"://"+r.Host {
			http.Error(w, "cross-origin request refused", http.StatusForbidden)
			return
		}
		if site := r.Header.Get("Sec-Fetch-Site"); site == "cross-site" {
			// Allow top-level GET/HEAD navigations to the UI (e.g. opening a LAN
			// link or proceeding past a self-signed cert warning), while blocking
			// cross-site API calls, iframes, subresources, and state-changing requests.
			dest := r.Header.Get("Sec-Fetch-Dest")
			isTopNav := (r.Method == http.MethodGet || r.Method == http.MethodHead) &&
				r.Header.Get("Sec-Fetch-Mode") == "navigate" &&
				(dest == "" || dest == "document") &&
				!strings.HasPrefix(r.URL.Path, "/api/")
			if !isTopNav {
				http.Error(w, "cross-site request refused", http.StatusForbidden)
				return
			}
		}
		if hasPassword {
			_, pass, ok := r.BasicAuth()
			gotHash := sha256.Sum256([]byte(pass))
			if !ok || subtle.ConstantTimeCompare(gotHash[:], wantHash[:]) != 1 {
				w.Header().Set("WWW-Authenticate", `Basic realm="treefx"`)
				http.Error(w, "authentication required", http.StatusUnauthorized)
				return
			}
		}
		w.Header().Set("Cache-Control", "no-cache")
		// ?tests=1 includes test code; ?os=windows reads generic code as that platform.
		if q := r.URL.Query(); q.Has("tests") || q.Has("os") {
			t := q.Get("tests")
			r = r.WithContext(core.WithOpts(r.Context(), core.Opts{Tests: t == "1" || t == "true", OS: q.Get("os")}))
		}
		next.ServeHTTP(w, r)
	})
}

// Run serves until ctx ends.
func Run(ctx context.Context, svc *core.Service, addr string, st *Status) error {
	return RunWithOptions(ctx, svc, addr, st, Options{})
}

// RunWithOptions serves over HTTP or HTTPS until ctx ends.
func RunWithOptions(ctx context.Context, svc *core.Service, addr string, st *Status, opts Options) error {
	useTLS := opts.HTTPS || opts.CertFile != "" || opts.KeyFile != ""
	var tlsCfg *tls.Config
	var fingerprint string
	if useTLS {
		cert, fp, err := loadOrCreateTLS(addr, opts)
		if err != nil {
			return err
		}
		fingerprint = fp
		tlsCfg = &tls.Config{
			Certificates: []tls.Certificate{cert},
			MinVersion:   tls.VersionTLS12,
		}
	}
	ln, err := net.Listen("tcp", addr)
	if err != nil {
		return err
	}
	if host, _, _ := net.SplitHostPort(addr); host != "127.0.0.1" && host != "localhost" && host != "::1" {
		if opts.Password == "" {
			log.Printf("warning: treefx listens on %s without a password (--password); it serves repository source", addr)
		}
		if !useTLS {
			log.Printf("warning: treefx listens on %s over plain HTTP; pass --https for TLS on a LAN", addr)
		}
	}
	srv := &http.Server{
		Handler:           HandlerWithOptions(svc, st, opts),
		TLSConfig:         tlsCfg,
		ReadHeaderTimeout: 10 * time.Second,
	}
	go func() {
		<-ctx.Done()
		sc, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		_ = srv.Shutdown(sc)
	}()
	scheme := "http"
	if useTLS {
		scheme = "https"
	}
	fmt.Printf("treefx listening on %s://%s\n", scheme, ln.Addr())
	for _, u := range lanURLs(scheme, ln.Addr()) {
		fmt.Printf("  LAN: %s\n", u)
	}
	if fingerprint != "" {
		fmt.Printf("  TLS SHA-256: %s\n", fingerprint)
	}
	if useTLS {
		err = srv.ServeTLS(ln, "", "")
	} else {
		err = srv.Serve(ln)
	}
	if err != nil && !errors.Is(err, http.ErrServerClosed) {
		return err
	}
	return nil
}

func writeJSON(w http.ResponseWriter, v any) {
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(v)
}

func fail(w http.ResponseWriter, err error) {
	code := http.StatusBadGateway
	if strings.Contains(err.Error(), "not found") {
		code = http.StatusNotFound
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(code)
	_ = json.NewEncoder(w).Encode(map[string]string{"error": err.Error()})
}

func intParam(r *http.Request, name string, def int) int {
	if v, err := strconv.Atoi(r.URL.Query().Get(name)); err == nil {
		return v
	}
	return def
}

func (s *Server) statusHandler(w http.ResponseWriter, r *http.Request) {
	snap := s.status.snapshot()
	snap.Ready = s.tfx.Reachable(r.Context())
	if !snap.Ready && snap.Phase == PhaseReady {
		// Startup finished earlier, but the index server stopped answering.
		snap.Phase, snap.Message = PhaseStarting, "waiting for the tfx index server"
	}
	writeJSON(w, snap)
}

func (s *Server) health(w http.ResponseWriter, r *http.Request) {
	if !s.tfx.Reachable(r.Context()) {
		fail(w, errors.New("tfx index server not reachable"))
		return
	}
	writeJSON(w, map[string]any{"status": "ok"})
}

func (s *Server) repos(w http.ResponseWriter, r *http.Request) {
	repos, err := s.svc.Repos(r.Context())
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, repos)
}

func (s *Server) files(w http.ResponseWriter, r *http.Request) {
	files, err := s.svc.Files(r.Context(), r.URL.Query().Get("repo"))
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, files)
}

func (s *Server) file(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	f, err := s.svc.File(r.Context(), q.Get("repo"), q.Get("path"))
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, f)
}

// line resolves a position. With `word`, a reference of that name on the line
// is preferred over the enclosing definition.
func (s *Server) line(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	li, err := s.svc.Line(r.Context(), q.Get("repo"), q.Get("path"), intParam(r, "line", 1))
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, li)
}

func (s *Server) site(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	res, err := s.svc.Site(r.Context(), q.Get("repo"), q.Get("path"), intParam(r, "line", 1))
	if err != nil {
		fail(w, err)
		return
	}
	if res == nil {
		res = []core.SiteRef{}
	}
	writeJSON(w, res)
}

func (s *Server) search(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	res, err := s.svc.Search(r.Context(), q.Get("q"), q.Get("kind"), q.Get("repo"), intParam(r, "limit", 30))
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, res)
}

func (s *Server) graph(w http.ResponseWriter, r *http.Request) {
	g, err := s.svc.Graph(r.Context(), r.URL.Query().Get("id"), intParam(r, "up", 2), intParam(r, "down", 2), intParam(r, "limit", 60))
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, g)
}

type refsResp struct {
	Refs  []core.Ref  `json:"refs"`
	Graph *core.Graph `json:"graph"`
}

func (s *Server) usages(w http.ResponseWriter, r *http.Request) {
	refs, g, err := s.svc.Usages(r.Context(), r.URL.Query().Get("id"), r.URL.Query().Get("kind"), intParam(r, "limit", 200))
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, refsResp{refs, g})
}

func (s *Server) allocations(w http.ResponseWriter, r *http.Request) {
	refs, g, err := s.svc.Allocations(r.Context(), r.URL.Query().Get("id"), intParam(r, "limit", 200))
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, refsResp{refs, g})
}

func (s *Server) implementations(w http.ResponseWriter, r *http.Request) {
	id := r.URL.Query().Get("id")
	impls, err := s.svc.Implementations(r.Context(), id)
	if err != nil {
		fail(w, err)
		return
	}
	g := &core.Graph{Focus: id, Levels: map[string]int{id: 0}}
	if f, err := s.svc.Symbol(r.Context(), id); err == nil {
		g.Nodes = append(g.Nodes, *f)
	}
	var refs []core.Ref
	for _, i := range impls {
		refs = append(refs, core.Ref{Symbol: i, Kind: "implements", Path: i.Path, Line: i.Line})
		g.Nodes = append(g.Nodes, i)
		g.Levels[i.ID] = -1
		g.Edges = append(g.Edges, core.Edge{From: i.ID, To: id, Kind: "implements", Path: i.Path, Line: i.Line})
	}
	writeJSON(w, refsResp{refs, g})
}

func (s *Server) locate(w http.ResponseWriter, r *http.Request) {
	repo, rel, err := s.svc.Locate(r.Context(), r.URL.Query().Get("file"))
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, map[string]string{"repo": repo, "path": rel})
}

// open tells the indexer which file the user is looking at, so that it and
// its neighbourhood are indexed ahead of the rest.
func (s *Server) open(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	if err := s.svc.Open(r.Context(), q.Get("repo"), q.Get("path")); err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, map[string]bool{"ok": true})
}

// enrich asks the language server about the unsettled references of a file and waits for it.
func (s *Server) enrich(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "POST only", http.StatusMethodNotAllowed)
		return
	}
	q := r.URL.Query()
	ctx, cancel := context.WithTimeout(r.Context(), 4*time.Minute)
	defer cancel()
	st, err := s.svc.Enrich(ctx, q.Get("repo"), q.Get("path"), true)
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, st)
}

// hover returns the documentation the language server has for a name (C# library calls).
func (s *Server) hover(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	line, _ := strconv.Atoi(q.Get("line"))
	col, _ := strconv.Atoi(q.Get("col"))
	ctx, cancel := context.WithTimeout(r.Context(), 4*time.Minute)
	defer cancel()
	text, err := s.svc.Hover(ctx, q.Get("repo"), q.Get("path"), line, col)
	if err != nil {
		fail(w, err)
		return
	}
	writeJSON(w, map[string]string{"text": text})
}

// events turns the index server's change log into a server-sent event stream
// so the UI can refresh when files are indexed, changed or removed.
func (s *Server) events(w http.ResponseWriter, r *http.Request) {
	fl, ok := w.(http.Flusher)
	if !ok {
		http.Error(w, "streaming unsupported", http.StatusInternalServerError)
		return
	}
	w.Header().Set("Content-Type", "text/event-stream")
	w.Header().Set("X-Accel-Buffering", "no")
	fmt.Fprint(w, ": connected\n\n")
	fl.Flush()
	ctx := r.Context()
	// Start at "now": the UI loads current state itself.
	_, since, err := s.tfx.Events(ctx, 0, 0)
	if err != nil {
		return
	}
	for ctx.Err() == nil {
		evs, next, err := s.tfx.Events(ctx, since, 20*time.Second)
		if err != nil {
			time.Sleep(2 * time.Second)
			continue
		}
		since = next
		for _, e := range evs {
			kind := ""
			switch e.Kind {
			case "changed", "indexed":
				kind = "modified"
			case "removed":
				kind = "deleted"
			case "enriched":
				kind = "enriched"
			case "scanned":
				var d struct{ Added, Removed int }
				_ = json.Unmarshal(e.Data, &d)
				if d.Added > 0 || d.Removed > 0 {
					kind = "created"
				}
			}
			if kind == "" {
				continue
			}
			detail := ""
			if kind == "enriched" {
				var d struct{ Resolved, External int }
				_ = json.Unmarshal(e.Data, &d)
				detail = fmt.Sprintf("%d resolved, %d in libraries", d.Resolved, d.External)
			}
			b, _ := json.Marshal(map[string]string{"repo_prefix": e.Repo, "kind": kind, "file_path": e.Path, "detail": detail})
			fmt.Fprintf(w, "event: graph_change\ndata: %s\n\n", b)
		}
		fmt.Fprint(w, ": keepalive\n\n")
		fl.Flush()
	}
}
