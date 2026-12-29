package mcp

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/ld9999999999/treefx/internal/core"
	"github.com/ld9999999999/treefx/internal/tfx"
)

// session drives a server over pipes the way an MCP client does.
type session struct {
	t   *testing.T
	in  io.WriteCloser
	out *bufio.Reader
	id  int
}

func newSession(t *testing.T, s *Server) *session {
	t.Helper()
	inR, inW := io.Pipe()
	outR, outW := io.Pipe()
	go func() {
		_ = s.Serve(context.Background(), inR, outW)
		outW.Close()
	}()
	t.Cleanup(func() { inW.Close() })
	return &session{t: t, in: inW, out: bufio.NewReader(outR)}
}

func (c *session) send(method string, params any) {
	c.t.Helper()
	m := map[string]any{"jsonrpc": "2.0", "method": method}
	if params != nil {
		m["params"] = params
	}
	b, _ := json.Marshal(m)
	c.in.Write(append(b, '\n'))
}

func (c *session) rpc(method string, params any) map[string]any {
	c.t.Helper()
	c.id++
	m := map[string]any{"jsonrpc": "2.0", "id": c.id, "method": method}
	if params != nil {
		m["params"] = params
	}
	b, _ := json.Marshal(m)
	c.in.Write(append(b, '\n'))
	line, err := c.out.ReadBytes('\n')
	if err != nil {
		c.t.Fatalf("no reply to %s: %v", method, err)
	}
	var r map[string]any
	if err := json.Unmarshal(line, &r); err != nil {
		c.t.Fatalf("bad reply %q: %v", line, err)
	}
	if int(r["id"].(float64)) != c.id {
		c.t.Fatalf("reply id %v, want %d", r["id"], c.id)
	}
	return r
}

// tool calls a tool and returns its text and error flag.
func (c *session) tool(name string, a map[string]any) (string, bool) {
	c.t.Helper()
	r := c.rpc("tools/call", map[string]any{"name": name, "arguments": a})
	res := r["result"].(map[string]any)
	text := res["content"].([]any)[0].(map[string]any)["text"].(string)
	isErr, _ := res["isError"].(bool)
	return text, isErr
}

func TestProtocol(t *testing.T) {
	s := &Server{Svc: core.New(tfx.New("http://127.0.0.1:1")), Cwd: "/"}
	c := newSession(t, s)
	r := c.rpc("initialize", map[string]any{"protocolVersion": "2025-03-26", "capabilities": map[string]any{}})
	res := r["result"].(map[string]any)
	if res["protocolVersion"] != "2025-03-26" {
		t.Errorf("version not negotiated: %v", res["protocolVersion"])
	}
	if res["serverInfo"].(map[string]any)["name"] != "treefx" || res["instructions"] == "" {
		t.Errorf("initialize result: %v", res)
	}
	// An unknown client version gets the newest one we speak.
	r = c.rpc("initialize", map[string]any{"protocolVersion": "1999-01-01"})
	if r["result"].(map[string]any)["protocolVersion"] != protocolVersions[0] {
		t.Errorf("fallback version: %v", r["result"])
	}
	c.send("notifications/initialized", nil) // no reply expected
	if r := c.rpc("ping", nil); r["error"] != nil {
		t.Errorf("ping: %v", r)
	}
	r = c.rpc("tools/list", nil)
	list := r["result"].(map[string]any)["tools"].([]any)
	var names []string
	for _, x := range list {
		tl := x.(map[string]any)
		names = append(names, tl["name"].(string))
		if tl["description"] == "" || tl["inputSchema"].(map[string]any)["type"] != "object" {
			t.Errorf("tool %v lacks a description or schema", tl["name"])
		}
	}
	if got := strings.Join(names, " "); got != strings.Join(toolOrder, " ") {
		t.Errorf("tools = %s", got)
	}
	if r := c.rpc("nope/nothing", nil); r["error"].(map[string]any)["code"].(float64) != -32601 {
		t.Errorf("unknown method: %v", r)
	}
	if txt, isErr := c.tool("not_a_tool", nil); !isErr || !strings.Contains(txt, "unknown tool") {
		t.Errorf("unknown tool: %q %v", txt, isErr)
	}
	// A garbage line gets a parse error and the session carries on.
	c.in.Write([]byte("{not json\n"))
	line, _ := c.out.ReadBytes('\n')
	if !strings.Contains(string(line), "-32700") {
		t.Errorf("parse error reply: %s", line)
	}
	if r := c.rpc("ping", nil); r["error"] != nil {
		t.Errorf("ping after garbage: %v", r)
	}
}

const odinSample = `package a

Vec :: struct { x: int }

leaf :: proc() {}
mid :: proc() { leaf() }
top :: proc() { mid() }
mk :: proc() -> ^Vec { return new(Vec) }
`

func startTfx(t *testing.T) (*core.Service, string) {
	t.Helper()
	bin := os.Getenv("TREEFX_TFX")
	if bin == "" {
		bin, _ = filepath.Abs("../../idx/target/release/tfx")
	}
	if _, err := os.Stat(bin); err != nil {
		t.Skip("tfx binary not built; run `make tfx`")
	}
	repo := t.TempDir()
	if err := os.WriteFile(filepath.Join(repo, "a.odin"), []byte(odinSample), 0o644); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	addr := ln.Addr().String()
	ln.Close()
	cmd := exec.Command(bin, "serve", "--addr", addr, "--data-dir", t.TempDir(), "--no-watch", "--track", repo)
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = cmd.Process.Kill(); _, _ = cmd.Process.Wait() })
	s := core.New(tfx.New("http://" + addr))
	for end := time.Now().Add(20 * time.Second); time.Now().Before(end); time.Sleep(100 * time.Millisecond) {
		if rs, err := s.Repos(context.Background()); err == nil && len(rs) == 1 && rs[0].State == "ready" {
			root, _ := filepath.EvalSymlinks(repo)
			return s, root
		}
	}
	t.Fatal("tfx did not finish indexing the sample repo")
	return nil, ""
}

func TestTools(t *testing.T) {
	svc, root := startTfx(t)
	s := &Server{Svc: svc, Cwd: root}
	c := newSession(t, s)
	c.rpc("initialize", map[string]any{"protocolVersion": protocolVersions[0]})

	txt, isErr := c.tool("search", map[string]any{"query": "leaf"})
	if isErr || !strings.Contains(txt, "a.odin:5: function leaf") || !strings.Contains(txt, "id=") {
		t.Errorf("search: %q", txt)
	}

	// Callers by name, with depth: mid is direct, top is one level further.
	txt, isErr = c.tool("callers", map[string]any{"target": "leaf", "depth": 2})
	if isErr {
		t.Fatalf("callers: %q", txt)
	}
	for _, want := range []string{"callers of leaf (a.odin:5)", "a.odin:6: function mid [calls]", "a.odin:7: function top [calls]"} {
		if !strings.Contains(txt, want) {
			t.Errorf("callers lacks %q:\n%s", want, txt)
		}
	}
	// Transitive callers are indented under the level they were found at.
	if !strings.Contains(txt, "\n  a.odin:7:") {
		t.Errorf("depth-2 caller not indented:\n%s", txt)
	}

	// The same question asked by position (relative to the working directory).
	if txt2, _ := c.tool("callers", map[string]any{"target": "a.odin:5"}); !strings.Contains(txt2, "function mid") {
		t.Errorf("callers by FILE:LINE: %s", txt2)
	}

	txt, _ = c.tool("callees", map[string]any{"target": "top", "depth": 2})
	if !strings.Contains(txt, "function mid") || !strings.Contains(txt, "function leaf") {
		t.Errorf("callees: %s", txt)
	}

	txt, _ = c.tool("allocations", map[string]any{"target": "Vec"})
	if !strings.Contains(txt, "function mk") {
		t.Errorf("allocations: %s", txt)
	}

	txt, _ = c.tool("graph", map[string]any{"target": "mid"})
	if !strings.Contains(txt, "callers:") || !strings.Contains(txt, "top [function] a.odin:7") || !strings.Contains(txt, "leaf [function] a.odin:5") {
		t.Errorf("graph: %s", txt)
	}

	txt, _ = c.tool("definition", map[string]any{"target": "mid"})
	if !strings.Contains(txt, "a.odin:6: function mid") || !strings.Contains(txt, "lines 6-6") {
		t.Errorf("definition: %s", txt)
	}

	txt, _ = c.tool("outline", map[string]any{"file": "a.odin"})
	if !strings.Contains(txt, "5 symbols") || !strings.Contains(txt, "type Vec") {
		t.Errorf("outline: %s", txt)
	}

	txt, _ = c.tool("line", map[string]any{"file": "a.odin", "line": 7})
	if !strings.Contains(txt, "1 references") || !strings.Contains(txt, "mid [calls]") || !strings.Contains(txt, "function mid") {
		t.Errorf("line: %s", txt)
	}

	txt, isErr = c.tool("enrich", map[string]any{"file": "a.odin"})
	if !isErr || !strings.Contains(txt, "no language server is enabled") {
		t.Errorf("enrich while off should explain itself: %v %q", isErr, txt)
	}

	txt, _ = c.tool("status", nil)
	if !strings.Contains(txt, root) || !strings.Contains(txt, "is in repository") {
		t.Errorf("status: %s", txt)
	}

	// Errors are tool errors with a hint, not protocol errors.
	txt, isErr = c.tool("callers", map[string]any{"target": "nothing_like_this"})
	if !isErr || !strings.Contains(txt, "no symbol matches") || !strings.Contains(txt, "search") {
		t.Errorf("missing symbol: %q %v", txt, isErr)
	}
	txt, isErr = c.tool("callers", map[string]any{"target": "/somewhere/else/x.go:3"})
	if !isErr || !strings.Contains(txt, "track") {
		t.Errorf("untracked file: %q %v", txt, isErr)
	}
	if _, isErr = c.tool("callers", nil); !isErr {
		t.Error("callers without a target should be an error")
	}
}

func TestOptions(t *testing.T) {
	a := args{"n": float64(7), "s": "4", "t": true, "u": "true", "big": float64(9999)}
	if a.num("n", 1, 0) != 7 || a.num("s", 1, 0) != 4 || a.num("missing", 5, 0) != 5 || a.num("big", 1, 100) != 100 {
		t.Error("num")
	}
	if !a.bool("t") || !a.bool("u") || a.bool("missing") {
		t.Error("bool")
	}
	if got := fmt.Sprint(a.has("n"), a.has("zz")); got != "true false" {
		t.Error("has", got)
	}
}

// readUntilReply reads JSON lines from out, answering any server->client
// roots/list requests until the response with wantID arrives.
func (c *session) rpcWithRoots(method string, params any, roots func() []string) map[string]any {
	c.t.Helper()
	c.id++
	wantID := c.id
	m := map[string]any{"jsonrpc": "2.0", "id": wantID, "method": method}
	if params != nil {
		m["params"] = params
	}
	b, _ := json.Marshal(m)
	c.in.Write(append(b, '\n'))
	for {
		line, err := c.out.ReadBytes('\n')
		if err != nil {
			c.t.Fatalf("no reply to %s: %v", method, err)
		}
		var msg map[string]any
		if err := json.Unmarshal(line, &msg); err != nil {
			c.t.Fatalf("bad message %q: %v", line, err)
		}
		if reqMethod, _ := msg["method"].(string); reqMethod == "roots/list" {
			var list []map[string]string
			for _, dir := range roots() {
				list = append(list, map[string]string{"uri": "file://" + dir})
			}
			resp, _ := json.Marshal(map[string]any{
				"jsonrpc": "2.0",
				"id":      msg["id"],
				"result":  map[string]any{"roots": list},
			})
			c.in.Write(append(resp, '\n'))
			continue
		}
		if id, ok := msg["id"].(float64); ok && int(id) == wantID {
			return msg
		}
	}
}

func (c *session) toolWithRoots(name string, a map[string]any, roots func() []string) (string, bool) {
	c.t.Helper()
	r := c.rpcWithRoots("tools/call", map[string]any{"name": name, "arguments": a}, roots)
	res := r["result"].(map[string]any)
	text := res["content"].([]any)[0].(map[string]any)["text"].(string)
	isErr, _ := res["isError"].(bool)
	return text, isErr
}

func TestMCPRootsAndWorkspace(t *testing.T) {
	svc, root := startTfx(t)
	outside := t.TempDir()
	// Start the server with Cwd outside the tracked repo (as a global MCP server).
	s := &Server{Svc: svc, Cwd: outside}
	c := newSession(t, s)

	// 1. Before roots, status against outside Cwd fails to match, but path/workspace works.
	c.rpc("initialize", map[string]any{
		"protocolVersion": protocolVersions[0],
		"capabilities":    map[string]any{"roots": map[string]any{"listChanged": true}},
	})
	activeRoots := []string{root}
	c.send("notifications/initialized", nil)

	txt, isErr := c.toolWithRoots("status", nil, func() []string { return activeRoots })
	if isErr || !strings.Contains(txt, "working directory "+root+" is in repository") {
		t.Errorf("status via MCP roots: %v %q", isErr, txt)
	}

	// Relative FILE:LINE resolves against the MCP root and formats relative to it.
	txt, isErr = c.toolWithRoots("callers", map[string]any{"target": "a.odin:5"}, func() []string { return activeRoots })
	if isErr || !strings.Contains(txt, "a.odin:6: function mid") {
		t.Errorf("callers via MCP root: %v %q", isErr, txt)
	}

	// Roots change to an untracked directory, then explicit workspace/path still works.
	activeRoots = []string{outside}
	c.send("notifications/roots/list_changed", nil)
	// Wait briefly by calling status until the root switches, or use a fresh toolWithRoots call.
	var switched bool
	for end := time.Now().Add(2 * time.Second); time.Now().Before(end); time.Sleep(20 * time.Millisecond) {
		txt, _ = c.toolWithRoots("status", nil, func() []string { return activeRoots })
		if strings.Contains(txt, "working directory "+outside+" is not inside a tracked repository") {
			switched = true
			break
		}
	}
	if !switched {
		t.Errorf("expected roots/list_changed to switch cwd to %s, got %q", outside, txt)
	}

	// Explicit status path and workspace parameter override outside cwd/root.
	txt, isErr = c.tool("status", map[string]any{"path": root})
	if isErr || !strings.Contains(txt, "working directory "+root+" is in repository") {
		t.Errorf("status with explicit path: %v %q", isErr, txt)
	}
	txt, isErr = c.tool("outline", map[string]any{"file": "a.odin", "workspace": root})
	if isErr || !strings.Contains(txt, "a.odin (odin): 5 symbols") {
		t.Errorf("outline with explicit workspace: %v %q", isErr, txt)
	}
}

func TestAgyPluginFiles(t *testing.T) {
	for _, rel := range []string{"../../agy/plugin.json", "../../agy/mcp_config.json"} {
		b, err := os.ReadFile(rel)
		if err != nil {
			t.Fatalf("read %s: %v", rel, err)
		}
		var v map[string]any
		if err := json.Unmarshal(b, &v); err != nil {
			t.Fatalf("parse %s: %v", rel, err)
		}
	}
	want, err := os.ReadFile("../../skills/treefx/SKILL.md")
	if err != nil {
		t.Fatalf("read canonical SKILL.md: %v", err)
	}
	got, err := os.ReadFile("../../agy/skills/treefx/SKILL.md")
	if err != nil {
		t.Fatalf("read agy SKILL.md: %v", err)
	}
	if string(got) != string(want) {
		t.Errorf("agy/skills/treefx/SKILL.md differs from skills/treefx/SKILL.md")
	}
}
