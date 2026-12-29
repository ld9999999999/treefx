package core

import (
	"context"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/ld9999999999/treefx/internal/tfx"
)

const sample = `package a

Vec :: struct { x: int }

leaf :: proc() {}
mid :: proc() { leaf() }
top :: proc() { mid() }
mk :: proc() -> ^Vec { return new(Vec) }
`

// startTfx runs a real tfx server over a small Odin repo. The test is skipped
// when the tfx binary has not been built (make tfx).
func startTfx(t *testing.T) (*Service, string) {
	t.Helper()
	return startTfxFiles(t, map[string]string{"a.odin": sample})
}

func startTfxFiles(t *testing.T, files map[string]string) (*Service, string) {
	t.Helper()
	bin := os.Getenv("TREEFX_TFX")
	if bin == "" {
		bin, _ = filepath.Abs("../../idx/target/release/tfx")
	}
	if _, err := os.Stat(bin); err != nil {
		t.Skip("tfx binary not built; run `make tfx`")
	}
	repo := t.TempDir()
	for name, body := range files {
		p := filepath.Join(repo, name)
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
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
	c := tfx.New("http://" + addr)
	s := New(c)
	ctx := context.Background()
	deadline := time.Now().Add(20 * time.Second)
	for time.Now().Before(deadline) {
		if rs, err := s.Repos(ctx); err == nil && len(rs) == 1 && rs[0].State == "ready" {
			root, _ := filepath.EvalSymlinks(repo)
			return s, root
		}
		time.Sleep(100 * time.Millisecond)
	}
	t.Fatal("tfx did not finish indexing the sample repo")
	return nil, ""
}

func find(t *testing.T, s *Service, name string) Symbol {
	t.Helper()
	res, err := s.Search(context.Background(), name, "", "", 5)
	if err != nil || len(res) == 0 || res[0].Name != name {
		t.Fatalf("Search(%s) = %+v, %v", name, res, err)
	}
	return res[0]
}

func TestGraphLevels(t *testing.T) {
	s, _ := startTfx(t)
	leaf := find(t, s, "leaf")
	g, err := s.Graph(context.Background(), leaf.ID, 2, 1, 50)
	if err != nil {
		t.Fatal(err)
	}
	names := map[string]int{}
	for _, n := range g.Nodes {
		names[n.Name] = g.Levels[n.ID]
	}
	want := map[string]int{"leaf": 0, "mid": -1, "top": -2}
	for n, l := range want {
		if got, ok := names[n]; !ok || got != l {
			t.Errorf("level[%s] = %d (present=%v), want %d; all=%v", n, got, ok, l, names)
		}
	}
	for _, e := range g.Edges {
		if e.Kind != "calls" || e.Path != "a.odin" {
			t.Errorf("unexpected edge %+v", e)
		}
	}
}

func TestCallersAndCallees(t *testing.T) {
	s, _ := startTfx(t)
	ctx := context.Background()
	refs, err := s.Callers(ctx, find(t, s, "leaf").ID, 1, 10)
	if err != nil || len(refs) != 1 || refs[0].Symbol.Name != "mid" || refs[0].Line != 6 {
		t.Fatalf("callers = %+v, %v", refs, err)
	}
	refs, err = s.Callees(ctx, find(t, s, "top").ID, 1, 10)
	if err != nil || len(refs) != 1 || refs[0].Symbol.Name != "mid" {
		t.Fatalf("callees = %+v, %v", refs, err)
	}
}

func TestAllocationsKeepOnlyInstantiates(t *testing.T) {
	s, _ := startTfx(t)
	vec := find(t, s, "Vec")
	refs, _, err := s.Allocations(context.Background(), vec.ID, 10)
	if err != nil || len(refs) != 1 || refs[0].Kind != "instantiates" || refs[0].Line != 8 || refs[0].Symbol.Name != "mk" {
		t.Fatalf("allocations = %+v, %v", refs, err)
	}
	if refs[0].Context == "" {
		t.Error("usage should carry the source line as context")
	}
}

func TestLineAndSymbolAt(t *testing.T) {
	s, _ := startTfx(t)
	ctx := context.Background()
	repos, _ := s.Repos(ctx)
	repo := repos[0].ID
	li, err := s.Line(ctx, repo, "a.odin", 6)
	if err != nil || li.Enclosing == nil || li.Enclosing.Name != "mid" {
		t.Fatalf("line 6 = %+v, %v", li, err)
	}
	if len(li.Refs) != 1 || li.Refs[0].Name != "leaf" {
		t.Errorf("refs = %+v, want leaf", li.Refs)
	}
	sym, _, err := s.SymbolAt(ctx, repo, "a.odin", 6, "leaf")
	if err != nil || sym.Name != "leaf" {
		t.Fatalf("SymbolAt(word=leaf) = %+v, %v", sym, err)
	}
	sym, _, _ = s.SymbolAt(ctx, repo, "a.odin", 6, "")
	if sym == nil || sym.Name != "mid" {
		t.Fatalf("SymbolAt(line 6) = %+v, want mid", sym)
	}
}

func TestFileAndLocateAndResolveTarget(t *testing.T) {
	s, root := startTfx(t)
	ctx := context.Background()
	f, err := s.File(ctx, mustRepo(t, s), "a.odin")
	if err != nil || f.Content != sample || !f.Indexed || len(f.Symbols) < 4 || len(f.Calls[6]) != 1 {
		t.Fatalf("file = %+v, %v", f, err)
	}
	repo, rel, err := s.Locate(ctx, filepath.Join(root, "a.odin"))
	if err != nil || rel != "a.odin" {
		t.Fatalf("Locate = %q %q %v", repo, rel, err)
	}
	if _, _, err := s.Locate(ctx, "/elsewhere/x.odin"); err == nil {
		t.Error("expected an error for a file outside every repo")
	}
	sym, err := s.ResolveTarget(ctx, "a.odin:7", root)
	if err != nil || sym.Name != "top" {
		t.Fatalf("ResolveTarget(file:line) = %+v, %v", sym, err)
	}
	sym, err = s.ResolveTarget(ctx, sym.ID, root)
	if err != nil || sym.Name != "top" {
		t.Fatalf("ResolveTarget(id) = %+v, %v", sym, err)
	}
	sym, err = s.ResolveTarget(ctx, "a.odin:6:18", root) // column of `leaf` in `mid :: proc() { leaf() }`
	if err != nil || sym.Name != "leaf" {
		t.Fatalf("ResolveTarget(file:line:col) = %+v, %v", sym, err)
	}
}

func mustRepo(t *testing.T, s *Service) string {
	t.Helper()
	rs, err := s.Repos(context.Background())
	if err != nil || len(rs) == 0 {
		t.Fatal("no repos", err)
	}
	return rs[0].ID
}

func TestFilesListEveryFile(t *testing.T) {
	s, _ := startTfx(t)
	fs, err := s.Files(context.Background(), mustRepo(t, s))
	if err != nil || len(fs) != 1 || fs[0].Path != "a.odin" || !fs[0].Indexed {
		t.Fatalf("files = %+v, %v", fs, err)
	}
	if _, err := s.File(context.Background(), mustRepo(t, s), "../etc/passwd"); err == nil {
		t.Error("path traversal must be refused")
	}
}

func TestWordAt(t *testing.T) {
	dir := t.TempDir()
	p := filepath.Join(dir, "x.go")
	_ = os.WriteFile(p, []byte("a := fooBar(1)\n"), 0o644)
	if w := wordAt(p, 1, 8); w != "fooBar" {
		t.Errorf("wordAt = %q", w)
	}
	if w := wordAt(p, 1, 3); w != "" {
		t.Errorf("wordAt on punctuation = %q", w)
	}
}

// Opening a file in a fully indexed repository must not leave the indexer
// spinning (an undrained boost once made it re-run endlessly).
func TestOpenOnIndexedRepoIsQuiet(t *testing.T) {
	s, _ := startTfx(t)
	ctx := context.Background()
	if err := s.Open(ctx, mustRepo(t, s), "a.odin"); err != nil {
		t.Fatal(err)
	}
	// Open makes the indexer re-read the file. How long that takes depends on
	// the machine, so wait until the event count stops changing (a busy loop never
	// does) and only then watch an idle window.
	_, a, _ := s.T.Events(ctx, 0, 0)
	settled := false
	for deadline := time.Now().Add(15 * time.Second); time.Now().Before(deadline); {
		time.Sleep(400 * time.Millisecond)
		_, n, _ := s.T.Events(ctx, 0, 0)
		if n == a {
			settled = true
			break
		}
		a = n
	}
	if !settled {
		t.Fatal("indexer is busy-looping: events keep arriving 15s after the file was opened")
	}
	time.Sleep(1200 * time.Millisecond)
	_, b, _ := s.T.Events(ctx, 0, 0)
	if a != b {
		t.Fatalf("indexer is busy-looping: %d events in 1.2s while idle", b-a)
	}
	if err := s.Open(ctx, mustRepo(t, s), "../x"); err == nil {
		t.Error("path traversal must be refused")
	}
}

func callerNames(t *testing.T, s *Service, ctx context.Context, id string) []string {
	t.Helper()
	refs, err := s.Callers(ctx, id, 1, 50)
	if err != nil {
		t.Fatal(err)
	}
	var out []string
	for _, r := range refs {
		out = append(out, r.Symbol.Name)
	}
	return out
}

// Tests are skipped unless asked for, and per-OS variants resolve by platform.
func TestTestsAndPlatformsAreScoped(t *testing.T) {
	s, _ := startTfxFiles(t, map[string]string{
		"a/work.odin":           "package a\nwork :: proc() {}\nuse_work :: proc() { work() }\n",
		"a/work_test.odin":      "package a\n@(test)\nit_works :: proc() { work() }\n",
		"ev/event_linux.odin":   "package ev\nupdate :: proc() {}\n",
		"ev/event_windows.odin": "package ev\nupdate :: proc() {}\n",
		"ev/generic.odin":       "package ev\nrun :: proc() { update() }\n",
	})
	ctx := context.Background()
	work := find(t, s, "work")
	if got := callerNames(t, s, ctx, work.ID); len(got) != 1 || got[0] != "use_work" {
		t.Fatalf("callers without tests = %v", got)
	}
	withTests := WithOpts(ctx, Opts{Tests: true})
	if got := callerNames(t, s, withTests, work.ID); len(got) != 2 {
		t.Fatalf("callers with tests = %v", got)
	}
	res, err := s.Search(ctx, "it_works", "", "", 5)
	if err != nil || len(res) != 0 {
		t.Fatalf("test function found without asking: %+v, %v", res, err)
	}
	res, _ = s.Search(withTests, "it_works", "", "", 5)
	if len(res) != 1 || !res[0].Test {
		t.Fatalf("search with tests = %+v", res)
	}
	// Platform variants.
	ups, err := s.Search(ctx, "update", "function", "", 10)
	if err != nil || len(ups) != 2 {
		t.Fatalf("update variants = %+v, %v", ups, err)
	}
	var lin, win Symbol
	for _, u := range ups {
		switch u.Platform {
		case "linux":
			lin = u
		case "windows":
			win = u
		}
	}
	if lin.ID == "" || win.ID == "" {
		t.Fatalf("platform not reported: %+v", ups)
	}
	if got := callerNames(t, s, WithOpts(ctx, Opts{OS: "linux"}), lin.ID); len(got) != 1 {
		t.Fatalf("linux variant read as linux = %v", got)
	}
	if got := callerNames(t, s, WithOpts(ctx, Opts{OS: "linux"}), win.ID); len(got) != 0 {
		t.Fatalf("windows variant read as linux = %v", got)
	}
	if got := callerNames(t, s, WithOpts(ctx, Opts{OS: "windows"}), win.ID); len(got) != 1 {
		t.Fatalf("windows variant read as windows = %v", got)
	}
}

func TestCSharpNamespacesBindCallers(t *testing.T) {
	s, _ := startTfxFiles(t, map[string]string{
		"a/Log.cs":  "namespace Acme.A;\npublic class Log {\n public void Write(string s) { }\n}\n",
		"b/Log.cs":  "namespace Acme.B;\npublic class Log {\n public void Write(string s) { }\n}\n",
		"u/UseA.cs": "using Acme.A;\nnamespace App;\nclass UseA { void Go() { var l = new Log(); l.Write(\"x\"); } }\n",
		"u/UseB.cs": "using Acme.B;\nnamespace App;\nclass UseB { void Go() { var l = new Log(); l.Write(\"y\"); } }\n",
	})
	ctx := context.Background()
	writes, err := s.Search(ctx, "Write", "function", "", 10)
	if err != nil || len(writes) != 2 {
		t.Fatalf("Write definitions = %+v, %v", writes, err)
	}
	for _, w := range writes {
		want := map[string]string{"Acme.A": "UseA", "Acme.B": "UseB"}[w.Namespace]
		if want == "" {
			t.Fatalf("namespace not reported: %+v", w)
		}
		callers, err := s.Callers(ctx, w.ID, 1, 10)
		if err != nil {
			t.Fatal(err)
		}
		if len(callers) != 1 || !strings.Contains(callers[0].Symbol.Path, want) {
			t.Fatalf("callers of %s.Write = %+v, want only %s", w.Namespace, callers, want)
		}
	}
}

func TestSiteListsAmbiguousCandidates(t *testing.T) {
	s, _ := startTfxFiles(t, map[string]string{
		"a.cs": "namespace D;\npublic class A1 { public void Ping() { } }\npublic class B1 { public void Ping() { } }\npublic class Caller {\n  void Go() {\n    thing.Ping();\n    Own();\n  }\n  void Own() { }\n}\n",
	})
	ctx := context.Background()
	repos, _ := s.Repos(ctx)
	refs, err := s.Site(ctx, repos[0].ID, "a.cs", 6)
	if err != nil || len(refs) != 1 {
		t.Fatalf("Site = %+v, %v", refs, err)
	}
	r := refs[0]
	if r.Name != "Ping" || !r.Ambiguous || len(r.Targets) != 2 || r.Kind != "calls" {
		t.Errorf("ambiguous call: %+v", r)
	}
	// A call that resolves is reported with one target and not marked.
	refs, _ = s.Site(ctx, repos[0].ID, "a.cs", 7)
	if len(refs) != 1 || refs[0].Ambiguous || len(refs[0].Targets) != 1 || refs[0].Targets[0].Name != "Own" {
		t.Errorf("resolved call: %+v", refs)
	}
	// The same fact reaches graph edges, for the UI's "?" mark.
	callers, err := s.Callers(ctx, r.Targets[0].ID, 1, 10)
	if err != nil || len(callers) != 1 || !callers[0].Ambiguous {
		t.Errorf("caller of an ambiguous call should be marked: %+v, %v", callers, err)
	}
}

// Language-server enrichment is off until asked for; its settings are per repository, and
// changing them keeps the rest of the repository's setup.
func TestLSPConfigAndNotEnabledError(t *testing.T) {
	s, _ := startTfx(t)
	ctx := context.Background()
	repo := mustRepo(t, s)

	st, err := s.LSP(ctx)
	if err != nil || len(st.Repos) != 1 || len(st.Repos[0].Languages) != 0 || st.Server.Running {
		t.Fatalf("fresh server: %+v, %v", st, err)
	}
	if _, err := s.Enrich(ctx, repo, "a.odin", true); err == nil || !strings.Contains(err.Error(), "no language server is enabled") {
		t.Errorf("enrich while off: %v", err)
	}

	// A custom command is kept; the repository is not rebuilt from scratch.
	if err := s.SetLSP(ctx, repo, map[string][]string{"odin": {"my-ols", "--flag"}, "rust": {}}); err != nil {
		t.Fatal(err)
	}
	st, _ = s.LSP(ctx)
	r := st.Repos[0]
	if len(r.Languages) != 2 || len(r.Config["odin"]) != 2 || r.Config["odin"][0] != "my-ols" {
		t.Errorf("after on: %+v", r)
	}
	if rs, _ := s.Repos(ctx); len(rs) != 1 || rs[0].ID != repo {
		t.Errorf("repo changed: %+v", rs)
	}
	if err := s.SetLSP(ctx, repo, map[string][]string{"cobol": {}}); err == nil {
		t.Error("an unknown language must be refused")
	}
	if err := s.SetLSP(ctx, repo, nil); err != nil {
		t.Fatal(err)
	}
	if st, _ = s.LSP(ctx); len(st.Repos[0].Languages) != 0 {
		t.Errorf("after off: %+v", st.Repos[0])
	}
}
