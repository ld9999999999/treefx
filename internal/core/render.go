package core

import (
	"fmt"
	"sort"
	"strings"
)

func nodeLabel(n Symbol) string {
	if n.Container != "" && !strings.Contains(n.Name, n.Container) {
		return n.Container + "." + n.Name
	}
	return n.Name
}

// Text renders a graph as an indented tree: callers above, callees below.
func Text(g *Graph) string {
	byID := map[string]Symbol{}
	for _, n := range g.Nodes {
		byID[n.ID] = n
	}
	var b strings.Builder
	line := func(depth int, n Symbol, e *Edge) {
		at := ""
		if e != nil && e.Line > 0 {
			at = fmt.Sprintf("  (%s:%d)", e.Path, e.Line)
			if e.Ambiguous {
				at += " ?"
			}
		}
		fmt.Fprintf(&b, "%s%s [%s] %s:%d%s\n", strings.Repeat("  ", depth), nodeLabel(n), n.Kind, n.Path, n.Line, at)
	}
	out := map[string][]Edge{}
	in := map[string][]Edge{}
	for _, e := range g.Edges {
		out[e.From] = append(out[e.From], e)
		in[e.To] = append(in[e.To], e)
	}
	for k := range out {
		sort.Slice(out[k], func(i, j int) bool { return out[k][i].To < out[k][j].To })
	}
	for k := range in {
		sort.Slice(in[k], func(i, j int) bool { return in[k][i].From < in[k][j].From })
	}
	var up func(id string, depth int, seen map[string]bool)
	up = func(id string, depth int, seen map[string]bool) {
		for _, e := range in[id] {
			if seen[e.From] || g.Levels[e.From] >= g.Levels[id] {
				continue
			}
			seen[e.From] = true
			fmt.Fprintf(&b, "%s<- ", strings.Repeat("  ", depth))
			line(0, byID[e.From], &e)
			up(e.From, depth+1, seen)
		}
	}
	b.WriteString("callers:\n")
	up(g.Focus, 1, map[string]bool{g.Focus: true})
	b.WriteString("focus:\n")
	line(1, byID[g.Focus], nil)
	b.WriteString("calls:\n")
	var down func(id string, depth int, seen map[string]bool)
	down = func(id string, depth int, seen map[string]bool) {
		for _, e := range out[id] {
			if seen[e.To] || g.Levels[e.To] <= g.Levels[id] {
				continue
			}
			seen[e.To] = true
			fmt.Fprintf(&b, "%s-> ", strings.Repeat("  ", depth))
			line(0, byID[e.To], &e)
			down(e.To, depth+1, seen)
		}
	}
	down(g.Focus, 1, map[string]bool{g.Focus: true})
	return b.String()
}

func quote(s string) string { return `"` + strings.ReplaceAll(s, `"`, `\"`) + `"` }

// DOT renders Graphviz source.
func DOT(g *Graph) string {
	var b strings.Builder
	b.WriteString("digraph treefx {\n  rankdir=LR;\n  node [shape=box, fontname=\"monospace\"];\n")
	for _, n := range g.Nodes {
		extra := ""
		if n.ID == g.Focus {
			extra = ", style=filled, fillcolor=lightyellow"
		}
		fmt.Fprintf(&b, "  %s [label=%s%s];\n", quote(n.ID), quote(nodeLabel(n)+"\\n"+n.Path+":"+fmt.Sprint(n.Line)), extra)
	}
	for _, e := range g.Edges {
		fmt.Fprintf(&b, "  %s -> %s [label=%s];\n", quote(e.From), quote(e.To), quote(e.Kind))
	}
	b.WriteString("}\n")
	return b.String()
}

// Mermaid renders a Mermaid flowchart.
func Mermaid(g *Graph) string {
	ids := map[string]string{}
	var b strings.Builder
	b.WriteString("flowchart LR\n")
	for i, n := range g.Nodes {
		id := fmt.Sprintf("n%d", i)
		ids[n.ID] = id
		fmt.Fprintf(&b, "  %s[%s]\n", id, quote(nodeLabel(n)))
	}
	for _, e := range g.Edges {
		fmt.Fprintf(&b, "  %s -->|%s| %s\n", ids[e.From], e.Kind, ids[e.To])
	}
	if f, ok := ids[g.Focus]; ok {
		fmt.Fprintf(&b, "  style %s fill:#ffd,stroke:#a80\n", f)
	}
	return b.String()
}
