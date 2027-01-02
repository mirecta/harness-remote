// Workspace: agent chat (ACP events over SSE), file browser, git changes and history.
(() => {
  const ws = document.querySelector("[data-ws]");
  if (!ws) return;
  const T = (k) => (window.I18N && window.I18N[k]) || k;
  const W = ws.dataset.worker, P = ws.dataset.project, SID = ws.dataset.session;
  let TASK = ws.dataset.task;
  let ROOT = ws.dataset.root;
  let OWN_ROOT = ROOT;
  const $ = (s, r = document) => r.querySelector(s);

  // ------------------------------------------------------------- helpers
  const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  const h = (tag, attrs = {}, ...kids) => {
    const e = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs)) {
      if (v == null || v === false) continue;
      if (k === "class") e.className = v;
      else if (k === "html") e.innerHTML = v;
      else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
      else e.setAttribute(k, v === true ? "" : v);
    }
    for (const kid of kids.flat()) if (kid != null && kid !== false) e.append(kid instanceof Node ? kid : document.createTextNode(kid));
    return e;
  };
  const md = (s) => window.DOMPurify.sanitize(window.marked.parse(s || "", { gfm: true }));
  async function errorText(r) {
    const t = await r.text();
    try { const d = new DOMParser().parseFromString(t, "text/html"); const e = d.querySelector(".error"); if (e) return e.textContent; } catch (_) {}
    return t.slice(0, 400) || r.statusText;
  }
  async function getJSON(url, opts) {
    const r = await fetch(url, opts);
    if (!r.ok) throw new Error(await errorText(r));
    return r.json();
  }
  const postJSON = (url, body) => getJSON(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body || {}) });
  const api = (p, q) => `/api/ws/${encodeURIComponent(W)}/${encodeURIComponent(P)}/${p}` + (q ? "?" + new URLSearchParams(q) : "");
  const debounce = (fn, ms) => { let t; return (...a) => { clearTimeout(t); t = setTimeout(() => fn(...a), ms); }; };
  const errBox = (msg) => h("div", { class: "ws-error" }, msg);

  // -------------------------------------------------------- highlighting
  const LANG = { rs: "rust", toml: "ini", js: "javascript", mjs: "javascript", cjs: "javascript", jsx: "javascript", ts: "typescript", tsx: "typescript",
    py: "python", sh: "bash", bash: "bash", zsh: "bash", json: "json", md: "markdown", html: "xml", htm: "xml", xml: "xml", svg: "xml", css: "css", scss: "scss",
    less: "less", c: "c", h: "c", cpp: "cpp", hpp: "cpp", cc: "cpp", cxx: "cpp", go: "go", java: "java", kt: "kotlin", swift: "swift", yaml: "yaml", yml: "yaml",
    sql: "sql", glsl: "glsl", vert: "glsl", frag: "glsl", comp: "glsl", geom: "glsl", tesc: "glsl", tese: "glsl", hlsl: "cpp", wgsl: "rust", lua: "lua", rb: "ruby",
    php: "php", cs: "csharp", ini: "ini", cfg: "ini", conf: "ini", lock: "ini", diff: "diff", patch: "diff", proto: "protobuf", graphql: "graphql", r: "r", pl: "perl" };
  const IMG = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "avif"];
  const VIDEO = ["mp4", "webm", "mov", "m4v"];
  const AUDIO = ["wav", "mp3", "ogg", "oga", "opus", "flac", "m4a", "aac"];
  const isMedia = (path) => VIDEO.includes(extOf(path)) || AUDIO.includes(extOf(path));
  const extOf = (p) => { const n = p.split("/").pop().toLowerCase(); return n.includes(".") ? n.split(".").pop() : n; };
  const langOf = (p) => { const n = p.split("/").pop().toLowerCase(); if (n === "makefile") return "makefile"; if (n === "dockerfile") return "dockerfile"; return LANG[extOf(p)]; };
  function hl(code, lang) {
    try { if (lang && window.hljs && hljs.getLanguage(lang)) return hljs.highlight(code, { language: lang, ignoreIllegals: true }).value; } catch (_) {}
    return esc(code);
  }
  function codeBlock(text, lang) {
    const lines = text.split("\n");
    if (lines.length > 1 && lines[lines.length - 1] === "") lines.pop();
    const gutter = lines.map((_, i) => i + 1).join("\n");
    return h("div", { class: "code" }, h("pre", { class: "gutter" }, gutter), h("pre", { class: "src" }, h("code", { class: "hljs", html: hl(lines.join("\n"), lang) })));
  }

  // Unified diff text → colored block.
  function renderUnified(text) {
    const box = h("div", { class: "diff" });
    if (!text.trim()) { box.append(h("p", { class: "muted center" }, T("ws.no_changes"))); return box; }
    let file = null;
    for (const line of text.split("\n")) {
      if (line.startsWith("diff --git")) {
        const m = line.match(/ b\/(.*)$/);
        file = h("div", { class: "diff-file" }, h("div", { class: "diff-name" }, m ? m[1] : line));
        box.append(file);
        continue;
      }
      if (!file) { file = h("div", { class: "diff-file" }); box.append(file); }
      if (/^(index |--- |\+\+\+ |new file|deleted file|similarity|rename |old mode|new mode)/.test(line)) continue;
      const cls = line.startsWith("@@") ? "hunk" : line.startsWith("+") ? "add" : line.startsWith("-") ? "del" : line.startsWith("\\") ? "meta" : "ctx";
      file.append(h("div", { class: "dl " + cls }, line || " "));
    }
    return box;
  }

  // oldText/newText (from ACP edit tool calls) → line diff.
  function renderEdit(path, oldText, newText) {
    const a = (oldText || "").split("\n"), b = (newText || "").split("\n");
    const rows = [];
    if (!oldText) b.forEach((l) => rows.push(["add", l]));
    else if (a.length * b.length > 400000) { a.forEach((l) => rows.push(["del", l])); b.forEach((l) => rows.push(["add", l])); }
    else {
      const n = a.length, m = b.length, dp = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
      for (let i = n - 1; i >= 0; i--) for (let j = m - 1; j >= 0; j--) dp[i][j] = a[i] === b[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
      let i = 0, j = 0;
      while (i < n && j < m) {
        if (a[i] === b[j]) { rows.push(["ctx", a[i]]); i++; j++; }
        else if (dp[i + 1][j] >= dp[i][j + 1]) rows.push(["del", a[i++]]);
        else rows.push(["add", b[j++]]);
      }
      while (i < n) rows.push(["del", a[i++]]);
      while (j < m) rows.push(["add", b[j++]]);
    }
    const lang = langOf(path || "");
    const box = h("div", { class: "diff" }, h("div", { class: "diff-file" }, path ? h("div", { class: "diff-name", onclick: () => openFile(relPath(path)) }, relPath(path)) : null,
      ...rows.map(([c, l]) => h("div", { class: "dl " + c, html: (c === "add" ? "+" : c === "del" ? "-" : " ") + hl(l, lang) || " " }))));
    return box;
  }
  let CWD = "";
  const relPath = (p) => (CWD && p && p.startsWith(CWD + "/") ? p.slice(CWD.length + 1) : p);

  // ---------------------------------------------------------------- tabs
  document.querySelectorAll(".tab").forEach((b) => b.addEventListener("click", () => {
    document.querySelectorAll(".tab").forEach((x) => x.classList.toggle("on", x === b));
    document.querySelectorAll(".pane").forEach((p) => (p.hidden = p.dataset.pane !== b.dataset.tab));
    if (b.dataset.tab === "changes") loadChanges();
    if (b.dataset.tab === "history") loadHistory();
  }));

  // ---------------------------------------------------------------- tree
  let FILES = [], IGNORED = new Set(), STATUS = {}, openPath = null;
  const treeEl = $("#tree"), filterEl = $("#tree-filter");

  // Loaded at least once. Until then every sign of life of the agent tries again (it may still be starting).
  let treeOk = false, treeBusy = false;
  function firstTree() {
    if (treeOk || treeBusy) return;
    treeBusy = true;
    loadTree().finally(() => (treeBusy = false));
    loadStatus();
  }
  // The folder of a session is known only once its agent is up, and goes by another name when the session has ended:
  // take the current one and the list of folders from a fresh copy of the page.
  async function syncRoots() {
    try {
      const doc = new DOMParser().parseFromString(await (await fetch(location.pathname, { cache: "no-store" })).text(), "text/html");
      const root = doc.querySelector("[data-ws]").dataset.root, sel = doc.querySelector("#ws-root"), own = ROOT === OWN_ROOT;
      const moved = own && root !== ROOT;
      OWN_ROOT = root;
      if (own) ROOT = root;
      const cur = $("#ws-root");
      if (cur && sel) { cur.replaceChildren(...sel.children); cur.value = ROOT; cur.hidden = cur.options.length < 2; }
      if (moved) { loadTree(); loadStatus(); }
    } catch (_) {}
  }

  async function loadTree() {
    if (!W) return;
    try {
      const v = await getJSON(api("tree", { root: ROOT }));
      IGNORED = new Set(v.ignored || []);
      FILES = [...(v.files || []), ...IGNORED];
      treeOk = true;
      renderTree();
      // #tab or #path/to/file in the URL (shareable links)
      const hash = decodeURIComponent(location.hash.slice(1));
      if (hash === "changes" || hash === "history") document.querySelector(`.tab[data-tab="${hash}"]`)?.click();
      else if (hash && FILES.includes(hash) && openPath !== hash) openFile(hash);
    } catch (e) { treeEl.replaceChildren(errBox(e.message)); }
  }

  function buildTree(files) {
    const root = { dirs: new Map(), files: [] };
    for (const f of files) {
      const parts = f.split("/");
      let node = root;
      for (const d of parts.slice(0, -1)) {
        if (!node.dirs.has(d)) node.dirs.set(d, { dirs: new Map(), files: [] });
        node = node.dirs.get(d);
      }
      node.files.push(f);
    }
    return root;
  }

  function fileRow(path, label) {
    const st = STATUS[path];
    return h("a", { class: "tf" + (path === openPath ? " on" : "") + (st ? " st-" + st : "") + (IGNORED.has(path) ? " ign" : ""), href: "#", title: path,
      onclick: (e) => { e.preventDefault(); openFile(path); } }, label, st ? h("span", { class: "gs" }, st) : null);
  }

  const onlyIgnored = (node, prefix) =>
    node.files.every((f) => IGNORED.has(f)) && [...node.dirs.entries()].every(([n, d]) => onlyIgnored(d, prefix + n + "/"));

  function renderDir(node, prefix, container) {
    for (const [name, sub] of [...node.dirs.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
      const path = prefix + name + "/";
      const changed = Object.keys(STATUS).some((p) => p.startsWith(path));
      const ign = IGNORED.size && onlyIgnored(sub, path);
      const det = h("details", { class: "td" }, h("summary", { class: changed ? "changed" : ign ? "ign" : "", title: ign ? T("ws.ignored") : null }, name));
      let rendered = false;
      det.addEventListener("toggle", () => {
        if (det.open && !rendered) { rendered = true; const box = h("div", { class: "tchildren" }); renderDir(sub, path, box); det.append(box); }
      });
      if (openPath && openPath.startsWith(path)) det.open = true;
      container.append(det);
    }
    for (const f of node.files.sort()) container.append(fileRow(f, f.split("/").pop()));
  }

  function renderTree() {
    const q = filterEl.value.trim().toLowerCase();
    treeEl.replaceChildren();
    if (q) {
      const hits = FILES.filter((f) => f.toLowerCase().includes(q)).slice(0, 400);
      hits.forEach((f) => treeEl.append(fileRow(f, f)));
      return;
    }
    renderDir(buildTree(FILES), "", treeEl);
  }
  filterEl && filterEl.addEventListener("input", debounce(renderTree, 120));

  // -------------------------------------------------------------- viewer
  const viewer = $("#viewer");

  const nothingOpen = () => h("p", { class: "muted center" }, T("ws.select_file"));
  const closeBtn = (fn) => h("button", { type: "button", class: "small-btn vclose", title: T("ws.close_file") + " (Esc)", "aria-label": T("ws.close_file"), onclick: fn }, "✕");
  function closeFile() {
    openPath = null;
    history.replaceState(null, "", location.pathname + location.search);
    treeEl.querySelectorAll(".tf.on").forEach((a) => a.classList.remove("on"));
    viewer.replaceChildren(nothingOpen()); // stops a playing video too
  }
  const closeDiff = () => diffEl.replaceChildren(nothingOpen());
  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape" || e.defaultPrevented || document.querySelector(".lightbox.open, details.pop[open]")) return;
    if (e.target.closest("input, textarea, select")) return;
    if (!$(".pane[data-pane=files]").hidden) { if (openPath) closeFile(); }
    else if (!$(".pane[data-pane=changes]").hidden) closeDiff();
  });

  async function openFile(path) {
    openPath = path;
    history.replaceState(null, "", "#" + encodeURI(path));
    document.querySelectorAll(".tab").forEach((x) => x.classList.toggle("on", x.dataset.tab === "files"));
    document.querySelectorAll(".pane").forEach((p) => (p.hidden = p.dataset.pane !== "files"));
    treeEl.querySelectorAll(".tf").forEach((a) => a.classList.toggle("on", a.title === path));
    const url = api("raw", { root: ROOT, path });
    const ext = extOf(path);
    const head = h("div", { class: "viewer-head" }, h("span", { class: "vpath" }, path));
    const actions = h("span", { class: "row" });
    head.append(actions);
    const body = h("div", { class: "viewer-body" });
    viewer.replaceChildren(head, body);
    if (TASK) actions.append(h("button", { class: "small-btn", onclick: (e) => attach(path, e.target) }, T("ws.attach")));
    actions.append(h("a", { class: "btn small-btn", href: url + "&dl=1", download: path.split("/").pop() }, T("ws.download")), closeBtn(closeFile));

    if (IMG.includes(ext)) {
      body.append(h("div", { class: "imgview" }, h("img", { src: url, alt: path })));
      return;
    }
    if (isMedia(path)) {
      try {
        const r = await fetch(url, { headers: { Range: "bytes=0-0" } });
        if (!r.ok) throw new Error(await errorText(r));
        r.body?.cancel();
        if (openPath === path) {
          const audio = AUDIO.includes(ext);
          body.append(h(audio ? "audio" : "video", { class: audio ? "vaudio" : "vvideo", src: url, controls: true, playsinline: true, preload: "metadata" }));
        }
      } catch (e) { body.append(errBox(e.message)); }
      return;
    }
    if (ext === "pdf") { body.append(h("p", {}, h("a", { href: url, target: "_blank" }, path))); return; }
    try {
      const r = await fetch(url);
      if (!r.ok) throw new Error(await errorText(r));
      if (r.headers.get("X-Harnessr-Binary") === "1") { body.append(h("p", { class: "muted center" }, T("ws.binary"))); return; }
      const text = await r.text();
      if (ext === "svg") {
        body.append(h("div", { class: "imgview" }, h("img", { src: "data:image/svg+xml;charset=utf-8," + encodeURIComponent(text) })));
        body.append(codeBlock(text, "xml"));
        return;
      }
      if (ext === "md" || ext === "markdown") {
        const rendered = h("div", { class: "md mdview", html: md(text) });
        const source = codeBlock(text, "markdown");
        source.hidden = true;
        const toggle = h("button", { class: "small-btn", onclick: () => { source.hidden = !source.hidden; rendered.hidden = !rendered.hidden; toggle.textContent = source.hidden ? T("ws.source") : T("ws.rendered"); } }, T("ws.source"));
        actions.prepend(toggle);
        body.append(rendered, source);
        window.hrMermaid && window.hrMermaid(rendered);
        return;
      }
      body.append(codeBlock(text, langOf(path)));
    } catch (e) { body.append(errBox(e.message)); }
  }

  async function attach(path, btn) {
    btn.disabled = true;
    try { await postJSON(api("attach"), { root: ROOT, path, task_id: Number(TASK) }); btn.textContent = T("ws.attached"); }
    catch (e) { alert(e.message); btn.disabled = false; }
  }

  // ------------------------------------------------------------- changes
  const changesEl = $("#changes"), diffEl = $("#diff");
  async function loadStatus() {
    if (!W) return;
    try {
      const s = await getJSON(api("git/status", { root: ROOT }));
      STATUS = {};
      for (const f of s.files) STATUS[f.path] = (f.x === "?" ? "?" : (f.x.trim() || f.y.trim()));
      const cnt = $("#changes-count");
      if (cnt) cnt.textContent = s.files.length || "";
      const br = $("#ws-branch");
      if (br && s.branch && ROOT === OWN_ROOT) { br.hidden = false; br.textContent = "⎇ " + s.branch; }
      $("#git-branch").textContent = s.branch ? `⎇ ${s.branch}` + (s.ahead != null ? `  ↑${s.ahead} ↓${s.behind}` : "") : "";
      renderMerge(s);
      changesEl.replaceChildren();
      if (!s.files.length) changesEl.append(h("p", { class: "muted small" }, T("ws.no_changes")));
      else {
        changesEl.append(h("a", { class: "tf", href: "#", onclick: (e) => { e.preventDefault(); showDiff(null); } }, T("ws.whole_diff")));
        for (const f of s.files) {
          const code = STATUS[f.path];
          changesEl.append(h("a", { class: "tf st-" + code, href: "#", title: f.path, onclick: (e) => { e.preventDefault(); showDiff(f.path); } }, f.path, h("span", { class: "gs" }, code)));
        }
      }
      if (filterEl && !filterEl.value) renderTree();
      return s;
    } catch (e) { changesEl.replaceChildren(errBox(e.message)); }
  }
  async function loadChanges() { await loadStatus(); }
  async function showDiff(path) {
    diffEl.replaceChildren(h("p", { class: "muted center" }, "…"));
    try {
      const q = { root: ROOT };
      if (path) q.path = path;
      const d = await getJSON(api("git/diff", q));
      const head = h("div", { class: "viewer-head" }, h("span", { class: "vpath" }, path || T("ws.whole_diff")));
      if (path) head.append(h("button", { class: "small-btn", onclick: () => openFile(path) }, T("ws.files")));
      head.append(closeBtn(closeDiff));
      diffEl.replaceChildren(head, renderUnified(d.diff));
      if (d.truncated) diffEl.append(h("p", { class: "muted" }, T("ws.truncated")));
    } catch (e) { diffEl.replaceChildren(errBox(e.message)); }
  }
  const gitOut = $("#git-out");
  const showOut = (text, bad) => { gitOut.hidden = false; gitOut.textContent = text; gitOut.classList.toggle("bad", !!bad); };
  $("#commit-form") && $("#commit-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const msg = $("#commit-msg").value.trim();
    if (!msg) return;
    try { const r = await postJSON(api("git/commit"), { root: ROOT, message: msg }); showOut(r.output); $("#commit-msg").value = ""; loadStatus(); loadHistory(); }
    catch (err) { showOut(err.message, true); }
  });
  $("#push-btn") && $("#push-btn").addEventListener("click", async (e) => {
    e.target.disabled = true;
    try { const r = await postJSON(api("git/push"), { root: ROOT }); showOut(r.output || "ok"); loadStatus(); }
    catch (err) { showOut(err.message, true); }
    e.target.disabled = false;
  });

  const fill = (k, s) => T(k).replaceAll("{b}", s.branch).replaceAll("{base}", s.base).replaceAll("{n}", s.unmerged);
  let MERGE = null;
  function renderMerge(s) {
    const box = $("#merge-box");
    if (!box) return;
    MERGE = s.base ? s : null;
    box.hidden = !s.base;
    if (!s.base) return;
    $("#merge-info").textContent = s.unmerged ? fill("ws.unmerged", s) : fill("ws.in_sync", s);
    $("#merge-btn").textContent = fill("ws.merge", s);
    $("#merge-btn").disabled = !s.unmerged;
    $("#merge-push-label").textContent = fill("ws.merge_push", s);
  }
  $("#merge-btn") && $("#merge-btn").addEventListener("click", async (e) => {
    if (!MERGE || !confirm(fill("ws.merge_confirm", MERGE))) return;
    e.target.disabled = true;
    try {
      const r = await postJSON(api("git/merge"), { root: ROOT, push: $("#merge-push").checked });
      showOut(`${T("ws.merged")} ${r.branch} → ${r.base} (${r.sha})\n\n${r.output}`);
      loadStatus(); loadHistory();
    } catch (err) { showOut(err.message, true); e.target.disabled = false; }
  });
  for (const [id, op] of [["#pull-btn", "pull"], ["#fetch-btn", "fetch"]]) {
    $(id) && $(id).addEventListener("click", async (e) => {
      e.target.disabled = true;
      try { const r = await postJSON(api("git/" + op), { root: ROOT }); showOut(r.output || "ok"); loadStatus(); loadHistory(); }
      catch (err) { showOut(err.message, true); }
      e.target.disabled = false;
    });
  }

  async function loadHistory() {
    const el = $("#history");
    try {
      const v = await getJSON(api("git/log", { root: ROOT }));
      el.replaceChildren(...v.commits.map((c) => h("div", { class: "commit-row" }, h("code", {}, c.short), h("span", { class: "grow" }, c.subject), h("span", { class: "muted small" }, `${c.author} · ${c.when}`))));
    } catch (e) { el.replaceChildren(errBox(e.message)); }
  }

  const rootEl = $("#ws-root");
  rootEl && rootEl.addEventListener("change", () => {
    ROOT = rootEl.value; openPath = null; FILES = []; IGNORED = new Set(); STATUS = {};
    const u = new URL(location.href); u.hash = "";
    if (!SID) u.searchParams.set("root", ROOT);
    history.replaceState(null, "", u);
    for (const id of ["#viewer", "#diff"]) $(id).replaceChildren(h("p", { class: "muted center" }, T("ws.select_file")));
    treeEl.replaceChildren(); changesEl.replaceChildren(); $("#merge-box").hidden = true; $("#git-out").hidden = true;
    loadTree(); loadStatus().then(() => filterEl.value || renderTree());
    if (!$(".pane[data-pane=history]").hidden) loadHistory();
  });
  $("#ws-refresh") && $("#ws-refresh").addEventListener("click", () => { loadTree(); loadStatus(); if (openPath) openFile(openPath); });
  const refreshSoon = debounce(() => { loadTree(); loadStatus(); if (openPath && !isMedia(openPath) && !$(".pane[data-pane=files]").hidden) openFile(openPath); }, 1500);

  // ----------------------------------------------------------------- chat
  if (SID) initChat();

  function initChat() {
    const log = $("#chat-log");
    const statusEl = $("#ws-status"), modeEl = $("#ws-mode"), modelEl = $("#ws-model"), promptEl = $("#prompt");
    const fillSelect = (sel, items, current) => {
      if (!sel || !Array.isArray(items) || !items.length) return;
      sel.innerHTML = "";
      for (const it of items) {
        const o = document.createElement("option");
        o.value = it.id; o.textContent = sel === modelEl && it.id === "default" && it.description ? `Default (${it.description.split(" · ")[0]})` : it.name || it.id; if (it.description) o.title = it.description;
        sel.appendChild(o);
      }
      if (current) sel.value = current;
      sel.hidden = false;
    };
    const tools = new Map(), perms = new Map();
    let assistant = null, assistantText = "", thought = null, thoughtText = "", planEl = null, lastSeq = 0;
    const nearBottom = () => log.scrollHeight - log.scrollTop - log.clientHeight < 120;
    // Follow the end of the chat (also while the history replays after load) until the user scrolls up.
    let follow = true;
    // ↓ button: shown when scrolled up from the end of the chat.
    const bottomBtn = $("#ws-bottom");
    let lastTop = 0;
    const toEnd = () => { log.scrollTop = log.scrollHeight; lastTop = log.scrollTop; };
    const syncBottom = () => {
      if (follow) toEnd();
      if (!bottomBtn) return;
      bottomBtn.hidden = nearBottom();
      bottomBtn.style.bottom = ($("#composer").offsetHeight + 16) + "px";
    };
    // Only the user stops following (wheel/keys/touch/scrollbar drag), however little they scroll up, and only
    // scrolling back down to the end starts it again. Our own scrolls set lastTop, so they never count as either.
    let dragging = false, touchY = 0;
    const gap = () => log.scrollHeight - log.scrollTop - log.clientHeight;
    const userUp = () => {
      follow = false;
      // Nothing moved (short chat, or a box inside a message scrolled instead): still at the end, keep following.
      setTimeout(() => { if (gap() < 2) follow = true; }, 400);
    };
    log.addEventListener("wheel", (e) => { if (e.deltaY < 0) userUp(); }, { passive: true });
    log.addEventListener("touchstart", (e) => { touchY = e.touches[0].clientY; }, { passive: true });
    log.addEventListener("touchmove", (e) => { if (e.touches[0].clientY > touchY + 3) userUp(); }, { passive: true });
    log.addEventListener("pointerdown", () => { dragging = true; });
    for (const t of ["pointerup", "pointercancel"]) window.addEventListener(t, () => { dragging = false; });
    log.addEventListener("keydown", (e) => { if (["ArrowUp", "PageUp", "Home"].includes(e.key)) userUp(); });
    log.addEventListener("scroll", () => {
      const top = log.scrollTop;
      if (top > lastTop && gap() < 40) follow = true;
      else if (dragging && top < lastTop) follow = false;
      lastTop = top;
      syncBottom();
    }, { passive: true });
    new ResizeObserver(syncBottom).observe(log);
    new MutationObserver(syncBottom).observe(log, { childList: true, subtree: true, characterData: true });
    window.addEventListener("load", () => { if (follow) toEnd(); });
    log.addEventListener("load", () => { if (follow) toEnd(); }, true); // images in the chat
    bottomBtn && bottomBtn.addEventListener("click", () => { follow = true; log.scrollTo({ top: log.scrollHeight, behavior: "smooth" }); });
    // Other adapter options (effort, fast, …): one picker each, "Name: value".
    const cfgBox = $("#ws-config"), cfgEls = new Map();
    const renderConfig = (list) => {
      if (!cfgBox || !Array.isArray(list)) return;
      cfgBox.replaceChildren(); cfgEls.clear();
      for (const c of list) {
        const sel = document.createElement("select");
        sel.title = c.description || c.name || c.id;
        for (const o of c.options || []) {
          const opt = document.createElement("option");
          opt.value = o.id; opt.textContent = `${c.name || c.id}: ${o.name || o.id}`; if (o.description) opt.title = o.description;
          sel.appendChild(opt);
        }
        if (c.value != null) sel.value = c.value;
        sel.addEventListener("change", () => {
          if (curStatus === "ended" || curStatus === "error") return;
          postJSON(`/api/sessions/${SID}/config`, { config_id: c.id, value: sel.value }).catch((e) => add(errBox(e.message)));
        });
        cfgEls.set(c.id, sel); cfgBox.appendChild(sel);
      }
    };
    // While older history is rendered, it goes into its own box that is then put above the chat.
    let hist = null;
    const add = (node) => (hist || log).append(node);
    const flushAssistant = () => { if (assistant) assistant.innerHTML = md(assistantText); };
    const breakText = () => { if (raf) { cancelAnimationFrame(raf); raf = 0; } flushAssistant(); assistant = null; assistantText = ""; thought = null; thoughtText = ""; };
    let raf = 0;
    const renderAssistant = () => { if (raf) return; raf = requestAnimationFrame(() => { raf = 0; flushAssistant(); }); };

    let curStatus = "";
    const inboxEls = new Map();
    // Requests nobody answered yet: the agent is not working, it waits for the human.
    const asks = new Set();
    let lastEvStatus = "";
    function showWaiting() {
      if (!statusEl || curStatus !== "running") return;
      const s = asks.size ? "waiting" : "running";
      statusEl.className = "badge ss-" + s;
      statusEl.textContent = (asks.size ? "🔐 " : "") + T("ws.status." + s);
    }
    function setStatus(s) {
      if (!statusEl || !s) return;
      curStatus = s;
      const busy = s === "running";
      $("#ws-interrupt").hidden = !busy;
      const ended = s === "ended" || s === "error";
      $("#ws-send").textContent = ended ? T("ws.restart") : busy ? T("ws.send_note") : T("ws.send");
      promptEl.placeholder = ended ? T("ws.restart_ph") : T("ws.prompt_ph");
      statusEl.className = "badge ss-" + s;
      statusEl.textContent = T("ws.status." + s);
      $("#ws-cancel").hidden = s !== "running";
      $("#ws-stop").hidden = ended;
      if (s !== "running") asks.clear();
      showWaiting();
    }

    const ICON = { read: "📖", edit: "✏️", delete: "🗑", move: "📦", search: "🔎", execute: "▶", think: "💭", fetch: "🌐", switch_mode: "🔀", other: "🔧" };
    function toolContent(box, content) {
      box.replaceChildren();
      for (const c of content || []) {
        if (c.type === "diff") box.append(renderEdit(c.path, c.oldText, c.newText));
        else if (c.type === "content" && c.content && c.content.type === "text") {
          const t = c.content.text || "";
          const pre = h("pre", { class: "tool-out" }, t.length > 6000 ? t.slice(0, 6000) + "\n…" : t);
          box.append(pre);
        } else if (c.type === "content" && c.content && c.content.type === "image") {
          box.append(h("img", { class: "tool-img", src: `data:${c.content.mimeType};base64,${c.content.data}` }));
        }
      }
    }
    function toolCard(u) {
      const card = h("div", { class: "tool" });
      const title = h("span", { class: "tool-title" });
      const st = h("span", { class: "tool-st" });
      const body = h("div", { class: "tool-body" });
      const icon = h("span", { class: "tool-icon" }, ICON[u.kind] || "🔧");
      const head = h("div", { class: "tool-head", onclick: () => card.classList.toggle("open") }, icon, title, st);
      card.append(head, body);
      const rec = { card, title, st, body, icon, kind: u.kind, locations: [], page: hist };
      tools.set(u.toolCallId, rec);
      return rec;
    }
    function updateTool(rec, u) {
      // Older history loaded after a later update of the same tool: it only fills in what is missing.
      if (hist && rec.page !== hist) {
        if (u.kind && !rec.kind) { rec.kind = u.kind; rec.icon.textContent = ICON[u.kind] || "🔧"; }
        if (u.title && !rec.title.textContent) rec.title.textContent = u.title;
        if (u.rawInput && u.rawInput.command && !rec.cmd) { rec.cmd = h("pre", { class: "tool-cmd" }, "$ " + u.rawInput.command); rec.body.prepend(rec.cmd); }
        return;
      }
      if (u.title) rec.title.textContent = u.title;
      if (u.kind) { rec.kind = u.kind; rec.icon.textContent = ICON[u.kind] || "🔧"; }
      if (u.status) { rec.st.className = "tool-st " + u.status; rec.st.textContent = u.status === "completed" ? "✓" : u.status === "failed" ? "✕" : "…"; }
      if (u.locations && u.locations.length) {
        rec.locations = u.locations;
        rec.title.title = u.locations.map((l) => l.path).join("\n");
      }
      if (u.rawInput && u.rawInput.command && !rec.cmd) {
        rec.cmd = h("pre", { class: "tool-cmd" }, "$ " + u.rawInput.command);
        rec.body.prepend(rec.cmd);
      }
      if (u.content) {
        const box = h("div");
        toolContent(box, u.content);
        rec.body.replaceChildren(...(rec.cmd ? [rec.cmd] : []), box);
        if (u.content.some((c) => c.type === "diff")) rec.card.classList.add("open", "has-diff");
      }
      if (!hist && u.status === "completed" && (rec.kind === "edit" || rec.kind === "delete" || rec.kind === "move" || rec.kind === "execute")) refreshSoon();
    }

    // "Continue in Zed": folder + Claude session id for `claude --resume`.
    const shq = (s) => (/^[\w@%+=:,./~-]+$/.test(s) ? s : "'" + s.replace(/'/g, "'\\''") + "'");
    let contCwd = "", contId = "";
    function showContinue(cwd, id) {
      if (cwd) contCwd = cwd;
      if (id) contId = id;
      const box = $("#ws-continue");
      if (!box || !contCwd) return;
      box.hidden = false;
      $("#cz-zed").textContent = "zed " + shq(contCwd);
      if (contId) { $("#cz-resume-box").hidden = false; $("#cz-resume").textContent = `cd ${shq(contCwd)} && claude --resume ${contId}`; }
    }
    document.querySelectorAll("[data-copy]").forEach((b) => b.addEventListener("click", async () => {
      const text = $("#" + b.dataset.copy).textContent;
      try { await navigator.clipboard.writeText(text); } catch {
        const r = document.createRange(); r.selectNodeContents($("#" + b.dataset.copy)); const s = getSelection(); s.removeAllRanges(); s.addRange(r); document.execCommand("copy");
      }
      const old = b.textContent; b.textContent = T("ws.copied"); setTimeout(() => (b.textContent = old), 1200);
    }));

    function permissionCard(ev) {
      const tc = ev.toolCall || {};
      const btns = h("div", { class: "row" });
      const card = h("div", { class: "perm" }, h("div", { class: "perm-title" }, "🔐 " + T("ws.permission")), h("div", { class: "perm-tool" }, tc.title || ""));
      const hasDiff = (tc.content || []).some((c) => c.type === "diff");
      if (tc.rawInput && !hasDiff) {
        const preview = tc.rawInput.command ? "$ " + tc.rawInput.command : JSON.stringify(tc.rawInput, null, 2);
        card.append(h("pre", { class: "tool-out" }, preview.length > 3000 ? preview.slice(0, 3000) + "…" : preview));
      }
      if (tc.content) { const box = h("div"); toolContent(box, tc.content); card.append(box); }
      for (const o of ev.options || []) {
        const cls = o.kind && o.kind.startsWith("reject") ? "danger" : o.kind === "allow_once" ? "primary" : "";
        btns.append(h("button", { class: cls, "data-opt": o.optionId, onclick: async (e) => {
          btns.querySelectorAll("button").forEach((b) => (b.disabled = true));
          try { await postJSON(`/api/sessions/${SID}/permission`, { request_id: ev.request_id, option_id: o.optionId }); }
          catch (err) { alert(err.message); btns.querySelectorAll("button").forEach((b) => (b.disabled = false)); }
        } }, o.name));
      }
      card.append(btns);
      perms.set(ev.request_id, { card, btns, options: ev.options || [] });
      return card;
    }

    // A form from the agent (AskUserQuestion: one or more questions, each with options and an "Other" box).
    const elicits = new Map();
    function elicitationCard(ev) {
      const card = h("form", { class: "perm ask" });
      card.append(h("div", { class: "perm-title" }, "❓ " + T("ws.question")));
      if (ev.message) card.append(h("div", { class: "ask-msg" }, ev.message));
      const props = (ev.schema && ev.schema.properties) || {};
      const readers = [];
      for (const [key, f] of Object.entries(props)) {
        const name = `${ev.request_id}-${key}`;
        const field = h("div", { class: "ask-field" });
        const opts = f.oneOf || (f.items && (f.items.anyOf || f.items.oneOf)) || (f.enum || (f.items && f.items.enum) || []).map((v) => ({ const: v, title: v }));
        const custom = f.type === "string" && !opts.length;
        if (custom) {
          // The "Other" box of the question above it.
          const inp = h("input", { type: "text", name, placeholder: T("ws.other_ph"), title: f.description || "" });
          field.classList.add("ask-other");
          field.append(inp);
          readers.push(() => [key, inp.value.trim() || undefined]);
        } else if (opts.length) {
          if (f.title) field.append(h("div", { class: "ask-head" }, f.title));
          if (f.description) field.append(h("div", { class: "ask-q" }, f.description));
          const multi = f.type === "array";
          const inputs = [];
          for (const o of opts) {
            const inp = h("input", { type: multi ? "checkbox" : "radio", name, value: o.const });
            inputs.push(inp);
            field.append(h("label", { class: "ask-opt" }, inp, h("span", {}, h("strong", {}, o.title || o.const), o.description ? h("span", { class: "muted small" }, " — " + o.description) : "")));
          }
          readers.push(() => {
            const picked = inputs.filter((i) => i.checked).map((i) => i.value);
            return [key, multi ? (picked.length ? picked : undefined) : picked[0]];
          });
        } else if (f.type === "boolean") {
          const inp = h("input", { type: "checkbox", name });
          field.append(h("label", { class: "ask-opt" }, inp, h("span", {}, f.title || f.description || key)));
          readers.push(() => [key, inp.checked]);
        } else {
          if (f.title || f.description) field.append(h("div", { class: "ask-q" }, f.title || f.description));
          const inp = h("input", { type: f.type === "number" || f.type === "integer" ? "number" : "text", name });
          field.append(inp);
          readers.push(() => [key, inp.value === "" ? undefined : f.type === "number" || f.type === "integer" ? Number(inp.value) : inp.value]);
        }
        card.append(field);
      }
      if (ev.mode === "url" && ev.url) card.append(h("a", { href: ev.url, target: "_blank", rel: "noopener" }, T("ws.open_link") + " ↗"));
      const btns = h("div", { class: "row" });
      const send = async (response) => {
        card.querySelectorAll("input, button").forEach((b) => (b.disabled = true));
        try { await postJSON(`/api/sessions/${SID}/elicit`, { request_id: ev.request_id, response }); }
        catch (err) { alert(err.message); card.querySelectorAll("input, button").forEach((b) => (b.disabled = false)); }
      };
      btns.append(
        h("button", { type: "submit", class: "primary" }, ev.mode === "url" ? T("ws.done") : T("ws.answer")),
        h("button", { type: "button", onclick: () => send({ action: "decline" }) }, T("ws.skip")),
      );
      card.append(btns);
      card.addEventListener("submit", (e) => {
        e.preventDefault();
        const content = {};
        for (const r of readers) { const [k, v] = r(); if (v !== undefined) content[k] = v; }
        // A picked option plus text in its "Other" box: the adapter would keep only the pick as the answer and pass
        // the text as a side note the agent tends to miss. Put both into the answer.
        for (const k of Object.keys(content)) {
          const base = k.endsWith("_custom") ? k.slice(0, -7) : null;
          if (base && typeof content[base] === "string" && content[base] !== "") {
            content[base] = `${content[base]} — ${content[k]}`;
            delete content[k];
          }
        }
        send({ action: "accept", content });
      });
      elicits.set(ev.request_id, card);
      return card;
    }

    // Images of a message travel as lines naming their ids; the agent opens them with its harnessr tool.
    const picLine = (id) => `🖼 Image #${id}: look at it with harnessr view_attachment(attachment_id=${id})`;
    function bubble(text) {
      const ids = [];
      const rest = (text || "").replace(/^🖼 Image #(\d+): look at it with harnessr view_attachment\(attachment_id=\1\)$/gm, (_, id) => { ids.push(id); return ""; });
      if (!ids.length) return h("div", { class: "bubble" }, text);
      const pics = h("div", { class: "msg-pics" }, ...ids.map((id) => h("a", { class: "thumb", href: "/files/" + id, target: "_blank" }, h("img", { src: "/files/" + id, alt: "#" + id }))));
      return h("div", { class: "bubble" }, rest.trim() || null, pics);
    }

    // Outcomes seen so far, for messages and requests of older history that is loaded later.
    const delivered = new Map(), deletedInbox = new Set(), resolved = new Map();
    function apply(ev, mode) {
      const old = mode === "hist";
      switch (ev.kind) {
        case "inbox": {
          if (deletedInbox.has(ev.id)) break;
          breakText();
          const state = h("span", { class: "inbox-state muted small" }, T("ws.inbox_waiting"));
          const del = h("button", { type: "button", class: "inbox-del", title: T("ws.inbox_delete"), onclick: async () => {
            del.disabled = true;
            try { await postJSON(`/api/sessions/${SID}/inbox_delete`, { id: ev.id }); }
            catch (e) { del.disabled = false; alert(e.message); }
          } }, "✕");
          const mine = ev.author === (window.ME || "human");
          const who = mine ? T("ws.you") : String(ev.author || "").replace(/^human:/, "👤 ");
          const el = h("div", { class: "msg user inbox" + (mine ? "" : " from-other") },
            h("div", { class: "who-line" }, "📨 " + who + (ev.interrupt ? " · ⏹" : ""), " ", state, del),
            bubble(ev.text));
          inboxEls.set(ev.id, { el, state, del });
          add(el);
          if (delivered.has(ev.id)) apply({ kind: "inbox_delivered", ids: [ev.id], via: delivered.get(ev.id) }, mode);
          break;
        }
        case "inbox_delivered":
          for (const id of ev.ids || []) {
            delivered.set(id, ev.via);
            const m = inboxEls.get(id), st = m && m.state;
            if (st) { m.del.remove(); st.textContent = "✓ " + T(ev.via === "hook" ? "ws.inbox_hook" : "ws.inbox_prompt"); st.classList.add("ok"); }
          }
          break;
        case "inbox_deleted":
          deletedInbox.add(ev.id);
          inboxEls.get(ev.id)?.el.remove();
          inboxEls.delete(ev.id);
          break;
        case "user":
          // Inbox messages handed over as a prompt are already shown as 📨 bubbles.
          if ((ev.text || "").startsWith("📨 ")) break;
          breakText();
          add(h("div", { class: "msg user" }, h("div", { class: "who-line" }, T("ws.you")), bubble(ev.text)));
          break;
        case "update": {
          const u = ev.update || {};
          switch (u.sessionUpdate) {
            case "agent_message_chunk":
              if (u.content && u.content.type === "text") {
                if (!assistant) { thought = null; assistant = h("div", { class: "md" }); add(h("div", { class: "msg agent" }, assistant)); assistantText = ""; }
                assistantText += u.content.text;
                renderAssistant();
              }
              break;
            case "agent_thought_chunk":
              if (u.content && u.content.type === "text") {
                if (!thought) { assistant = null; thoughtText = ""; thought = h("div", { class: "thought-body" }); add(h("details", { class: "thought" }, h("summary", {}, "💭 " + T("ws.thinking")), thought)); }
                thoughtText += u.content.text;
                thought.textContent = thoughtText;
              }
              break;
            case "tool_call": {
              breakText();
              const rec = tools.get(u.toolCallId) || toolCard(u);
              if (!rec.card.parentNode) add(rec.card);
              updateTool(rec, u);
              break;
            }
            case "tool_call_update": {
              let rec = tools.get(u.toolCallId);
              if (!rec) { rec = toolCard(u); add(rec.card); }
              updateTool(rec, u);
              break;
            }
            case "plan": {
              if (old && planEl) break;
              const entries = u.entries || [];
              const list = h("ul", { class: "plan-list" }, ...entries.map((e) => h("li", { class: "plan-" + e.status }, h("span", { class: "pmark" }, e.status === "completed" ? "☑" : e.status === "in_progress" ? "▶" : "☐"), e.content)));
              if (!planEl) { planEl = h("div", { class: "plan" }); add(planEl); }
              planEl.replaceChildren(h("div", { class: "plan-title" }, "🗒 " + T("ws.plan")), list);
              break;
            }
            case "current_mode_update":
              if (old) break;
              if (modeEl && u.currentModeId) modeEl.value = u.currentModeId;
              break;
            case "config_option_update":
              if (old) break;
              for (const o of u.configOptions || []) {
                if (o.id === "model" && modelEl && o.currentValue) modelEl.value = o.currentValue;
                if (o.id === "mode" && modeEl && o.currentValue) modeEl.value = o.currentValue;
                if (cfgEls.has(o.id) && o.currentValue != null) cfgEls.get(o.id).value = o.currentValue;
              }
              break;
            case "usage_update": {
              if (old) break;
              const el = $("#ws-usage");
              if (el && u.used != null && u.size) el.textContent = `context ${Math.round((100 * u.used) / u.size)}%`;
              break;
            }
          }
          break;
        }
        case "permission":
          breakText();
          add(permissionCard(ev));
          if (resolved.has(ev.request_id)) apply(resolved.get(ev.request_id), "hist");
          else if (!old) { asks.add(ev.request_id); showWaiting(); }
          break;
        case "elicitation":
          breakText();
          add(elicitationCard(ev));
          if (resolved.has(ev.request_id)) apply(resolved.get(ev.request_id), "hist");
          else if (!old) { asks.add(ev.request_id); showWaiting(); }
          break;
        case "elicitation_resolved": {
          resolved.set(ev.request_id, ev);
          if (!old) { asks.delete(ev.request_id); showWaiting(); }
          const card = elicits.get(ev.request_id);
          if (card) {
            const r = ev.response || {};
            const c = r.content || {};
            // Show what was answered (also after a reload, from the replayed history).
            card.querySelectorAll("input").forEach((i) => {
              const key = i.name.slice(ev.request_id.length + 1);
              const v = c[key];
              if (i.type === "radio") i.checked = v === i.value;
              else if (i.type === "checkbox") i.checked = Array.isArray(v) ? v.includes(i.value) : v === true;
              else if (v !== undefined) i.value = v;
              i.disabled = true;
            });
            card.querySelectorAll("button").forEach((b) => (b.disabled = true));
            card.classList.add("resolved");
            card.querySelector(".perm-title").textContent = "❓ " + T("ws.question") + " · " + (r.action === "accept" ? T("ws.answered") : T("ws.skipped"));
          }
          break;
        }
        case "permission_resolved": {
          resolved.set(ev.request_id, ev);
          if (!old) { asks.delete(ev.request_id); showWaiting(); }
          const p = perms.get(ev.request_id);
          if (p) {
            p.btns.querySelectorAll("button").forEach((b) => { b.disabled = true; if (b.dataset.opt === ev.optionId) b.classList.add("chosen"); });
            p.card.classList.add("resolved");
            if (!ev.optionId) p.card.classList.add("cancelled");
          }
          break;
        }
        case "status":
          if (old) {
            if (ev.error && !(ev.status === "ended" && histStatus === "ended")) add(errBox(ev.error));
            histStatus = ev.status || histStatus;
            break;
          }
          setStatus(ev.status);
          if (ev.cwd) CWD = ev.cwd;
          if (ev.cwd || ev.agent_session_id) showContinue(ev.cwd, ev.agent_session_id);
          if (ev.branch) { const br = $("#ws-branch"); br.hidden = false; br.textContent = "⎇ " + ev.branch; }
          if (ev.modes) fillSelect(modeEl, ev.modes, ev.mode);
          if (ev.models) fillSelect(modelEl, ev.models, ev.model);
          if (ev.config) renderConfig(ev.config);
          if (ev.config_value && cfgEls.has(ev.config_value.id)) cfgEls.get(ev.config_value.id).value = ev.config_value.value;
          if (ev.mode && modeEl) modeEl.value = ev.mode;
          if (ev.model && modelEl) modelEl.value = ev.model;
          if (ev.status === "idle" || ev.status === "running") firstTree();
          if (ev.cwd && bornHere) { bornHere = false; syncRoots(); }
          if ((ev.status === "ended" || ev.status === "error") && OWN_ROOT.startsWith("session:")) syncRoots();
          // After "End session" the killed agent still sends the tail of its log: that is not an error.
          if (ev.error && mode !== "prelude" && !(ev.status === "ended" && lastEvStatus === "ended")) add(errBox(ev.error));
          lastEvStatus = ev.status || lastEvStatus;
          break;
        case "task": {
          // The agent claimed another task: this session now belongs to it.
          breakText();
          add(h("div", { class: "turn-end" }, `↪ ${T("ws.now_on")} `, h("a", { href: `/t/${ev.task_id}` }, ev.title)));
          if (old) break;
          const el = $("#ws-task"), a = el.querySelector("a");
          el.hidden = false; a.href = `/t/${ev.task_id}`; a.textContent = ev.title; TASK = String(ev.task_id);
          break;
        }
        case "turn_end":
          breakText();
          add(h("div", { class: "turn-end" }, `— ${T("ws.turn_end")}` + (ev.stopReason && ev.stopReason !== "end_turn" ? ` (${ev.stopReason})` : "") + " —"));
          if (!old) refreshSoon();
          break;
        case "error":
          breakText();
          add(errBox(ev.message));
          break;
      }
    }

    // The page was opened while the agent was still starting.
    let bornHere = !!statusEl && statusEl.dataset.status === "starting";
    if (bornHere) treeEl.replaceChildren(h("p", { class: "muted small" }, T("ws.status.starting") + "…"));
    if (statusEl) setStatus(statusEl.dataset.status);
    // Only the end of a long chat is loaded; older parts come when scrolled up to them.
    const PAGE = Number(new URLSearchParams(location.search).get("page")) || 300;
    let firstSeq = 0, loadingOld = false, histStatus = "";
    const es = new EventSource(`/api/sessions/${SID}/events?tail=${PAGE}`);
    es.addEventListener("prelude", (m) => { try { apply(JSON.parse(m.data), "prelude"); } catch (e) { console.error(e); } });
    es.addEventListener("first", (m) => { firstSeq = Number(m.data) || 0; setTimeout(loadOlder, 100); });
    es.onmessage = (m) => {
      const seq = Number(m.lastEventId || 0);
      if (seq && seq <= lastSeq) return; // replay after reconnect
      if (seq) lastSeq = seq;
      try { apply(JSON.parse(m.data)); } catch (e) { console.error(e); }
    };
    const olderBox = h("div", { class: "older muted small" });
    log.prepend(olderBox);
    async function loadOlder() {
      // Also while the chat does not fill the window yet (nothing to scroll).
      if (loadingOld || firstSeq <= 1 || (log.scrollTop > 600 && log.scrollHeight > log.clientHeight + 10)) return;
      loadingOld = true;
      olderBox.textContent = T("ws.loading_older");
      try {
        const { events } = await getJSON(`/api/sessions/${SID}/history?before=${firstSeq}&limit=${PAGE}`);
        // Text being streamed at the end of the chat must not continue in the older part.
        const keep = { assistant, assistantText, thought, thoughtText };
        flushAssistant(); assistant = null; assistantText = ""; thought = null; thoughtText = "";
        hist = h("div", { class: "older-page" }); histStatus = "";
        for (const [seq, data] of events) { try { apply(JSON.parse(data), "hist"); } catch (e) { console.error(e); } firstSeq = seq; }
        if (raf) { cancelAnimationFrame(raf); raf = 0; }
        flushAssistant();
        const page = hist; hist = null;
        ({ assistant, assistantText, thought, thoughtText } = keep);
        if (!events.length) firstSeq = 0; else firstSeq = events[0][0];
        // Keep what the user is looking at in place.
        const below = log.scrollHeight - log.scrollTop;
        olderBox.after(page);
        log.scrollTop = log.scrollHeight - below; lastTop = log.scrollTop;
      } catch (e) { olderBox.textContent = e.message; loadingOld = false; return; }
      olderBox.textContent = "";
      loadingOld = false;
      if (firstSeq > 1) setTimeout(loadOlder, 50);
    }
    log.addEventListener("scroll", () => { if (log.scrollTop < 600) loadOlder(); }, { passive: true });

    // Images waiting to be sent with the message: pasted, dropped, or picked with the button.
    let pics = [];
    const picsEl = $("#chat-pics"), picFile = $("#ws-pic-file");
    function showPics() {
      picsEl.hidden = !pics.length;
      picsEl.replaceChildren(...pics.map((p) => h("div", { class: "chat-pic" }, h("img", { src: p.url, alt: p.file.name }),
        h("button", { type: "button", title: T("ws.image_remove"), "aria-label": T("ws.image_remove"), onclick: () => { pics = pics.filter((x) => x !== p); URL.revokeObjectURL(p.url); showPics(); } }, "✕"))));
    }
    function addPics(files) {
      const imgs = [...files].filter((f) => f.type.startsWith("image/") && f.type !== "image/svg+xml");
      for (const f of imgs) {
        const ext = f.type.split("/")[1].replace("jpeg", "jpg");
        const file = /\.\w+$/.test(f.name) ? f : new File([f], `image.${ext}`, { type: f.type });
        pics.push({ file, url: URL.createObjectURL(file) });
      }
      if (imgs.length) { showPics(); promptEl.focus({ preventScroll: true }); }
      return imgs.length;
    }
    // Sends those not sent yet; returns the lines for the message.
    async function uploadPics(list) {
      const fresh = list.filter((p) => !p.id);
      if (fresh.length) {
        const form = new FormData();
        fresh.forEach((p) => form.append("files", p.file, p.file.name));
        const r = await getJSON(`/api/sessions/${SID}/images`, { method: "POST", body: form });
        fresh.forEach((p, i) => (p.id = r.ids[i]));
      }
      return list.map((p) => picLine(p.id)).join("\n");
    }
    document.addEventListener("paste", (e) => {
      // Text pasted elsewhere (file filter, commit message…) is none of the chat's business.
      if (e.target !== promptEl && e.target.closest && e.target.closest("input, textarea")) return;
      if (addPics(e.clipboardData.files)) e.preventDefault();
    });
    const chatEl = $(".ws-chat"), hasFiles = (e) => [...e.dataTransfer.types].includes("Files");
    chatEl.addEventListener("dragover", (e) => { if (hasFiles(e)) { e.preventDefault(); chatEl.classList.add("over"); } });
    chatEl.addEventListener("dragleave", (e) => { if (!chatEl.contains(e.relatedTarget)) chatEl.classList.remove("over"); });
    chatEl.addEventListener("drop", (e) => { if (hasFiles(e)) { e.preventDefault(); chatEl.classList.remove("over"); addPics(e.dataTransfer.files); } });
    $("#ws-pic").addEventListener("click", () => picFile.click());
    picFile.addEventListener("change", () => { addPics(picFile.files); picFile.value = ""; });

    let sending = false;
    $("#composer").addEventListener("submit", async (e) => {
      e.preventDefault();
      if (sending) return;
      const typed = promptEl.value, sent = pics;
      let text = typed.trim();
      if (sent.length) {
        sending = true; picsEl.classList.add("sending");
        try { text = [text, await uploadPics(sent)].filter(Boolean).join("\n\n"); }
        catch (err) { add(errBox(err.message)); return; }
        finally { sending = false; picsEl.classList.remove("sending"); }
      }
      if (curStatus === "ended" || curStatus === "error") {
        // An ended session cannot continue: start a new one like it and go there.
        const btn = $("#ws-send");
        btn.disabled = true;
        try { const r = await postJSON(`/api/sessions/${SID}/restart`, { text, mode: modeEl ? modeEl.value : "", model: modelEl && !modelEl.hidden ? modelEl.value : "" }); location.href = `/s/${r.id}`; }
        catch (err) { btn.disabled = false; add(errBox(err.message)); }
        return;
      }
      if (!text) return;
      promptEl.value = ""; pics = pics.filter((p) => !sent.includes(p)); showPics();
      // While the agent works, a message does not interrupt it: it gets it at its next step.
      const interrupt = e.submitter && e.submitter.id === "ws-interrupt";
      try {
        if (curStatus === "running" || interrupt) await postJSON(`/api/sessions/${SID}/inbox`, { text, interrupt });
        else await postJSON(`/api/sessions/${SID}/prompt`, { text });
      }
      catch (err) { promptEl.value = typed; pics = [...sent, ...pics]; showPics(); add(errBox(err.message)); }
    });
    promptEl.addEventListener("keydown", (e) => { if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) { e.preventDefault(); $("#composer").requestSubmit(); } });
    $("#ws-cancel").addEventListener("click", () => postJSON(`/api/sessions/${SID}/cancel`).catch((e) => add(errBox(e.message))));
    $("#ws-stop").addEventListener("click", async (e) => {
      if (!confirm(T("ws.stop_confirm"))) return;
      const btn = e.currentTarget;
      btn.disabled = true;
      try { await postJSON(`/api/sessions/${SID}/stop`); location.href = `/p/${encodeURIComponent(P)}`; }
      catch (err) { btn.disabled = false; add(errBox(err.message)); }
    });
    const live = () => curStatus !== "ended" && curStatus !== "error"; // ended: the choice applies to the new session
    modelEl && modelEl.addEventListener("change", () => live() && postJSON(`/api/sessions/${SID}/model`, { model: modelEl.value }).catch((e) => add(errBox(e.message))));
    modeEl && modeEl.addEventListener("change", () => live() && postJSON(`/api/sessions/${SID}/mode`, { mode: modeEl.value }).catch((e) => add(errBox(e.message))));
    setTimeout(() => { if (curStatus !== "starting") firstTree(); }, 2500);
  }

  if (!SID) { loadTree(); loadStatus(); }
})();
