// Package mcp serves treefx's code-navigation queries over the Model Context
// Protocol (JSON-RPC 2.0 on stdin/stdout), so an agent can ask who calls a
// function, what it calls and where a type is used without reading files.
//
// The protocol part is small enough to write by hand: initialize, ping,
// tools/list and tools/call, one JSON message per line.
package mcp

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/ld9999999999/treefx/internal/core"
)

// Versions of the protocol this server can speak, newest first.
var protocolVersions = []string{"2025-06-18", "2025-03-26", "2024-11-05"}

const instructions = `treefx answers code-navigation questions from a pre-built index of the tracked repositories (C#, C, Odin, Rust). Prefer it to grep when you need a call graph:
- "who calls X" -> callers; "what does X call" -> callees; "where is type T used / created" -> usages / allocations; "what implements I" -> implementations; "where is X defined" -> definition or search.
- A target is a symbol name, a symbol id (repo#123), or FILE:LINE[:COL] (relative to the workspace/working directory, or absolute).
- If the MCP server was started globally outside your repository, pass absolute paths, pass workspace, or check status with path set to your workspace root.
- Test code is hidden unless tests=true. Generic OS/arch code is read as this machine unless os is given.
- Results marked "?" matched several definitions: check them. A note says when the index is still being built.
- The index is by name and structure, not by type checking: calls through function pointers, interfaces or reflection are missed. Read the code to confirm an edge that matters.`

// Server is one MCP session.
type Server struct {
	Svc *core.Service
	// Cwd resolves relative FILE:LINE targets and shortens printed paths when
	// the client has not provided MCP roots or a per-call workspace.
	Cwd string
	// Ready blocks until the index server is usable (started on demand).
	Ready   func(context.Context) error
	Version string

	mu  sync.Mutex // serialises writes
	out io.Writer

	rootsMu sync.Mutex
	roots   map[string]string
	rootsAt time.Time

	clientMu      sync.Mutex
	supportsRoots bool
	clientRoots   []string
	rootsDone     chan struct{}
	nextReqID     int
	pending       map[string]chan message
}

type message struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id,omitempty"`
	Method  string          `json:"method,omitempty"`
	Params  json.RawMessage `json:"params,omitempty"`
	Result  json.RawMessage `json:"result,omitempty"`
	Error   *rpcError       `json:"error,omitempty"`
}

type rpcError struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
}

type response struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id"`
	Result  any             `json:"result,omitempty"`
	Error   *rpcError       `json:"error,omitempty"`
}

type clientRequest struct {
	JSONRPC string `json:"jsonrpc"`
	ID      string `json:"id"`
	Method  string `json:"method"`
}

// Serve reads requests from r until it closes and writes responses to w.
func (s *Server) Serve(ctx context.Context, r io.Reader, w io.Writer) error {
	s.out = w
	br := bufio.NewReaderSize(r, 1<<20)
	var wg sync.WaitGroup
	defer wg.Wait()
	for ctx.Err() == nil {
		line, err := br.ReadBytes('\n')
		if len(line) > 0 {
			s.handleLine(ctx, line, &wg)
		}
		if err != nil {
			if errors.Is(err, io.EOF) {
				return nil
			}
			return err
		}
	}
	return ctx.Err()
}

func (s *Server) handleLine(ctx context.Context, line []byte, wg *sync.WaitGroup) {
	line = trim(line)
	if len(line) == 0 {
		return
	}
	var msg message
	if err := json.Unmarshal(line, &msg); err != nil {
		s.send(response{JSONRPC: "2.0", ID: json.RawMessage("null"), Error: &rpcError{-32700, "parse error"}})
		return
	}
	if msg.Method == "" && len(msg.ID) > 0 {
		s.deliverResponse(msg)
		return
	}
	isNote := len(msg.ID) == 0
	switch msg.Method {
	case "initialize":
		s.reply(msg, s.initialize(msg.Params))
	case "notifications/initialized", "notifications/roots/list_changed":
		if s.clientSupportsRoots() {
			s.triggerRootsRefresh(ctx, wg)
		}
	case "ping":
		s.reply(msg, map[string]any{})
	case "tools/list":
		s.reply(msg, map[string]any{"tools": toolList()})
	case "tools/call":
		wg.Add(1)
		go func() {
			defer wg.Done()
			s.reply(msg, s.call(ctx, msg.Params))
		}()
	default:
		if !isNote { // notifications (cancelled, ...) need no answer
			s.send(response{JSONRPC: "2.0", ID: msg.ID, Error: &rpcError{-32601, "method not found: " + msg.Method}})
		}
	}
}

func (s *Server) reply(req message, result any) {
	if len(req.ID) == 0 {
		return
	}
	s.send(response{JSONRPC: "2.0", ID: req.ID, Result: result})
}

func (s *Server) send(v any) {
	b, err := json.Marshal(v)
	if err != nil {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.out.Write(append(b, '\n'))
}

func (s *Server) initialize(params json.RawMessage) any {
	var p struct {
		ProtocolVersion string `json:"protocolVersion"`
		Capabilities    struct {
			Roots *json.RawMessage `json:"roots"`
		} `json:"capabilities"`
	}
	_ = json.Unmarshal(params, &p)
	if p.Capabilities.Roots != nil {
		s.clientMu.Lock()
		s.supportsRoots = true
		s.clientMu.Unlock()
	}
	ver := protocolVersions[0]
	for _, v := range protocolVersions {
		if v == p.ProtocolVersion {
			ver = v
		}
	}
	v := s.Version
	if v == "" {
		v = "dev"
	}
	return map[string]any{
		"protocolVersion": ver,
		"capabilities":    map[string]any{"tools": map[string]any{}},
		"serverInfo":      map[string]any{"name": "treefx", "version": v},
		"instructions":    instructions,
	}
}

func (s *Server) clientSupportsRoots() bool {
	s.clientMu.Lock()
	defer s.clientMu.Unlock()
	return s.supportsRoots
}

func (s *Server) triggerRootsRefresh(ctx context.Context, wg *sync.WaitGroup) {
	s.clientMu.Lock()
	if s.pending == nil {
		s.pending = map[string]chan message{}
	}
	s.nextReqID++
	id := fmt.Sprintf("roots-%d", s.nextReqID)
	rawID, _ := json.Marshal(id)
	key := string(rawID)
	ch := make(chan message, 1)
	s.pending[key] = ch
	done := make(chan struct{})
	s.rootsDone = done
	s.clientMu.Unlock()

	wg.Add(1)
	go func() {
		defer wg.Done()
		defer func() {
			s.clientMu.Lock()
			delete(s.pending, key)
			if s.rootsDone == done {
				s.rootsDone = nil
			}
			s.clientMu.Unlock()
			close(done)
		}()
		s.send(clientRequest{JSONRPC: "2.0", ID: id, Method: "roots/list"})
		t := time.NewTimer(2 * time.Second)
		defer t.Stop()
		select {
		case msg := <-ch:
			if msg.Error != nil {
				return
			}
			var res struct {
				Roots []struct {
					URI string `json:"uri"`
				} `json:"roots"`
			}
			if err := json.Unmarshal(msg.Result, &res); err != nil {
				return
			}
			var dirs []string
			for _, r := range res.Roots {
				if dir := fileURIToDir(r.URI); dir != "" {
					dirs = append(dirs, dir)
				}
			}
			s.clientMu.Lock()
			s.clientRoots = dirs
			s.clientMu.Unlock()
		case <-t.C:
		case <-ctx.Done():
		}
	}()
}

func (s *Server) deliverResponse(msg message) {
	s.clientMu.Lock()
	ch := s.pending[string(msg.ID)]
	s.clientMu.Unlock()
	if ch != nil {
		select {
		case ch <- msg:
		default:
		}
	}
}

func (s *Server) waitRoots(ctx context.Context) {
	s.clientMu.Lock()
	done := s.rootsDone
	s.clientMu.Unlock()
	if done == nil {
		return
	}
	t := time.NewTimer(time.Second)
	defer t.Stop()
	select {
	case <-done:
	case <-t.C:
	case <-ctx.Done():
	}
}

func fileURIToDir(raw string) string {
	u, err := url.Parse(raw)
	if err != nil || u.Scheme != "file" {
		return ""
	}
	if u.Host != "" && u.Host != "localhost" {
		return ""
	}
	p := filepath.Clean(u.Path)
	if st, err := os.Stat(p); err == nil && st.IsDir() {
		return p
	}
	return ""
}

type cwdKey struct{}

func withCwd(ctx context.Context, cwd string) context.Context {
	return context.WithValue(ctx, cwdKey{}, cwd)
}

func (s *Server) cwdFrom(ctx context.Context) string {
	if cwd, ok := ctx.Value(cwdKey{}).(string); ok && cwd != "" {
		return cwd
	}
	return s.defaultCwd()
}

func (s *Server) defaultCwd() string {
	s.clientMu.Lock()
	defer s.clientMu.Unlock()
	if len(s.clientRoots) > 0 {
		return s.clientRoots[0]
	}
	return s.Cwd
}

func (s *Server) allRoots() []string {
	s.clientMu.Lock()
	defer s.clientMu.Unlock()
	return append([]string(nil), s.clientRoots...)
}

func (s *Server) call(ctx context.Context, params json.RawMessage) any {
	var p struct {
		Name      string         `json:"name"`
		Arguments map[string]any `json:"arguments"`
	}
	if err := json.Unmarshal(params, &p); err != nil {
		return textResult("bad tools/call parameters: "+err.Error(), true)
	}
	t, ok := tools[p.Name]
	if !ok {
		return textResult("unknown tool "+p.Name, true)
	}
	if s.Ready != nil {
		wctx, cancel := context.WithTimeout(ctx, 90*time.Second)
		err := s.Ready(wctx)
		cancel()
		if err != nil {
			return textResult("the tfx index server is not available: "+err.Error(), true)
		}
	}
	s.waitRoots(ctx)
	a := args(p.Arguments)
	// Per-call query options override the defaults of the server.
	o := s.Svc.Default
	if a.has("tests") {
		o.Tests = a.bool("tests")
	}
	if a.has("os") {
		o.OS = a.str("os")
	}
	cwd := s.defaultCwd()
	if ws := a.str("workspace"); ws != "" {
		if !filepath.IsAbs(ws) && cwd != "" {
			ws = filepath.Join(cwd, ws)
		}
		cwd = filepath.Clean(ws)
	}
	ctx = withCwd(core.WithOpts(ctx, o), cwd)
	text, err := t.run(ctx, s, a)
	note := s.pendingNote(ctx, p.Name)
	if err != nil {
		return textResult(err.Error()+note, true)
	}
	return textResult(text+note, false)
}

// pendingNote warns that the index is still being built, since an answer
// from a half-built index can look complete when it is not.
func (s *Server) pendingNote(ctx context.Context, tool string) string {
	if tool == "status" || tool == "track" {
		return ""
	}
	repos, err := s.Svc.Repos(ctx)
	if err != nil {
		return ""
	}
	var parts []string
	for _, r := range repos {
		if r.Pending > 0 {
			parts = append(parts, fmt.Sprintf("%s: %d files left", r.ID, r.Pending))
		}
	}
	if len(parts) == 0 {
		return ""
	}
	return "\nNOTE: indexing is still running (" + strings.Join(parts, ", ") + "); results may be incomplete. Ask again later to confirm a missing result."
}

func textResult(text string, isErr bool) map[string]any {
	r := map[string]any{"content": []map[string]any{{"type": "text", "text": text}}}
	if isErr {
		r["isError"] = true
	}
	return r
}

func trim(b []byte) []byte {
	for len(b) > 0 && (b[len(b)-1] == '\n' || b[len(b)-1] == '\r' || b[len(b)-1] == ' ' || b[len(b)-1] == '\t') {
		b = b[:len(b)-1]
	}
	for len(b) > 0 && (b[0] == ' ' || b[0] == '\t') {
		b = b[1:]
	}
	return b
}

// New returns a server for svc working in the current directory.
func New(svc *core.Service, ready func(context.Context) error, version string) *Server {
	cwd, _ := os.Getwd()
	return &Server{Svc: svc, Cwd: cwd, Ready: ready, Version: version}
}

// ---- tool arguments ----------------------------------------------------------

type args map[string]any

func (a args) has(k string) bool { _, ok := a[k]; return ok }

func (a args) str(k string) string {
	if v, ok := a[k].(string); ok {
		return v
	}
	return ""
}

func (a args) bool(k string) bool {
	switch v := a[k].(type) {
	case bool:
		return v
	case string:
		return v == "true" || v == "1"
	}
	return false
}

// num reads a number, with a default and an upper bound.
func (a args) num(k string, def, max int) int {
	n := def
	switch v := a[k].(type) {
	case float64:
		n = int(v)
	case string:
		fmt.Sscanf(v, "%d", &n)
	}
	if n < 1 {
		n = def
	}
	if max > 0 && n > max {
		n = max
	}
	return n
}
