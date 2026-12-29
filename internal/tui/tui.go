// Package tui is a small terminal browser for treefx queries.
package tui

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"regexp"
	"strings"

	"github.com/charmbracelet/bubbles/textinput"
	tea "github.com/charmbracelet/bubbletea"
	"github.com/charmbracelet/lipgloss"
	"github.com/ld9999999999/treefx/internal/core"
)

var tabs = []string{"callers", "calls", "usages", "allocs", "impls"}

type item struct {
	sym  core.Symbol
	path string // repo-relative file of the site
	line int
	note string
	amb  bool // the target was one of several equally good matches
}

type model struct {
	ctx  context.Context
	svc  *core.Service
	cwd  string
	w, h int

	input   textinput.Model
	editing bool // typing in the search box

	focus   *core.Symbol
	hist    []*core.Symbol
	tab     int
	items   []item
	cursor  int
	top     int
	loading bool
	err     error
	preview string
	gen     int // discards results of superseded queries
}

type itemsMsg struct {
	gen   int
	items []item
	err   error
}
type focusMsg struct {
	gen int
	sym *core.Symbol
	err error
}
type previewMsg struct {
	gen  int
	text string
}

// Run starts the TUI. initial may be empty, a symbol name, an ID or FILE:LINE.
func Run(ctx context.Context, svc *core.Service, cwd, initial string) error {
	ti := textinput.New()
	ti.Placeholder = "search symbols, or FILE:LINE"
	ti.Prompt = "/ "
	ti.CharLimit = 200
	m := &model{ctx: ctx, svc: svc, cwd: cwd, input: ti, editing: true}
	if initial != "" {
		m.input.SetValue(initial)
		m.editing = false // results are shown straight away; "/" edits the query
	} else {
		m.input.Focus()
	}
	p := tea.NewProgram(m, tea.WithAltScreen(), tea.WithContext(ctx))
	_, err := p.Run()
	return err
}

func (m *model) Init() tea.Cmd {
	if v := strings.TrimSpace(m.input.Value()); v != "" {
		return m.resolve(v)
	}
	return textinput.Blink
}

// ---- commands ------------------------------------------------------------

var posRe = regexp.MustCompile(`:\d+(:\d+)?$`)

// resolve opens a symbol ID or FILE:LINE directly; plain names list matches.
func (m *model) resolve(q string) tea.Cmd {
	if !strings.Contains(q, "::") && !posRe.MatchString(q) {
		return m.search(q)
	}
	m.gen++
	gen := m.gen
	m.loading = true
	return func() tea.Msg {
		// A FILE:LINE or ID resolves directly; anything else lists matches.
		sym, err := m.svc.ResolveTarget(m.ctx, q, m.cwd)
		return focusMsg{gen: gen, sym: sym, err: err}
	}
}

func (m *model) search(q string) tea.Cmd {
	m.gen++
	gen := m.gen
	m.loading = true
	return func() tea.Msg {
		res, err := m.svc.Search(m.ctx, q, "", "", 60)
		items := make([]item, 0, len(res))
		for _, r := range res {
			items = append(items, item{sym: r, path: r.Path, line: r.Line, note: r.Kind})
		}
		return itemsMsg{gen: gen, items: items, err: err}
	}
}

func (m *model) load() tea.Cmd {
	if m.focus == nil {
		return nil
	}
	m.gen++
	gen, id, tab := m.gen, m.focus.ID, m.tab
	m.loading, m.err = true, nil
	return func() tea.Msg {
		var refs []core.Ref
		var err error
		switch tabs[tab] {
		case "callers":
			refs, err = m.svc.Callers(m.ctx, id, 1, 200)
		case "calls":
			refs, err = m.svc.Callees(m.ctx, id, 1, 200)
		case "usages":
			refs, _, err = m.svc.Usages(m.ctx, id, "", 200)
		case "allocs":
			refs, _, err = m.svc.Allocations(m.ctx, id, 200)
		case "impls":
			var impls []core.Symbol
			impls, err = m.svc.Implementations(m.ctx, id)
			for _, i := range impls {
				refs = append(refs, core.Ref{Symbol: i, Kind: "implements", Path: i.Path, Line: i.Line})
			}
		}
		items := make([]item, 0, len(refs))
		for _, r := range refs {
			items = append(items, item{sym: r.Symbol, path: r.Path, line: r.Line, note: r.Kind, amb: r.Ambiguous})
		}
		return itemsMsg{gen: gen, items: items, err: err}
	}
}

func (m *model) loadPreview() tea.Cmd {
	if m.cursor >= len(m.items) {
		return nil
	}
	it := m.items[m.cursor]
	gen := m.gen
	return func() tea.Msg {
		abs := m.svc.Abs(m.ctx, core.Symbol{Repo: it.sym.Repo, Path: it.path})
		return previewMsg{gen: gen, text: snippet(abs, it.line, 12)}
	}
}

func snippet(abs string, line, radius int) string {
	b, err := os.ReadFile(abs)
	if err != nil {
		return "(cannot read " + abs + ")"
	}
	lines := strings.Split(string(b), "\n")
	from, to := max(1, line-radius), min(len(lines), line+radius)
	var sb strings.Builder
	for i := from; i <= to; i++ {
		mark := "  "
		if i == line {
			mark = "▶ "
		}
		fmt.Fprintf(&sb, "%s%4d  %s\n", mark, i, strings.ReplaceAll(lines[i-1], "\t", "    "))
	}
	return sb.String()
}

// ---- update --------------------------------------------------------------

func (m *model) Update(msg tea.Msg) (tea.Model, tea.Cmd) {
	switch msg := msg.(type) {
	case tea.WindowSizeMsg:
		m.w, m.h = msg.Width, msg.Height
		m.input.Width = max(10, msg.Width-6)
		return m, nil
	case focusMsg:
		if msg.gen != m.gen {
			return m, nil
		}
		m.loading = false
		if msg.err != nil {
			// Not resolvable as a single symbol: show search matches instead.
			return m, m.search(m.input.Value())
		}
		m.setFocus(msg.sym)
		return m, m.load()
	case itemsMsg:
		if msg.gen != m.gen {
			return m, nil
		}
		m.loading, m.err = false, msg.err
		m.items, m.cursor, m.top = msg.items, 0, 0
		if len(m.items) == 0 {
			m.preview = ""
		}
		return m, m.loadPreview()
	case previewMsg:
		if msg.gen == m.gen {
			m.preview = msg.text
		}
		return m, nil
	case tea.KeyMsg:
		return m.key(msg)
	}
	return m, nil
}

func (m *model) setFocus(s *core.Symbol) {
	if m.focus != nil && m.focus.ID != s.ID {
		m.hist = append(m.hist, m.focus)
	}
	m.focus, m.editing = s, false
	m.input.Blur()
	// Pick the most useful starting tab for the symbol kind.
	switch {
	case s.Callable():
		m.tab = 0
	case s.TypeLike():
		m.tab = 3
	default:
		m.tab = 2
	}
}

func (m *model) key(k tea.KeyMsg) (tea.Model, tea.Cmd) {
	s := k.String()
	if s == "ctrl+c" {
		return m, tea.Quit
	}
	if m.editing {
		switch s {
		case "enter":
			q := strings.TrimSpace(m.input.Value())
			if q == "" {
				return m, nil
			}
			m.editing = false
			m.input.Blur()
			return m, m.resolve(q)
		case "esc":
			if m.focus != nil || len(m.items) > 0 {
				m.editing = false
				m.input.Blur()
			}
			return m, nil
		}
		var cmd tea.Cmd
		m.input, cmd = m.input.Update(k)
		return m, cmd
	}
	switch s {
	case "q":
		return m, tea.Quit
	case "/":
		m.editing = true
		m.input.SetValue("")
		m.input.Focus()
		return m, textinput.Blink
	case "j", "down":
		if m.cursor < len(m.items)-1 {
			m.cursor++
			m.fit()
			return m, m.loadPreview()
		}
	case "k", "up":
		if m.cursor > 0 {
			m.cursor--
			m.fit()
			return m, m.loadPreview()
		}
	case "g", "home":
		m.cursor, m.top = 0, 0
		return m, m.loadPreview()
	case "G", "end":
		m.cursor = max(0, len(m.items)-1)
		m.fit()
		return m, m.loadPreview()
	case "tab", "l", "right":
		if m.focus != nil {
			m.tab = (m.tab + 1) % len(tabs)
			return m, m.load()
		}
	case "shift+tab", "h", "left":
		if m.focus != nil {
			m.tab = (m.tab + len(tabs) - 1) % len(tabs)
			return m, m.load()
		}
	case "1", "2", "3", "4", "5":
		if m.focus != nil {
			m.tab = int(s[0] - '1')
			return m, m.load()
		}
	case "enter":
		// Drill into the selected symbol.
		if m.cursor < len(m.items) {
			sym := m.items[m.cursor].sym
			m.setFocus(&sym)
			return m, m.load()
		}
	case "backspace", "esc":
		if n := len(m.hist); n > 0 {
			m.focus, m.hist = m.hist[n-1], m.hist[:n-1]
			return m, m.load()
		}
	case "o", "e":
		if m.cursor < len(m.items) {
			it := m.items[m.cursor]
			abs := m.svc.Abs(m.ctx, core.Symbol{Repo: it.sym.Repo, Path: it.path})
			return m, openEditor(abs, it.line)
		}
	}
	return m, nil
}

func (m *model) fit() {
	rows := m.listRows()
	if m.cursor < m.top {
		m.top = m.cursor
	}
	if m.cursor >= m.top+rows {
		m.top = m.cursor - rows + 1
	}
}

func (m *model) listRows() int { return max(3, m.h-7) }

func openEditor(abs string, line int) tea.Cmd {
	ed := os.Getenv("VISUAL")
	if ed == "" {
		ed = os.Getenv("EDITOR")
	}
	if ed == "" {
		ed = "vi"
	}
	parts := strings.Fields(ed)
	args := append(parts[1:], fmt.Sprintf("+%d", line), abs)
	return tea.ExecProcess(exec.Command(parts[0], args...), func(error) tea.Msg { return nil })
}

// ---- view ----------------------------------------------------------------

// Greys, to match the web UI. Only the things that need attention get a colour:
// the line being looked at (amber) and references that may point elsewhere (rose).
var (
	accent  = lipgloss.Color("252") // ~#d0d0d0
	muted   = lipgloss.Color("244")
	faint   = lipgloss.Color("238")
	hot     = lipgloss.Color("179") // amber
	rose    = lipgloss.Color("175") // ambiguous references
	danger  = lipgloss.Color("203")
	ink     = lipgloss.Color("234") // text on a grey block
	titleSt = lipgloss.NewStyle().Bold(true).Foreground(accent)
	mutedSt = lipgloss.NewStyle().Foreground(muted)
	roseSt  = lipgloss.NewStyle().Foreground(rose)
	selSt   = lipgloss.NewStyle().Bold(true).Foreground(ink).Background(accent)
	tabOn   = lipgloss.NewStyle().Bold(true).Foreground(ink).Background(accent).Padding(0, 1)
	tabOff  = lipgloss.NewStyle().Foreground(muted).Padding(0, 1)
	boxSt   = lipgloss.NewStyle().Border(lipgloss.RoundedBorder()).BorderForeground(faint)
)

// kindW is the width of the kind column of the list.
const kindW = 5

var shortKinds = map[string]string{
	"function": "fn", "method": "meth", "constructor": "ctor", "closure": "fn", "lambda": "fn",
	"property": "prop", "namespace": "ns", "type": "type", "interface": "iface", "record": "rec",
	"constant": "const", "variable": "var",
}

// shortKind is a symbol kind in at most kindW characters.
func shortKind(k string) string {
	if v, ok := shortKinds[k]; ok {
		return v
	}
	if len(k) > kindW {
		return k[:kindW]
	}
	return k
}

func clip(s string, n int) string {
	r := []rune(s)
	if n <= 0 {
		return ""
	}
	if len(r) > n {
		return string(r[:n-1]) + "…"
	}
	return s
}

func (m *model) View() string {
	if m.w == 0 {
		return "loading…"
	}
	var head string
	if m.editing {
		head = m.input.View()
	} else if m.focus != nil {
		f := m.focus
		var tb []string
		for i, t := range tabs {
			if i == m.tab {
				tb = append(tb, tabOn.Render(fmt.Sprintf("%d %s", i+1, t)))
			} else {
				tb = append(tb, tabOff.Render(fmt.Sprintf("%d %s", i+1, t)))
			}
		}
		name := f.Name
		if f.Container != "" {
			name = f.Container + "." + name
		}
		head = titleSt.Render(name) + mutedSt.Render(fmt.Sprintf("  %s  %s:%d", f.Kind, f.Path, f.Line)) + "\n" + strings.Join(tb, "")
	} else {
		head = titleSt.Render("treefx") + mutedSt.Render("  search results")
	}
	if m.focus == nil && !m.editing {
		head = titleSt.Render("treefx") + mutedSt.Render("  search results")
	}

	listW := m.w * 45 / 100
	prevW := m.w - listW - 2
	rows := m.listRows()
	var lines []string
	switch {
	case m.loading:
		lines = append(lines, mutedSt.Render("loading…"))
	case m.err != nil:
		lines = append(lines, lipgloss.NewStyle().Foreground(danger).Render(clip(m.err.Error(), listW-4)))
	case len(m.items) == 0:
		lines = append(lines, mutedSt.Render("no results"))
	}
	for i := m.top; i < len(m.items) && i < m.top+rows; i++ {
		it := m.items[i]
		name := it.sym.Name
		if it.sym.Container != "" && !strings.Contains(name, it.sym.Container) {
			name = it.sym.Container + "." + name
		}
		// A "?" in front of references that may point elsewhere (the web UI draws them dotted).
		mark := "  "
		if it.amb {
			mark = "? "
		}
		// First column: what the symbol is, short. A relation other than a plain call
		// (instantiates, implements, ...) follows the name.
		via := ""
		if it.note != "" && it.note != "calls" && it.note != it.sym.Kind {
			via = " (" + it.note + ")"
		}
		l := clip(fmt.Sprintf("%s%-*s %s%s  %s:%d", mark, kindW, shortKind(it.sym.Kind), name, via, it.path, it.line), listW-4)
		switch {
		case i == m.cursor:
			l = selSt.Render(l)
		case it.amb:
			l = roseSt.Render(l[:len(mark)]) + mutedSt.Render(l[len(mark):])
		case len(l) > len(mark)+kindW:
			l = mutedSt.Render(l[:len(mark)+kindW]) + l[len(mark)+kindW:] // the kind column is grey
		}
		lines = append(lines, l)
	}
	list := boxSt.Width(listW - 2).Height(rows).Render(strings.Join(lines, "\n"))

	pv := strings.Split(m.preview, "\n")
	for i := range pv {
		pv[i] = clip(pv[i], prevW-4)
		if strings.HasPrefix(pv[i], "▶") {
			pv[i] = lipgloss.NewStyle().Foreground(hot).Bold(true).Render(pv[i])
		}
	}
	prev := boxSt.Width(prevW - 2).Height(rows).Render(strings.Join(pv, "\n"))

	help := mutedSt.Render("/ search  j/k move  enter drill in  tab/1-5 relation  bksp back  o open in $EDITOR  q quit   ")
	return head + "\n" + lipgloss.JoinHorizontal(lipgloss.Top, list, prev) + "\n" + help + roseSt.Render("?") + mutedSt.Render(" may be another target")
}
