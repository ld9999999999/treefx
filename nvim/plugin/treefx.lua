if vim.g.loaded_treefx then return end
vim.g.loaded_treefx = 1

local function tf() return require("treefx") end

vim.api.nvim_create_user_command("TreefxSearch", function(o) tf().search(o.args) end,
  { nargs = "*", desc = "Search symbols and jump to one" })
vim.api.nvim_create_user_command("TreefxDefinition", function() tf().definition() end,
  { desc = "Jump to the definition of the symbol under the cursor" })
vim.api.nvim_create_user_command("TreefxGo", function() tf().go() end,
  { desc = "Definition of the symbol under the cursor; its usages when already on the definition" })
vim.api.nvim_create_user_command("TreefxDocs", function() tf().docs() end,
  { desc = "Documentation of the symbol under the cursor, from the language server" })
for cmd, kind in pairs({ TreefxCallers = "callers", TreefxCalls = "calls", TreefxUsages = "usages", TreefxAllocs = "allocs", TreefxImpls = "impls" }) do
  vim.api.nvim_create_user_command(cmd, function(o) tf().relation(kind, { quickfix = o.bang }) end,
    { bang = true, desc = "treefx " .. kind .. " of the symbol under the cursor (! = quickfix list)" })
end
vim.api.nvim_create_user_command("TreefxGraph", function() tf().graph() end,
  { desc = "Open the call graph for this line in the browser" })
vim.api.nvim_create_user_command("TreefxTui", function() tf().tui() end,
  { desc = "Open the treefx TUI at the cursor" })
vim.api.nvim_create_user_command("TreefxTrack", function(o) tf().track(o.args) end,
  { nargs = "?", complete = "dir", desc = "Track a repository (default: cwd) with the tfx index server" })
vim.api.nvim_create_user_command("TreefxEnrich", function() tf().enrich() end,
  { desc = "Ask the language server about the unsettled (?) references of this file" })
