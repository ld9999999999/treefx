package core

import (
	"context"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"
	"unicode/utf16"

	"github.com/ld9999999999/treefx/internal/tfx"
)

// Service answers code-navigation questions against a tfx index server.
type Service struct {
	T       *tfx.Client
	Default Opts // used when the context carries none
}

// New builds a Service.
func New(c *tfx.Client) *Service { return &Service{T: c} }

// Opts are per-query settings.
type Opts struct {
	// Tests includes test code (test files, test functions) in results. Off by
	// default: tests call into everything and would drown real callers.
	Tests bool
	// OS is the platform generic code is read as ("linux", "windows/arm64");
	// empty means the machine tfx runs on.
	OS string
}

type optsKey struct{}

// WithOpts returns a context whose queries use o instead of the service default.
func WithOpts(ctx context.Context, o Opts) context.Context {
	return context.WithValue(ctx, optsKey{}, o)
}

// q builds query parameters, adding the query options.
func (s *Service) q(ctx context.Context, kv ...string) url.Values {
	v := url.Values{}
	for i := 0; i+1 < len(kv); i += 2 {
		if kv[i+1] != "" {
			v.Set(kv[i], kv[i+1])
		}
	}
	o := s.Default
	if c, ok := ctx.Value(optsKey{}).(Opts); ok {
		o = c
	}
	if o.Tests {
		v.Set("tests", "1")
	}
	if o.OS != "" {
		v.Set("os", o.OS)
	}
	return v
}

func itoa(n int) string { return strconv.Itoa(n) }

// ---- repositories and files ---------------------------------------------

// Repos lists tracked repositories with their indexing progress.
func (s *Service) Repos(ctx context.Context) ([]Repo, error) {
	var out []Repo
	if err := s.T.Get(ctx, "/v1/repos", nil, &out); err != nil {
		return nil, err
	}
	return out, nil
}

// Files lists every file of a repository, indexed or not.
func (s *Service) Files(ctx context.Context, repo string) ([]FileEntry, error) {
	var out []FileEntry
	if err := s.T.Get(ctx, "/v1/files", s.q(ctx, "repo", repo), &out); err != nil {
		return nil, err
	}
	return out, nil
}

// Open asks the indexer to index a file, and what surrounds it, next.
func (s *Service) Open(ctx context.Context, repo, path string) error {
	return s.T.Post(ctx, "/v1/open", map[string]string{"repo": repo, "path": path}, nil)
}

// Track starts tracking a repository.
func (s *Service) Track(ctx context.Context, root string, submodules []string, all bool, excludes []string) (string, error) {
	var r struct {
		ID string `json:"id"`
	}
	err := s.T.Post(ctx, "/v1/track", map[string]any{"root": root, "submodules": submodules, "all_submodules": all, "excludes": excludes}, &r)
	return r.ID, err
}

// TrackSDK tracks the SDK sources of a language ("odin", "rust"): they are indexed like a
// repository, but only jumping to a definition looks into them.
func (s *Service) TrackSDK(ctx context.Context, lang, root string, excludes []string) (string, error) {
	var r struct {
		ID string `json:"id"`
	}
	err := s.T.Post(ctx, "/v1/track", map[string]any{"root": root, "id": "sdk-" + lang, "sdk": lang, "excludes": excludes}, &r)
	return r.ID, err
}

// Untrack stops tracking a repository (by id or root path).
func (s *Service) Untrack(ctx context.Context, idOrRoot string) error {
	return s.T.Post(ctx, "/v1/untrack", map[string]string{"id": idOrRoot}, nil)
}

// ---- symbols --------------------------------------------------------------

// File returns a source file with its symbols and per-line call targets.
func (s *Service) File(ctx context.Context, repo, path string) (*File, error) {
	var f File
	if err := s.T.Get(ctx, "/v1/file", s.q(ctx, "repo", repo, "path", path), &f); err != nil {
		return nil, err
	}
	if f.Symbols == nil {
		f.Symbols = []Symbol{}
	}
	if f.Calls == nil {
		f.Calls = map[int][]Symbol{}
	}
	return &f, nil
}

// Line describes what sits on a line of a file.
func (s *Service) Line(ctx context.Context, repo, path string, line int) (*LineInfo, error) {
	var li LineInfo
	if err := s.T.Get(ctx, "/v1/line", s.q(ctx, "repo", repo, "path", path, "line", itoa(line)), &li); err != nil {
		return nil, err
	}
	return &li, nil
}

// SiteRef is one reference on a line with every definition it matched. When
// Ambiguous is set the first target is not necessarily the right one.
type SiteRef struct {
	Name      string `json:"name"`
	Col       int    `json:"col"`
	Kind      string `json:"kind"`
	Ambiguous bool   `json:"ambiguous"`
	// LSP is set when a language server decided what this reference points to.
	LSP     bool     `json:"lsp"`
	Targets []Symbol `json:"targets"`
}

// EnrichStats is what asking a language server about one file came to.
type EnrichStats struct {
	Asked    int    `json:"asked"`
	Resolved int    `json:"resolved"`
	External int    `json:"external"`
	Unknown  int    `json:"unknown"`
	Skipped  int    `json:"skipped"`
	MS       int    `json:"ms"`
	Error    string `json:"error,omitempty"`
}

// Enrich asks the language server about the references of a file the heuristics could not
// settle, and waits for the answer. It can take a while the first time: the server loads the
// project.
func (s *Service) Enrich(ctx context.Context, repo, path string, force bool) (EnrichStats, error) {
	var out EnrichStats
	err := s.T.PostLong(ctx, "/v1/enrich", map[string]any{"repo": repo, "path": path, "wait": true, "force": force}, &out)
	return out, err
}

// Hover returns the documentation the language server has for the name at a position
// (line from 1, col from 0 in UTF-16 units). Empty text: it knows nothing about it.
func (s *Service) Hover(ctx context.Context, repo, path string, line, col int) (string, error) {
	var out struct {
		Text string `json:"text"`
	}
	err := s.T.PostLong(ctx, "/v1/hover", map[string]any{"repo": repo, "path": path, "line": line, "col": col}, &out)
	return out.Text, err
}

// DocsAt is Hover for FILE:LINE:COL (COL in bytes, from 1, as editors give it).
func (s *Service) DocsAt(ctx context.Context, arg, cwd string) (string, error) {
	m := posRe.FindStringSubmatch(arg)
	if m == nil || m[3] == "" {
		return "", fmt.Errorf("want FILE:LINE:COL, got %q", arg)
	}
	line, _ := strconv.Atoi(m[2])
	col, _ := strconv.Atoi(m[3])
	abs := m[1]
	if !filepath.IsAbs(abs) {
		abs = filepath.Join(cwd, abs)
	}
	abs = filepath.Clean(abs)
	repo, rel, err := s.Locate(ctx, abs)
	if err != nil {
		return "", err
	}
	// The word's start, counted in UTF-16 units as the language server wants.
	u16 := 0
	if b, err := os.ReadFile(abs); err == nil {
		ls := strings.Split(string(b), "\n")
		if line >= 1 && line <= len(ls) {
			l := ls[line-1]
			i := min(max(col-1, 0), len(l))
			for i > 0 && (l[i-1] == '_' || l[i-1] >= '0' && l[i-1] <= '9' || l[i-1] >= 'a' && l[i-1] <= 'z' || l[i-1] >= 'A' && l[i-1] <= 'Z' || l[i-1] >= 0x80) {
				i--
			}
			u16 = len(utf16.Encode([]rune(l[:i])))
			// Point at the first character of the word.
		}
	}
	return s.Hover(ctx, repo, rel, line, u16)
}

// LSPRepo says which languages are enriched in a repository.
type LSPRepo struct {
	Repo      string   `json:"repo"`
	Languages []string `json:"languages"`
	// Config is what the repository itself enables (language -> command; empty: the default).
	// Languages enabled for the whole server are in Languages only.
	Config map[string][]string `json:"config"`
}

// LSPStatus is the language-server side of the tfx server.
type LSPStatus struct {
	Server struct {
		Running bool     `json:"running"`
		Repo    string   `json:"repo"`
		Lang    string   `json:"lang"`
		Command []string `json:"command"`
		RSSMB   int      `json:"rss_mb"`
		IdleS   int      `json:"idle_s"`
	} `json:"server"`
	Repos    []LSPRepo `json:"repos"`
	MemCapMB int       `json:"mem_cap_mb"`
}

// LSP reports the language-server state.
func (s *Service) LSP(ctx context.Context) (LSPStatus, error) {
	var out LSPStatus
	err := s.T.Get(ctx, "/v1/lsp", nil, &out)
	return out, err
}

// SetLSP turns enrichment on for the given languages of a repository (and off for the rest).
// A language maps to the command to run, or to nothing for the default one.
func (s *Service) SetLSP(ctx context.Context, repo string, languages map[string][]string) error {
	if languages == nil {
		languages = map[string][]string{}
	}
	return s.T.Post(ctx, "/v1/lsp", map[string]any{"repo": repo, "languages": languages}, nil)
}

// Site lists the references on a line and what each could be.
func (s *Service) Site(ctx context.Context, repo, path string, line int) ([]SiteRef, error) {
	var out []SiteRef
	if err := s.T.Get(ctx, "/v1/site", s.q(ctx, "repo", repo, "path", path, "line", itoa(line)), &out); err != nil {
		return nil, err
	}
	return out, nil
}

// Symbol loads one symbol by ID.
func (s *Service) Symbol(ctx context.Context, id string) (*Symbol, error) {
	var sym Symbol
	if err := s.T.Get(ctx, "/v1/symbol", s.q(ctx, "id", id), &sym); err != nil {
		return nil, err
	}
	return &sym, nil
}

// Search finds definitions by name. kind and repo are optional filters.
func (s *Service) Search(ctx context.Context, query, kind, repo string, limit int) ([]Symbol, error) {
	if limit <= 0 {
		limit = 30
	}
	var out []Symbol
	if err := s.T.Get(ctx, "/v1/search", s.q(ctx, "q", query, "kind", kind, "repo", repo, "limit", itoa(limit)), &out); err != nil {
		return nil, err
	}
	return out, nil
}

// ---- graphs ---------------------------------------------------------------

// Graph returns a focus symbol with callers (up levels) and callees (down).
func (s *Service) Graph(ctx context.Context, id string, up, down, limit int) (*Graph, error) {
	if limit <= 0 {
		limit = 60
	}
	var g Graph
	if err := s.T.Get(ctx, "/v1/graph", s.q(ctx, "id", id, "up", itoa(up), "down", itoa(down), "limit", itoa(limit)), &g); err != nil {
		return nil, err
	}
	if g.Levels == nil {
		g.Levels = map[string]int{}
	}
	return &g, nil
}

// Callers returns the direct (and optionally transitive) callers as a flat list.
func (s *Service) Callers(ctx context.Context, id string, depth, limit int) ([]Ref, error) {
	g, err := s.Graph(ctx, id, depth, 0, limit)
	if err != nil {
		return nil, err
	}
	return graphRefs(g, true), nil
}

// Callees returns what the symbol calls.
func (s *Service) Callees(ctx context.Context, id string, depth, limit int) ([]Ref, error) {
	g, err := s.Graph(ctx, id, 0, depth, limit)
	if err != nil {
		return nil, err
	}
	return graphRefs(g, false), nil
}

func graphRefs(g *Graph, callers bool) []Ref {
	byID := map[string]Symbol{}
	for _, n := range g.Nodes {
		byID[n.ID] = n
	}
	var out []Ref
	for _, n := range g.Nodes {
		l := g.Levels[n.ID]
		if n.ID == g.Focus || (callers && l >= 0) || (!callers && l <= 0) {
			continue
		}
		// The site is the call edge that touches this node on the focus side.
		lvl := l
		if lvl < 0 {
			lvl = -lvl
		}
		r := Ref{Symbol: n, Kind: "calls", Path: n.Path, Line: n.Line, Level: lvl}
		for _, e := range g.Edges {
			if callers && e.From == n.ID {
				r.Path, r.Line, r.Kind, r.Context, r.Ambiguous = e.Path, e.Line, e.Kind, e.Context, e.Ambiguous
				break
			}
			if !callers && e.To == n.ID {
				if p, ok := byID[e.From]; ok && p.ID == g.Focus {
					r.Path, r.Line, r.Kind, r.Ambiguous = e.Path, e.Line, e.Kind, e.Ambiguous
					break
				}
			}
		}
		out = append(out, r)
	}
	return out
}

// Usages lists every reference to a symbol. kind filters edge kinds
// ("instantiates" gives allocations); empty keeps all.
func (s *Service) Usages(ctx context.Context, id, kind string, limit int) ([]Ref, *Graph, error) {
	if limit <= 0 {
		limit = 200
	}
	var r struct {
		Refs  []Ref  `json:"refs"`
		Graph *Graph `json:"graph"`
	}
	if err := s.T.Get(ctx, "/v1/usages", s.q(ctx, "id", id, "kind", kind, "limit", itoa(limit)), &r); err != nil {
		return nil, nil, err
	}
	if r.Graph != nil && r.Graph.Levels == nil {
		r.Graph.Levels = map[string]int{}
	}
	return r.Refs, r.Graph, nil
}

// Allocations lists where a type is instantiated.
func (s *Service) Allocations(ctx context.Context, id string, limit int) ([]Ref, *Graph, error) {
	return s.Usages(ctx, id, "instantiates", limit)
}

// Implementations lists the concrete types implementing an interface.
func (s *Service) Implementations(ctx context.Context, id string) ([]Symbol, error) {
	var out []Symbol
	if err := s.T.Get(ctx, "/v1/impls", s.q(ctx, "id", id), &out); err != nil {
		return nil, err
	}
	return out, nil
}

// ---- locating ------------------------------------------------------------

// Locate maps an absolute file path to the repo and repo-relative path that
// contain it.
func (s *Service) Locate(ctx context.Context, abs string) (repo, rel string, err error) {
	var r struct {
		Repo string `json:"repo"`
		Path string `json:"path"`
	}
	if err := s.T.Get(ctx, "/v1/locate", s.q(ctx, "path", abs), &r); err != nil {
		return "", "", err
	}
	return r.Repo, r.Path, nil
}

// AbsPath returns the absolute path for a repo-relative file.
func (s *Service) AbsPath(ctx context.Context, repo, rel string) (string, error) {
	repos, err := s.Repos(ctx)
	if err != nil {
		return "", err
	}
	for _, r := range repos {
		if r.ID == repo && r.Root != "" {
			return r.Root + "/" + rel, nil
		}
	}
	return "", fmt.Errorf("unknown repo %q", repo)
}

// lineIndexed is Line for callers that need an answer now: if the file has not
// been indexed yet it is moved to the front of the queue and waited for (a few
// seconds at most), instead of reporting "no symbol" for a file that is merely
// waiting its turn.
func (s *Service) lineIndexed(ctx context.Context, repo, path string, line int) (*LineInfo, error) {
	li, err := s.Line(ctx, repo, path, line)
	if err != nil || li.Indexed {
		return li, err
	}
	if err := s.Open(ctx, repo, path); err != nil {
		return li, nil
	}
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) && ctx.Err() == nil {
		time.Sleep(100 * time.Millisecond)
		if l2, err := s.Line(ctx, repo, path, line); err == nil {
			li = l2
			if li.Indexed {
				break
			}
		}
	}
	return li, nil
}

// Jump resolves where "go to definition" should land. Like ResolveTarget, and for a position
// with a column also the SDK sources: a name the repository cannot bind (`thread.create`) is
// looked up there.
func (s *Service) Jump(ctx context.Context, arg, cwd string) (*Symbol, error) {
	if m := posRe.FindStringSubmatch(arg); m != nil && m[3] != "" {
		line, _ := strconv.Atoi(m[2])
		col, _ := strconv.Atoi(m[3])
		abs := m[1]
		if !filepath.IsAbs(abs) {
			abs = filepath.Join(cwd, abs)
		}
		abs = filepath.Clean(abs)
		if r, rel, err := s.Locate(ctx, abs); err == nil {
			if word := wordAt(abs, line, col); word != "" {
				if li, err := s.lineIndexed(ctx, r, rel, line); err == nil {
					bound := false
					for _, x := range li.Refs {
						bound = bound || x.Name == word
					}
					if !bound {
						for _, x := range li.SDKRefs {
							if x.Name == word {
								x := x
								return &x, nil
							}
						}
					}
				}
			}
		}
	}
	return s.ResolveTarget(ctx, arg, cwd)
}

// SymbolAt resolves a position to the symbol a graph query should start from.
// When the line has an identifier-named reference matching word, that wins;
// otherwise the innermost enclosing definition is used.
func (s *Service) SymbolAt(ctx context.Context, repo, path string, line int, word string) (*Symbol, *LineInfo, error) {
	li, err := s.lineIndexed(ctx, repo, path, line)
	if err != nil {
		return nil, nil, err
	}
	if word != "" {
		for _, r := range li.Refs {
			if r.Name == word {
				r := r
				return &r, li, nil
			}
		}
		for _, c := range li.Chain {
			if c.Name == word {
				c := c
				return &c, li, nil
			}
		}
	}
	if li.Enclosing != nil {
		return li.Enclosing, li, nil
	}
	if len(li.Refs) > 0 {
		return &li.Refs[0], li, nil
	}
	return nil, li, fmt.Errorf("no symbol at %s:%d", path, line)
}
