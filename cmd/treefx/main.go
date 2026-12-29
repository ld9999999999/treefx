// treefx: call-graph navigation over a tfx index.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/ld9999999999/treefx/internal/core"
	"github.com/ld9999999999/treefx/internal/daemon"
	"github.com/ld9999999999/treefx/internal/mcp"
	"github.com/ld9999999999/treefx/internal/server"
	"github.com/ld9999999999/treefx/internal/tfx"
	"github.com/ld9999999999/treefx/internal/tui"
)

// version is set at build time (-ldflags "-X main.version=...").
var version = "dev"

const usage = `treefx - call graph navigation over a tfx index

Usage: treefx <command> [flags] [args]

Servers and UI
  serve [paths...]        run the API + web UI (starts the tfx index server if needed;
                          paths are tracked first; --addr, --https, --password)
  tui                     terminal UI
  mcp [paths...]          MCP server on stdin/stdout, so an agent can query the index
                          (paths are tracked first; see README "Agents")

Queries (a <target> is a symbol ID, FILE:LINE[:COL], or a symbol name)
  search <query>          find symbols by name
  symbol <target>         show where a symbol is defined
  callers <target>        who calls it            (--depth N)
  calls <target>          what it calls           (--depth N)
  usages <target>         every reference
  allocs <target>         where a type is instantiated
  impls <target>          implementations of an interface
  graph <target>          caller/callee graph     (--format text|json|dot|mermaid)
  locate <file>           which repo a file belongs to
  repos                   tracked repositories and indexing progress
  files <repo>            files of a repository

Index management
  track <path>            start tracking a repository
                          (--submodule PATH ... or --all-submodules; --exclude PATTERN ...)
  untrack <path>          stop tracking
  daemon start|status     start the tfx index server / show its state
  lsp [on|off] [lang...]  language-server enrichment of ambiguous references: show or set
                          the languages (csharp, rust, c, odin) of this repository
  enrich <file>           ask the language server now (--force: even if asked a moment ago)
  docs FILE:LINE:COL      the language server's documentation of the name there (needs: lsp on)
  sdk [odin PATH | rust [PATH] | off LANG]
                          SDK sources to jump into (go to definition): the Odin checkout
                          (core:, base:, vendor:) or the rust-src of rustup (default ~/.rustup)

Common flags: --url URL (default $TREEFX_URL or ` + tfx.DefaultURL + `), --json,
              --tfx PATH ($TREEFX_TFX), --tests (include test code; skipped by default),
              --os NAME (read generic Odin code as another platform, e.g. windows)
`

type common struct {
	url, tfx, os string
	json, tests  bool
}

func (c *common) bind(fs *flag.FlagSet) {
	fs.StringVar(&c.url, "url", envOr("TREEFX_URL", tfx.DefaultURL), "tfx server URL")
	fs.StringVar(&c.tfx, "tfx", "", "path to the tfx binary")
	fs.BoolVar(&c.json, "json", false, "JSON output")
	fs.BoolVar(&c.tests, "tests", false, "include test code (skipped by default)")
	fs.StringVar(&c.os, "os", "", "read generic Odin code as this platform, e.g. windows or linux/arm64 (default: this machine)")
}

// svc returns a service for the tfx server, starting a local one if none runs.
func (c *common) svc() *core.Service {
	cl := tfx.New(c.url)
	if err := daemon.Ensure(context.Background(), cl, c.tfx, nil); err != nil {
		fmt.Fprintln(os.Stderr, "treefx:", err)
	}
	s := core.New(cl)
	s.Default = core.Opts{Tests: c.tests, OS: c.os}
	return s
}

func envOr(k, d string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return d
}

func main() {
	if len(os.Args) < 2 || os.Args[1] == "-h" || os.Args[1] == "--help" || os.Args[1] == "help" {
		fmt.Print(usage)
		return
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	cmd, args := os.Args[1], os.Args[2:]
	var err error
	switch cmd {
	case "serve":
		err = cmdServe(ctx, args)
	case "tui":
		err = cmdTUI(ctx, args)
	case "mcp":
		err = cmdMCP(ctx, args)
	case "search":
		err = cmdSearch(ctx, args)
	case "symbol":
		err = cmdSymbol(ctx, args)
	case "callers", "calls", "usages", "allocs", "impls":
		err = cmdRelation(ctx, cmd, args)
	case "graph":
		err = cmdGraph(ctx, args)
	case "locate":
		err = cmdLocate(ctx, args)
	case "repos":
		err = cmdRepos(ctx, args)
	case "files":
		err = cmdFiles(ctx, args)
	case "lsp":
		err = cmdLSP(ctx, args)
	case "sdk":
		err = cmdSDK(ctx, args)
	case "docs":
		err = cmdDocs(ctx, args)
	case "enrich":
		err = cmdEnrich(ctx, args)
	case "track", "untrack":
		err = cmdTrack(ctx, cmd, args)
	case "daemon":
		err = cmdDaemon(ctx, args)
	default:
		fmt.Fprintf(os.Stderr, "treefx: unknown command %q\n\n%s", cmd, usage)
		os.Exit(2)
	}
	if err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return
		}
		fmt.Fprintln(os.Stderr, "treefx:", err)
		os.Exit(1)
	}
}

func parse(fs *flag.FlagSet, args []string) error {
	// Allow flags after positional args (treefx callers Foo --depth 2).
	var pos []string
	for len(args) > 0 {
		if err := fs.Parse(args); err != nil {
			return err
		}
		args = fs.Args()
		if len(args) == 0 {
			break
		}
		pos = append(pos, args[0])
		args = args[1:]
	}
	return fs.Parse(append([]string{"--"}, pos...))
}

func printJSON(v any) error {
	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	return enc.Encode(v)
}

// ---- serve / tui ---------------------------------------------------------

func cmdServe(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("serve", flag.ContinueOnError)
	c.bind(fs)
	addr := fs.String("addr", envOr("TREEFX_ADDR", "127.0.0.1:7480"), "listen address for the treefx server")
	https := fs.Bool("https", false, "serve over HTTPS (generates and caches a self-signed certificate unless --tls-cert and --tls-key are set)")
	tlsCert := fs.String("tls-cert", "", "path to TLS certificate PEM file (implies --https)")
	tlsKey := fs.String("tls-key", "", "path to TLS private key PEM file (implies --https)")
	password := fs.String("password", envOr("TREEFX_PASSWORD", ""), "require this password to view the web UI and API (HTTP Basic Auth; $TREEFX_PASSWORD)")
	var subs, excl multi
	fs.Var(&subs, "submodule", "also index this git submodule of the paths given (repeatable)")
	all := fs.Bool("all-submodules", false, "also index every submodule")
	fs.Var(&excl, "exclude", "gitignore-style pattern to leave out (repeatable)")
	if err := parse(fs, args); err != nil {
		return err
	}
	cl := tfx.New(c.url)
	svc := core.New(cl)
	// Listen first; the index server starts in the background and the UI shows
	// its progress. Indexing itself continues after tracking returns.
	st := server.NewStatus(server.PhaseStarting, "starting the tfx index server")
	paths := fs.Args()
	go func() {
		if err := daemon.Ensure(ctx, cl, c.tfx, st.Note); err != nil {
			if ctx.Err() == nil {
				st.Set(server.PhaseError, err.Error())
				fmt.Fprintln(os.Stderr, "treefx: "+err.Error())
			}
			return
		}
		if len(paths) > 0 {
			st.Set(server.PhaseTracking, "tracking repositories")
		}
		for _, p := range paths {
			if abs, err := filepath.Abs(p); err == nil {
				p = abs
			}
			fmt.Fprintf(os.Stderr, "tracking %s\n", p)
			if _, err := svc.Track(ctx, p, subs, *all, excl); err != nil {
				if ctx.Err() == nil {
					st.Set(server.PhaseError, fmt.Sprintf("track %s: %v", p, err))
					fmt.Fprintf(os.Stderr, "treefx: track %s: %v\n", p, err)
				}
				return
			}
		}
		st.Set(server.PhaseReady, "")
	}()
	return server.RunWithOptions(ctx, svc, *addr, st, server.Options{
		HTTPS:    *https,
		CertFile: *tlsCert,
		KeyFile:  *tlsKey,
		Password: *password,
	})
}

// multi is a repeatable string flag.
type multi []string

func (m *multi) String() string     { return strings.Join(*m, ",") }
func (m *multi) Set(v string) error { *m = append(*m, v); return nil }

// cmdMCP serves the queries over the Model Context Protocol on stdin/stdout.
// Nothing but protocol messages may reach stdout; progress goes to stderr.
func cmdMCP(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("mcp", flag.ContinueOnError)
	c.bind(fs)
	var subs, excl multi
	fs.Var(&subs, "submodule", "also index this git submodule of the paths given (repeatable)")
	all := fs.Bool("all-submodules", false, "also index every submodule")
	fs.Var(&excl, "exclude", "gitignore-style pattern to leave out (repeatable)")
	if err := parse(fs, args); err != nil {
		return err
	}
	cl := tfx.New(c.url)
	svc := core.New(cl)
	svc.Default = core.Opts{Tests: c.tests, OS: c.os}
	// Answer the protocol handshake at once; start (and wait for) the index
	// server only when a tool is first used.
	var once sync.Once
	var startErr error
	ready := func(ctx context.Context) error {
		once.Do(func() {
			startErr = daemon.Ensure(context.Background(), cl, c.tfx, nil)
			if startErr != nil {
				return
			}
			for _, p := range fs.Args() {
				if abs, err := filepath.Abs(p); err == nil {
					p = abs
				}
				fmt.Fprintf(os.Stderr, "treefx mcp: tracking %s\n", p)
				if _, err := svc.Track(context.Background(), p, subs, *all, excl); err != nil {
					fmt.Fprintf(os.Stderr, "treefx mcp: track %s: %v\n", p, err)
				}
			}
		})
		return startErr
	}
	return mcp.New(svc, ready, version).Serve(ctx, os.Stdin, os.Stdout)
}

func cmdTUI(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("tui", flag.ContinueOnError)
	c.bind(fs)
	if err := parse(fs, args); err != nil {
		return err
	}
	cwd, _ := os.Getwd()
	return tui.Run(ctx, c.svc(), cwd, strings.Join(fs.Args(), " "))
}

// ---- queries -------------------------------------------------------------

func cmdSearch(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("search", flag.ContinueOnError)
	c.bind(fs)
	kind := fs.String("kind", "", "restrict to a symbol kind (function, method, type, ...)")
	repo := fs.String("repo", "", "restrict to a repository")
	limit := fs.Int("limit", 30, "max results")
	if err := parse(fs, args); err != nil {
		return err
	}
	if fs.NArg() == 0 {
		return errors.New("usage: treefx search <query>")
	}
	s := c.svc()
	res, err := s.Search(ctx, strings.Join(fs.Args(), " "), *kind, *repo, *limit)
	if err != nil {
		return err
	}
	if c.json {
		return withAbs(ctx, s, res)
	}
	for _, r := range res {
		printSymbol(ctx, s, r)
	}
	return nil
}

func withAbs(ctx context.Context, s *core.Service, syms []core.Symbol) error {
	for i := range syms {
		syms[i].AbsPath = s.Abs(ctx, syms[i])
	}
	if syms == nil {
		syms = []core.Symbol{}
	}
	return printJSON(syms)
}

func printSymbol(ctx context.Context, s *core.Service, r core.Symbol) {
	fmt.Printf("%s:%d: %s %s\n", s.Abs(ctx, r), r.Line, r.Kind, label(r))
}

func label(r core.Symbol) string {
	if r.Container != "" && !strings.Contains(r.Name, r.Container) {
		return r.Container + "." + r.Name
	}
	return r.Name
}

func target(ctx context.Context, s *core.Service, args []string) (*core.Symbol, error) {
	if len(args) == 0 {
		return nil, errors.New("missing <target> (symbol ID, FILE:LINE[:COL] or name)")
	}
	cwd, _ := os.Getwd()
	return s.ResolveTarget(ctx, strings.Join(args, " "), cwd)
}

func cmdSymbol(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("symbol", flag.ContinueOnError)
	c.bind(fs)
	jump := fs.Bool("jump", false, "for FILE:LINE:COL, also look into the language's SDK sources (go to definition)")
	if err := parse(fs, args); err != nil {
		return err
	}
	s := c.svc()
	var sym *core.Symbol
	var err error
	if *jump && len(fs.Args()) > 0 {
		cwd, _ := os.Getwd()
		sym, err = s.Jump(ctx, strings.Join(fs.Args(), " "), cwd)
	} else {
		sym, err = target(ctx, s, fs.Args())
	}
	if err != nil {
		return err
	}
	if c.json {
		sym.AbsPath = s.Abs(ctx, *sym)
		return printJSON(sym)
	}
	printSymbol(ctx, s, *sym)
	if sym.Signature != "" {
		fmt.Println("  " + sym.Signature)
	}
	fmt.Println("  id: " + sym.ID)
	return nil
}

func cmdRelation(ctx context.Context, which string, args []string) error {
	var c common
	fs := flag.NewFlagSet(which, flag.ContinueOnError)
	c.bind(fs)
	depth := fs.Int("depth", 1, "traversal depth (callers/calls)")
	limit := fs.Int("limit", 200, "max results")
	if err := parse(fs, args); err != nil {
		return err
	}
	s := c.svc()
	sym, err := target(ctx, s, fs.Args())
	if err != nil {
		return err
	}
	var refs []core.Ref
	switch which {
	case "callers":
		refs, err = s.Callers(ctx, sym.ID, *depth, *limit)
	case "calls":
		refs, err = s.Callees(ctx, sym.ID, *depth, *limit)
	case "usages":
		refs, _, err = s.Usages(ctx, sym.ID, "", *limit)
	case "allocs":
		refs, _, err = s.Allocations(ctx, sym.ID, *limit)
	case "impls":
		var impls []core.Symbol
		impls, err = s.Implementations(ctx, sym.ID)
		for _, i := range impls {
			refs = append(refs, core.Ref{Symbol: i, Kind: "implements", Path: i.Path, Line: i.Line})
		}
	}
	if err != nil {
		return err
	}
	if c.json {
		for i := range refs {
			refs[i].Symbol.AbsPath = s.Abs(ctx, refs[i].Symbol)
			refs[i].Abs = s.Abs(ctx, core.Symbol{Repo: refs[i].Symbol.Repo, Path: refs[i].Path})
		}
		if refs == nil {
			refs = []core.Ref{}
		}
		return printJSON(map[string]any{"target": sym, "results": refs})
	}
	fmt.Fprintf(os.Stderr, "%s of %s (%d)\n", which, label(*sym), len(refs))
	if len(refs) >= *limit {
		fmt.Fprintf(os.Stderr, "(limit %d reached; raise it with --limit)\n", *limit)
	}
	for _, r := range refs {
		abs := s.Abs(ctx, core.Symbol{Repo: r.Symbol.Repo, Path: r.Path})
		fmt.Printf("%s:%d: %s %s [%s]\n", abs, r.Line, r.Symbol.Kind, label(r.Symbol), r.Kind)
	}
	return nil
}

func cmdGraph(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("graph", flag.ContinueOnError)
	c.bind(fs)
	up := fs.Int("up", 2, "caller depth")
	down := fs.Int("down", 2, "callee depth")
	format := fs.String("format", "text", "text|json|dot|mermaid")
	if err := parse(fs, args); err != nil {
		return err
	}
	s := c.svc()
	sym, err := target(ctx, s, fs.Args())
	if err != nil {
		return err
	}
	g, err := s.Graph(ctx, sym.ID, *up, *down, 100)
	if err != nil {
		return err
	}
	if c.json {
		*format = "json"
	}
	switch *format {
	case "json":
		return printJSON(g)
	case "dot":
		fmt.Print(core.DOT(g))
	case "mermaid":
		fmt.Print(core.Mermaid(g))
	default:
		fmt.Print(core.Text(g))
	}
	return nil
}

func cmdLocate(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("locate", flag.ContinueOnError)
	c.bind(fs)
	if err := parse(fs, args); err != nil {
		return err
	}
	if fs.NArg() != 1 {
		return errors.New("usage: treefx locate <absolute-file>")
	}
	repo, rel, err := c.svc().Locate(ctx, fs.Arg(0))
	if err != nil {
		return err
	}
	if c.json {
		return printJSON(map[string]string{"repo": repo, "path": rel})
	}
	fmt.Println(repo + "\t" + rel)
	return nil
}

func cmdRepos(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("repos", flag.ContinueOnError)
	c.bind(fs)
	if err := parse(fs, args); err != nil {
		return err
	}
	repos, err := c.svc().Repos(ctx)
	if err != nil {
		return err
	}
	if c.json {
		return printJSON(repos)
	}
	for _, r := range repos {
		left := ""
		if r.Pending > 0 {
			left = fmt.Sprintf("  (%d to index)", r.Pending)
		}
		fmt.Printf("%-24s %6d files %9d symbols  %-9s %s%s\n", r.ID, r.Files, r.Nodes, r.State, r.Root, left)
	}
	return nil
}

func cmdFiles(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("files", flag.ContinueOnError)
	c.bind(fs)
	if err := parse(fs, args); err != nil {
		return err
	}
	if fs.NArg() != 1 {
		return errors.New("usage: treefx files <repo>")
	}
	files, err := c.svc().Files(ctx, fs.Arg(0))
	if err != nil {
		return err
	}
	if c.json {
		return printJSON(files)
	}
	for _, f := range files {
		fmt.Println(f.Path)
	}
	return nil
}

// ---- index management ----------------------------------------------------

func cmdTrack(ctx context.Context, which string, args []string) error {
	var c common
	fs := flag.NewFlagSet(which, flag.ContinueOnError)
	c.bind(fs)
	var subs, excl multi
	all := fs.Bool("all-submodules", false, "also index every git submodule")
	if which == "track" {
		fs.Var(&subs, "submodule", "also index this git submodule (repeatable)")
		fs.Var(&excl, "exclude", "gitignore-style pattern to leave out (repeatable)")
	}
	if err := parse(fs, args); err != nil {
		return err
	}
	if fs.NArg() != 1 {
		return fmt.Errorf("usage: treefx %s <path>", which)
	}
	s := c.svc()
	p := fs.Arg(0)
	if abs, err := filepath.Abs(p); err == nil {
		p = abs
	}
	if which == "untrack" {
		return s.Untrack(ctx, p)
	}
	id, err := s.Track(ctx, p, subs, *all, excl)
	if err != nil {
		return err
	}
	fmt.Printf("tracking %s as %s; indexing continues in the background (treefx repos)\n", p, id)
	return nil
}

func cmdDaemon(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("daemon", flag.ContinueOnError)
	c.bind(fs)
	if err := parse(fs, args); err != nil {
		return err
	}
	if fs.NArg() != 1 {
		return errors.New("usage: treefx daemon start|status")
	}
	cl := tfx.New(c.url)
	switch fs.Arg(0) {
	case "start":
		return daemon.Ensure(ctx, cl, c.tfx, nil)
	case "status":
		var st map[string]any
		if err := cl.Get(ctx, "/v1/status", nil, &st); err != nil {
			return err
		}
		return printJSON(st)
	}
	return fmt.Errorf("unknown daemon action %q (tfx runs until killed: use pkill tfx)", fs.Arg(0))
}

// repoOf finds the repository for --repo (an id), or the one holding the working directory.
func repoOf(ctx context.Context, s *core.Service, id string) (string, error) {
	if id != "" {
		return id, nil
	}
	cwd, err := os.Getwd()
	if err != nil {
		return "", err
	}
	repo, _, err := s.Locate(ctx, filepath.Join(cwd, ".")+"/.")
	if err != nil {
		return "", fmt.Errorf("%s is not inside a tracked repository (use --repo ID)", cwd)
	}
	return repo, nil
}

func cmdLSP(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("lsp", flag.ContinueOnError)
	c.bind(fs)
	repoFlag := fs.String("repo", "", "repository id (default: the one containing the working directory)")
	if err := parse(fs, args); err != nil {
		return err
	}
	s := c.svc()
	st, err := s.LSP(ctx)
	if err != nil {
		return err
	}
	sub := "status"
	if fs.NArg() > 0 {
		sub = fs.Arg(0)
	}
	if sub == "status" {
		if c.json {
			return printJSON(st)
		}
		if st.Server.Running {
			fmt.Printf("server: %s for %s (%s), %d MB, idle %ds; stopped above %d MB or after 2 min idle\n",
				strings.Join(st.Server.Command, " "), st.Server.Repo, st.Server.Lang, st.Server.RSSMB, st.Server.IdleS, st.MemCapMB)
		} else {
			fmt.Printf("server: not running (starts when a file with unsettled references is opened; memory cap %d MB)\n", st.MemCapMB)
		}
		for _, r := range st.Repos {
			l := "off"
			if len(r.Languages) > 0 {
				l = strings.Join(r.Languages, ", ")
			}
			fmt.Printf("%-20s %s\n", r.Repo, l)
		}
		return nil
	}
	if sub != "on" && sub != "off" {
		return errors.New("usage: treefx lsp [status | on <lang>... | off [<lang>...]]")
	}
	repo, err := repoOf(ctx, s, *repoFlag)
	if err != nil {
		return err
	}
	cfg := map[string][]string{}
	for _, r := range st.Repos {
		if r.Repo == repo {
			for l, cmd := range r.Config {
				cfg[l] = cmd
			}
		}
	}
	var langs []string
	for _, a := range fs.Args()[1:] {
		for _, l := range strings.Split(a, ",") {
			if l = strings.TrimSpace(l); l != "" {
				langs = append(langs, l)
			}
		}
	}
	switch sub {
	case "on":
		if len(langs) == 0 {
			return errors.New("usage: treefx lsp on <lang>...   (csharp, rust, c, odin)")
		}
		for _, l := range langs {
			if _, ok := cfg[l]; !ok {
				cfg[l] = []string{}
			}
		}
	case "off":
		if len(langs) == 0 {
			cfg = map[string][]string{}
		}
		for _, l := range langs {
			delete(cfg, l)
		}
	}
	if err := s.SetLSP(ctx, repo, cfg); err != nil {
		return err
	}
	var on []string
	for l := range cfg {
		on = append(on, l)
	}
	sort.Strings(on)
	if len(on) == 0 {
		fmt.Printf("%s: language-server enrichment off\n", repo)
	} else {
		fmt.Printf("%s: language-server enrichment on for %s; it runs when a file is opened\n", repo, strings.Join(on, ", "))
	}
	return nil
}

func cmdEnrich(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("enrich", flag.ContinueOnError)
	c.bind(fs)
	force := fs.Bool("force", false, "ask again even if this file was enriched a moment ago")
	if err := parse(fs, args); err != nil {
		return err
	}
	if fs.NArg() != 1 {
		return errors.New("usage: treefx enrich [--force] <file>")
	}
	abs, err := filepath.Abs(fs.Arg(0))
	if err != nil {
		return err
	}
	s := c.svc()
	repo, rel, err := s.Locate(ctx, abs)
	if err != nil {
		return err
	}
	if err := s.Open(ctx, repo, rel); err != nil { // index it first if it is not yet
		return err
	}
	ctx, cancel := context.WithTimeout(ctx, 5*time.Minute)
	defer cancel()
	var st core.EnrichStats
	for i := 0; ; i++ {
		st, err = s.Enrich(ctx, repo, rel, *force)
		if err == nil || i >= 20 || !strings.Contains(err.Error(), "not indexed") {
			break
		}
		time.Sleep(500 * time.Millisecond)
	}
	if err != nil {
		return err
	}
	if c.json {
		return printJSON(st)
	}
	fmt.Printf("%s: asked %d, resolved %d, outside the repository %d, no answer %d (%d ms)\n", rel, st.Asked, st.Resolved, st.External, st.Unknown, st.MS)
	if st.Skipped > 0 {
		fmt.Printf("%d more references were left out (limit per file)\n", st.Skipped)
	}
	if st.Error != "" {
		fmt.Println("stopped early:", st.Error)
	}
	return nil
}

// SDK sources are tracked as repositories of their own, looked into only when jumping to a
// definition. Folders that are not library code are left out.
var sdkExcludes = map[string][]string{
	"odin": {"/src", "/tests", "/examples", "/misc", "/ci", "/.github", "/bin", "/shared", "/build"},
	"rust": {"/stdarch", "/backtrace", "/portable-simd", "/coretests", "/alloctests", "/test", "/sysroot", "tests", "benches", "/rustc-std-workspace-*"},
}

func cmdSDK(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("sdk", flag.ContinueOnError)
	c.bind(fs)
	if err := parse(fs, args); err != nil {
		return err
	}
	s := c.svc()
	a := fs.Args()
	if len(a) == 0 {
		repos, err := s.Repos(ctx)
		if err != nil {
			return err
		}
		n := 0
		for _, r := range repos {
			if r.SDK != "" {
				n++
				fmt.Printf("%-6s %-9s %6d files  %s\n", r.SDK, r.State, r.Files, r.Root)
			}
		}
		if n == 0 {
			fmt.Println("no SDK sources set (treefx sdk odin PATH, treefx sdk rust)")
		}
		return nil
	}
	switch a[0] {
	case "off":
		if len(a) < 2 {
			return errors.New("usage: treefx sdk off <odin|rust>")
		}
		return s.Untrack(ctx, "sdk-"+a[1])
	case "odin":
		if len(a) < 2 {
			return errors.New("usage: treefx sdk odin <path of the Odin checkout> (the folder with core/, base/ and vendor/)")
		}
		root, err := filepath.Abs(expandHome(a[1]))
		if err != nil {
			return err
		}
		for _, d := range []string{"core", "base"} {
			if st, err := os.Stat(filepath.Join(root, d)); err != nil || !st.IsDir() {
				return fmt.Errorf("%s has no %s/ folder: give the root of the Odin repository", root, d)
			}
		}
		return trackSDK(ctx, s, "odin", root)
	case "rust":
		p := ""
		if len(a) > 1 {
			p = a[1]
		}
		root, err := rustLibrary(p)
		if err != nil {
			return err
		}
		return trackSDK(ctx, s, "rust", root)
	}
	return fmt.Errorf("unknown SDK %q (odin, rust, off)", a[0])
}

func trackSDK(ctx context.Context, s *core.Service, lang, root string) error {
	id, err := s.TrackSDK(ctx, lang, root, sdkExcludes[lang])
	if err != nil {
		return err
	}
	fmt.Printf("%s: %s SDK sources %s; indexing continues in the background (treefx sdk)\n", id, lang, root)
	fmt.Println("They are looked into only when you jump to a definition (not in searches or call graphs).")
	return nil
}

func expandHome(p string) string {
	if p == "~" || strings.HasPrefix(p, "~/") {
		if h, err := os.UserHomeDir(); err == nil {
			return filepath.Join(h, strings.TrimPrefix(p, "~"))
		}
	}
	return p
}

// rustLibrary finds the standard library sources (`library/` with core and std) from a rustup
// home, a toolchain, or the folder itself. They come with `rustup component add rust-src`.
func rustLibrary(p string) (string, error) {
	if p == "" {
		p = os.Getenv("RUSTUP_HOME")
	}
	if p == "" {
		h, _ := os.UserHomeDir()
		p = filepath.Join(h, ".rustup")
	}
	p = expandHome(p)
	isLib := func(d string) bool {
		for _, n := range []string{"core", "std"} {
			if st, err := os.Stat(filepath.Join(d, n)); err != nil || !st.IsDir() {
				return false
			}
		}
		return true
	}
	rel := filepath.Join("lib", "rustlib", "src", "rust", "library")
	cands := []string{p, filepath.Join(p, "library"), filepath.Join(p, rel)}
	// The default toolchain first, then any other.
	var tcs []string
	if b, err := os.ReadFile(filepath.Join(p, "settings.toml")); err == nil {
		for _, l := range strings.Split(string(b), "\n") {
			if k, v, ok := strings.Cut(l, "="); ok && strings.TrimSpace(k) == "default_toolchain" {
				tcs = append(tcs, strings.Trim(strings.TrimSpace(v), `"`))
			}
		}
	}
	if es, err := os.ReadDir(filepath.Join(p, "toolchains")); err == nil {
		for _, e := range es {
			tcs = append(tcs, e.Name())
		}
	}
	for _, t := range tcs {
		cands = append(cands, filepath.Join(p, "toolchains", t, rel))
	}
	for _, d := range cands {
		if isLib(d) {
			return filepath.Clean(d), nil
		}
	}
	return "", fmt.Errorf("no Rust standard library sources under %s (install them with: rustup component add rust-src)", p)
}

func cmdDocs(ctx context.Context, args []string) error {
	var c common
	fs := flag.NewFlagSet("docs", flag.ContinueOnError)
	c.bind(fs)
	if err := parse(fs, args); err != nil {
		return err
	}
	if len(fs.Args()) == 0 {
		return errors.New("usage: treefx docs FILE:LINE:COL")
	}
	cwd, _ := os.Getwd()
	text, err := c.svc().DocsAt(ctx, strings.Join(fs.Args(), " "), cwd)
	if err != nil {
		return err
	}
	if c.json {
		return printJSON(map[string]string{"text": text})
	}
	if text == "" {
		return errors.New("the language server has no documentation for that")
	}
	fmt.Println(text)
	return nil
}
