local M = {}

function M.check()
  vim.health.start("treefx")
  if vim.fn.has("nvim-0.10") == 0 then
    vim.health.error("Neovim 0.10+ is required (vim.system)")
  else
    vim.health.ok("Neovim " .. tostring(vim.version()))
  end
  local cfg = require("treefx").config
  if vim.fn.executable(cfg.bin) == 1 then
    vim.health.ok("found " .. vim.fn.exepath(cfg.bin))
  else
    vim.health.error("'" .. cfg.bin .. "' is not executable", { "Build it: go build -o ~/.local/bin/treefx ./cmd/treefx", "Or set bin = '/path/to/treefx' in setup()" })
    return
  end
  local out = vim.system({ cfg.bin, "repos" }, { text = true }):wait(5000)
  if out.code == 0 then
    local n = #vim.split(vim.trim(out.stdout), "\n", { trimempty = true })
    vim.health.ok(string.format("tfx index server reachable, %d tracked repositories", n))
    if n == 0 then vim.health.warn("no repositories tracked", { "Run :TreefxTrack or `treefx track <path>`" }) end
  else
    vim.health.error("cannot query the index server: " .. vim.trim(out.stderr or ""), { "Run `treefx daemon start` or `treefx serve`" })
  end
  if pcall(require, "telescope") then vim.health.ok("telescope.nvim found (live symbol picker)") else vim.health.info("telescope.nvim not found; using vim.ui.select") end
end

return M
