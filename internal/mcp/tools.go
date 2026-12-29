package mcp

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"time"

	"github.com/ld9999999999/treefx/internal/core"
)

type tool struct {
	name, desc string
	props      map[string]any
	required   []string
	run        func(context.Context, *Server, args) (string, error)
}

var toolOrder = []string{"search", "definition", "callers", "callees", "usages", "allocations", "implementations", "graph", "outline", "line", "enrich", "status", "track"}
var tools = map[string]tool{}

func toolList() []map[string]any {
	var out []map[string]any
	for _, n := range toolOrder {
		t := tools[n]
		schema := map[string]any{"type": "object", "properties": t.props}
		if len(t.required) > 0 {
			schema["required"] = t.required
		}
		out = append(out, map[string]any{"name": t.name, "description": t.desc, "inputSchema": schema})
	}
	return out
}

func prop(typ, desc string) map[string]any { return map[string]any{"type": typ, "description": desc} }

// Properties every query tool takes.
func withCommon(p map[string]any) map[string]any {
	p["tests"] = prop("boolean", "Include test code (test files and test functions). Default false: tests call into everything and hide the real callers.")
	p["os"] = prop("string", "Read generic Odin/C code as this platform, e.g. windows, linux/arm64. Default: this machine.")
	p["workspace"] = prop("string", "Workspace directory to resolve relative paths against and shorten printed paths. Optional when MCP roots or process cwd match the project.")
	return p
}

const targetDesc = "What to look at: a symbol name (Name, Type.Method), a symbol id (repo#123 from an earlier result), or FILE:LINE[:COL] (absolute, or relative to the workspace/working directory; the column picks the identifier on that line)."

func init() {
	add := func(t tool) { tools[t.name] = t }

	add(tool{
		name: "search",
		desc: "Find definitions by name (functions, methods, types, constants, macros). Use it to locate a symbol, or to discover the exact name before asking for callers.",
		props: withCommon(map[string]any{
			"query": prop("string", "Name or part of a name."),
			"kind":  prop("string", "Restrict to a kind: function, method, type, class, struct, interface, enum, macro, constant."),
			"repo":  prop("string", "Restrict to one tracked repository id (see status)."),
			"limit": prop("integer", "Maximum results (default 30)."),
		}),
		required: []string{"query"},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			res, err := s.Svc.Search(ctx, a.str("query"), a.str("kind"), a.str("repo"), a.num("limit", 30, 200))
			if err != nil {
				return "", err
			}
			if len(res) == 0 {
				return "no definitions match " + quote(a.str("query")), nil
			}
			roots := s.rootMap(ctx)
			cwd := s.cwdFrom(ctx)
			var b strings.Builder
			fmt.Fprintf(&b, "%d definitions:\n", len(res))
			for _, r := range res {
				fmt.Fprintf(&b, "%s\n", s.symLine(cwd, roots, r, true))
			}
			return b.String(), nil
		},
	})

	add(tool{
		name: "definition",
		desc: "Where a symbol is defined, with its signature and id. Also lists other definitions that share the name, so you can pick the right one by id.",
		props: withCommon(map[string]any{
			"target": prop("string", targetDesc),
			"repo":   prop("string", "Restrict a name lookup to one repository id."),
		}),
		required: []string{"target"},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			sym, others, err := s.resolve(ctx, a, a.str("target"), a.str("repo"))
			if err != nil {
				return "", s.targetErr(a, err)
			}
			roots := s.rootMap(ctx)
			cwd := s.cwdFrom(ctx)
			var b strings.Builder
			b.WriteString(s.symLine(cwd, roots, *sym, true) + "\n")
			if sym.Signature != "" {
				b.WriteString("  " + sym.Signature + "\n")
			}
			fmt.Fprintf(&b, "  lines %d-%d\n", sym.Line, sym.EndLine)
			writeOthers(&b, s, cwd, roots, others)
			return b.String(), nil
		},
	})

	relation := func(name, desc string, callers bool) tool {
		return tool{
			name: name,
			desc: desc,
			props: withCommon(map[string]any{
				"target": prop("string", targetDesc),
				"depth":  prop("integer", "How many call levels to follow (default 1, at most 5)."),
				"limit":  prop("integer", "Maximum results (default 100)."),
				"repo":   prop("string", "Restrict a name lookup to one repository id."),
			}),
			required: []string{"target"},
			run: func(ctx context.Context, s *Server, a args) (string, error) {
				sym, others, err := s.resolve(ctx, a, a.str("target"), a.str("repo"))
				if err != nil {
					return "", s.targetErr(a, err)
				}
				limit := a.num("limit", 100, 500)
				var refs []core.Ref
				if callers {
					refs, err = s.Svc.Callers(ctx, sym.ID, a.num("depth", 1, 5), limit)
				} else {
					refs, err = s.Svc.Callees(ctx, sym.ID, a.num("depth", 1, 5), limit)
				}
				if err != nil {
					return "", err
				}
				what := "callees (what it calls)"
				if callers {
					what = "callers"
				}
				return s.refList(ctx, sym, others, what, refs, limit), nil
			},
		}
	}
	add(relation("callers", "Who calls a function or method. Each line is the call site and the function it is in. Use depth > 1 for transitive callers.", true))
	add(relation("callees", "What a function or method calls (its direct callees, or transitive with depth > 1). Each line is the called definition and the call site.", false))

	add(tool{
		name: "usages",
		desc: "Every place a symbol is used: calls, instantiations and type references, with the source line. Use it for types, constants and enum members as well as functions.",
		props: withCommon(map[string]any{
			"target": prop("string", targetDesc),
			"kind":   prop("string", "Only calls, instantiates, references or passes. Default: all."),
			"limit":  prop("integer", "Maximum results (default 100)."),
			"repo":   prop("string", "Restrict a name lookup to one repository id."),
		}),
		required: []string{"target"},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			sym, others, err := s.resolve(ctx, a, a.str("target"), a.str("repo"))
			if err != nil {
				return "", s.targetErr(a, err)
			}
			limit := a.num("limit", 100, 500)
			refs, _, err := s.Svc.Usages(ctx, sym.ID, a.str("kind"), limit)
			if err != nil {
				return "", err
			}
			return s.refList(ctx, sym, others, "usages", refs, limit), nil
		},
	})

	add(tool{
		name: "allocations",
		desc: "Where a type is instantiated (new, struct literals, make/new in Odin, compound literals in C).",
		props: withCommon(map[string]any{
			"target": prop("string", targetDesc),
			"limit":  prop("integer", "Maximum results (default 100)."),
			"repo":   prop("string", "Restrict a name lookup to one repository id."),
		}),
		required: []string{"target"},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			sym, others, err := s.resolve(ctx, a, a.str("target"), a.str("repo"))
			if err != nil {
				return "", s.targetErr(a, err)
			}
			limit := a.num("limit", 100, 500)
			refs, _, err := s.Svc.Allocations(ctx, sym.ID, limit)
			if err != nil {
				return "", err
			}
			return s.refList(ctx, sym, others, "allocations (where it is created)", refs, limit), nil
		},
	})

	add(tool{
		name: "implementations",
		desc: "Types that implement an interface or trait, or extend a base class (C# base lists, Rust impl blocks).",
		props: withCommon(map[string]any{
			"target": prop("string", targetDesc),
			"repo":   prop("string", "Restrict a name lookup to one repository id."),
		}),
		required: []string{"target"},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			sym, others, err := s.resolve(ctx, a, a.str("target"), a.str("repo"))
			if err != nil {
				return "", s.targetErr(a, err)
			}
			impls, err := s.Svc.Implementations(ctx, sym.ID)
			if err != nil {
				return "", err
			}
			roots := s.rootMap(ctx)
			cwd := s.cwdFrom(ctx)
			var b strings.Builder
			fmt.Fprintf(&b, "implementations of %s (%d):\n", s.label(*sym), len(impls))
			for _, i := range impls {
				b.WriteString(s.symLine(cwd, roots, i, false) + "\n")
			}
			writeOthers(&b, s, cwd, roots, others)
			return b.String(), nil
		},
	})

	add(tool{
		name: "graph",
		desc: "A call graph around one symbol as an indented tree: callers above, callees below. Good for a first overview of how a function fits in.",
		props: withCommon(map[string]any{
			"target": prop("string", targetDesc),
			"up":     prop("integer", "Caller levels (default 2, at most 5)."),
			"down":   prop("integer", "Callee levels (default 2, at most 5)."),
			"limit":  prop("integer", "Maximum nodes (default 60)."),
			"repo":   prop("string", "Restrict a name lookup to one repository id."),
		}),
		required: []string{"target"},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			sym, others, err := s.resolve(ctx, a, a.str("target"), a.str("repo"))
			if err != nil {
				return "", s.targetErr(a, err)
			}
			g, err := s.Svc.Graph(ctx, sym.ID, a.num("up", 2, 5), a.num("down", 2, 5), a.num("limit", 60, 300))
			if err != nil {
				return "", err
			}
			roots := s.rootMap(ctx)
			cwd := s.cwdFrom(ctx)
			repoOf := map[string]string{}
			for i := range g.Nodes {
				repoOf[g.Nodes[i].ID] = g.Nodes[i].Repo
				g.Nodes[i].Path = s.disp(cwd, roots, g.Nodes[i].Repo, g.Nodes[i].Path)
			}
			for i := range g.Edges {
				g.Edges[i].Path = s.disp(cwd, roots, repoOf[g.Edges[i].From], g.Edges[i].Path)
			}
			var b strings.Builder
			b.WriteString(core.Text(g))
			if g.Truncated {
				b.WriteString("(truncated: raise limit or lower up/down)\n")
			}
			writeOthers(&b, s, cwd, roots, others)
			return b.String(), nil
		},
	})

	add(tool{
		name: "outline",
		desc: "The symbols defined in one file with their line ranges: a table of contents to read before opening a large file. A file that is not indexed yet is indexed first.",
		props: map[string]any{
			"file":      prop("string", "File path, absolute or relative to the workspace/working directory."),
			"workspace": prop("string", "Workspace directory to resolve a relative file path against. Optional when MCP roots or process cwd match the project."),
		},
		required: []string{"file"},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			abs := s.absPath(ctx, a, a.str("file"))
			repo, rel, err := s.Svc.Locate(ctx, abs)
			if err != nil {
				return "", s.targetErr(a, err)
			}
			f, err := s.Svc.File(ctx, repo, rel)
			if err != nil {
				return "", err
			}
			if !f.Indexed {
				_ = s.Svc.Open(ctx, repo, rel)
				for end := time.Now().Add(8 * time.Second); !f.Indexed && time.Now().Before(end) && ctx.Err() == nil; {
					time.Sleep(150 * time.Millisecond)
					if g, err := s.Svc.File(ctx, repo, rel); err == nil {
						f = g
					}
				}
			}
			syms := f.Symbols
			sort.SliceStable(syms, func(i, j int) bool { return syms[i].Line < syms[j].Line })
			var b strings.Builder
			fmt.Fprintf(&b, "%s (%s): %d symbols\n", s.disp(s.cwdFrom(ctx), s.rootMap(ctx), repo, rel), f.Language, len(syms))
			if !f.Indexed {
				b.WriteString("(this file is not indexed yet: the list may be empty)\n")
			}
			for _, y := range syms {
				fmt.Fprintf(&b, "%d-%d %s %s\n", y.Line, y.EndLine, y.Kind, s.label(y))
			}
			return b.String(), nil
		},
	})

	add(tool{
		name: "line",
		desc: "What each call, instantiation and type reference on one source line resolves to. When a reference is ambiguous (marked ?) every candidate definition is listed, so you can pick the right one by id.",
		props: withCommon(map[string]any{
			"file": prop("string", "File path, absolute or relative to the workspace/working directory."),
			"line": prop("integer", "1-based line number."),
		}),
		required: []string{"file", "line"},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			abs := s.absPath(ctx, a, a.str("file"))
			repo, rel, err := s.Svc.Locate(ctx, abs)
			if err != nil {
				return "", s.targetErr(a, err)
			}
			line := a.num("line", 1, 0)
			// Make sure the file is indexed, as FILE:LINE targets do.
			if _, _, err := s.Svc.SymbolAt(ctx, repo, rel, line, ""); err != nil && !strings.Contains(err.Error(), "no symbol at") {
				return "", err
			}
			refs, err := s.Svc.Site(ctx, repo, rel, line)
			if err != nil {
				return "", err
			}
			roots := s.rootMap(ctx)
			cwd := s.cwdFrom(ctx)
			var b strings.Builder
			fmt.Fprintf(&b, "%s:%d: %d references\n", s.disp(cwd, roots, repo, rel), line, len(refs))
			for _, r := range refs {
				fmt.Fprintf(&b, "col %d %s [%s]", r.Col+1, r.Name, r.Kind)
				if r.LSP {
					b.WriteString(" (decided by the language server)")
				}
				if r.Ambiguous {
					fmt.Fprintf(&b, " ? matches %d definitions:", len(r.Targets))
				}
				b.WriteString("\n")
				for _, t := range r.Targets {
					b.WriteString("  " + s.symLine(cwd, roots, t, true) + "\n")
				}
			}
			return b.String(), nil
		},
	})

	add(tool{
		name: "enrich",
		desc: "Settle a file's unsettled references with the language server: calls marked ? and calls the index could not bind. Afterwards callers, callees and usages involving that file are exact where the server could tell. Slow the first time (the server loads the project, seconds to a minute), so use it for the file you are about to change or rely on. Works only when language-server enrichment is on for the file's language (a person runs `treefx lsp on <language>`).",
		props: withCommon(map[string]any{
			"file": prop("string", "File path, absolute or relative to the workspace/working directory."),
		}),
		required: []string{"file"},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			abs := s.absPath(ctx, a, a.str("file"))
			repo, rel, err := s.Svc.Locate(ctx, abs)
			if err != nil {
				return "", s.targetErr(a, err)
			}
			if err := s.Svc.Open(ctx, repo, rel); err != nil { // index it first if need be
				return "", err
			}
			ctx, cancel := context.WithTimeout(ctx, 110*time.Second)
			defer cancel()
			var st core.EnrichStats
			for i := 0; ; i++ {
				st, err = s.Svc.Enrich(ctx, repo, rel, false)
				if err == nil || i >= 20 || !strings.Contains(err.Error(), "not indexed") {
					break
				}
				time.Sleep(500 * time.Millisecond)
			}
			if err != nil {
				if ctx.Err() != nil {
					return "", errors.New("the language server is still working (it may be loading the project); ask again in a minute")
				}
				return "", err
			}
			var b strings.Builder
			fmt.Fprintf(&b, "%s: asked the language server about %d references: %d resolved to a definition in the repository, %d to code outside it, %d without an answer (%d ms).",
				s.disp(s.cwdFrom(ctx), s.rootMap(ctx), repo, rel), st.Asked, st.Resolved, st.External, st.Unknown, st.MS)
			if st.Asked == 0 {
				b.WriteString(" Nothing in this file was unsettled.")
			}
			if st.Skipped > 0 {
				fmt.Fprintf(&b, " %d more were left out (per-file limit).", st.Skipped)
			}
			if st.Error != "" {
				b.WriteString(" Stopped early: " + st.Error + ".")
			}
			if st.Resolved+st.External > 0 {
				b.WriteString(" Ask callers/usages again to see the improved results.")
			}
			return b.String(), nil
		},
	})

	add(tool{
		name: "status",
		desc: "Which repositories are tracked, how many files are indexed and how many are still pending, and whether a directory is inside a tracked repository.",
		props: map[string]any{
			"path":      prop("string", "Directory to check (absolute, or relative to the workspace/working directory). Default: the active workspace or process working directory."),
			"workspace": prop("string", "Alias for path."),
		},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			repos, err := s.Svc.Repos(ctx)
			if err != nil {
				return "", err
			}
			var b strings.Builder
			if len(repos) == 0 {
				b.WriteString("no repositories are tracked; use the track tool\n")
			}
			for _, r := range repos {
				fmt.Fprintf(&b, "%s  %s  files %d  symbols %d  state %s", r.ID, r.Root, r.Files, r.Nodes, r.State)
				if r.Pending > 0 {
					fmt.Fprintf(&b, "  PENDING %d (results incomplete)", r.Pending)
				}
				b.WriteString("\n")
			}
			checkDir := s.cwdFrom(ctx)
			if p := a.str("path"); p != "" {
				checkDir = s.absPath(ctx, a, p)
			}
			// Locate matches path prefixes, so ask about a file inside the directory.
			if id, _, err := s.Svc.Locate(ctx, filepath.Join(checkDir, ".")+"/."); err == nil {
				fmt.Fprintf(&b, "working directory %s is in repository %s\n", checkDir, id)
			} else {
				fmt.Fprintf(&b, "working directory %s is not inside a tracked repository (pass path or use the track tool)\n", checkDir)
			}
			return b.String(), nil
		},
	})

	add(tool{
		name: "track",
		desc: "Start indexing a repository (a git working tree). The choice persists across sessions. Use it only when status says a directory is not tracked. Indexing continues in the background; queries work on what is indexed so far.",
		props: map[string]any{
			"path": prop("string", "Directory, absolute or relative to the workspace/working directory. Default: the active workspace or process working directory."),
		},
		run: func(ctx context.Context, s *Server, a args) (string, error) {
			p := a.str("path")
			if p == "" {
				p = s.cwdFrom(ctx)
			} else {
				p = s.absPath(ctx, a, p)
			}
			id, err := s.Svc.Track(ctx, p, nil, false, nil)
			if err != nil {
				return "", err
			}
			return fmt.Sprintf("tracking %s as repository %q. Indexing runs in the background (see status); files you query are indexed first.", p, id), nil
		},
	})
}

// ---- formatting ----------------------------------------------------------------

var posTargetRe = regexp.MustCompile(`^(.+?):(\d+)(?::(\d+))?$`)

func (s *Server) absPath(ctx context.Context, a args, p string) string {
	if filepath.IsAbs(p) {
		return filepath.Clean(p)
	}
	cwd := s.cwdFrom(ctx)
	cand := filepath.Clean(filepath.Join(cwd, p))
	if a.str("workspace") != "" {
		return cand
	}
	if _, err := os.Stat(cand); err == nil {
		return cand
	}
	for _, root := range s.allRoots() {
		alt := filepath.Clean(filepath.Join(root, p))
		if _, err := os.Stat(alt); err == nil {
			return alt
		}
	}
	return cand
}

func (s *Server) resolve(ctx context.Context, a args, target, repo string) (*core.Symbol, []core.Symbol, error) {
	cwd := s.cwdFrom(ctx)
	if a.str("workspace") == "" {
		if m := posTargetRe.FindStringSubmatch(target); m != nil && !filepath.IsAbs(m[1]) {
			if _, err := os.Stat(filepath.Join(cwd, m[1])); err != nil {
				for _, root := range s.allRoots() {
					if _, err := os.Stat(filepath.Join(root, m[1])); err == nil {
						cwd = root
						break
					}
				}
			}
		}
	}
	return s.Svc.Resolve(ctx, target, cwd, repo)
}

func quote(s string) string { return `"` + s + `"` }

func (s *Server) label(r core.Symbol) string {
	if r.Container != "" && !strings.Contains(r.Name, r.Container) {
		return r.Container + "." + r.Name
	}
	return r.Name
}

// rootMap gives repository id -> root directory, cached for a few seconds.
func (s *Server) rootMap(ctx context.Context) map[string]string {
	s.rootsMu.Lock()
	defer s.rootsMu.Unlock()
	if s.roots != nil && time.Since(s.rootsAt) < 5*time.Second {
		return s.roots
	}
	m := map[string]string{}
	if repos, err := s.Svc.Repos(ctx); err == nil {
		for _, r := range repos {
			m[r.ID] = r.Root
		}
	}
	s.roots, s.rootsAt = m, time.Now()
	return m
}

// disp is the path to show for a repo-relative file: relative to cwd
// when inside it, absolute otherwise.
func (s *Server) disp(cwd string, roots map[string]string, repo, rel string) string {
	root := roots[repo]
	if root == "" {
		return rel
	}
	abs := filepath.Join(root, rel)
	if cwd != "" {
		if r, err := filepath.Rel(cwd, abs); err == nil && !strings.HasPrefix(r, "..") {
			return r
		}
	}
	return abs
}

func (s *Server) symLine(cwd string, roots map[string]string, r core.Symbol, withID bool) string {
	var b strings.Builder
	fmt.Fprintf(&b, "%s:%d: %s %s", s.disp(cwd, roots, r.Repo, r.Path), r.Line, r.Kind, s.label(r))
	if r.Namespace != "" {
		b.WriteString("  [" + r.Namespace + "]")
	}
	if r.Platform != "" {
		b.WriteString("  {" + r.Platform + "}")
	}
	if r.Test {
		b.WriteString("  (test)")
	}
	if r.Ambiguous {
		b.WriteString(" ?")
	}
	if withID {
		b.WriteString("  id=" + r.ID)
	}
	return b.String()
}

func writeOthers(b *strings.Builder, s *Server, cwd string, roots map[string]string, others []core.Symbol) {
	if len(others) == 0 {
		return
	}
	fmt.Fprintf(b, "%d other definitions with this name (pass their id as target to use one):\n", len(others))
	for i, o := range others {
		if i == 8 {
			fmt.Fprintf(b, "  ... and %d more\n", len(others)-i)
			break
		}
		b.WriteString("  " + s.symLine(cwd, roots, o, true) + "\n")
	}
}

// refList renders callers, callees and usages.
func (s *Server) refList(ctx context.Context, sym *core.Symbol, others []core.Symbol, what string, refs []core.Ref, limit int) string {
	roots := s.rootMap(ctx)
	cwd := s.cwdFrom(ctx)
	sort.SliceStable(refs, func(i, j int) bool {
		if refs[i].Level != refs[j].Level {
			return refs[i].Level < refs[j].Level
		}
		if refs[i].Path != refs[j].Path {
			return refs[i].Path < refs[j].Path
		}
		return refs[i].Line < refs[j].Line
	})
	var b strings.Builder
	fmt.Fprintf(&b, "%s of %s (%s:%d), %d results", what, s.label(*sym), s.disp(cwd, roots, sym.Repo, sym.Path), sym.Line, len(refs))
	if len(refs) >= limit {
		fmt.Fprintf(&b, " (limit %d reached: raise limit or narrow the query)", limit)
	}
	b.WriteString("\n")
	type siteKey struct {
		path, kind, sym string
		line, level     int
	}
	seen := map[siteKey]bool{}
	for _, r := range refs {
		// Two uses on one line are one line to read.
		k := siteKey{r.Path, r.Kind, r.Symbol.ID, r.Line, r.Level}
		if seen[k] {
			continue
		}
		seen[k] = true
		site := s.disp(cwd, roots, r.Symbol.Repo, r.Path)
		indent := ""
		if r.Level > 1 {
			indent = strings.Repeat("  ", r.Level-1)
		}
		fmt.Fprintf(&b, "%s%s:%d: %s %s [%s]", indent, site, r.Line, r.Symbol.Kind, s.label(r.Symbol), r.Kind)
		if r.Ambiguous {
			b.WriteString(" ?")
		}
		if r.Symbol.Test {
			b.WriteString(" (test)")
		}
		if c := strings.TrimSpace(r.Context); c != "" {
			if len(c) > 160 {
				c = c[:160] + "…"
			}
			b.WriteString("\n" + indent + "    " + c)
		}
		b.WriteString("\n")
	}
	writeOthers(&b, s, cwd, roots, others)
	return b.String()
}

// targetErr adds what an agent can do about a target that did not resolve.
func (s *Server) targetErr(a args, err error) error {
	msg := err.Error()
	switch {
	case strings.Contains(msg, "no symbol matches"):
		return fmt.Errorf("%s. Try search with a shorter or different name, or a FILE:LINE target.", msg)
	case strings.Contains(msg, "not inside a tracked repository"):
		return fmt.Errorf("%s. Use the track tool to index it first.", msg)
	}
	return err
}
