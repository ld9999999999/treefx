'use strict';
// treefx web UI: file tree, source viewer, call graph. No build step, no deps.

const $ = (s) => document.querySelector(s);
const el = (tag, cls, text) => { const e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; };
const store = {
  get(k) { try { return localStorage.getItem('treefx.' + k); } catch { return null; } },
  set(k, v) { try { localStorage.setItem('treefx.' + k, v); } catch { /* private mode */ } },
};
const state = {
  repo: '', repos: [], files: [], file: null, sel: null, lineInfo: null, target: null,
  graph: null, // {focus, nodes: Map, edges: [], levels: Map}
  openDirs: new Set(), picked: null,
  opts: loadOpts(), // {tests, os}: sent with every query
};

function loadOpts() {
  let o = {}; try { o = JSON.parse(store.get('opts') || '{}'); } catch { /* ignore */ }
  return { tests: !!o.tests, os: typeof o.os === 'string' ? o.os : '' };
}

async function api(path, params) {
  const p = new URLSearchParams(params || {});
  if (state.opts.tests) p.set('tests', '1');
  if (state.opts.os) p.set('os', state.opts.os);
  const qs = p.toString();
  const url = '/api/' + path + (qs ? '?' + qs : '');
  const r = await fetch(url);
  const body = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(body.error || r.statusText);
  return body;
}
function toast(msg, ms = 2500) {
  const t = $('#toast'); t.textContent = msg; t.hidden = false;
  clearTimeout(toast.t); toast.t = setTimeout(() => { t.hidden = true; }, ms);
}
const fail = (e) => {
  const st = state.startup;
  if (st && !(st.phase === 'ready' && st.ready)) return toast('The index server is still starting — try again in a moment', 4000);
  toast('Error: ' + e.message, 5000);
};
const label = (n) => (n.container && !n.name.includes(n.container) ? n.container + '.' : '') + n.name;
// Where a symbol lives, most specific last: `Cosineq.Fabric.RpcClient`.
const scope = (n) => [n.namespace, n.container].filter(Boolean).join('.');
// A short note for symbols that are not plain production code.
const badge = (n) => n.test ? 'test' : (n.platform || '');

// ---- repos & tree --------------------------------------------------------
const sleep = (ms) => new Promise(r => setTimeout(r, ms));

// The server listens before the index server is up. Show what it is doing,
// and while repositories are still being indexed say how far along they are.
async function showBanner() {
  const b = $('#banner');
  let st = null;
  try { st = await api('status'); } catch { /* treefx itself unreachable */ }
  state.startup = st;
  if (!st || (st.phase === 'ready' && st.ready)) {
    // Up. Is a repository still being indexed?
    let busy = [];
    try { busy = (await api('repos')).filter(r => r.pending > 0); } catch { /* keep banner as is */ }
    if (!busy.length) { b.hidden = true; return st; }
    const left = busy.reduce((n, r) => n + r.pending, 0);
    b.className = '';
    b.textContent = `Indexing ${busy.map(r => r.id).join(', ')}: ${left.toLocaleString()} files left — results cover what is indexed so far; the file you open is indexed first`;
    b.hidden = false;
    return st;
  }
  const secs = st.seconds ? ` (${st.seconds}s)` : '';
  b.className = st.phase === 'error' ? 'err' : '';
  b.textContent = st.phase === 'error'
    ? 'Index server failed to start: ' + st.message
    : (st.message || 'Starting the index server…') + secs;
  b.hidden = false;
  return st;
}

async function loadRepos() {
  const repos = await api('repos');
  const sel = $('#repo');
  const have = new Set([...sel.options].map(o => o.value));
  // SDK sources are only visited by jumping to a definition: they are not in the list.
  for (const r of repos) if (!r.sdk && !have.has(r.id)) { const o = el('option', '', r.id); o.value = r.id; sel.append(o); }
  state.repos = repos;
  return repos;
}

async function init() {
  const sel = $('#repo');
  sel.onchange = () => loadRepo(sel.value);
  // Wait for the index server, retrying quietly.
  for (;;) {
    try { await loadRepos(); if (state.repos.length) break; } catch { /* not up yet */ }
    const st = await showBanner();
    if (st && st.phase === 'error') return;
    if (st && st.phase === 'ready' && st.ready && !state.repos.length) {
      $('#status').textContent = 'No repositories tracked. Run: treefx track <path>'; return;
    }
    $('#status').textContent = 'waiting for the index server…';
    await sleep(3000);
  }
  const h = parseHash();
  curHash = location.hash;
  await loadRepo(h && state.repos.some(r => r.id === h.repo) ? h.repo : (state.repos.find(r => !r.sdk) || state.repos[0]).id, !h);
  if (h) {
    await openFile(h.path, h.line, { nohash: true });
    if (h.line && h.graph) await showGraph();
  }
  startEvents();
  watchProgress();
}

// Keep the repo list, counts and file tree fresh while the index server is still
// indexing, so queries become available progressively.
async function watchProgress() {
  let stable = 0, last = '';
  while (stable < 3) {
    const st = await showBanner();
    try {
      await loadRepos();
      const r = state.repos.find(r => r.id === state.repo);
      const sig = state.repos.map(r => r.id + ':' + r.files + ':' + r.nodes + ':' + r.edges).join(',');
      if (sig !== last) {
        last = sig; stable = 0;
        if (r) { try { state.files = await api('files', { repo: state.repo }); renderTree(); } catch {} }
        $('#status').textContent = r ? `${state.files.length} files · ${r.nodes} symbols` : '';
      } else if (st && st.phase === 'ready' && st.ready && !state.repos.some(r => r.pending > 0)) stable++;
    } catch { /* server busy: keep waiting */ }
    await sleep(4000);
  }
  $('#banner').hidden = true;
}

async function loadRepo(id, quiet) {
  state.repo = id;
  const sel = $('#repo');
  if (![...sel.options].some(o => o.value === id)) { const o = el('option', '', id + ' (SDK)'); o.value = id; sel.append(o); } // reached by a jump
  sel.value = id;
  try { state.files = await api('files', { repo: id }); } catch (e) { return fail(e); }
  const r = state.repos.find(r => r.id === id);
  $('#status').textContent = r ? `${state.files.length} files · ${r.nodes} symbols` : '';
  renderTree();
}

function buildTree(files) {
  const root = { dirs: new Map(), files: [] };
  for (const f of files) {
    const parts = f.path.split('/'); let d = root;
    for (let i = 0; i < parts.length - 1; i++) {
      if (!d.dirs.has(parts[i])) d.dirs.set(parts[i], { dirs: new Map(), files: [] });
      d = d.dirs.get(parts[i]);
    }
    d.files.push({ name: parts[parts.length - 1], path: f.path });
  }
  return root;
}

function renderTree() {
  const host = $('#tree'); host.textContent = '';
  const filter = $('#ffilter').value.trim().toLowerCase();
  if (filter) {
    const hits = state.files.filter(f => f.path.toLowerCase().includes(filter)).slice(0, 300);
    for (const f of hits) host.append(fileNode(f.path, f.path));
    return;
  }
  const draw = (dir, prefix, parent) => {
    for (const [name, sub] of [...dir.dirs].sort((a, b) => a[0].localeCompare(b[0]))) {
      const full = prefix + name; const open = state.openDirs.has(full);
      const n = el('div', 'node'); n.append(el('span', 'ic', open ? '▾' : '▸'), name + '/');
      n.onclick = () => { open ? state.openDirs.delete(full) : state.openDirs.add(full); renderTree(); };
      parent.append(n);
      if (open) { const c = el('div', 'children'); parent.append(c); draw(sub, full + '/', c); }
    }
    for (const f of dir.files.sort((a, b) => a.name.localeCompare(b.name))) parent.append(fileNode(f.name, f.path));
  };
  draw(buildTree(state.files), '', host);
}

function fileNode(text, path) {
  const n = el('div', 'node' + (state.file && state.file.path === path ? ' sel' : ''));
  n.append(el('span', 'ic', '·'), text); n.title = path; n.dataset.path = path;
  n.onclick = () => openFile(path);
  return n;
}

function revealPath(path) {
  const parts = path.split('/'); let acc = '';
  for (let i = 0; i < parts.length - 1; i++) { acc += (i ? '/' : '') + parts[i]; state.openDirs.add(acc); }
}

// ---- source viewer -------------------------------------------------------
const KW = new Set(('func function def class struct type interface enum trait impl fn let var const val mut pub public private protected static final abstract ' +
  'return if else elif for while do switch case default break continue go defer select chan map range import from package module use as new delete ' +
  'try catch except finally throw throws raise with yield async await in is not and or null nil None true false self this super void int string bool float ' +
  'char long double byte uint int32 int64 uint32 uint64 error any extends implements override virtual namespace using').split(' '));
const COMMENT = { hash: ['py', 'rb', 'sh', 'bash', 'yaml', 'yml', 'toml', 'r', 'pl'], dash: ['lua', 'sql', 'hs'] };
function commentMarker(path) {
  const ext = path.split('.').pop();
  if (COMMENT.hash.includes(ext)) return '#';
  if (COMMENT.dash.includes(ext)) return '--';
  if (['json', 'md', 'txt'].includes(ext)) return null;
  return '//';
}

// Highlights one line; returns a DocumentFragment. `block` carries /* */ state.
function highlight(line, marker, st) {
  const f = document.createDocumentFragment();
  const push = (cls, txt) => { if (!txt) return; if (!cls) f.append(txt); else f.append(el('span', cls, txt)); };
  let i = 0;
  const words = (txt) => { // identifiers become spans so clicks can pick a word
    const re = /[A-Za-z_][A-Za-z0-9_]*|\d[\w.]*|[^A-Za-z0-9_]+/g; let m;
    while ((m = re.exec(txt))) {
      const w = m[0];
      if (/^[A-Za-z_]/.test(w)) { const s = el('span', KW.has(w) ? 'w k' : 'w', w); f.append(s); }
      else if (/^\d/.test(w)) push('d', w); else f.append(w);
    }
  };
  while (i < line.length) {
    if (st.block) {
      const e = line.indexOf('*/', i);
      if (e < 0) { push('c', line.slice(i)); return f; }
      push('c', line.slice(i, e + 2)); i = e + 2; st.block = false; continue;
    }
    const rest = line.slice(i);
    let nextSpecial = -1;
    for (let j = i; j < line.length; j++) {
      const c = line[j];
      if (c === '"' || c === "'" || c === '`') { nextSpecial = j; break; }
      if (marker && line.startsWith(marker, j)) { nextSpecial = j; break; }
      if (marker === '//' && line.startsWith('/*', j)) { nextSpecial = j; break; }
    }
    if (nextSpecial < 0) { words(rest); break; }
    words(line.slice(i, nextSpecial)); i = nextSpecial;
    if (marker === '//' && line.startsWith('/*', i)) { st.block = true; push('c', '/*'); i += 2; continue; }
    if (marker && line.startsWith(marker, i)) { push('c', line.slice(i)); break; }
    const q = line[i]; let j = i + 1;
    while (j < line.length && line[j] !== q) { if (line[j] === '\\') j++; j++; }
    push('s', line.slice(i, j + 1)); i = j + 1;
  }
  return f;
}

async function openFile(path, line, opts = {}) {
  let f;
  try { f = await api('file', { repo: state.repo, path }); } catch (e) { return fail(e); }
  if (!opts.keep) api('open', { repo: state.repo, path }).catch(() => {});
  const keepSel = opts.keep && state.sel;
  // Every jump or opened file is a history entry, so the browser's Back returns to the previous spot.
  if (!opts.keep && !opts.nohash) setHash(`#${state.repo}/${path}${line ? ':' + line : ''}`, true);
  state.file = f; if (!keepSel) { state.sel = null; state.lineInfo = null; state.target = null; }
  revealPath(path); renderTree();
  $('#filepath').textContent = `${state.repo}/${path}`; $('#filepath').title = path;
  renderCode(); updateTargetBar();
  if (line) await selectLine(line, null, { scroll: true });
  else if (keepSel) await selectLine(state.sel.line, state.sel.word, { quiet: true });
}

function renderCode() {
  const host = $('#code'); const top = host.scrollTop; host.textContent = '';
  const lines = state.file.content.split('\n');
  if (lines.length && lines[lines.length - 1] === '') lines.pop();
  const marker = commentMarker(state.file.path); const st = { block: false };
  const frag = document.createDocumentFragment();
  lines.forEach((text, i) => {
    const n = i + 1;
    const row = el('div', 'row'); row.dataset.n = n;
    const num = el('span', 'n', String(n));
    const mark = el('span', 'm', state.file.calls[n] ? '•' : '');
    if (state.file.calls[n]) mark.title = state.file.calls[n].map(c => c.name).join(', ');
    const t = el('span', 't'); t.append(highlight(text, marker, st)); if (!text) t.append(' ');
    row.append(num, mark, t); frag.append(row);
  });
  host.append(frag); host.scrollTop = top;
  runFind(false);
}

// ---- find in the open file ---------------------------------------------
// Not case-sensitive, matches anywhere in a line (so a symbol name is found inside
// longer names too). Matches are painted with the CSS Highlight API, which leaves the
// per-word spans alone; without it, whole rows are shaded instead.
const find = { q: '', hits: [], cur: -1 };
function rangeAt(root, s, e) {
  const w = document.createTreeWalker(root, NodeFilter.SHOW_TEXT); const r = document.createRange();
  let pos = 0, started = false, node;
  while ((node = w.nextNode())) {
    const len = node.nodeValue.length;
    if (!started && s < pos + len) { r.setStart(node, s - pos); started = true; }
    if (started && e <= pos + len) { r.setEnd(node, e - pos); return r; }
    pos += len;
  }
  return null;
}
function paintFind() {
  const input = $('#cfind'), count = $('#cfcount');
  document.querySelectorAll('.row.found').forEach(r => r.classList.remove('found'));
  if (window.CSS && CSS.highlights) { CSS.highlights.delete('find'); CSS.highlights.delete('find-cur'); }
  input.classList.toggle('none', !!find.q && !find.hits.length && !!state.file);
  count.textContent = !find.q ? '' : !find.hits.length ? 'no matches' : `${find.cur + 1} / ${find.hits.length}${find.hits.length >= 2000 ? '+' : ''}`;
  if (!find.q || !find.hits.length) return;
  if (window.CSS && CSS.highlights && window.Highlight) {
    const all = [], cur = [];
    find.hits.forEach((h, i) => {
      const row = $(`.row[data-n="${h.line}"] .t`); if (!row) return;
      const r = rangeAt(row, h.col, h.col + find.q.length); if (r) (i === find.cur ? cur : all).push(r);
    });
    CSS.highlights.set('find', new Highlight(...all));
    CSS.highlights.set('find-cur', new Highlight(...cur));
  } else {
    for (const h of find.hits) $(`.row[data-n="${h.line}"]`)?.classList.add('found');
  }
}
// Search the open file. `go`: move to a match (the first one at or after the selected line).
function runFind(go) {
  find.q = $('#cfind').value.toLowerCase(); find.hits = [];
  if (find.q && state.file) {
    const lines = state.file.content.split('\n');
    for (let i = 0; i < lines.length && find.hits.length < 2000; i++) {
      const low = lines[i].toLowerCase(); let c = low.indexOf(find.q);
      while (c >= 0 && find.hits.length < 2000) { find.hits.push({ line: i + 1, col: c }); c = low.indexOf(find.q, c + find.q.length); }
    }
  }
  if (go) { const from = state.sel ? state.sel.line : 1; const k = find.hits.findIndex(h => h.line >= from); find.cur = find.hits.length ? (k < 0 ? 0 : k) : -1; }
  else find.cur = Math.min(find.cur, find.hits.length - 1);
  if (find.hits.length && find.cur < 0) find.cur = 0;
  paintFind();
  if (go) showFind();
}
function showFind() {
  const h = find.hits[find.cur]; if (!h) return;
  $(`.row[data-n="${h.line}"]`)?.scrollIntoView({ block: 'center' });
}
function stepFind(d) {
  if (!find.hits.length) return;
  find.cur = (find.cur + d + find.hits.length) % find.hits.length; paintFind(); showFind();
}
$('#cfind').addEventListener('input', () => runFind(true));
$('#cfind').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') { e.preventDefault(); stepFind(e.shiftKey ? -1 : 1); }
  else if (e.key === 'Escape') { e.target.value = ''; runFind(false); e.target.blur(); e.stopPropagation(); }
});
$('#cfnext').onclick = () => stepFind(1);
$('#cfprev').onclick = () => stepFind(-1);

$('#code').addEventListener('click', (ev) => {
  const row = ev.target.closest('.row'); if (!row) return;
  const w = ev.target.closest('.w');
  if ((ev.ctrlKey || ev.metaKey) && w) { ev.preventDefault(); jumpToDefinition(+row.dataset.n, w.textContent, w); return; }
  selectLine(+row.dataset.n, w ? w.textContent : null, { target: w });
});
$('#code').addEventListener('dblclick', (ev) => {
  const row = ev.target.closest('.row'); if (!row) return;
  // Resolve the identifier under the pointer now; the click handlers' lookups may still be running.
  const w = ev.target.closest('.w');
  selectLine(+row.dataset.n, w ? w.textContent : null, { target: w, show: true });
});

// Go to definition (Ctrl/Cmd+click on a word, or F12 on the selected one): the definition the
// index found, else one in the language's SDK sources (`thread.create` -> core/thread). On the
// definition itself, where it is used. SDK sources show up only here, not in searches or graphs.
async function jumpToDefinition(n, word, target) {
  await selectLine(n, word, { target, quiet: true });
  const li = state.lineInfo;
  if (!li || !word) { toast('Select a word first (click it)', 2000); return; }
  const hit = (li.refs || []).find(r => r.name === word) || (li.sdk_refs || []).find(r => r.name === word);
  if (hit) { await goTo(hit); return; }
  const def = (li.chain || []).find(c => c.name === word && c.line === n);
  if (def) {
    try { const r = await api('usages', { id: def.id }); showDrawer(`Usages of ${label(def)} (${r.refs.length})`, r.refs); if (!r.refs.length) toast(`No usages found for ${label(def)}`); }
    catch (e) { fail(e); }
    return;
  }
  // A library call of a language that has a language server (C#): show its documentation.
  if (await showDocs(n, word, target)) return;
  toast(`No definition found for "${word}"`, 2500);
}

// What the language server says about a name (signature and doc comment) in a popup.
// Returns false when there is no language server for the file or it knows nothing.
async function showDocs(n, word, target) {
  closeDocs();
  if (!state.file || !target) return false;
  const row = target.closest('.row'); if (!row) return false;
  const rg = document.createRange(); rg.setStart(row.querySelector('.t'), 0); rg.setEnd(target, 0);
  const col = rg.toString().length;
  let text;
  try {
    const r = await fetch('/api/hover?' + new URLSearchParams({ repo: state.repo, path: state.file.path, line: n, col }), { method: 'POST' });
    const body = await r.json().catch(() => ({}));
    if (!r.ok) { toast(String(body.error || r.statusText).replace(/^treefx: /, ''), 4500); return true; }
    text = body.text;
  } catch (e) { toast(String(e.message || e), 4000); return true; }
  if (!text) return false;
  const d = $('#doc'); d.textContent = '';
  const x = el('span', 'dx', '✕'); x.onclick = closeDocs; d.append(x);
  d.append(el('div', 'dh', word));
  d.append(document.createTextNode(text.replace(/^```\w*\n?/gm, '').replace(/```$/gm, '').replace(/^---$/gm, "").replace(/\n{3,}/g, '\n\n').trim()));
  d.hidden = false;
  const b = target.getBoundingClientRect();
  d.style.left = Math.max(8, Math.min(b.left, innerWidth - d.offsetWidth - 8)) + 'px';
  d.style.top = (b.bottom + 6 + d.offsetHeight > innerHeight ? Math.max(8, b.top - d.offsetHeight - 6) : b.bottom + 6) + 'px';
  return true;
}
function closeDocs() { const d = $('#doc'); if (d) d.hidden = true; }
document.addEventListener('keydown', (e) => { if (e.key === 'Escape') closeDocs(); });
document.addEventListener('mousedown', (e) => { if (!e.target.closest('#doc')) closeDocs(); });

async function selectLine(n, word, opts = {}) {
  state.sel = { line: n, word: word || null };
  document.querySelectorAll('.row.sel').forEach(r => r.classList.remove('sel'));
  document.querySelectorAll('.w.target').forEach(w => w.classList.remove('target'));
  const row = $(`.row[data-n="${n}"]`);
  if (row) { row.classList.add('sel'); if (opts.scroll) row.scrollIntoView({ block: 'center' }); }
  if (opts.target) opts.target.classList.add('target');
  setHash(`#${state.repo}/${state.file.path}:${n}`, false); // clicking lines within a file does not fill the history
  try { state.lineInfo = await api('line', { repo: state.repo, path: state.file.path, line: n }); }
  catch (e) { state.lineInfo = null; if (!opts.quiet) fail(e); }
  // Preferred target: the clicked word if it names a reference/definition on this line, else the enclosing symbol.
  state.target = pickTarget(word);
  updateTargetBar();
  if (opts.show) {
    // Say so when the word is not a known symbol, instead of silently graphing something else.
    if (word && /^[A-Za-z_]\w*$/.test(word) && (!state.target || state.target.name !== word) && !state.lineInfo?.chain?.some(c => c.name === word)) {
      const busy = !$('#banner').hidden && /Indexing/.test($('#banner').textContent);
      // Double-clicking a library name the SDK sources define is a jump to its definition
      // (the graph has nothing to draw for it).
      const sdk = (state.lineInfo?.sdk_refs || []).find(r => r.name === word);
      if (sdk) { goTo(sdk); return; }
      toast(`"${word}" is not an indexed symbol here` + (busy ? ' — indexing is still running, try again shortly' : ' (a variable, a library name, or defined outside the index; Definition / F12 also asks the language server)'), 4000);
    }
    showGraph();
  }
}

function pickTarget(word) {
  const li = state.lineInfo; if (!li) return null;
  const cands = [...(li.refs || []), ...(li.chain || [])];
  if (word) { const hit = cands.find(c => c.name === word); if (hit) return hit; }
  return li.enclosing || (li.refs && li.refs[0]) || null;
}

function updateTargetBar() {
  const info = $('#selinfo'), chips = $('#chips'); chips.textContent = '';
  const li = state.lineInfo;
  if (!state.sel) { info.textContent = 'Click a line, then Display graph'; $('#show').disabled = true; $('#def').disabled = true; return; }
  info.textContent = `Line ${state.sel.line}`;
  const add = (sym, prefix) => {
    const c = el('span', 'chip' + (state.target && state.target.id === sym.id ? ' on' : ''));
    c.append(prefix + ' ' + label(sym)); c.append(el('small', '', sym.kind));
    if (sym.ambiguous) { c.classList.add('amb'); c.append(el('small', 'q', '?')); }
    c.title = `${scope(sym) ? scope(sym) + '.' : ''}${sym.name}\n${sym.id}${sym.ambiguous ? '\nambiguous: this name matched several definitions on this line' : ''}`; c.onclick = () => { state.target = sym; updateTargetBar(); };
    chips.append(c);
  };
  if (li) {
    const seen = new Set();
    if (li.enclosing) { add(li.enclosing, 'in'); seen.add(li.enclosing.id); }
    for (const r of li.refs || []) if (!seen.has(r.id)) { add(r, '→'); seen.add(r.id); }
  }
  $('#show').disabled = !state.target;
  $('#def').disabled = !(state.sel && state.sel.word);
}
$('#show').onclick = () => showGraph();
$('#def').onclick = () => { if (state.sel && state.sel.word) jumpToDefinition(state.sel.line, state.sel.word, document.querySelector('.w.target')); };

// ---- graph state ---------------------------------------------------------
function newGraph(g) {
  state.graph = { focus: g.focus, nodes: new Map(), edges: [], levels: new Map(), edgeKeys: new Set(), hlLine: null };
  mergeGraph(g, 0);
}
function mergeGraph(g, baseLevel) {
  const G = state.graph;
  for (const n of g.nodes) {
    if (!G.nodes.has(n.id)) G.nodes.set(n.id, n);
    if (!G.levels.has(n.id)) G.levels.set(n.id, baseLevel + (g.levels[n.id] || 0));
  }
  for (const e of g.edges) {
    const k = `${e.from}|${e.to}|${e.kind}|${e.line}`;
    if (!G.edgeKeys.has(k)) { G.edgeKeys.add(k); G.edges.push(e); }
  }
}

async function showGraph(sym) {
  sym = sym || state.target; if (!sym) return;
  const up = +$('#up').value, down = +$('#down').value;
  let g;
  try { g = await api('graph', { id: sym.id, up, down }); } catch (e) { return fail(e); }
  newGraph(g);
  state.graph.hlFile = state.file ? state.file.path : null;
  state.graph.hlLine = state.sel ? state.sel.line : null;
  state.picked = null; closeMenu(); closeDrawer();
  $('#graphtitle').textContent = `${label(sym)} · ${sym.kind}`;
  $('#graphtitle').title = `${scope(sym) ? scope(sym) + '.' : ''}${sym.name}\n${sym.path}:${sym.line}`;
  if (g.truncated) toast('Graph truncated: some callers/callees are not shown', 4000);
  else if (g.caveat) toast(/name-only/.test(g.caveat) ? 'Low confidence: some matches are by name only' : 'Note: ' + g.caveat.slice(0, 120), 4000);
  renderGraph(true);
}

// Expand the graph around one node: callers, callees, usages, allocations, implementations.
async function expand(node, what) {
  closeMenu();
  const lvl = state.graph.levels.get(node.id) || 0;
  try {
    if (what === 'callers' || what === 'callees') {
      const g = await api('graph', { id: node.id, up: what === 'callers' ? 1 : 0, down: what === 'callees' ? 1 : 0 });
      const before = state.graph.nodes.size;
      mergeGraph(g, lvl);
      if (state.graph.nodes.size === before) toast(`No new ${what} for ${label(node)}`);
    } else {
      const ep = { usages: 'usages', allocations: 'allocations', implementations: 'implementations' }[what];
      const r = await api(ep, { id: node.id });
      mergeGraph(r.graph, lvl);
      showDrawer(`${what[0].toUpperCase() + what.slice(1)} of ${label(node)} (${r.refs.length})`, r.refs);
      if (!r.refs.length) toast(`No ${what} found for ${label(node)}`);
    }
  } catch (e) { return fail(e); }
  renderGraph(false);
}

// ---- graph rendering -----------------------------------------------------
const NH = 58, GX = 96, GY = 26, NWMIN = 150, NWMAX = 520, PADX = 14;
let view = { x: 0, y: 0, k: 1 };
const SVGNS = 'http://www.w3.org/2000/svg';
const sv = (tag, attrs = {}, text) => { const e = document.createElementNS(SVGNS, tag); for (const k in attrs) e.setAttribute(k, attrs[k]); if (text != null) e.textContent = text; return e; };
const kindClass = (k) => /interface|trait|protocol/.test(k) ? 'k-if' : /type|class|struct|enum|record/.test(k) ? 'k-ty' : /func|method|constructor|closure|lambda|property/.test(k) ? 'k-fn' : 'k-var';

// Text is monospace, so a width is a character count times one measured width.
const charW = (() => {
  let w = null;
  return () => {
    if (w) return w;
    const mono = getComputedStyle(document.documentElement).getPropertyValue('--mono') || 'monospace';
    const ctx = document.createElement('canvas').getContext('2d');
    const m = (font) => { ctx.font = font + ' ' + mono; return ctx.measureText('0'.repeat(40)).width / 40 || 7; };
    return (w = { nm: m('600 12.5px'), sm: m('10.5px'), bd: m('9.5px') });
  };
})();
// Cut to `n` characters with an ellipsis, keeping the start or (tail) the end.
const cut = (s, n, tail) => n < 2 ? '' : s.length <= n ? s : tail ? '…' + s.slice(s.length - (n - 1)) : s.slice(0, n - 1) + '…';

// What a node says, line by line.
function nodeText(n) {
  return {
    name: n.name,
    ctx: scope(n) || n.kind,
    sub: `${n.path}:${n.line}`,
    badge: badge(n),
  };
}

// Columns are as wide as their longest text (within limits), so a long
// namespace or name is read in full instead of being cut to a fixed width.
function layout() {
  const G = state.graph, cols = new Map(), cw = charW();
  for (const n of G.nodes.values()) {
    const l = G.levels.get(n.id); if (!cols.has(l)) cols.set(l, []);
    cols.get(l).push(n);
  }
  const pos = new Map();
  let x = 0;
  for (const l of [...cols.keys()].sort((a, b) => a - b)) {
    const ns = cols.get(l);
    ns.sort((a, b) => (a.path + a.line).localeCompare(b.path + b.line));
    const texts = ns.map(nodeText);
    // The name and the class decide the width. A long namespace or path is cut
    // from its start (its end is the useful part), so it never widens the column.
    const want = ns.map((n, i) => 2 * PADX + Math.max(
      texts[i].name.length * cw.nm + (texts[i].badge ? texts[i].badge.length * cw.bd + 22 : 0),
      Math.min((n.container || n.kind).length, 40) * cw.sm,
      Math.min(texts[i].sub.length, 34) * cw.sm));
    const w = Math.round(Math.min(NWMAX, Math.max(NWMIN, ...want)));
    ns.forEach((n, i) => pos.set(n.id, { x, y: i * (NH + GY), w, t: texts[i] }));
    x += w + GX;
  }
  spread(cols, pos);
  return pos;
}

// Vertical placement, as a tree grown from the focus to each side. Every node
// hangs off the nearer node it is connected to and gets a band of rows as tall as
// the leaves below it; it sits level with the middle of that band. So a graph that
// branches fans out, each branch in its own band and none of them squeezed towards
// the middle. Nodes that are reached from several places stay with the first one
// (their other edges are drawn across).
function spread(cols, pos) {
  const G = state.graph, step = NH + GY, f = G.levels.get(G.focus) ?? 0;
  const nb = new Map();
  for (const n of G.nodes.values()) nb.set(n.id, []);
  for (const e of G.edges) {
    if (e.from === e.to || !nb.has(e.from) || !nb.has(e.to)) continue;
    nb.get(e.from).push(e.to); nb.get(e.to).push(e.from);
  }
  const dist = (id) => Math.abs(G.levels.get(id) - f);
  // Where a node stood when its column was filled: the order inside a family.
  const rank = new Map([...pos].sort((a, b) => a[1].x - b[1].x || a[1].y - b[1].y).map(([id], i) => [id, i]));
  // The focus column (normally only the focus itself), stacked around the middle.
  const mid = [...G.nodes.values()].filter(n => G.levels.get(n.id) === f).sort((a, b) => rank.get(a.id) - rank.get(b.id));
  mid.forEach((n, i) => { pos.get(n.id).y = (i - (mid.length - 1) / 2) * step; });
  for (const side of [1, -1]) {
    const ns = [...G.nodes.values()].filter(n => Math.sign(G.levels.get(n.id) - f) === side);
    const kids = new Map(ns.map(n => [n.id, []])), roots = [];
    const byRank = (a, b) => rank.get(a) - rank.get(b);
    for (const n of ns) {
      const d = dist(n.id), near = nb.get(n.id).filter(m => kids.has(m) && dist(m) < d).sort(byRank);
      // Prefer the column right before this one; otherwise any nearer node.
      const par = near.find(m => dist(m) === d - 1) ?? near[0];
      (par ? kids.get(par) : roots).push(n.id);
    }
    let slot = 0;
    const place = (id) => {
      const k = kids.get(id).sort(byRank);
      if (!k.length) { pos.get(id).y = slot++ * step; return; }
      k.forEach(place);
      pos.get(id).y = (pos.get(k[0]).y + pos.get(k[k.length - 1]).y) / 2;
    };
    roots.sort(byRank).forEach(place);
    // Put the focus level with the middle of what it is directly connected to.
    if (roots.length) {
      const m = roots.reduce((t, id) => t + pos.get(id).y, 0) / roots.length;
      for (const n of ns) pos.get(n.id).y -= m;
    }
  }
}

function renderGraph(fit) {
  const G = state.graph, vp = $('#viewport'); vp.textContent = '';
  $('#empty').hidden = !!G;
  if (!G) return;
  const pos = layout();
  const edgeLayer = sv('g'), nodeLayer = sv('g'); vp.append(edgeLayer, nodeLayer);
  const hl = (e) => G.hlLine && e.line === G.hlLine && e.path === G.hlFile;
  // Several call sites between one pair of nodes collapse into one drawn edge.
  const groups = new Map();
  for (const e of G.edges) {
    const k = `${e.from}|${e.to}|${e.kind}`;
    if (!groups.has(k)) groups.set(k, { ...e, sites: [], hot: false, amb: null });
    const g = groups.get(k); g.sites.push(`${e.path}:${e.line}${e.ambiguous ? ' ?' : ''}`); g.hot = g.hot || hl(e);
    if (e.ambiguous && !g.amb) g.amb = e; // the site to ask about
  }
  // Draw highlighted edges last so they sit on top.
  const edges = [...groups.values()].sort((a, b) => a.hot - b.hot);
  // Where an edge meets a node: several edges on one side use different heights
  // (ordered by where the other end is, so they do not cross), not all the middle.
  const ports = new Map();
  const plug = (e, id, side, other) => { const k = id + side; if (!ports.has(k)) ports.set(k, []); ports.get(k).push({ e, other }); };
  for (const e of edges) {
    const a = pos.get(e.from), b = pos.get(e.to); if (!a || !b || e.from === e.to) continue;
    if (a.x < b.x) { plug(e, e.from, 'R', b.y); plug(e, e.to, 'L', a.y); }
    else if (a.x > b.x) { plug(e, e.from, 'L', b.y); plug(e, e.to, 'R', a.y); }
    else { plug(e, e.from, 'R', b.y); plug(e, e.to, 'R', a.y); }
  }
  for (const [k, list] of ports) {
    list.sort((p, q) => p.other - q.other);
    const m = list.length, span = Math.min(NH - 20, 8 * (m - 1)), y0 = NH / 2 - span / 2;
    list.forEach((p, i) => { (p.e.py ||= {})[k] = m === 1 ? NH / 2 : y0 + span * i / (m - 1); });
  }
  const py = (e, id, side) => (e.py && e.py[id + side]) ?? NH / 2;
  // Edges between the same two columns would all bend at the same x and run together.
  // Give each its own bend position; the order is the one that crosses least
  // (going down, the lower the start the earlier it bends; going up, the opposite).
  const lanes = new Map();
  for (const e of edges) {
    const a = pos.get(e.from), b = pos.get(e.to); if (!a || !b || a.x === b.x) continue;
    const y1 = a.y + py(e, e.from, a.x < b.x ? 'R' : 'L'), y2 = b.y + py(e, e.to, a.x < b.x ? 'L' : 'R');
    if (Math.abs(y2 - y1) < NH / 2) continue; // nearly straight
    const k = a.x + '>' + b.x + (y2 > y1 ? 'd' : 'u'); // one direction between two columns
    if (!lanes.has(k)) lanes.set(k, []);
    lanes.get(k).push({ e, y1, down: y2 > y1 });
  }
  for (const list of lanes.values()) {
    list.sort((p, q) => (p.down ? q.y1 - p.y1 : p.y1 - q.y1) || 0);
    list.forEach((l, i) => { l.e.lane = list.length === 1 ? 0.5 : 0.22 + 0.56 * i / (list.length - 1); });
  }
  for (const e of edges) {
    const a = pos.get(e.from), b = pos.get(e.to); if (!a || !b) continue;
    const hot = e.hot;
    const cls = 'gedge' + (hot ? ' hl' : '') + (e.kind !== 'calls' ? ' dash' : '') + (e.amb ? ' amb' : '');
    let d, mid;
    if (e.from === e.to) { d = `M${a.x + a.w} ${a.y + NH / 2} c 50 -10 50 ${NH + 10} 0 ${NH / 2 + 6}`; mid = [a.x + a.w + 38, a.y + NH / 2 + NH / 4 + 3]; }
    else if (a.x < b.x) { const x1 = a.x + a.w, y1 = a.y + py(e, e.from, 'R'), x2 = b.x, y2 = b.y + py(e, e.to, 'L'), mx = x1 + (x2 - x1) * (e.lane ?? 0.5); d = `M${x1} ${y1} C${mx} ${y1} ${mx} ${y2} ${x2} ${y2}`; mid = [mx, (y1 + y2) / 2]; }
    else if (a.x > b.x) { const x1 = a.x, y1 = a.y + py(e, e.from, 'L'), x2 = b.x + b.w, y2 = b.y + py(e, e.to, 'R'), mx = x1 + (x2 - x1) * (e.lane ?? 0.5); d = `M${x1} ${y1} C${mx} ${y1} ${mx} ${y2} ${x2} ${y2}`; mid = [mx, (y1 + y2) / 2]; }
    else { const x1 = a.x + a.w, y1 = a.y + py(e, e.from, 'R'), y2 = b.y + py(e, e.to, 'R'); d = `M${x1} ${y1} C${x1 + 70} ${y1} ${x1 + 70} ${y2} ${x1} ${y2}`; mid = [x1 + 52, (y1 + y2) / 2]; }
    const p = sv('path', { d, class: cls, 'data-from': e.from, 'data-to': e.to, 'marker-end': hot ? 'url(#arrow-hl)' : 'url(#arrow)' });
    p.append(sv('title', {}, `${e.kind}${e.amb ? ' (ambiguous: click ? for the candidates)' : ''}\n${e.sites.join('\n')}`));
    edgeLayer.append(p);
    if (e.amb) {
      // A "?" on the edge: this call matched several definitions and may not go here.
      const q = sv('g', { class: 'ambq', transform: `translate(${mid[0]},${mid[1]})` });
      q.append(sv('circle', { r: 9 }), sv('text', { 'text-anchor': 'middle', y: 4 }, '?'));
      q.append(sv('title', {}, 'Ambiguous call: several definitions match. Click to see them.'));
      q.onclick = (ev) => { ev.stopPropagation(); openAmbiguity(e.amb, ev); };
      edgeLayer.append(q);
    }
    if (e.kind !== 'calls' && a.x !== b.x) {
      edgeLayer.append(sv('text', { class: 'elabel', x: (a.x + a.w + b.x) / 2, y: (a.y + b.y + NH) / 2 - 4, 'text-anchor': 'middle' }, e.kind));
    }
  }
  for (const n of G.nodes.values()) {
    const p = pos.get(n.id); if (!p) continue;
    const g = sv('g', { class: 'gnode' + (n.id === G.focus ? ' focus' : '') + (state.picked === n.id ? ' picked' : ''), transform: `translate(${p.x},${p.y})`, 'data-id': n.id });
    const t = p.t, cw = charW(), inner = p.w - 2 * PADX;
    const bw = t.badge ? Math.min(t.badge.length, 16) * cw.bd + 12 : 0; // badge pill width
    g.append(sv('rect', { class: 'box', width: p.w, height: NH, rx: 8 }));
    g.append(sv('rect', { class: 'stripe ' + kindClass(n.kind), x: 0, y: 0, width: 5, height: NH, rx: 2 }));
    g.append(sv('text', { class: 'nm', x: PADX, y: 20 }, cut(t.name, Math.floor((inner - (bw ? bw + 6 : 0)) / cw.nm))));
    if (t.badge) {
      g.append(sv('rect', { class: 'pill', x: p.w - PADX - bw + 4, y: 8, width: bw, height: 16 }));
      g.append(sv('text', { class: 'badge', x: p.w - PADX - bw / 2 + 4, y: 19.5, 'text-anchor': 'middle' }, cut(t.badge, 16)));
    }
    g.append(sv('text', { class: 'ctx', x: PADX, y: 36 }, cut(t.ctx, Math.floor(inner / cw.sm), true)));
    g.append(sv('text', { class: 'sub', x: PADX, y: 50 }, cut(t.sub, Math.floor(inner / cw.sm), true)));
    g.append(sv('title', {}, `${n.kind} ${n.namespace ? n.namespace + ' · ' : ''}${label(n)}\n${n.path}:${n.line}${n.platform ? '\nplatform: ' + n.platform : ''}${n.test ? '\ntest code' : ''}${n.signature ? '\n' + n.signature : ''}`));
    g.onclick = (ev) => { ev.stopPropagation(); openMenu(n, ev); };
    g.ondblclick = (ev) => { ev.stopPropagation(); goTo(n); };
    nodeLayer.append(g);
  }
  applyGraphFilter();
  if (fit) fitView(pos);
  applyView();
}

// Name filter of the graph: matching nodes are highlighted, the others dulled (and
// edges that touch no match). Not case-sensitive; empty shows everything normally.
function applyGraphFilter() {
  const q = ($('#gfilter').value || '').trim().toLowerCase(), G = state.graph;
  const hit = new Set();
  if (q && G) for (const n of G.nodes.values()) if (label(n).toLowerCase().includes(q)) hit.add(n.id);
  document.querySelectorAll('#viewport .gnode').forEach(g => {
    const on = !!q && hit.has(g.getAttribute('data-id'));
    g.classList.toggle('match', on);
    g.classList.toggle('dim', !!q && !on);
  });
  document.querySelectorAll('#viewport .gedge').forEach(e => {
    e.classList.toggle('dim', !!q && !hit.has(e.getAttribute('data-from')) && !hit.has(e.getAttribute('data-to')));
  });
  $('#gfilter').classList.toggle('none', !!q && !!G && !hit.size);
}
$('#gfilter').addEventListener('input', applyGraphFilter);
$('#gfilter').addEventListener('keydown', (e) => { if (e.key === 'Escape') { e.target.value = ''; applyGraphFilter(); e.stopPropagation(); } });

function fitView(pos) {
  pos = pos || layout();
  const svg = $('#svg').getBoundingClientRect();
  let x0 = 1e9, y0 = 1e9, x1 = -1e9, y1 = -1e9;
  for (const p of pos.values()) { x0 = Math.min(x0, p.x); y0 = Math.min(y0, p.y); x1 = Math.max(x1, p.x + p.w); y1 = Math.max(y1, p.y + NH); }
  if (x0 > x1) return;
  const pad = 40, k = Math.min(1.1, (svg.width - 2 * pad) / (x1 - x0), (svg.height - 2 * pad) / (y1 - y0));
  view = { k, x: svg.width / 2 - k * (x0 + x1) / 2, y: svg.height / 2 - k * (y0 + y1) / 2 };
}
function applyView() { $('#viewport').setAttribute('transform', `translate(${view.x},${view.y}) scale(${view.k})`); }
$('#fit').onclick = () => { fitView(); applyView(); };
$('#maxg').onclick = () => { $('#layout').classList.toggle('maxgraph'); setTimeout(() => { fitView(); applyView(); }, 30); };

// Pan and zoom.
(() => {
  const svg = $('#svg'); let drag = null;
  svg.addEventListener('pointerdown', (e) => { if (e.target.closest('.gnode, .ambq')) return; drag = { x: e.clientX, y: e.clientY, vx: view.x, vy: view.y }; svg.setPointerCapture(e.pointerId); svg.classList.add('panning'); });
  svg.addEventListener('pointermove', (e) => { if (!drag) return; view.x = drag.vx + e.clientX - drag.x; view.y = drag.vy + e.clientY - drag.y; applyView(); });
  const end = () => { drag = null; svg.classList.remove('panning'); };
  svg.addEventListener('pointerup', end); svg.addEventListener('pointercancel', end);
  svg.addEventListener('click', () => closeMenu());
  svg.addEventListener('wheel', (e) => {
    e.preventDefault();
    const r = svg.getBoundingClientRect(), px = e.clientX - r.left, py = e.clientY - r.top;
    const f = Math.exp(-e.deltaY * 0.0015), k = Math.min(3, Math.max(0.1, view.k * f)), s = k / view.k;
    view.x = px - (px - view.x) * s; view.y = py - (py - view.y) * s; view.k = k; applyView();
  }, { passive: false });
})();

// ---- node menu & drawer --------------------------------------------------
function closeMenu() { $('#menu').hidden = true; if (state.picked) { state.picked = null; if (state.graph) renderGraph(false); } }
function openMenu(n, ev) {
  state.picked = n.id; renderGraph(false);
  const m = $('#menu'); m.textContent = '';
  m.append(el('h4', '', `${label(n)}  ·  ${n.kind}`));
  const note = [scope(n), badge(n)].filter(Boolean).join('  ·  ');
  if (note) m.append(el('div', 'where', note));
  m.append(el('div', 'where', `${n.path}:${n.line}`));
  if (n.signature) m.append(el('div', 'sig', n.signature));
  const item = (text, fn) => { const b = el('button', '', text); b.onclick = (e) => { e.stopPropagation(); fn(); }; m.append(b); };
  const callable = /func|method|constructor|closure|lambda|property/.test(n.kind);
  const typeLike = /type|class|struct|interface|enum|trait|record/.test(n.kind);
  if (callable) { item('Show callers', () => expand(n, 'callers')); item('Show callees', () => expand(n, 'callees')); }
  item('Find usages', () => expand(n, 'usages'));
  if (typeLike) { item('Find allocations (instantiations)', () => expand(n, 'allocations')); item('Find implementations', () => expand(n, 'implementations')); }
  m.append(el('hr'));
  item('Center graph on this', () => { closeMenu(); showGraph(n); });
  item('Open source', () => { closeMenu(); goTo(n); });
  placeMenu(m, ev);
}
function placeMenu(m, ev) {
  const r = $('#stage').getBoundingClientRect();
  m.hidden = false;
  m.style.left = Math.max(6, Math.min(ev.clientX - r.left + 8, r.width - m.offsetWidth - 6)) + 'px';
  m.style.top = Math.max(6, Math.min(ev.clientY - r.top + 8, r.height - m.offsetHeight - 6)) + 'px';
}

// What an ambiguous call could be: every definition its name matched at that site.
async function openAmbiguity(e, ev) {
  const G = state.graph, caller = G.nodes.get(e.from);
  const m = $('#menu'); m.textContent = '';
  m.append(el('h4', '', 'Ambiguous call'));
  m.append(el('div', 'where', `${e.path}:${e.line}`));
  m.append(el('div', 'sig', 'Loading the candidates…'));
  placeMenu(m, ev);
  let refs;
  try { refs = await api('site', { repo: caller ? caller.repo : state.repo, path: e.path, line: e.line }); }
  catch (err) { m.querySelector('.sig').textContent = 'Could not load the candidates: ' + (err.message || err); return; }
  const here = refs.filter(r => r.ambiguous && r.targets.some(t => t.id === e.to));
  const list = here.length ? here : refs.filter(r => r.ambiguous);
  m.textContent = '';
  m.append(el('h4', '', 'Ambiguous call'));
  m.append(el('div', 'where', `${e.path}:${e.line}${caller ? '  ·  in ' + label(caller) : ''}`));
  if (!list.length) { m.append(el('div', 'sig wrap', 'This call is no longer ambiguous (the index changed).')); placeMenu(m, ev); return; }
  for (const r of list) {
    m.append(el('div', 'sig wrap', `${r.name}(…) matches ${r.targets.length} definitions (● is the edge you clicked):`));
    for (const t of r.targets) {
      const b = el('button', 'cand' + (t.id === e.to ? ' cur' : ''));
      b.append(el('span', 'nm', (t.id === e.to ? '● ' : '○ ') + label(t)));
      b.append(el('span', 'loc', `${scope(t) ? scope(t) + ' · ' : ''}${t.path}:${t.line}${badge(t) ? ' · ' + badge(t) : ''}`));
      b.title = 'Click: open source. Shift-click: center the graph on it.';
      b.onclick = (x) => { x.stopPropagation(); closeMenu(); if (x.shiftKey) showGraph(t); else goTo(t); };
      m.append(b);
    }
  }
  m.append(el('div', 'where', 'Click: open source · Shift-click: center graph'));
  const ask = el('button', 'ask', 'Ask the language server');
  ask.title = 'Let the language server decide these calls (needs: treefx lsp on <language>)';
  ask.onclick = async (x) => {
    x.stopPropagation(); closeMenu();
    toast('Asking the language server…', 60000);
    try {
      const r = await fetch('/api/enrich?' + new URLSearchParams({ repo: caller ? caller.repo : state.repo, path: e.path }), { method: 'POST' });
      const body = await r.json().catch(() => ({}));
      if (!r.ok) throw new Error(body.error || r.statusText);
      toast(body.error ? `Language server stopped early: ${body.error}` : `Language server: ${body.resolved} resolved, ${body.external} in libraries, ${body.unknown} unknown`, 4000);
      // The event stream refreshes the file and graph when something changed.
    } catch (err) { toast(String(err.message || err), 5000); }
  };
  m.append(ask);
  placeMenu(m, ev);
}

async function goTo(sym, line) {
  if (sym.repo && sym.repo !== state.repo) await loadRepo(sym.repo, true);
  await openFile(sym.path, line || sym.line, {});
}

function showDrawer(title, refs) {
  $('#drawertitle').textContent = title;
  const ul = $('#drawerlist'); ul.textContent = '';
  for (const r of refs) {
    const li = el('li'); li.append(el('span', 'kind', r.kind), el('span', 'sym', label(r.symbol) + (r.ambiguous ? ' ?' : '')), el('span', 'loc', `${r.path}:${r.line}`));
    if (r.ambiguous) li.classList.add('amb');
    li.title = `${scope(r.symbol) ? scope(r.symbol) + '\n' : ''}${r.path}:${r.line}`;
    li.onclick = () => goTo(r.symbol, r.line);
    ul.append(li);
  }
  $('#drawer').hidden = false;
}
function closeDrawer() { $('#drawer').hidden = true; }
$('#drawerclose').onclick = closeDrawer;

// ---- symbol search -------------------------------------------------------
(() => {
  const q = $('#q'), list = $('#results'); let timer, items = [], active = -1;
  const close = () => { list.hidden = true; active = -1; };
  const choose = async (s) => {
    close(); q.blur();
    await goTo(s, s.line);
    state.target = s; updateTargetBar(); showGraph(s);
  };
  const paint = () => {
    list.textContent = '';
    items.forEach((s, i) => {
      const li = el('li', i === active ? 'active' : ''); const nm = el('span', 'nm', label(s)); if (badge(s)) nm.append(el('span', 'badge', badge(s)));
      li.append(el('span', 'kind muted', s.kind), nm, el('span', 'where', `${scope(s) ? scope(s) + ' · ' : ''}${s.repo}/${s.path}:${s.line}`));
      li.title = `${label(s)}\n${s.path}:${s.line}`;
      li.onmousedown = (e) => { e.preventDefault(); choose(s); };
      list.append(li);
    });
    list.hidden = !items.length;
  };
  q.addEventListener('input', () => {
    clearTimeout(timer);
    const v = q.value.trim(); if (!v) return close();
    timer = setTimeout(async () => {
      try { items = await api('search', { q: v, limit: 25 }); active = items.length ? 0 : -1; paint(); } catch (e) { fail(e); }
    }, 150);
  });
  q.addEventListener('keydown', (e) => {
    if (e.key === 'ArrowDown') { active = Math.min(items.length - 1, active + 1); paint(); e.preventDefault(); }
    else if (e.key === 'ArrowUp') { active = Math.max(0, active - 1); paint(); e.preventDefault(); }
    else if (e.key === 'Enter' && items[active]) choose(items[active]);
    else if (e.key === 'Escape') { close(); q.blur(); }
  });
  q.addEventListener('blur', () => setTimeout(close, 100));
})();
$('#ffilter').addEventListener('input', renderTree);

document.addEventListener('keydown', (e) => {
  const typing = /INPUT|SELECT|TEXTAREA/.test(document.activeElement.tagName);
  if (e.key === '/' && !typing) { e.preventDefault(); $('#q').focus(); }
  else if (e.key === 'F12' && state.sel && state.sel.word) { e.preventDefault(); jumpToDefinition(state.sel.line, state.sel.word, $('.w.target')); }
  else if (e.key === 'i' && !typing && !e.ctrlKey && !e.metaKey && !e.altKey && state.sel && state.sel.word) { e.preventDefault(); showDocs(state.sel.line, state.sel.word, $('.w.target')).then(ok => { if (!ok) toast('No documentation from the language server for "' + state.sel.word + '"', 2500); }); }
  else if (e.key === 'f' && !typing && !e.ctrlKey && !e.metaKey && !e.altKey) { e.preventDefault(); $('#cfind').focus(); $('#cfind').select(); }
  else if (e.key === 'g' && !typing && !e.ctrlKey && !e.metaKey) { e.preventDefault(); showGraph(); }
  else if (e.key === 'Escape') { closeMenu(); closeDrawer(); }
  else if ((e.key === 'j' || e.key === 'k') && !typing && state.sel && state.file) {
    const n = Math.max(1, state.sel.line + (e.key === 'j' ? 1 : -1)); selectLine(n, null, { scroll: true });
  }
});

// ---- hash & live events --------------------------------------------------
// The address bar follows the view. `curHash` is what the view shows, so the hashchange that
// our own change causes is told apart from the user pressing Back or Forward.
let curHash = '';
const sameHash = (a, b) => { try { return decodeURIComponent(a) === decodeURIComponent(b); } catch { return a === b; } };
function setHash(h, push) {
  if (sameHash(h, curHash) && sameHash(h, location.hash)) return;
  curHash = h;
  if (push) location.hash = h; else history.replaceState(history.state, '', h);
}
window.addEventListener('hashchange', async () => {
  if (sameHash(location.hash, curHash)) return;
  const h = parseHash(); if (!h || !state.repos.some(r => r.id === h.repo)) return;
  curHash = location.hash;
  if (h.repo !== state.repo) await loadRepo(h.repo, true);
  await openFile(h.path, h.line, { nohash: true });
  if (h.line && h.graph) await showGraph();
});

function parseHash() {
  // #repo/path/to/file.go:42 opens a line; a trailing !g also displays its graph.
  const m = decodeURIComponent(location.hash.slice(1)).match(/^([^/]+)\/(.+?)(?::(\d+))?(!g)?$/);
  return m ? { repo: m[1], path: m[2], line: m[3] ? +m[3] : 0, graph: !!m[4] } : null;
}

function startEvents() {
  const live = $('#live'); let retry = 1000;
  const connect = () => {
    const es = new EventSource('/api/events');
    es.onopen = () => { live.classList.add('on'); retry = 1000; };
    es.onerror = () => { live.classList.remove('on'); es.close(); setTimeout(connect, retry); retry = Math.min(15000, retry * 2); };
    es.addEventListener('graph_change', async (m) => {
      let ev; try { ev = JSON.parse(m.data); } catch { return; }
      live.classList.add('pulse'); setTimeout(() => live.classList.remove('pulse'), 600);
      if (ev.repo_prefix !== state.repo) return;
      if (ev.kind === 'created' || ev.kind === 'deleted') { try { state.files = await api('files', { repo: state.repo }); renderTree(); } catch {} }
      if (state.file && ev.file_path && (ev.file_path === state.file.path || ev.file_path.endsWith('/' + state.file.path))) {
        await openFile(state.file.path, 0, { keep: true });
        if (state.graph) { const g = state.graph; await refreshGraph(g); }
        toast(ev.kind === 'enriched' ? `Language server settled references in ${state.file.path}: ${ev.detail}` : 'Re-indexed ' + state.file.path, ev.kind === 'enriched' ? 3500 : 1500);
      }
    });
  };
  connect();
}

// After a re-index, rebuild the graph around the same focus. Expansions the user
// made are dropped because their edges may no longer exist.
async function refreshGraph(g) {
  try {
    const fresh = await api('graph', { id: g.focus, up: +$('#up').value, down: +$('#down').value });
    const hlLine = g.hlLine, hlFile = g.hlFile;
    newGraph(fresh); state.graph.hlLine = hlLine; state.graph.hlFile = hlFile;
    renderGraph(false);
  } catch { /* focus symbol may be gone */ }
}

// ---- options: tests and platform ------------------------------------------
(() => {
  const t = $('#tests'), o = $('#os');
  t.checked = state.opts.tests;
  if (state.opts.os && ![...o.options].some(x => x.value === state.opts.os)) { const x = el('option', '', state.opts.os); x.value = state.opts.os; o.append(x); }
  o.value = state.opts.os;
  const changed = async () => {
    state.opts = { tests: t.checked, os: o.value };
    store.set('opts', JSON.stringify(state.opts));
    // Everything shown may differ now: the line's references, the graph.
    if (state.file) await openFile(state.file.path, 0, { keep: true });
    if (state.graph) await refreshGraph(state.graph);
    const q = $('#q'); if (q.value.trim()) q.dispatchEvent(new Event('input'));
    toast(`${state.opts.tests ? 'Including' : 'Skipping'} test code · platform: ${state.opts.os || 'this machine'}`, 1800);
  };
  t.onchange = changed; o.onchange = changed;
})();

// ---- draggable pane borders -------------------------------------------------
(() => {
  const main = $('#layout'), root = document.documentElement.style;
  const apply = (v) => {
    if (v.cf) root.setProperty('--cf', v.cf + 'px');
    if (v.cs) { root.setProperty('--cs', v.cs + 'fr'); root.setProperty('--cg', (1 - v.cs) + 'fr'); }
  };
  let saved = {}; try { saved = JSON.parse(store.get('panes') || '{}'); } catch { /* ignore */ }
  apply(saved);
  const handle = (host, kind) => {
    const h = el('div', 'split'); h.title = 'Drag to resize · double-click to reset'; host.append(h);
    h.addEventListener('pointerdown', (e) => {
      h.setPointerCapture(e.pointerId); h.classList.add('drag'); document.body.classList.add('dragging'); e.preventDefault();
    });
    h.addEventListener('pointermove', (e) => {
      if (!h.hasPointerCapture(e.pointerId)) return;
      const r = main.getBoundingClientRect(), x = e.clientX - r.left;
      const cf = saved.cf || 250;
      if (kind === 'files') saved.cf = Math.round(Math.min(Math.max(x, 140), r.width * 0.5));
      else saved.cs = Math.min(0.8, Math.max(0.2, (x - cf) / Math.max(1, r.width - cf)));
      apply(saved); if (state.graph) { fitView(); applyView(); }
    });
    const end = (e) => { h.classList.remove('drag'); document.body.classList.remove('dragging'); store.set('panes', JSON.stringify(saved)); };
    h.addEventListener('pointerup', end); h.addEventListener('pointercancel', end);
    h.addEventListener('dblclick', () => {
      if (kind === 'files') { delete saved.cf; root.removeProperty('--cf'); } else { delete saved.cs; root.removeProperty('--cs'); root.removeProperty('--cg'); }
      store.set('panes', JSON.stringify(saved)); if (state.graph) { fitView(); applyView(); }
    });
  };
  handle($('#files'), 'files'); handle($('#source'), 'source');
})();

window.addEventListener('resize', () => { if (state.graph) { fitView(); applyView(); } });
init();
