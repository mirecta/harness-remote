// File drop zones: drag & drop, clipboard paste (Ctrl+V) and previews.
document.querySelectorAll("[data-drop]").forEach((zone) => {
  const input = zone.querySelector("input[type=file]");
  const previews = zone.querySelector(".previews");
  const form = zone.closest("form");

  const add = (files) => {
    const dt = new DataTransfer();
    for (const f of input.files) dt.items.add(f);
    for (const f of files) dt.items.add(f);
    input.files = dt.files;
    render();
  };
  const render = () => {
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
  input.addEventListener("change", render);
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
});

// Avoid double submits.
document.querySelectorAll("form").forEach((f) =>
  f.addEventListener("submit", () => setTimeout(() =>
    f.querySelectorAll("button").forEach((b) => (b.disabled = true)), 0)));

// Live refresh: reload when something changed and the user is not typing.
(async () => {
  if (location.pathname === "/login") return;
  let last = null;
  const busy = () => {
    const a = document.activeElement;
    if (a && (a.tagName === "TEXTAREA" || a.tagName === "INPUT" || a.tagName === "SELECT")) return true;
    if ([...document.querySelectorAll("textarea, input:not([type=hidden]):not([type=checkbox])")].some((el) => el.value && el.defaultValue !== el.value)) return true;
    if ([...document.querySelectorAll("input[type=file]")].some((el) => el.files.length)) return true;
    return !!document.querySelector("details.pop[open], details.edit[open]");
  };
  const tick = async () => {
    try {
      const r = await fetch("/api/changes", { cache: "no-store" });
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

  board.querySelectorAll(".card[draggable]").forEach((card) => {
    card.addEventListener("dragstart", (e) => {
      dragged = card;
      moved = false;
      e.dataTransfer.effectAllowed = "move";
      e.dataTransfer.setData("text/plain", card.dataset.id);
      setTimeout(() => card.classList.add("dragging"), 0);
    });
    card.addEventListener("dragend", async () => {
      card.classList.remove("dragging");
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
