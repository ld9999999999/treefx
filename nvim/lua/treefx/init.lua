-- treefx.nvim: symbol search, call-graph navigation and jumping, backed by the
-- `treefx` CLI (which talks to the tfx index server). Needs Neovim 0.10+.
local M = {}

local defaults = {
  bin = "treefx",          -- treefx executable
  url = nil,               -- tfx server URL (default: $TREEFX_URL or http://127.0.0.1:7421)
  tests = false,           -- include test code in results (skipped by default)
  os = nil,                -- read generic Odin code as this platform, e.g. "windows" (default: this machine)
  web_url = "http://127.0.0.1:7480", -- where `treefx serve` listens, for :TreefxGraph
  picker = "auto",         -- "auto" | "telescope" | "select"
  open_cmd = "edit",       -- how to open a target file: edit, split, vsplit, tabedit
  depth = 1,               -- depth for callers / calls
  keymaps = false,         -- set true (or a prefix string) to install default maps
}

M.config = vim.deepcopy(defaults)

function M.setup(opts)
  M.config = vim.tbl_deep_extend("force", vim.deepcopy(defaults), opts or {})
  local km = M.config.keymaps
  if km then
    local p = type(km) == "string" and km or "\\"
    local map = function(k, fn, d) vim.keymap.set("n", p .. k, fn, { desc = "treefx: " .. d }) end
    map("s", function() M.search() end, "search symbols")
    map("d", function() M.definition() end, "go to definition")
    map("f", function() M.go() end, "definition, or usages when on the definition")
    map("k", function() M.docs() end, "documentation from the language server")
    map("c", function() M.relation("callers") end, "callers")
    map("o", function() M.relation("calls") end, "calls (callees)")
    map("u", function() M.relation("usages") end, "usages")
    map("a", function() M.relation("allocs") end, "allocations")
    map("i", function() M.relation("impls") end, "implementations")
    map("g", function() M.graph() end, "open call graph in browser")
  end
end

--- Greys that follow the colour scheme; only "may be another target" gets its own colour.
local function setup_highlights()
  vim.api.nvim_set_hl(0, "TreefxKind", { link = "Comment", default = true })
  vim.api.nvim_set_hl(0, "TreefxPath", { link = "Comment", default = true })
  vim.api.nvim_set_hl(0, "TreefxAmbiguous", { fg = "#d98aa0", ctermfg = 175, default = true })
end
setup_highlights()
vim.api.nvim_create_autocmd("ColorScheme", { group = vim.api.nvim_create_augroup("treefx_hl", { clear = true }), callback = setup_highlights })

local function notify(msg, level) vim.notify("treefx: " .. msg, level or vim.log.levels.INFO) end

local function base_cmd(args)
  local cmd = { M.config.bin }
  vim.list_extend(cmd, args)
  if M.config.url then vim.list_extend(cmd, { "--url", M.config.url }) end
  if M.config.tests then table.insert(cmd, "--tests") end
  if M.config.os then vim.list_extend(cmd, { "--os", M.config.os }) end
  return cmd
end

--- Run treefx asynchronously and call cb(decoded_json_or_nil, err).
local function run_json(args, cb)
  local cmd = base_cmd(args)
  table.insert(cmd, "--json")
  local ok, err = pcall(vim.system, cmd, { text = true }, function(res)
    vim.schedule(function()
      if res.code ~= 0 then
        local msg = vim.trim(res.stderr or ""):gsub("^treefx: ", "")
        if msg == "" then msg = "exit code " .. res.code end
        return cb(nil, msg)
      end
      local dok, data = pcall(vim.json.decode, res.stdout, { luanil = { object = true, array = true } })
      if not dok then return cb(nil, "bad JSON from treefx: " .. tostring(data)) end
      cb(data)
    end)
  end)
  if not ok then cb(nil, "cannot run '" .. M.config.bin .. "': " .. tostring(err)) end
end

---------------------------------------------------------------------------
-- Positions and jumping
---------------------------------------------------------------------------

--- FILE:LINE:COL for the cursor, which `treefx` resolves to a symbol.
local function cursor_target()
  local name = vim.api.nvim_buf_get_name(0)
  if name == "" then return nil, "buffer has no file" end
  if vim.bo.modified then
    notify("buffer has unsaved changes; the index only sees the saved file", vim.log.levels.WARN)
  end
  local pos = vim.api.nvim_win_get_cursor(0)
  return string.format("%s:%d:%d", vim.fn.fnamemodify(name, ":p"), pos[1], pos[2] + 1)
end

function M.jump(path, line, col)
  if not path or path == "" then return notify("no file for this entry", vim.log.levels.WARN) end
  vim.cmd("normal! m'") -- keep <C-o> working
  local cur = vim.fn.fnamemodify(vim.api.nvim_buf_get_name(0), ":p")
  if vim.fn.fnamemodify(path, ":p") ~= cur or M.config.open_cmd ~= "edit" then
    vim.cmd(M.config.open_cmd .. " " .. vim.fn.fnameescape(path))
  end
  local last = vim.api.nvim_buf_line_count(0)
  vim.api.nvim_win_set_cursor(0, { math.max(1, math.min(line or 1, last)), math.max(0, (col or 1) - 1) })
  vim.cmd("normal! zz")
end

---------------------------------------------------------------------------
-- Pickers
---------------------------------------------------------------------------

local function sym_label(s)
  if s.container and s.container ~= "" and not s.name:find(s.container, 1, true) then
    return s.container .. "." .. s.name
  end
  return s.name
end

local function have_telescope()
  if M.config.picker == "select" then return false end
  return pcall(require, "telescope")
end

--- Show a static list. items: { {display=, path=, line=, col=}, ... }
local function pick(title, items)
  if #items == 0 then return notify("no results for " .. title) end
  if have_telescope() then
    local pickers, finders = require("telescope.pickers"), require("telescope.finders")
    local conf = require("telescope.config").values
    local actions, state = require("telescope.actions"), require("telescope.actions.state")
    -- Coloured columns; if telescope's helper is not as expected, rows show plain text.
    local ok, ed = pcall(require, "telescope.pickers.entry_display")
    local dok, displayer = false, nil
    if ok then dok, displayer = pcall(ed.create, { separator = " ", items = { { width = 1 }, { width = 9 }, { remaining = true } } }) end
    return pickers
      .new({}, {
        prompt_title = title,
        finder = finders.new_table({
          results = items,
          entry_maker = function(it)
            return {
              value = it, ordinal = it.display, filename = it.path, lnum = it.line, col = it.col or 1,
              display = dok and function()
                return displayer({
                  { it.amb and "?" or " ", "TreefxAmbiguous" },
                  { it.kind, "TreefxKind" },
                  { it.label .. "  " .. it.where },
                })
              end or it.display,
            }
          end,
        }),
        sorter = conf.generic_sorter({}),
        previewer = conf.grep_previewer({}),
        attach_mappings = function(bufnr)
          actions.select_default:replace(function()
            local e = state.get_selected_entry()
            actions.close(bufnr)
            if e then M.jump(e.value.path, e.value.line, e.value.col) end
          end)
          return true
        end,
      })
      :find()
  end
  vim.ui.select(items, {
    prompt = title,
    format_item = function(it) return it.display end,
  }, function(it)
    if it then M.jump(it.path, it.line, it.col) end
  end)
end

local function to_quickfix(title, items)
  local qf = {}
  for _, it in ipairs(items) do
    table.insert(qf, { filename = it.path, lnum = it.line, col = it.col or 1, text = vim.trim(it.display) })
  end
  vim.fn.setqflist({}, " ", { title = title, items = qf })
  vim.cmd("copen")
end

--- One picker row. `amb` marks a reference that may point to another definition.
local function make_item(kind, label, where, line, path, amb)
  return {
    kind = kind, label = label, where = where .. ":" .. line, amb = amb,
    display = string.format("%s%-9s %s  %s:%d", amb and "? " or "  ", kind, label, where, line),
    path = path, line = line,
  }
end

local function sym_item(s)
  local it = make_item(s.kind, sym_label(s), s.path, s.line, s.abs_path, false)
  return it
end

---------------------------------------------------------------------------
-- Commands
---------------------------------------------------------------------------

--- Symbol search. With telescope this is a live picker; otherwise prompts for a query.
function M.search(query)
  if (not query or query == "") and have_telescope() then
    local pickers, finders = require("telescope.pickers"), require("telescope.finders")
    local conf = require("telescope.config").values
    local actions, state = require("telescope.actions"), require("telescope.actions.state")
    local function entry_maker(line)
      local path, lnum, rest = line:match("^(.-):(%d+): (.*)$")
      if not path then return nil end
      return { value = line, display = rest .. "  " .. vim.fn.fnamemodify(path, ":~:.") .. ":" .. lnum, ordinal = rest, filename = path, lnum = tonumber(lnum), col = 1 }
    end
    return pickers
      .new({}, {
        prompt_title = "treefx symbols",
        finder = finders.new_async_job({
          command_generator = function(prompt)
            if not prompt or #prompt < 2 then return nil end
            return base_cmd({ "search", "--limit", "60", "--", prompt })
          end,
          entry_maker = entry_maker,
        }),
        previewer = conf.grep_previewer({}),
        sorter = require("telescope.sorters").empty(), -- the index already ranks results
        attach_mappings = function(bufnr)
          actions.select_default:replace(function()
            local e = state.get_selected_entry()
            actions.close(bufnr)
            if e then M.jump(e.filename, e.lnum, e.col) end
          end)
          return true
        end,
      })
      :find()
  end
  local function go(q)
    if not q or q == "" then return end
    run_json({ "search", "--limit", "60", "--", q }, function(res, err)
      if err then return notify(err, vim.log.levels.ERROR) end
      local items = {}
      for _, s in ipairs(res or {}) do table.insert(items, sym_item(s)) end
      pick("treefx: " .. q, items)
    end)
  end
  if query and query ~= "" then go(query) else vim.ui.input({ prompt = "Symbol: " }, go) end
end

--- Jump to the definition of the symbol under the cursor.
function M.definition()
  local t, err = cursor_target()
  if not t then return notify(err, vim.log.levels.WARN) end
  run_json({ "symbol", "--jump", t }, function(sym, e)
    if e then return notify(e, vim.log.levels.ERROR) end
    M.jump(sym.abs_path, sym.line)
  end)
end

--- Like F12 in VS Code: on a call (or any use) jump to the definition; on the
--- definition itself list where it is used.
function M.go()
  local t, err = cursor_target()
  if not t then return notify(err, vim.log.levels.WARN) end
  local here = vim.fn.fnamemodify(vim.api.nvim_buf_get_name(0), ":p")
  local row = vim.api.nvim_win_get_cursor(0)[1]
  run_json({ "symbol", "--jump", t }, function(sym, e)
    if e then return notify(e, vim.log.levels.ERROR) end
    if sym.abs_path and vim.fn.fnamemodify(sym.abs_path, ":p") == here and sym.line == row then
      return M.relation("usages")
    end
    M.jump(sym.abs_path, sym.line)
  end)
end

--- Documentation of the name under the cursor, from the language server (`treefx lsp on`),
--- in a floating window. For library calls (C#) that have no definition in the index.
function M.docs()
  local t, err = cursor_target()
  if not t then return notify(err, vim.log.levels.WARN) end
  run_json({ "docs", t }, function(res, e)
    if e then return notify(e, vim.log.levels.ERROR) end
    if not res.text or res.text == "" then return notify("no documentation from the language server") end
    vim.lsp.util.open_floating_preview(vim.split(res.text, "\n", { plain = true }), "markdown", { border = "rounded", max_width = 90, max_height = 25 })
  end)
end

local relation_titles = {
  callers = "callers of", calls = "callees of", usages = "usages of",
  allocs = "allocations of", impls = "implementations of",
}

--- Relations of the symbol under the cursor: callers | calls | usages | allocs | impls.
--- opts.quickfix sends results to the quickfix list instead of a picker.
function M.relation(kind, opts)
  opts = opts or {}
  local t, err = cursor_target()
  if not t then return notify(err, vim.log.levels.WARN) end
  local args = { kind, t }
  if kind == "callers" or kind == "calls" then vim.list_extend(args, { "--depth", tostring(M.config.depth) }) end
  run_json(args, function(res, e)
    if e then return notify(e, vim.log.levels.ERROR) end
    local items = {}
    local jump_to_site = (kind == "callers" or kind == "usages" or kind == "allocs")
    for _, r in ipairs(res.results or {}) do
      local s = r.symbol
      local path, line = s.abs_path, s.line
      if jump_to_site and r.abs and r.abs ~= "" then path, line = r.abs, r.line end
      table.insert(items, make_item(s.kind, sym_label(s), vim.fn.fnamemodify(path or "", ":~:."), line, path, r.ambiguous and true or false))
    end
    local title = string.format("%s %s", relation_titles[kind], sym_label(res.target))
    if opts.quickfix then
      if #items == 0 then return notify("no results for " .. title) end
      return to_quickfix(title, items)
    end
    pick(title, items)
  end)
end

--- Open the call graph for the cursor line in the browser (needs `treefx serve`).
function M.graph()
  local name = vim.api.nvim_buf_get_name(0)
  if name == "" then return notify("buffer has no file", vim.log.levels.WARN) end
  run_json({ "locate", vim.fn.fnamemodify(name, ":p") }, function(loc, err)
    if err then return notify(err, vim.log.levels.ERROR) end
    local line = vim.api.nvim_win_get_cursor(0)[1]
    local url = string.format("%s/#%s/%s:%d!g", M.config.web_url, loc.repo, loc.path, line)
    local ok, e = vim.ui.open(url)
    if not ok then notify("cannot open browser: " .. tostring(e) .. "\n" .. url, vim.log.levels.WARN) end
  end)
end

--- Open the treefx TUI at the cursor in a terminal split.
function M.tui()
  local t = cursor_target()
  local cmd = base_cmd({ "tui" })
  if t then table.insert(cmd, t) end
  vim.cmd("botright 20split")
  vim.fn.jobstart(cmd, { term = true })
  vim.cmd("startinsert")
end

--- Ask the language server about the unsettled references ("?") of the current file.
--- It must be switched on first: `treefx lsp on <language>`.
function M.enrich()
  local name = vim.api.nvim_buf_get_name(0)
  if name == "" then return notify("buffer has no file", vim.log.levels.WARN) end
  if vim.bo.modified then notify("buffer has unsaved changes; the index only sees the saved file", vim.log.levels.WARN) end
  notify("asking the language server (the first time it loads the project)...")
  run_json({ "enrich", "--force", vim.fn.fnamemodify(name, ":p") }, function(st, err)
    if err then return notify(err, vim.log.levels.ERROR) end
    local msg = string.format("%d asked: %d resolved, %d in libraries, %d unknown", st.asked or 0, st.resolved or 0, st.external or 0, st.unknown or 0)
    if st.error and st.error ~= vim.NIL then notify(msg .. " (" .. st.error .. ")", vim.log.levels.WARN) else notify(msg) end
  end)
end

--- Track the repository containing the current file (or cwd) with the tfx index server.
function M.track(path)
  path = path and path ~= "" and path or vim.fn.getcwd()
  vim.system(base_cmd({ "track", path }), { text = true }, function(res)
    vim.schedule(function()
      if res.code == 0 then notify("tracking " .. path) else notify(vim.trim(res.stderr or ""), vim.log.levels.ERROR) end
    end)
  end)
end

return M
