// File drop zones: drag & drop, clipboard paste (Ctrl+V) and previews.
document.querySelectorAll("[data-drop]").forEach((zone) => {
  const input = zone.querySelector("input[type=file]");
  const previews = zone.querySelector(".previews");
  const form = zone.closest("form");

  const auto = form && form.hasAttribute("data-autosubmit");
  const submit = () => {
    if (!auto || !input.files.length) return;
    zone.classList.add("uploading");
    zone.querySelector("span").textContent = document.documentElement.dataset.uploading || "…";
    form.submit();
  };
  // Firefox may restore a file input after reload; an auto-upload zone must start empty.
  if (auto) { input.value = ""; window.addEventListener("pageshow", () => { input.value = ""; }); }
  const add = (files) => {
    const dt = new DataTransfer();
    if (!auto) for (const f of input.files) dt.items.add(f);
    for (const f of files) dt.items.add(f);
    input.files = dt.files;
    render();
    submit();
  };
  zone.addFiles = add;
  const render = () => {
    const btn = form && form.querySelector("[data-upload-btn]");
    if (btn) btn.hidden = !input.files.length;
    previews.innerHTML = "";
    for (const f of input.files) {
      if (f.type.startsWith("image/")) {
        const img = document.createElement("img");
        img.src = URL.createObjectURL(f);
        img.title = f.name;
        previews.appendChild(img);
      } else {
        const s = document.createElement("span");
        s.textContent = f.name;
        previews.appendChild(s);
      }
    }
  };
  input.addEventListener("change", () => { render(); submit(); });
  ["dragenter", "dragover"].forEach((ev) =>
    zone.addEventListener(ev, (e) => { e.preventDefault(); zone.classList.add("over"); }));
  ["dragleave", "drop"].forEach((ev) =>
    zone.addEventListener(ev, (e) => { e.preventDefault(); zone.classList.remove("over"); }));
  zone.addEventListener("drop", (e) => add(e.dataTransfer.files));
  // Paste anywhere inside the surrounding form (e.g. into the textarea).
  form && form.addEventListener("paste", (e) => {
    const files = [...e.clipboardData.items].filter((i) => i.kind === "file").map((i, n) => {
      const f = i.getAsFile();
      const ext = (f.type.split("/")[1] || "png").replace("jpeg", "jpg");
      return new File([f], f.name && f.name !== "image.png" ? f.name : `paste-${Date.now()}-${n}.${ext}`, { type: f.type });
    });
    if (files.length) { e.preventDefault(); add(files); }
  });
  // Images pasted on the page outside any form wait in the comment being written (sent with it). Only with the
  // mouse over the images section do they upload straight to the task.
  auto && document.addEventListener("paste", (e) => {
    if (e.target.closest && e.target.closest("form")) return;
    const files = [...e.clipboardData.items].filter((i) => i.kind === "file").map((i, n) => {
      const f = i.getAsFile();
      const ext = (f.type.split("/")[1] || "png").replace("jpeg", "jpg");
      return new File([f], `paste-${Date.now()}-${n}.${ext}`, { type: f.type });
    });
    if (!files.length) return;
    e.preventDefault();
    const comment = document.querySelector("form[data-comment]");
    if (!comment || form.parentElement.matches(":hover")) { add(files); return; }
    comment.querySelector("[data-drop]").addFiles(files);
    comment.querySelector("textarea").focus({ preventScroll: true });
    comment.scrollIntoView({ block: "center" });
  });
});

// Avoid double submits of forms that leave the page (not ones handled in JS, like the chat composer).
document.querySelectorAll("form").forEach((f) =>
  f.addEventListener("submit", (e) => setTimeout(() => {
    if (e.defaultPrevented) return;
    f.querySelectorAll("button").forEach((b) => (b.disabled = true));
  }, 0)));

// Live refresh: reload when something changed and the user is not typing.
(async () => {
  if (location.pathname === "/login" || document.querySelector("[data-ws], [data-no-reload]")) return;
  let last = null;
  // Watch only what this page shows: a task, a project board, or everything (overview, activity).
  const m = location.pathname.match(/^\/(t|p)\/([^/]+)\/?$/);
  const scope = !m ? "" : m[1] === "t" ? `?task=${m[2]}` : `?project=${encodeURIComponent(decodeURIComponent(m[2]))}`;
  const busy = () => {
    if (document.querySelector(".lightbox.open")) return true;
    // Reloading would throw a video or sound back to the start.
    if ([...document.querySelectorAll("video, audio")].some((v) => v.currentTime > 0.5 && !v.ended)) return true;
    const a = document.activeElement;
    if (a && (a.tagName === "TEXTAREA" || a.tagName === "INPUT" || a.tagName === "SELECT")) return true;
    if ([...document.querySelectorAll("textarea, input:not([type=hidden]):not([type=checkbox])")].some((el) => el.value && el.defaultValue !== el.value)) return true;
    if ([...document.querySelectorAll("input[type=file]")].some((el) => el.files.length)) return true;
    return !!document.querySelector("details.pop[open], details.edit[open], dialog[open], .card.dragging");
  };
  const tick = async () => {
    try {
      const r = await fetch("/api/changes" + scope, { cache: "no-store" });
      if (!r.ok) return;
      const { last: now } = await r.json();
      if (last === null) { last = now; return; }
      // Keep the old marker while the user is busy, so the reload happens afterwards.
      if (now !== last && !busy() && document.visibilityState === "visible") location.reload();
    } catch (_) {}
  };
  await tick();
  setInterval(tick, 5000);
})();

// Board drag & drop: reorder within a column or move to another column (changes status).
(() => {
  const board = document.querySelector("[data-board]");
  if (!board) return;
  let dragged = null;
  let moved = false;
  // The browser's own picture of the dragged card comes out huge on some (scaled) displays: hide it and move
  // a copy of the card instead.
  const blank = new Image();
  blank.src = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
  let ghost = null, grabX = 0, grabY = 0;
  const place = (e) => { if (ghost) ghost.style.transform = `translate(${e.clientX - grabX}px, ${e.clientY - grabY}px) rotate(1deg)`; };
  document.addEventListener("dragover", place);

  board.querySelectorAll(".card[draggable]").forEach((card) => {
    card.addEventListener("dragstart", (e) => {
      dragged = card;
      moved = false;
      e.dataTransfer.effectAllowed = "move";
      e.dataTransfer.setData("text/plain", card.dataset.id);
      e.dataTransfer.setDragImage(blank, 0, 0);
      const box = card.getBoundingClientRect();
      grabX = e.clientX - box.left; grabY = e.clientY - box.top;
      ghost = card.cloneNode(true);
      ghost.classList.add("drag-ghost");
      ghost.style.width = box.width + "px";
      place(e);
      document.body.append(ghost);
      setTimeout(() => card.classList.add("dragging"), 0);
    });
    card.addEventListener("dragend", async () => {
      card.classList.remove("dragging");
      if (ghost) { ghost.remove(); ghost = null; }
      board.querySelectorAll(".col").forEach((c) => c.classList.remove("over"));
      if (!moved) return;
      const col = card.closest(".col");
      const next = card.nextElementSibling;
      const res = await fetch(`/api/tasks/${card.dataset.id}/move`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ status: col.dataset.status, before: next ? Number(next.dataset.id) : null }),
      });
      if (!res.ok) alert(await res.text());
      location.reload();
    });
    // A click right after a drag should not open the task.
    card.addEventListener("click", (e) => { if (card.classList.contains("dragging")) e.preventDefault(); });
  });

  // ✕ on finished cards (the card itself is a link).
  board.querySelectorAll(".card-del").forEach((b) => b.addEventListener("click", async (e) => {
    e.preventDefault(); e.stopPropagation();
    if (!confirm(b.dataset.confirm)) return;
    b.disabled = true;
    const res = await fetch(`/api/tasks/${b.closest(".card").dataset.id}/delete`, { method: "POST" }).catch(() => null);
    if (res && res.ok) { location.reload(); return; }
    b.disabled = false;
    alert(res ? new DOMParser().parseFromString(await res.text(), "text/html").body.querySelector(".error")?.textContent || res.status : "offline");
  }));

  // The card that the pointer is above (drop position = before it).
  const after = (list, y) => {
    let best = null, bestOffset = -Infinity;
    list.querySelectorAll(".card:not(.dragging)").forEach((c) => {
      const box = c.getBoundingClientRect();
      const off = y - box.top - box.height / 2;
      if (off < 0 && off > bestOffset) { bestOffset = off; best = c; }
    });
    return best;
  };

  board.querySelectorAll(".col").forEach((col) => {
    const list = col.querySelector(".col-cards");
    col.addEventListener("dragover", (e) => {
      if (!dragged) return;
      e.preventDefault();
      col.classList.add("over");
      const ref = after(list, e.clientY);
      if (ref) { if (ref !== dragged.nextElementSibling) list.insertBefore(dragged, ref); }
      else if (list.lastElementChild !== dragged) list.appendChild(dragged);
      moved = true;
    });
    col.addEventListener("dragleave", (e) => { if (!col.contains(e.relatedTarget)) col.classList.remove("over"); });
    col.addEventListener("drop", (e) => e.preventDefault());
  });
})();

// "Give to a running agent" (board cards, task page).
(() => {
  const dlg = document.getElementById("give");
  if (!dlg) return;
  document.querySelectorAll("[data-give]").forEach((b) => b.addEventListener("click", (e) => {
    e.preventDefault(); e.stopPropagation();
    dlg.querySelector("form").action = `/t/${b.dataset.give}/give`;
    dlg.querySelector(".give-task").textContent = `#${b.dataset.give} ${b.dataset.title}`;
    dlg.showModal();
  }));
  dlg.addEventListener("click", (e) => { if (e.target === dlg || e.target.closest("[data-close]")) dlg.close(); });
})();

// Theme toggle: auto → light → dark (stored in localStorage, applied in <head> to avoid a flash).
(() => {
  const order = ["auto", "light", "dark"];
  const svg = (d) => `<svg viewBox="0 0 24 24" width="17" height="17" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">${d}</svg>`;
  const icons = {
    auto: svg('<rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/>'),
    light: svg('<circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/>'),
    dark: svg('<path d="M21 12.8A9 9 0 1 1 11.2 3a7 7 0 0 0 9.8 9.8z"/>'),
  };
  const root = document.documentElement;
  const get = () => root.dataset.theme || "auto";
  const paint = () => document.querySelectorAll("[data-theme-toggle]").forEach((b) => {
    b.innerHTML = icons[get()];
    b.title = "Theme: " + get();
  });
  document.querySelectorAll("[data-theme-toggle]").forEach((b) => b.addEventListener("click", (e) => {
    e.preventDefault();
    const next = order[(order.indexOf(get()) + 1) % order.length];
    if (next === "auto") { delete root.dataset.theme; localStorage.removeItem("theme"); }
    else { root.dataset.theme = next; localStorage.setItem("theme", next); }
    paint();
  }));
  paint();
})();

// Board → Machines: add the project on a machine (join existing checkout or clone), polling the job.
document.querySelectorAll("form.machine-add").forEach((form) => {
  const box = form.closest(".machines");
  const slug = box.dataset.slug, worker = form.dataset.worker;
  const T = (k) => box.dataset[k] || "";
  const status = form.querySelector(".status"), out = form.querySelector(".out"), btn = form.querySelector("button");
  const url = `/p/${encodeURIComponent(slug)}/machines`;
  const show = (job) => {
    const running = job.state === "running";
    btn.disabled = running;
    status.textContent = running ? T("running") : job.state === "ok" ? "✓ " + T("done") : "";
    if (job.output) { out.hidden = false; out.textContent = job.output; out.classList.toggle("err", job.state === "error"); }
    if (job.state === "ok" && !form.querySelector(".reload")) {
      const b = document.createElement("button"); b.type = "button"; b.className = "reload"; b.textContent = T("reload");
      b.onclick = () => location.reload(); btn.replaceWith(b);
    }
  };
  const poll = async () => {
    try {
      const r = await fetch(`${url}/${encodeURIComponent(worker)}`, { cache: "no-store" });
      const job = await r.json(); show(job);
      if (job.state === "running") setTimeout(poll, 2000);
    } catch (_) { setTimeout(poll, 4000); }
  };
  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    out.hidden = true;
    show({ state: "running" });
    try {
      const r = await fetch(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ worker, path: form.path.value }) });
      if (!r.ok) {
        const t = await r.text(); const d = new DOMParser().parseFromString(t, "text/html");
        show({ state: "error", output: d.querySelector(".error")?.textContent || t.slice(0, 400) }); return;
      }
      poll();
    } catch (err) { show({ state: "error", output: String(err) }); }
  });
  if (form.dataset.running) { show({ state: "running" }); poll(); }
});

// Lightbox: image thumbnails open in an overlay; ←/→ (or swipe) walk through every image on the page.
(() => {
  let box = null, list = [], at = 0, sx = null;
  const build = () => {
    box = document.createElement("div");
    box.className = "lightbox";
    box.innerHTML = `<figure><img alt=""><figcaption><span class="lb-cap"></span><span class="lb-n muted"></span>
      <a class="lb-orig" target="_blank" title="Original">↗</a><a class="lb-dl" download>⬇</a></figcaption></figure>
      <button type="button" class="lb-prev" aria-label="Previous">‹</button><button type="button" class="lb-next" aria-label="Next">›</button>
      <button type="button" class="lb-close" aria-label="Close">✕</button>`;
    document.body.appendChild(box);
    box.addEventListener("click", (e) => {
      if (e.target.closest(".lb-prev")) show(at - 1);
      else if (e.target.closest(".lb-next")) show(at + 1);
      else if (e.target.closest(".lb-close") || e.target === box || e.target.tagName === "FIGURE") close();
      else if (e.target.tagName === "IMG") box.classList.toggle("zoom");
    });
    box.addEventListener("touchstart", (e) => { sx = e.touches[0].clientX; }, { passive: true });
    box.addEventListener("touchend", (e) => {
      if (sx === null) return;
      const dx = e.changedTouches[0].clientX - sx; sx = null;
      if (Math.abs(dx) > 50) show(at + (dx < 0 ? 1 : -1));
    });
  };
  // Screen-size version of an attachment (the original can be several MB); other images as they are.
  const big = (a) => (/^\/files\/\d+$/.test(a.getAttribute("href")) ? a.getAttribute("href") + "?view=1" : a.href);
  let token = 0;
  const show = (i) => {
    if (!list.length) return;
    at = (i + list.length) % list.length;
    const a = list[at], img = box.querySelector("img"), my = ++token;
    box.classList.remove("zoom");
    // The thumbnail is cached already: show it at once, swap in the sharp one when it has arrived.
    const small = a.querySelector("img")?.currentSrc;
    img.src = small || big(a);
    box.classList.toggle("loading", !!small);
    const full = new Image();
    full.onload = () => {
      if (my !== token) return;
      img.src = full.src; box.classList.remove("loading");
      // Then the neighbours, one after another, so flipping is instant without slowing this one down.
      const next = [1, -1].map((d) => list[(at + d + list.length) % list.length]).filter((n) => n && n !== a);
      (function pre(k) { if (k < next.length && my === token) { const p = new Image(); p.onload = p.onerror = () => pre(k + 1); p.src = big(next[k]); } })(0);
    };
    full.onerror = () => { if (my === token) box.classList.remove("loading"); };
    full.src = big(a);
    box.querySelector(".lb-cap").textContent = a.title || a.querySelector("img")?.alt || "";
    box.querySelector(".lb-n").textContent = list.length > 1 ? `${at + 1} / ${list.length}` : "";
    box.querySelector(".lb-orig").href = a.href;
    // The download link next to the thumbnail (attachments of tasks have one).
    const from = a.parentElement.querySelector(".att-dl"), dl = box.querySelector(".lb-dl");
    dl.hidden = !from;
    if (from) { dl.href = from.href; dl.download = from.download; dl.textContent = "⬇ " + from.title.split(" ")[0]; }
    box.querySelectorAll(".lb-prev, .lb-next").forEach((b) => (b.hidden = list.length < 2));
  };
  const close = () => { box.classList.remove("open"); document.body.classList.remove("lb-on"); };
  document.addEventListener("click", (e) => {
    const a = e.target.closest("a.thumb");
    if (!a || e.ctrlKey || e.metaKey || e.shiftKey || e.button !== 0) return;
    e.preventDefault();
    if (!box) build();
    // Every image on the page once, in page order (the same file can show up in the gallery and the timeline).
    const seen = new Set();
    list = [...document.querySelectorAll("a.thumb")].filter((t) => !seen.has(t.href) && seen.add(t.href));
    box.classList.add("open"); document.body.classList.add("lb-on");
    show(list.findIndex((t) => t.href === a.href));
  });
  document.addEventListener("keydown", (e) => {
    if (!box?.classList.contains("open")) return;
    if (e.key === "Escape") close();
    else if (e.key === "ArrowLeft") show(at - 1);
    else if (e.key === "ArrowRight") show(at + 1);
    else return;
    e.preventDefault();
  });
})();

// Storage page: ticking finished tasks, worktrees and builds of the machines.
(() => {
  const size = (n) => n < 1048576 ? Math.round(n / 1024) + " kB" : n < 1073741824 ? (n / 1048576).toFixed(1) + " MB" : (n / 1073741824).toFixed(1) + " GB";
  const form = document.getElementById("stor-tasks");
  if (form) {
    const boxes = [...form.querySelectorAll("input[name=id]")], all = form.querySelector("[data-all]"), info = form.querySelector("[data-picked]");
    const update = () => {
      const on = boxes.filter((b) => b.checked), sum = (k) => on.reduce((n, b) => n + Number(b.dataset[k]), 0);
      info.textContent = on.length ? `${info.dataset.label}: ${on.length} · ${size(sum("size") + sum("chat"))}` : info.dataset.none;
      form.querySelectorAll("button[name=action]").forEach((b) => (b.disabled = !on.length));
      all.checked = on.length === boxes.length;
      all.indeterminate = on.length > 0 && !all.checked;
    };
    all.addEventListener("change", () => { boxes.forEach((b) => (b.checked = all.checked)); update(); });
    form.addEventListener("change", update);
    form.querySelectorAll("button[name=action]").forEach((b) => b.addEventListener("click", (e) => {
      if (!confirm(`${b.dataset.confirm}\n\n${info.textContent}`)) e.preventDefault();
    }));
    update();
  }

  const sec = document.getElementById("machines");
  if (!sec) return;
  const T = sec.dataset;
  const el = (tag, cls, text) => { const x = document.createElement(tag); if (cls) x.className = cls; if (text != null) x.textContent = text; return x; };
  const load = async (box) => {
    const url = `/api/storage/${encodeURIComponent(box.dataset.machine)}`;
    let items;
    try {
      const r = await fetch(url, { cache: "no-store" });
      if (!r.ok) throw new Error(await r.text());
      items = (await r.json()).items;
    } catch (e) { box.replaceChildren(el("p", "small error", `${T.fail}: ${e.message}`)); return; }
    if (!items.length) { box.replaceChildren(el("p", "small muted", T.empty)); return; }
    const total = (i) => (i.kind === "worktree" ? i.size : i.build_size);
    items.sort((a, b) => (b.kind === "worktree") - (a.kind === "worktree") || total(b) - total(a));
    const table = el("table", "stor"), body = el("tbody");
    for (const i of items) {
      const tr = el("tr"), what = el("td"), num = el("td", "num", size(total(i))), acts = el("td", "acts");
      const head = el("div");
      if (i.kind !== "worktree") head.append(`${T.build}: ${i.builds.join(", ")} `, el("span", "small muted", i.kind === "main" ? `${T.main} ${i.project}` : T.other));
      else if (i.tasks.length) i.tasks.forEach((x, n) => { if (n) head.append(", "); const a = el("a", "", `#${x.id} ${x.title}`); a.href = `/t/${x.id}`; head.append(a); });
      else head.append(i.branch || i.project);
      what.append(head, el("code", "small muted", i.path));
      if (i.kind === "worktree") {
        what.append(el("div", "small " + (i.keep.length ? "muted" : ""), i.keep.length ? i.keep.join(" · ") : "✓ " + T.ready));
        if (i.build_size) num.append(el("div", "small muted", `${T.build} ${size(i.build_size)}`));
      }
      const act = (label, op, cls, ask, force) => {
        const b = el("button", cls, label); b.type = "button"; b.disabled = !!(i.busy ?? i.in_use);
        if (b.disabled && i.in_use) b.title = i.in_use;
        b.onclick = async () => {
          if (!confirm(ask)) return;
          acts.querySelectorAll("button").forEach((x) => (x.disabled = true));
          const note = el("div", "small muted", T.working); acts.append(note);
          try {
            const r = await fetch(`${url}/${op}`, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ path: i.path, force }) });
            if (!r.ok) throw new Error(await r.text());
            acts.replaceChildren(el("span", "small", `✓ ${T.freed} ${size((await r.json()).freed)}`));
            if (op === "clean" && i.kind === "worktree") load(box);
          } catch (e) {
            note.className = "small error"; note.textContent = e.message;
            acts.querySelectorAll("button").forEach((x) => (x.disabled = false));
          }
        };
        acts.append(b);
      };
      if (i.build_size) act(T.clean, "clean", "", `${T.cleanAsk}\n\n${i.path}\n${size(i.build_size)}`, false);
      if (i.kind === "worktree") {
        const lose = i.lose.length ? `\n\n⚠ ${T.lose}\n${i.lose.join("\n")}` : "";
        act(T.remove, "remove", "danger", `${T.removeAsk}\n\n${i.path}${lose}`, !i.removable);
      }
      tr.append(what, num, acts); body.append(tr);
    }
    table.append(body);
    const wrap = el("div", "stor-scroll"); wrap.append(table); box.replaceChildren(wrap);
  };
  sec.querySelectorAll("[data-machine]").forEach(load);
})();

// The bell: questions, reviews and permission requests waiting for the human, on every page.
(() => {
  const bell = document.getElementById("bell");
  if (!bell) return;
  const list = bell.querySelector(".bell-list"), badge = bell.querySelector(".bell-n");
  const title = document.title;
  const count = (n) => { document.title = n ? `(${n}) ${title}` : title; badge.textContent = n > 99 ? "99+" : n; badge.hidden = !n; bell.classList.toggle("has", n > 0); };
  // Not while an answer is being written.
  const typing = () => bell.open && [...list.querySelectorAll("input[name=answer]")].some((i) => i.value || i === document.activeElement);
  let shown = "";
  const load = async () => {
    if (typing()) return;
    try {
      const r = await fetch("/api/notifications", { cache: "no-store" });
      if (!r.ok || r.redirected) return;
      const html = await r.text();
      if (typing() || html === shown) return;
      shown = html;
      const at = bell.querySelector(".pop-body").scrollTop;
      list.innerHTML = html;
      bell.querySelector(".pop-body").scrollTop = at;
      count(Number(list.firstElementChild.dataset.count));
    } catch (_) {}
  };
  // Answer right here, without leaving the page.
  list.addEventListener("submit", async (e) => {
    e.preventDefault();
    const form = e.target, data = new URLSearchParams(new FormData(form, e.submitter));
    const box = form.closest(".qbox"), buttons = box.querySelectorAll("button");
    buttons.forEach((b) => (b.disabled = true));
    try {
      const r = await fetch(form.action, form.hasAttribute("data-json")
        ? { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(Object.fromEntries(data)) }
        : { method: "POST", body: data });
      if (!r.ok) throw new Error(r.status);
      box.remove(); shown = "";
      document.activeElement.blur();
      await load();
    } catch (err) { buttons.forEach((b) => (b.disabled = false)); alert(`${bell.dataset.failed}: ${err.message}`); }
  });
  bell.addEventListener("toggle", () => { if (bell.open) load(); });
  document.addEventListener("click", (e) => { if (bell.open && !bell.contains(e.target) && e.target.isConnected) bell.open = false; });
  document.addEventListener("keydown", (e) => { if (e.key === "Escape") bell.open = false; });
  load();
  setInterval(load, 10000); // in background tabs too: the count is in the title
  document.addEventListener("visibilitychange", () => { if (document.visibilityState === "visible") load(); });
})();

// Small screens: links behind ☰; a tap outside closes an open panel.
(() => {
  const btn = document.getElementById("nav-toggle");
  if (!btn) return;
  const nav = btn.closest("nav");
  const set = (on) => { nav.classList.toggle("open", on); btn.setAttribute("aria-expanded", on); };
  btn.addEventListener("click", () => { set(!nav.classList.contains("open")); document.getElementById("bell").open = false; });
  document.addEventListener("click", (e) => {
    if (!e.target.isConnected) return;
    if (!nav.contains(e.target) || e.target.closest(".bell")) set(false);
  });
  // Only closes the panel: what is under the finger is not opened.
  document.addEventListener("click", (e) => {
    if (!matchMedia("(max-width: 1000px)").matches || !e.target.isConnected) return;
    const open = [...document.querySelectorAll("details.pop[open]")];
    if (!open.length || open.some((d) => d.contains(e.target))) return;
    open.forEach((d) => (d.open = false));
    if (!e.target.closest("summary, #nav-toggle")) { e.preventDefault(); e.stopPropagation(); }
  }, true);
})();

// Sticky task title: sit right under the top bar, shrink once it sticks.
(() => {
  const head = document.querySelector(".task-head"), top = document.querySelector("header.top");
  if (!head) return;
  const root = document.documentElement.style;
  const measure = () => {
    root.setProperty("--top-h", (top ? top.offsetHeight : 0) + "px");
    root.setProperty("--head-h", head.offsetHeight + "px");
  };
  measure();
  addEventListener("resize", measure);
  const mark = document.createElement("div");
  head.before(mark);
  new IntersectionObserver(([e]) => { head.classList.toggle("stuck", !e.isIntersecting && e.boundingClientRect.top < innerHeight / 2); measure(); },
    { rootMargin: `-${top ? top.offsetHeight + 1 : 1}px 0px 0px 0px` }).observe(mark);
})();

// Machines page: Claude accounts saved on each worker, switch the whole machine to another one.
document.querySelectorAll(".claude-acc[data-worker]").forEach((box) => {
  const d = box.dataset, url = `/desktops/${encodeURIComponent(d.worker)}/claude`;
  const el = (tag, attrs, ...kids) => { const e = document.createElement(tag); Object.assign(e, attrs || {}); e.append(...kids.filter((k) => k != null)); return e; };
  const name = (a) => [a.email || a.id, a.org].filter(Boolean).join(" · ");
  const errText = async (r) => { const t = await r.text(); const m = new DOMParser().parseFromString(t, "text/html").querySelector(".error"); return (m ? m.textContent : t).trim(); };
  const fail = (msg) => { box.replaceChildren(el("p", { className: "small error", textContent: /unknown method|claude\.accounts/.test(msg) ? d.old : msg })); };
  const render = (v) => {
    const kids = [el("div", { className: "small acc-title" }, el("strong", { textContent: d.title }))];
    if (!v.accounts.length) kids.push(el("p", { className: "small muted", textContent: d.none }));
    const list = el("ul", { className: "acc-list" });
    for (const a of v.accounts) {
      const li = el("li", { className: a.current ? "on" : "" },
        el("span", { className: "grow" }, el("span", { textContent: name(a) }), a.plan ? el("span", { className: "muted", textContent: ` (${a.plan})` }) : null));
      if (a.current) li.append(el("span", { className: "chip on", textContent: "✓ " + d.now }));
      else {
        li.append(el("button", { type: "button", className: "primary small-btn", textContent: d.switch, onclick: () => {
          if (!confirm(v.running ? `${v.running} ${d.running} ${name(a)}?` : `${d.switch}: ${name(a)}?`)) return;
          act("switch", a.id);
        } }));
        li.append(el("button", { type: "button", className: "small-btn", title: d.forget, textContent: "✕", onclick: () => { if (confirm(`${d.forgetAsk} ${name(a)}?`)) act("forget", a.id); } }));
      }
      list.append(li);
    }
    if (v.accounts.length) kids.push(list);
    kids.push(loginUi());
    kids.push(el("p", { className: "small muted", textContent: d.hint }));
    box.replaceChildren(...kids);
  };
  // Sign in to another account from here: the machine prints a URL, you sign in on this device and paste the code.
  const loginUi = () => {
    const wrap = el("div", { className: "acc-login" });
    const post = async (body) => {
      const r = await fetch(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });
      if (!r.ok) throw new Error(await errText(r));
      return r.json();
    };
    const start = el("button", { type: "button", className: "small-btn", textContent: "＋ " + d.login, onclick: async () => {
      start.disabled = true; start.textContent = d.loginWait;
      try {
        const v = await post({ action: "login_start" });
        const code = el("input", { placeholder: d.loginCode, autocomplete: "off", className: "grow" });
        const ok = el("button", { type: "button", className: "primary small-btn", textContent: d.loginDone });
        const cancel = el("button", { type: "button", className: "small-btn", textContent: "✕", title: d.loginCancel, onclick: async () => { try { await post({ action: "login_cancel" }); } catch (e) {} wrap.replaceWith(loginUi()); } });
        const msg = el("p", { className: "small muted" });
        ok.onclick = async () => {
          if (!code.value.trim()) return code.focus();
          ok.disabled = true; msg.textContent = d.loginWait;
          try { render(await post({ action: "login_code", code: code.value.trim() })); }
          catch (e) {
            // The machine's sign-in is over: start again.
            const again = loginUi();
            again.append(el("p", { className: "small error", textContent: e.message }));
            wrap.replaceWith(again);
          }
        };
        code.addEventListener("keydown", (e) => { if (e.key === "Enter") ok.click(); });
        wrap.replaceChildren(
          el("p", { className: "small", textContent: d.loginStep1 + " " },
            el("a", { href: v.url, target: "_blank", rel: "noopener", textContent: d.loginOpen + " ↗" })),
          el("p", { className: "small", textContent: d.loginStep2 }),
          el("div", { className: "row" }, code, ok, cancel), msg);
        code.focus();
      } catch (e) {
        start.disabled = false; start.textContent = "＋ " + d.login;
        wrap.append(el("p", { className: "small error", textContent: /unknown method/.test(e.message) ? d.old : e.message }));
      }
    } });
    wrap.append(start);
    return wrap;
  };
  const act = async (action, id) => {
    box.querySelectorAll("button").forEach((b) => (b.disabled = true));
    try {
      const r = await fetch(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ action, id }) });
      if (!r.ok) return fail(await errText(r));
      render(await r.json());
    } catch (e) { fail(String(e)); }
  };
  fetch(url).then(async (r) => (r.ok ? render(await r.json()) : fail(await errText(r)))).catch((e) => fail(String(e)));
});

// Mermaid diagrams in rendered Markdown (```mermaid blocks). The library (~3.5 MB) loads only when a page has one.
(() => {
  let lib = null;
  const load = () => lib || (lib = new Promise((ok, fail) => {
    const s = document.createElement("script");
    s.src = "/static/vendor/mermaid.min.js?v=11.17.2";
    s.onload = () => ok(window.mermaid); s.onerror = fail;
    document.head.append(s);
  }));
  const dark = () => { const t = document.documentElement.dataset.theme; return t ? t === "dark" : matchMedia("(prefers-color-scheme: dark)").matches; };
  window.hrMermaid = async (root) => {
    const blocks = [...(root || document).querySelectorAll("pre > code.language-mermaid")];
    if (!blocks.length) return;
    const nodes = blocks.map((code) => {
      const div = document.createElement("div");
      div.className = "mermaid";
      div.textContent = code.textContent;
      div.dataset.src = code.textContent;
      code.parentElement.replaceWith(div);
      return div;
    });
    try {
      const m = await load();
      m.initialize({ startOnLoad: false, securityLevel: "strict", theme: dark() ? "dark" : "default" });
      await m.run({ nodes, suppressErrors: true });
    } catch (e) { console.warn("mermaid", e); }
  };
  if (document.querySelector("pre > code.language-mermaid")) window.hrMermaid(document);
})();

// "príloha #1234" / "attachment #1234" in agents' texts: a link with the file's name and size.
(() => {
  const KEY = /(?<!\p{L})(?:pr[íi]lo[hzž]|přílo|attachment|s[úu]bor|soubor|file)[\p{L}]*\s*(?:id\s*)?#(\d+)((?:\s*(?:,|a|and|&|\/)\s*#\d+)*)/giu;
  const HAS = new RegExp(KEY.source, "iu");
  const info = new Map(); let want = new Set(), timer = null;
  const size = (n) => (n < 1024 ? n + " B" : n < 1048576 ? Math.round(n / 1024) + " kB" : (n / 1048576).toFixed(1) + " MB");
  const label = (a, d) => {
    a.textContent = `📎 ${d.filename} · ${size(d.size)}`;
    a.title = `#${d.id} ${d.filename}`;
    a.href = d.md ? `/files/${d.id}/view` : `/files/${d.id}`;
    if (!d.md) a.target = "_blank";
  };
  const fill = () => {
    timer = null;
    const ids = [...want].filter((id) => !info.has(id)); want = new Set();
    if (!ids.length) return paint();
    for (const id of ids) info.set(id, null);
    fetch(`/api/attachments?ids=${ids.join(",")}`).then((r) => (r.ok ? r.json() : [])).then((list) => {
      for (const d of list) info.set(String(d.id), d);
      // Not an attachment (or not one this account may see): plain text again.
      for (const id of ids) if (!info.get(id)) { info.set(id, false); }
      paint();
    }).catch(() => {});
  };
  const paint = () => document.querySelectorAll("a.att-ref:not(.done)").forEach((a) => {
    const d = info.get(a.dataset.att);
    if (d) { label(a, d); a.classList.add("done"); }
    else if (d === false) a.replaceWith(document.createTextNode(a.textContent));
  });
  const scan = (root) => {
    const walk = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, {
      acceptNode: (n) => (n.parentElement.closest("a, code, pre, textarea, script, style") ? NodeFilter.FILTER_REJECT : HAS.test(n.data) ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_SKIP),
    });
    const nodes = []; while (walk.nextNode()) nodes.push(walk.currentNode);
    for (const n of nodes) {
      const frag = document.createDocumentFragment(); let last = 0; KEY.lastIndex = 0;
      for (const m of n.data.matchAll(KEY)) {
        const first = m.index + m[0].indexOf("#");
        frag.append(n.data.slice(last, first));
        // Every "#N" of the match ("prílohy #1 a #2").
        const part = n.data.slice(first, m.index + m[0].length);
        let at = 0;
        for (const r of part.matchAll(/#(\d+)/g)) {
          frag.append(part.slice(at, r.index));
          const a = document.createElement("a");
          a.className = "att-ref"; a.dataset.att = r[1]; a.href = `/files/${r[1]}`; a.textContent = r[0];
          frag.append(a); want.add(r[1]); at = r.index + r[0].length;
        }
        frag.append(part.slice(at)); last = m.index + m[0].length;
      }
      frag.append(n.data.slice(last));
      n.replaceWith(frag);
    }
    if (want.size && !timer) timer = setTimeout(fill, 50);
    else paint();
  };
  const roots = () => document.querySelectorAll(".md, .timeline, .chat, #log");
  const start = () => roots().forEach(scan);
  start();
  // Chats and live pages render later: rescan what changed (batched).
  let pending = new Set(), t2 = null;
  new MutationObserver((muts) => {
    for (const m of muts) { const el = m.target.nodeType === 1 ? m.target : m.target.parentElement; if (el && !el.closest("a.att-ref")) pending.add(el); }
    if (!t2) t2 = setTimeout(() => { t2 = null; const els = [...pending]; pending = new Set(); els.forEach((e) => e.isConnected && scan(e)); }, 250);
  }).observe(document.body, { childList: true, subtree: true, characterData: true });
})();

// Start-agent form: the models the chosen machine's Claude Code offers (reported by its worker).
document.querySelectorAll("select[data-models]").forEach((sel) => {
  let per = {};
  try { per = JSON.parse(sel.dataset.models || "{}"); } catch (e) { return; }
  const form = sel.closest("form");
  const wsel = form && form.querySelector('select[name="worker"]');
  const fallback = [...sel.options].map((o) => [o.value, o.textContent]);
  const aliases = new Set(["opus", "fable", "sonnet", "haiku"]);
  const fill = () => {
    const list = wsel && per[wsel.value];
    const keep = sel.value;
    sel.textContent = "";
    const add = (v, label, title) => {
      const o = document.createElement("option");
      o.value = v; o.textContent = label;
      if (title) o.title = title;
      sel.append(o);
    };
    if (!list) {
      fallback.forEach(([v, l]) => add(v, l));
    } else {
      const def = list.find((m) => m.id === "default");
      add("", sel.dataset.default + (def && def.description ? " · " + def.description : ""));
      const have = new Set();
      list.filter((m) => m.id !== "default").forEach((m) => { have.add(m.id); add(m.id, m.name, m.description); });
      // Older versions the machine does not list but still runs.
      fallback.forEach(([v, l]) => { if (v && !aliases.has(v) && !have.has(v) && !list.some((m) => m.name === l)) add(v, l); });
    }
    if ([...sel.options].some((o) => o.value === keep)) sel.value = keep;
  };
  if (wsel) wsel.addEventListener("change", fill);
  fill();
});

// Machines page: update Claude Code on a worker.
document.querySelectorAll("button.claude-update[data-worker]").forEach((btn) => {
  btn.addEventListener("click", async () => {
    const out = btn.parentElement.querySelector(".claude-update-log");
    const label = btn.textContent;
    btn.disabled = true;
    btn.textContent = btn.dataset.busy;
    try {
      const r = await fetch("/desktops/" + encodeURIComponent(btn.dataset.worker) + "/claude-update", { method: "POST" });
      const text = await r.text();
      let msg = text;
      try { const j = JSON.parse(text); msg = (j.log || "").trim().split("\n").slice(-3).join("\n"); }
      catch (e) {
        // Error page: show only its message.
        const d = new DOMParser().parseFromString(text, "text/html");
        const err = d.querySelector(".error") || d.body;
        msg = (err && err.textContent || text).trim();
      }
      if (out) { out.hidden = false; out.textContent = msg || btn.dataset.done; }
      if (r.ok) setTimeout(() => location.reload(), 2500);
    } catch (e) {
      if (out) { out.hidden = false; out.textContent = String(e); }
    } finally {
      btn.disabled = false;
      btn.textContent = label;
    }
  });
});

// Settings → users: a role fills the permissions of a project; ticking by hand shows the matching role.
document.querySelectorAll(".perm-row").forEach((row) => {
  const proj = row.querySelector(".perm-proj input");
  const role = row.querySelector(".perm-role");
  const boxes = [...row.querySelectorAll(".perm-list input")];
  const sync = () => {
    const on = boxes.filter((b) => b.checked).map((b) => b.value).sort().join(",");
    const match = [...role.options].find((o) => o.value && (o.dataset.perms || "").split(",").filter(Boolean).sort().join(",") === on);
    role.value = match ? match.value : "";
    row.classList.toggle("off", !proj.checked);
  };
  role.addEventListener("change", () => {
    const o = role.selectedOptions[0];
    if (!o || !o.value) return;
    const want = (o.dataset.perms || "").split(",");
    boxes.forEach((b) => { b.checked = want.includes(b.value); });
    proj.checked = true;
    sync();
  });
  boxes.forEach((b) => b.addEventListener("change", () => { if (b.checked) proj.checked = true; sync(); }));
  proj.addEventListener("change", sync);
  sync();
});

// Users page: "Edit" opens the form row under a user or group.
document.querySelectorAll("[data-toggle-row]").forEach((b) => b.addEventListener("click", () => {
  const row = document.getElementById(b.dataset.toggleRow);
  if (row) row.hidden = !row.hidden;
}));
