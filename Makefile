# treefx build helpers.
#
# treefx is pure Go and talks to the tfx index server over HTTP. tfx is the Rust
# crate in ./idx (tree-sitter grammars compiled in; needs cargo and a C compiler).

BIN ?= bin

.PHONY: all treefx tfx test install-nvim install-skill install-agy install-agy-skill clean

all: treefx tfx

treefx:
	go build -o $(BIN)/treefx ./cmd/treefx

tfx:
	cd idx && cargo build --release
	mkdir -p $(BIN) && cp idx/target/release/tfx $(BIN)/tfx

test: tfx
	go vet ./... && go test ./...
	cd idx && cargo test --release

# Symlink the plugin into Neovim's native package path.
install-nvim:
	mkdir -p $(HOME)/.local/share/nvim/site/pack/treefx/start
	ln -sfn $(CURDIR)/nvim $(HOME)/.local/share/nvim/site/pack/treefx/start/treefx.nvim

# Make the lookup skill available to Claude Code in every project.
install-skill:
	mkdir -p $(HOME)/.claude/skills
	ln -sfn $(CURDIR)/skills/treefx $(HOME)/.claude/skills/treefx

# Install the bundled plugin (MCP server + lookup skill) for Antigravity (agy).
install-agy:
	mkdir -p $(HOME)/.gemini/config/plugins
	ln -sfn $(CURDIR)/agy $(HOME)/.gemini/config/plugins/treefx

# Make only the lookup skill available to Antigravity (agy) in every project.
install-agy-skill:
	mkdir -p $(HOME)/.gemini/config/skills
	ln -sfn $(CURDIR)/skills/treefx $(HOME)/.gemini/config/skills/treefx

clean:
	rm -rf $(BIN)
