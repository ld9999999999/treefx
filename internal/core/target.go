package core

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
)

// A symbol ID is "<repo>#<number>".
var idRe = regexp.MustCompile(`^[^#\s]+#\d+$`)

var posRe = regexp.MustCompile(`^(.+?):(\d+)(?::(\d+))?$`)

// ResolveTarget turns a user-typed target into a symbol. Accepted forms:
//
//	repo#1234                   a symbol ID
//	path/to/file.go:42[:7]      a position (relative paths resolve against cwd)
//	Name                        the best name match from search
func (s *Service) ResolveTarget(ctx context.Context, arg, cwd string) (*Symbol, error) {
	sym, _, err := s.Resolve(ctx, arg, cwd, "")
	return sym, err
}

// Resolve is ResolveTarget that also returns the other definitions a bare
// name matched (same name, other places), and can restrict a name to one repo.
func (s *Service) Resolve(ctx context.Context, arg, cwd, repo string) (*Symbol, []Symbol, error) {
	if idRe.MatchString(arg) {
		sym, err := s.Symbol(ctx, arg)
		return sym, nil, err
	}
	if m := posRe.FindStringSubmatch(arg); m != nil {
		line, _ := strconv.Atoi(m[2])
		abs := m[1]
		if !filepath.IsAbs(abs) {
			abs = filepath.Join(cwd, abs)
		}
		abs = filepath.Clean(abs)
		r, rel, err := s.Locate(ctx, abs)
		if err != nil {
			return nil, nil, err
		}
		word := ""
		if m[3] != "" {
			col, _ := strconv.Atoi(m[3])
			word = wordAt(abs, line, col)
		}
		sym, _, err := s.SymbolAt(ctx, r, rel, line, word)
		return sym, nil, err
	}
	res, err := s.Search(ctx, arg, "", repo, 30)
	if err != nil {
		return nil, nil, err
	}
	if len(res) == 0 {
		return nil, nil, fmt.Errorf("no symbol matches %q", arg)
	}
	exact := func(r Symbol) bool { return r.Name == arg || nodeLabel(r) == arg }
	var def, any []Symbol
	for _, r := range res {
		if exact(r) {
			any = append(any, r)
			if definableKinds[r.Kind] {
				def = append(def, r)
			}
		}
	}
	pick := def
	if len(pick) == 0 {
		pick = any
	}
	if len(pick) == 0 {
		return &res[0], nil, nil
	}
	return &pick[0], pick[1:], nil
}

// wordAt returns the identifier under a 1-based column on a 1-based line.
func wordAt(abs string, line, col int) string {
	b, err := os.ReadFile(abs)
	if err != nil {
		return ""
	}
	lines := strings.Split(string(b), "\n")
	if line < 1 || line > len(lines) {
		return ""
	}
	l := lines[line-1]
	i := col - 1
	if i < 0 || i >= len(l) {
		return ""
	}
	isID := func(c byte) bool {
		return c == '_' || (c >= '0' && c <= '9') || (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c >= 0x80
	}
	if !isID(l[i]) {
		return ""
	}
	a, z := i, i
	for a > 0 && isID(l[a-1]) {
		a--
	}
	for z < len(l)-1 && isID(l[z+1]) {
		z++
	}
	return l[a : z+1]
}

// Abs gives a symbol's absolute path, falling back to the repo root.
func (s *Service) Abs(ctx context.Context, sym Symbol) string {
	if sym.AbsPath != "" {
		return sym.AbsPath
	}
	if sym.Repo == "" || sym.Path == "" {
		return sym.Path
	}
	if p, err := s.AbsPath(ctx, sym.Repo, sym.Path); err == nil {
		return p
	}
	return sym.Path
}
