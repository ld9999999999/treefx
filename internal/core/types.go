// Package core turns the daemon's raw graph tools into the handful of
// questions treefx asks: where is this symbol, who calls it, what does it
// call, where is it used, where is it allocated.
package core

// Symbol is a named thing in a repository.
type Symbol struct {
	ID        string `json:"id"`
	Name      string `json:"name"`
	Kind      string `json:"kind"`
	Repo      string `json:"repo"`
	Path      string `json:"path"`     // repo-relative
	AbsPath   string `json:"abs_path"` // absolute, when known
	Line      int    `json:"line"`
	EndLine   int    `json:"end_line"`
	Language  string `json:"language,omitempty"`
	Signature string `json:"signature,omitempty"`
	Container string `json:"container,omitempty"`
	// Namespace is the C# namespace of the definition ("Cosineq.Fabric").
	Namespace string `json:"namespace,omitempty"`
	// Col is the 0-based column of the reference, set on symbols listed as a
	// line's references.
	Col       int  `json:"col,omitempty"`
	Ambiguous bool `json:"ambiguous,omitempty"` // several definitions matched
	// Platform lists the OSes/architectures an Odin definition is built for when
	// it is restricted ("linux,darwin"); Test marks test code.
	Platform string `json:"platform,omitempty"`
	Test     bool   `json:"test,omitempty"`
}

// Callable reports whether the symbol takes part in call edges.
func (s Symbol) Callable() bool { return callableKinds[s.Kind] }

// TypeLike reports whether the symbol is a type that can be allocated.
func (s Symbol) TypeLike() bool { return typeKinds[s.Kind] }

var callableKinds = map[string]bool{
	"function": true, "method": true, "constructor": true, "closure": true, "lambda": true, "property": true,
}

var typeKinds = map[string]bool{
	"type": true, "class": true, "struct": true, "interface": true, "enum": true, "trait": true, "record": true,
}

// definable kinds are what a "display graph" on a line can focus on.
var definableKinds = map[string]bool{
	"function": true, "method": true, "constructor": true, "closure": true, "lambda": true, "property": true,
	"type": true, "class": true, "struct": true, "interface": true, "enum": true, "trait": true, "record": true,
}

// Edge links two symbols.
type Edge struct {
	From    string `json:"from"`
	To      string `json:"to"`
	Kind    string `json:"kind"`
	Path    string `json:"path,omitempty"` // repo-relative file holding the site
	Line    int    `json:"line,omitempty"`
	Context string `json:"context,omitempty"`
	Origin  string `json:"origin,omitempty"`
	// Ambiguous marks an edge whose target was one of several equally good matches.
	Ambiguous bool `json:"ambiguous,omitempty"`
}

// Graph is a focus symbol with its neighbours.
type Graph struct {
	Focus     string         `json:"focus"`
	Nodes     []Symbol       `json:"nodes"`
	Edges     []Edge         `json:"edges"`
	Levels    map[string]int `json:"levels"` // <0 callers side, 0 focus, >0 callees side
	Truncated bool           `json:"truncated,omitempty"`
	Caveat    string         `json:"caveat,omitempty"`
}

// Ref is one place a symbol is used.
type Ref struct {
	Symbol  Symbol `json:"symbol"` // enclosing symbol of the use site
	Kind    string `json:"kind"`
	Path    string `json:"path"`
	Line    int    `json:"line"`
	Context string `json:"context,omitempty"`
	Abs     string `json:"abs,omitempty"` // absolute path of Path, when known
	// Level is how many calls away from the focus this is (1 = direct).
	Level     int  `json:"level,omitempty"`
	Ambiguous bool `json:"ambiguous,omitempty"`
}

// Repo is a tracked repository.
type Repo struct {
	ID    string `json:"id"`
	Root  string `json:"root,omitempty"`
	Files int    `json:"files"`
	Nodes int    `json:"nodes"`
	Edges int    `json:"edges"`
	Lang  string `json:"lang,omitempty"`
	// Pending counts files listed but not indexed yet; State is the indexer phase
	// (queued, scanning, indexing, ready).
	Pending int    `json:"pending"`
	State   string `json:"state,omitempty"`
	// SDK is the language whose SDK sources this repository holds ("odin", "rust"), if any.
	SDK string `json:"sdk,omitempty"`
}

// FileEntry is a file known to the index.
type FileEntry struct {
	Repo     string `json:"repo"`
	Path     string `json:"path"`
	Language string `json:"language,omitempty"`
	Indexed  bool   `json:"indexed"`
}

// File is a source file plus the symbols defined in it.
type File struct {
	Repo     string   `json:"repo"`
	Path     string   `json:"path"`
	Language string   `json:"language"`
	Content  string   `json:"content"`
	Symbols  []Symbol `json:"symbols"`
	// Calls lists, per line, the symbol targets referenced on that line.
	Calls map[int][]Symbol `json:"calls"`
	// Indexed is false while the file is still waiting to be indexed.
	Indexed bool `json:"indexed"`
}

// LineInfo describes what sits on a line.
type LineInfo struct {
	Repo      string   `json:"repo"`
	Path      string   `json:"path"`
	Line      int      `json:"line"`
	Enclosing *Symbol  `json:"enclosing,omitempty"` // innermost callable/type containing the line
	Chain     []Symbol `json:"chain,omitempty"`     // all definitions containing the line, innermost first
	Refs      []Symbol `json:"refs,omitempty"`      // symbols referenced on this line
	// SDKRefs are names on the line that the repository cannot bind but the language's SDK
	// sources define (`thread.create`). Only for jumping to a definition.
	SDKRefs []Symbol `json:"sdk_refs,omitempty"`
	Indexed bool     `json:"indexed"` // false while the file waits to be indexed
}
