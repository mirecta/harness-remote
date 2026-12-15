// Remote desktop in the browser: rust-rdp's web client (WASM) over /api/rdp/<worker>?relay=1.
const root = document.getElementById("rdp");
if (root) {
  const V = root.dataset.v, worker = root.dataset.worker;
  const form = root.querySelector(".rdp-login"), msg = root.querySelector(".rdp-msg");
  const view = root.querySelector(".rdp-view"), screen = root.querySelector(".rdp-screen");
  const canvas = root.querySelector("canvas"), status = root.querySelector(".rdp-status");
  let session = null, size = null, fit = true;
  const down = new Map(); // pressed keys, released when focus is lost

  // KeyboardEvent.code → AT set 1 scancode; [code, true] = E0-extended.
  const K = {
    Escape: 0x01, Digit1: 0x02, Digit2: 0x03, Digit3: 0x04, Digit4: 0x05, Digit5: 0x06, Digit6: 0x07, Digit7: 0x08, Digit8: 0x09, Digit9: 0x0a, Digit0: 0x0b,
    Minus: 0x0c, Equal: 0x0d, Backspace: 0x0e, Tab: 0x0f, KeyQ: 0x10, KeyW: 0x11, KeyE: 0x12, KeyR: 0x13, KeyT: 0x14, KeyY: 0x15, KeyU: 0x16, KeyI: 0x17,
    KeyO: 0x18, KeyP: 0x19, BracketLeft: 0x1a, BracketRight: 0x1b, Enter: 0x1c, ControlLeft: 0x1d, KeyA: 0x1e, KeyS: 0x1f, KeyD: 0x20, KeyF: 0x21, KeyG: 0x22,
    KeyH: 0x23, KeyJ: 0x24, KeyK: 0x25, KeyL: 0x26, Semicolon: 0x27, Quote: 0x28, Backquote: 0x29, ShiftLeft: 0x2a, Backslash: 0x2b, KeyZ: 0x2c, KeyX: 0x2d,
    KeyC: 0x2e, KeyV: 0x2f, KeyB: 0x30, KeyN: 0x31, KeyM: 0x32, Comma: 0x33, Period: 0x34, Slash: 0x35, ShiftRight: 0x36, NumpadMultiply: 0x37, AltLeft: 0x38,
    Space: 0x39, CapsLock: 0x3a, F1: 0x3b, F2: 0x3c, F3: 0x3d, F4: 0x3e, F5: 0x3f, F6: 0x40, F7: 0x41, F8: 0x42, F9: 0x43, F10: 0x44, NumLock: 0x45,
    ScrollLock: 0x46, Numpad7: 0x47, Numpad8: 0x48, Numpad9: 0x49, NumpadSubtract: 0x4a, Numpad4: 0x4b, Numpad5: 0x4c, Numpad6: 0x4d, NumpadAdd: 0x4e,
    Numpad1: 0x4f, Numpad2: 0x50, Numpad3: 0x51, Numpad0: 0x52, NumpadDecimal: 0x53, IntlBackslash: 0x56, F11: 0x57, F12: 0x58,
    NumpadEnter: [0x1c, true], ControlRight: [0x1d, true], NumpadDivide: [0x35, true], PrintScreen: [0x37, true], AltRight: [0x38, true], Home: [0x47, true],
    ArrowUp: [0x48, true], PageUp: [0x49, true], ArrowLeft: [0x4b, true], ArrowRight: [0x4d, true], End: [0x4f, true], ArrowDown: [0x50, true],
    PageDown: [0x51, true], Insert: [0x52, true], Delete: [0x53, true], MetaLeft: [0x5b, true], MetaRight: [0x5c, true], ContextMenu: [0x5d, true],
  };
  const sc = (code) => { const k = K[code]; return k === undefined ? null : Array.isArray(k) ? k : [k, false]; };
  const key = (code, pressed) => {
    const k = sc(code); if (!k || !session) return false;
    session.key(k[0], k[1], pressed);
    if (pressed) down.set(code, true); else down.delete(code);
    return true;
  };
  const releaseAll = () => { for (const code of [...down.keys()]) key(code, false); };

  const pos = (e) => {
    const r = canvas.getBoundingClientRect();
    const x = Math.round((e.clientX - r.left) * canvas.width / r.width), y = Math.round((e.clientY - r.top) * canvas.height / r.height);
    return [Math.max(0, Math.min(canvas.width - 1, x)), Math.max(0, Math.min(canvas.height - 1, y))];
  };
  const applyScale = () => screen.classList.toggle("fit", fit);

  const ended = (text, isError) => {
    session = null; size = null; codec = null; releaseAll();
    view.hidden = true; form.hidden = false;
    msg.hidden = !text; msg.textContent = text || ""; msg.classList.toggle("error", !!isError);
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
  };

  // H.264 from the server's EGFX channel, decoded by WebCodecs (hardware when
  // the browser can) and drawn into the same canvas. Returning false makes the
  // client stop acknowledging frames, and the server falls back to bitmaps.
  const makeVideo = () => {
    if (!("VideoDecoder" in window)) return null;
    let dec = null, failed = false, shown = false, ts = 0, w = 0, h = 0, decoded = 0;
    const ctx = canvas.getContext("2d");
    const close = () => { if (dec && dec.state !== "closed") { try { dec.close(); } catch (_) {} } dec = null; };
    // avc1.PPCCLL from the SPS (NAL type 7) of the first keyframe.
    const codecOf = (b) => {
      for (let i = 0; i + 7 < b.length; i++) {
        if (b[i] === 0 && b[i + 1] === 0 && b[i + 2] === 1 && (b[i + 3] & 0x1f) === 7) {
          return "avc1." + [b[i + 4], b[i + 5], b[i + 6]].map((x) => x.toString(16).padStart(2, "0")).join("");
        }
      }
      return null;
    };
    return {
      start(width, height) { close(); failed = false; w = width; h = height; ts = 0; return true; },
      frame(data, key) {
        if (failed) return false;
        try {
          if (!dec) {
            const codec = key && codecOf(data);
            if (!codec) return true; // wait for a keyframe with an SPS
            dec = new VideoDecoder({
              output: (f) => {
                if (shown) ctx.drawImage(f, 0, 0, canvas.width, canvas.height);
                f.close();
                if (++decoded === 1) mode("H.264");
              },
              error: (e) => { console.warn("H.264 decoder:", e); failed = true; mode(null); },
            });
            // No `description`: the chunks are Annex B.
            dec.configure({ codec, codedWidth: w, codedHeight: h, optimizeForLatency: true, hardwareAcceleration: "no-preference" });
          }
          dec.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: (ts += 16667), data }));
          return true;
        } catch (e) {
          console.warn("H.264:", e); failed = true; close(); mode(null);
          return false;
        }
      },
      visible(v) { shown = v; if (!v) mode(null); },
      stop() { close(); shown = false; decoded = 0; mode(null); },
    };
  };
  let codec = null;
  const mode = (m) => { codec = m; if (size) status.textContent = label(); };
  const label = () => `${worker} · ${size.width}×${size.height}${codec ? " · " + codec : ""}`;

  let wasm = null;
  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    msg.hidden = true;
    form.querySelector("button").disabled = true;
    try {
      if (!wasm) {
        wasm = await import(`/static/rdp/rdp_web.js?v=${V}`);
        await wasm.default({ module_or_path: `/static/rdp/rdp_web_bg.wasm?v=${V}` });
      }
      const proto = location.protocol === "https:" ? "wss" : "ws";
      const url = `${proto}://${location.host}/api/rdp/${encodeURIComponent(worker)}?relay=1`;
      const w = Math.round(screen.parentElement.clientWidth * devicePixelRatio), h = Math.round(window.innerHeight * 0.8 * devicePixelRatio);
      status.textContent = root.dataset.connecting;
      form.hidden = true; view.hidden = false; applyScale();
      const pw = form.password.value;
      form.password.value = "";
      session = wasm.Session.connect(url, form.username.value, pw, Math.min(w, 8192), Math.min(h, 8192), canvas, (kind, detail) => {
        if (kind === "resize") { size = detail; status.textContent = label(); canvas.focus(); }
        else if (kind === "clipboard") { navigator.clipboard?.writeText(detail).then(() => flash(root.dataset.clip), () => {}); }
        else if (kind === "closed") ended(`${root.dataset.closed} (${detail})`, false);
        else if (kind === "error") ended(detail, true);
      }, makeVideo());
    } catch (err) {
      ended(String(err), true);
    } finally {
      form.querySelector("button").disabled = false;
    }
  });

  const flash = (text) => { const old = status.textContent; status.textContent = text; setTimeout(() => { if (status.textContent === text) status.textContent = old; }, 1500); };

  canvas.addEventListener("mousemove", (e) => { if (session && size) session.mouse_move(...pos(e)); });
  canvas.addEventListener("mousedown", (e) => { if (!session) return; canvas.focus(); e.preventDefault(); session.mouse_button(e.button, true, ...pos(e)); });
  canvas.addEventListener("mouseup", (e) => { if (session) { e.preventDefault(); session.mouse_button(e.button, false, ...pos(e)); } });
  canvas.addEventListener("contextmenu", (e) => e.preventDefault());
  canvas.addEventListener("wheel", (e) => {
    if (!session) return;
    e.preventDefault();
    const horizontal = Math.abs(e.deltaX) > Math.abs(e.deltaY);
    const d = horizontal ? e.deltaX : e.deltaY;
    if (d) session.wheel(d > 0 ? (horizontal ? 120 : -120) : (horizontal ? -120 : 120), horizontal, ...pos(e));
  }, { passive: false });
  canvas.addEventListener("keydown", (e) => { if (key(e.code, true)) e.preventDefault(); });
  canvas.addEventListener("keyup", (e) => { if (key(e.code, false)) e.preventDefault(); });
  canvas.addEventListener("blur", releaseAll);

  root.querySelector(".rdp-bar").addEventListener("click", async (e) => {
    const act = e.target.closest("button")?.dataset.act;
    if (!act || !session) return;
    if (act === "cad") { for (const c of ["ControlLeft", "AltLeft", "Delete"]) key(c, true); for (const c of ["Delete", "AltLeft", "ControlLeft"]) key(c, false); }
    else if (act === "paste") {
      let text = null;
      try { text = await navigator.clipboard.readText(); } catch (_) { text = prompt(root.dataset.pastePrompt); }
      if (text) { session.clipboard_text(text); flash("📋 ✓"); }
    }
    else if (act === "scale") { fit = !fit; applyScale(); }
    else if (act === "full") { (document.fullscreenElement ? document.exitFullscreen() : view.requestFullscreen()).catch(() => {}); }
    else if (act === "bye") session.disconnect();
    canvas.focus();
  });
  window.addEventListener("beforeunload", () => session?.disconnect());
}
