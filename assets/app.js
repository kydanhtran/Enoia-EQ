/* Enoia EQ: interface.
   State logic, value ranges, unit conversion and every command payload are ported from the previous app.js;
   the widgets (slider, menu, strips, graph) are new. Names that come from outside (presets, devices, details)
   are only ever written with textContent. */
(() => {
  "use strict";

  const $ = (s, r = document) => r.querySelector(s);
  const $$ = (s, r = document) => Array.from(r.querySelectorAll(s));

  // =========================================================================
  // CONSTANTS & METADATA (as before)
  // =========================================================================
  const ADV_FREQS = [32, 64, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
  const ADV_LABELS = ["32", "64", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];
  const MAX_BANDS = 24;
  const BASIC_KEYS = ["bass", "mid", "treble"];
  const BASIC_NAMES = { bass: "Low", mid: "Mid", treble: "High" };

  const FILTER_TYPES = [
    { id: "peaking", label: "Peaking (Bell)", usesGain: true, usesBw: true },
    { id: "lowShelf", label: "Low Shelf", usesGain: true, usesBw: false },
    { id: "highShelf", label: "High Shelf", usesGain: true, usesBw: false },
    { id: "lowPass", label: "Low Pass", usesGain: false, usesBw: false },
    { id: "highPass", label: "High Pass", usesGain: false, usesBw: false },
    { id: "bandPass", label: "Band Pass", usesGain: false, usesBw: true },
    { id: "notch", label: "Notch", usesGain: false, usesBw: true },
    { id: "resonantLowPass", label: "Resonant Low Pass", usesGain: false, usesBw: true },
    { id: "resonantHighPass", label: "Resonant High Pass", usesGain: false, usesBw: true },
    { id: "resonantLowShelf", label: "Resonant Low Shelf", usesGain: true, usesBw: true },
    { id: "resonantHighShelf", label: "Resonant High Shelf", usesGain: true, usesBw: true },
  ];
  function filterMeta(id) {
    return FILTER_TYPES.find((f) => f.id === id) || FILTER_TYPES[0];
  }

  // =========================================================================
  // STORE & IPC BRIDGE
  // =========================================================================
  const store = {
    state: null,
    devices: [],
    connection: null,
    sampleRate: 48000,
    spectrumFreqs: [],
    telemetry: null,
    twoCols: false,
    activeBandIdx: -1,
    edited: false,
    presetKey: "",
  };

  function postIpc(cmd, payload = {}) {
    try {
      window.webkit?.messageHandlers?.enoia?.postMessage(JSON.stringify({ cmd, ...payload }));
    } catch (err) {
      console.error("IPC post error:", err);
    }
  }

  // The page must not depend on requestAnimationFrame alone (it stops when the window is hidden).
  function nextFrame(fn) {
    let done = false;
    const run = () => {
      if (done) return;
      done = true;
      fn();
    };
    requestAnimationFrame(run);
    setTimeout(run, 48);
  }

  // At most one message per frame for a control; the final value is always sent now() on release.
  function frameSender(fn) {
    let queued = false;
    let pending = false;
    return {
      schedule() {
        pending = true;
        if (queued) return;
        queued = true;
        nextFrame(() => {
          queued = false;
          if (pending) {
            pending = false;
            fn();
          }
        });
      },
      now() {
        pending = false;
        fn();
      },
      cancel() { pending = false; },
    };
  }

  // Active drags (slider, graph handle), each one an object that ends exactly once. While a control is
  // dragged only its own value stays local; everything else follows the incoming state.
  // drag = {node, pid, eq, cancel(), reapply?()}. cancel() ends it without sending and drops its unsent messages.
  const drags = new Set();
  function cancelDrags(pred) {
    let n = 0;
    for (const d of [...drags]) if (!pred || pred(d)) { d.cancel(); n++; }
    return n;
  }
  const cancelEqDrags = () => cancelDrags((d) => d.eq);
  function dropEqSends() { [globalSender, basicSender, advSender, expertSender].forEach((x) => x.cancel()); }
  function dropOutSends() { hwSender.cancel(); balSender.cancel(); spatialSender.cancel(); clearTimeout(volCommitTimer); }
  function pruneDrags() {
    for (const d of [...drags]) if (!d.node.isConnected) d.cancel();
  }

  // =========================================================================
  // MATH & FORMATTING HELPERS (ported)
  // =========================================================================
  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));

  function qFromBw(bwOct) {
    const bw = clamp(bwOct, 0.05, 5.0);
    const half = (Math.LN2 / 2) * bw;
    return clamp(1 / (2 * Math.sinh(half)), 0.05, 24.0);
  }
  function bwFromQ(q) {
    const qc = clamp(q, 0.05, 24.0);
    return clamp((2 / Math.LN2) * Math.asinh(1 / (2 * qc)), 0.05, 5.0);
  }
  // Vietnamese keyboards type a decimal comma; U+2212 comes from our own display.
  const normNum = (raw) => String(raw ?? "").trim().replace(/[\u2212\u2013\u2014]/g, "-").replace(",", ".");
  const parseNum = (raw) => parseFloat(normNum(raw));

  function fmtDbShort(v) {
    const r = Math.abs(v) < 0.05 ? 0 : v;
    return `${r > 0 ? "+" : ""}${r.toFixed(1)}`;
  }
  const fmtDbUnit = (v) => `${fmtDbShort(v)} dB`;
  function fmtHz(f) {
    if (f < 1000) return String(Math.round(f));
    const k = f / 1000;
    return `${Number((k >= 10 ? k.toFixed(1) : k.toFixed(2)))}k`;
  }
  function parseFreqInput(str) {
    const clean = normNum(str).toLowerCase().replace("hz", "");
    if (!clean) return null;
    if (clean.endsWith("k")) {
      const n = parseFloat(clean.slice(0, -1));
      return Number.isFinite(n) ? clamp(n * 1000, 20, 20000) : null;
    }
    const n = parseFloat(clean);
    return Number.isFinite(n) ? clamp(n, 20, 20000) : null;
  }
  const snapDb = (v, th) => (Math.abs(v) < th ? 0 : Number(v.toFixed(1)));
  const fmtKhz = (sr) => `${Math.round((sr || 48000) / 100) / 10} kHz`;

  // =========================================================================
  // SMALL DOM HELPERS
  // =========================================================================
  function el(tag, cls, html) {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (html != null) n.innerHTML = html;
    return n;
  }
  const icon = (id, cls = "") => `<svg class="i ${cls}" aria-hidden="true"><use href="#${String(id).replace(/[^\w-]/g, "")}"/></svg>`;
  function setText(node, text) {
    if (node.textContent !== text) node.textContent = text;
  }

  // =========================================================================
  // SLIDER / FADER (role="slider": arrows, Page, Home/End, wheel, double click resets)
  // =========================================================================
  function initSlider(node, o) {
    const min = o.min, max = o.max, rng = max - min;
    const origin = o.origin ?? min;
    const notch = o.notch ?? origin;
    const kstep = o.kstep || rng / 100;
    const quant = o.quantize || ((v) => v);
    const text = o.text || String;
    let value = clamp(o.value ?? origin, min, max);
    let drag = null;

    node.classList.add("slider");
    if (o.vertical) node.classList.add("v");
    if (o.fromStart) node.classList.add("from-start");
    node.setAttribute("role", "slider");
    node.tabIndex = 0;
    if (o.label) node.setAttribute("aria-label", o.label);
    node.setAttribute("aria-valuemin", min);
    node.setAttribute("aria-valuemax", max);
    if (o.vertical) node.setAttribute("aria-orientation", "vertical");
    node.innerHTML = '<span class="rail"></span><span class="fill"></span><span class="notch"></span><span class="thumb"></span>';
    const pos = (v) => (v - min) / rng;
    node.style.setProperty("--n", pos(notch));

    function paint() {
      node.style.setProperty("--p", pos(value));
      node.style.setProperty("--a", pos(Math.min(value, origin)));
      node.style.setProperty("--b", pos(Math.max(value, origin)));
      node.setAttribute("aria-valuenow", String(+value.toFixed(4)));
      node.setAttribute("aria-valuetext", text(value));
    }
    // snap: only while dragging with the pointer; wheel and keys step by exact amounts
    function user(raw, commit, snap) {
      const c = clamp(raw, min, max);
      const v = clamp(snap ? quant(c) : o.quantize ? Number(c.toFixed(1)) : c, min, max);
      if (v === value && !commit) return;
      value = v;
      paint();
      o.onInput?.(value, commit);
    }
    function fromPointer(e) {
      const r = node.getBoundingClientRect();
      const t = o.vertical ? 1 - (e.clientY - r.top - 6) / (r.height - 12) : (e.clientX - r.left - 6) / (r.width - 12);
      user(min + clamp(t, 0, 1) * rng, false, true);
    }
    const disabled = () => node.getAttribute("aria-disabled") === "true";

    function endDrag(commit) {
      if (!drag) return;
      const d = drag;
      drag = null;
      drags.delete(d);
      node.classList.remove("is-drag");
      try { if (node.hasPointerCapture(d.pid)) node.releasePointerCapture(d.pid); } catch {}
      if (commit) { o.onInput?.(value, true); o.onUser?.(); }
    }
    node.addEventListener("pointerdown", (e) => {
      if (e.button !== 0 || disabled()) return;
      if (drag) endDrag(true); // the previous release was lost: close that drag before starting a new one
      drag = {
        node, pid: e.pointerId, eq: !o.out,
        cancel() { endDrag(false); if (o.out) dropOutSends(); else dropEqSends(); },
        reapply() { // after a state push: the dragged control keeps its local value, if its band is still the same
          if (o.valid && !o.valid()) this.cancel(); else (o.reapply || ((v) => o.onInput?.(v, false)))(value);
        },
      };
      drags.add(drag);
      try { node.setPointerCapture(e.pointerId); } catch {}
      node.classList.add("is-drag");
      node.focus({ preventScroll: true });
      fromPointer(e);
      e.preventDefault();
    });
    node.addEventListener("pointermove", (e) => {
      if (drag && e.pointerId === drag.pid) fromPointer(e);
    });
    const end = (e) => { if (drag && e.pointerId === drag.pid) endDrag(true); };
    node.addEventListener("pointerup", end);
    node.addEventListener("pointercancel", end);
    node.addEventListener("lostpointercapture", end);
    node.addEventListener("dblclick", () => { if (!disabled()) { user(o.def ?? origin, true); o.onUser?.(); } });
    node.addEventListener("wheel", (e) => {
      if (!o.wheel || disabled()) return;
      // a mostly sideways swipe belongs to the band strip, unless Shift is held (macOS may move Shift+wheel to deltaX)
      if (!e.shiftKey && Math.abs(e.deltaX) > Math.abs(e.deltaY)) return;
      const d = e.deltaY || e.deltaX;
      if (!d) return;
      e.preventDefault();
      const st = e.shiftKey && o.wheelShift ? o.wheelShift : o.wheel;
      user(value + (d < 0 ? st : -st), true);
      o.onUser?.();
    }, { passive: false });
    node.addEventListener("keydown", (e) => {
      if (disabled()) return;
      let v = value;
      switch (e.key) {
        case "ArrowRight": case "ArrowUp": v += kstep; break;
        case "ArrowLeft": case "ArrowDown": v -= kstep; break;
        case "PageUp": v += kstep * 10; break;
        case "PageDown": v -= kstep * 10; break;
        case "Home": v = min; break;
        case "End": v = max; break;
        default: return;
      }
      e.preventDefault();
      user(v, true);
      o.onUser?.();
    });
    paint();
    return {
      el: node,
      setValue(v) { if (!drag) { value = clamp(v, min, max); paint(); } },
      dragging: () => !!drag,
      cancelDrag() { drag?.cancel(); },
      get: () => value,
      disable(b) { node.setAttribute("aria-disabled", b ? "true" : "false"); node.tabIndex = b ? -1 : 0; },
      refresh: paint,
    };
  }

  // Text field: commit on Enter / blur (when changed), revert on Escape, arrows step.
  function bindField(input, { show, edit, commit, step }) {
    let session = false;
    let start = "";
    const baseText = () => (edit ? edit() : show());
    const begin = () => {
      if (session) return;
      session = true;
      start = baseText();
    };
    function finish(doCommit) {
      if (!session) { input.value = show(); return; }
      session = false;
      if (doCommit && input.value !== start) commit(input.value);
      input.value = show();
    }
    input.addEventListener("focus", () => {
      if (edit) input.value = edit();
      session = true;
      start = input.value;
      input.select();
    });
    input.addEventListener("keydown", (e) => {
      begin();
      if (e.key === "Enter") { finish(true); input.blur(); }
      else if (e.key === "Escape") { e.preventDefault(); finish(false); input.blur(); }
      else if (step && (e.key === "ArrowUp" || e.key === "ArrowDown")) {
        e.preventDefault();
        step((e.key === "ArrowUp" ? 1 : -1) * (e.shiftKey ? 4 : 1));
        if (edit) input.value = edit();
        start = input.value;
        input.select();
      }
    });
    input.addEventListener("blur", () => finish(true));
    return { sync() { if (document.activeElement !== input) input.value = show(); } };
  }

  // =========================================================================
  // MENUS (role="menu": arrows, Home/End, Enter, Escape) AND TOOLTIP
  // =========================================================================
  const menus = [];
  function placeMenu(m, trigger, o) {
    const r = trigger.getBoundingClientRect();
    if (o.width) m.style.width = o.width + "px";
    else if (o.matchWidth) m.style.minWidth = Math.max(r.width, 200) + "px";
    const mw = m.offsetWidth, mh = m.offsetHeight;
    let top = r.bottom + 4;
    if (top + mh > innerHeight - 8) top = r.top - mh - 4 > 8 ? r.top - mh - 4 : Math.max(8, innerHeight - mh - 8);
    const left = o.alignEnd ? r.right - mw : r.left;
    const x = clamp(left, 8, Math.max(8, innerWidth - mw - 8)), y = Math.max(8, top);
    m.style.left = x + "px";
    m.style.top = y + "px";
    // grows out of the middle of the pressed button
    m.style.transformOrigin = `${r.left + r.width / 2 - x}px ${r.top + r.height / 2 - y}px`;
    m.style.maxHeight = innerHeight - Math.max(8, top) - 8 + "px";
  }
  function openMenuEl(trigger, m, o) {
    if (!o.keep) closeMenus(false);
    document.body.appendChild(m);
    placeMenu(m, trigger, o);
    trigger.setAttribute("aria-expanded", "true");
    menus.push({ m, trigger, onClose: o.onClose });
  }
  function closeTop(restore) {
    const top = menus.pop();
    if (!top) return;
    const hadFocus = top.m.contains(document.activeElement);
    top.m.remove();
    top.trigger.setAttribute("aria-expanded", "false");
    top.onClose?.();
    if (restore || hadFocus) top.trigger.focus({ preventScroll: true });
  }
  function closeMenus(restore) {
    while (menus.length) closeTop(restore && menus.length === 1);
  }
  document.addEventListener("pointerdown", (e) => {
    if (!menus.length) return;
    if (menus.some(({ m, trigger }) => m.contains(e.target) || trigger.contains(e.target))) return;
    closeMenus(false);
  }, true);
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && menus.length) { e.preventDefault(); closeTop(true); }
  });
  document.addEventListener("keydown", (e) => { // page menus, fields and dialogs handle Escape first
    if (e.key !== "Escape" || e.defaultPrevented || e.repeat || e.isComposing || !store.state?.popoverMode || dialogOpen()) return;
    e.preventDefault();
    postIpc("hidePopover");
  });
  addEventListener("blur", () => closeMenus(false));
  addEventListener("resize", () => closeMenus(false));

  // groups: [{label?, items:[{id,t,icon?,checked?,cmd?,danger?,meta?,disabled?}]}]. All text goes in with textContent.
  function menuList(trigger, groups, pick, o = {}) {
    if (trigger.getAttribute("aria-expanded") === "true") { closeMenus(true); return; }
    const m = el("div", "menu");
    m.setAttribute("role", "menu");
    m.setAttribute("aria-label", o.label || trigger.getAttribute("aria-label") || "");
    const radio = groups.some((g) => g.items.some((i) => "checked" in i));
    for (const g of groups) {
      if (!g.items.length) continue;
      const gd = el("div", "g");
      gd.setAttribute("role", "group");
      if (g.label) {
        const gl = el("div", "gl");
        gl.textContent = g.label;
        gl.setAttribute("aria-hidden", "true");
        gd.appendChild(gl);
        gd.setAttribute("aria-label", g.label);
      }
      for (const it of g.items) {
        const b = el("button", "mi" + (it.cmd ? " cmd" : "") + (it.danger ? " danger" : ""));
        b.type = "button";
        b.tabIndex = -1;
        b.setAttribute("role", radio ? "menuitemradio" : "menuitem");
        if (radio) b.setAttribute("aria-checked", it.checked ? "true" : "false");
        if (it.disabled) b.setAttribute("aria-disabled", "true");
        if (radio) { const ck = el("span", "ck", it.checked ? icon("i-check", "s") : ""); b.appendChild(ck); }
        if (it.icon) b.insertAdjacentHTML("beforeend", icon(it.icon, "s"));
        const t = el("span", "t"); t.textContent = it.t; b.appendChild(t);
        if (it.meta) { const mt = el("span", "meta"); mt.textContent = it.meta; b.appendChild(mt); }
        b.addEventListener("click", () => {
          if (it.disabled) return;
          if (o.stay) closeTop(true); else closeMenus(true); // stay: only this list closes, its panel stays open
          pick(it);
        });
        gd.appendChild(b);
      }
      m.appendChild(gd);
    }
    m.addEventListener("keydown", (e) => {
      const items = $$(".mi", m);
      let i = items.indexOf(document.activeElement);
      if (e.key === "ArrowDown") i = (i + 1) % items.length;
      else if (e.key === "ArrowUp") i = (i - 1 + items.length) % items.length;
      else if (e.key === "Home") i = 0;
      else if (e.key === "End") i = items.length - 1;
      else if (e.key === "Tab") { closeMenus(false); return; }
      else return;
      e.preventDefault();
      items[i].focus();
    });
    openMenuEl(trigger, m, { matchWidth: true, ...o });
    ($(".mi[aria-checked='true']", m) || $(".mi", m))?.focus();
  }
  function menuTrigger(btn, build) {
    btn.addEventListener("click", () => build());
    btn.addEventListener("keydown", (e) => {
      if (e.key === "ArrowDown" && btn.getAttribute("aria-expanded") !== "true") { e.preventDefault(); build(); }
    });
  }

  const dialogOpen = () => $$(".scrim").some((s) => !s.hidden);
  const tip = $("#tip");
  let tipTimer = 0;
  document.addEventListener("pointerover", (e) => {
    const t = e.target.closest && e.target.closest("[data-tip]");
    clearTimeout(tipTimer);
    if (!t) { tip.classList.remove("on"); return; }
    tipTimer = setTimeout(() => {
      if (t.getAttribute("aria-expanded") === "true") return;
      tip.textContent = t.dataset.tip;
      const r = t.getBoundingClientRect();
      tip.classList.add("on");
      const w = tip.offsetWidth, h = tip.offsetHeight;
      tip.style.left = clamp(r.left + r.width / 2 - w / 2, 8, innerWidth - w - 8) + "px";
      const below = r.bottom + 6;
      tip.style.top = (below + h > innerHeight - 4 ? Math.max(4, r.top - h - 6) : below) + "px";
    }, 400);
  });
  document.addEventListener("pointerdown", () => { clearTimeout(tipTimer); tip.classList.remove("on"); }, true);

  // =========================================================================
  // TOAST
  // =========================================================================
  let toastTimer = 0;
  function showToast(message, kind = "info") {
    const t = $("#toast");
    setText($("#toastText"), message);
    t.className = `toast ${kind}`;
    t.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => { t.hidden = true; }, 2400);
  }

  // =========================================================================
  // SELECTORS OVER STATE
  // =========================================================================
  function getActiveDevice() {
    const uid = store.connection?.deviceUid;
    return store.devices.find((d) => d.uid === uid) || store.devices.find((d) => d.isDefault) || store.devices[0] || null;
  }
  function getDevicePolicy(dev) {
    if (!dev || !store.state) return { autoSelect: true, linkedPresetId: null, digitalGain: 1.0 };
    return store.state.devicePolicies?.[dev.uid] || {
      uid: dev.uid, name: dev.name, autoSelect: true, linkedPresetId: null, digitalGain: 1.0,
    };
  }
  function activePresetId(s = store.state) {
    if (!s) return null;
    if (s.activeMode === "basic") return s.selectedPresetIds?.basic;
    if (s.activeMode === "expert") return s.selectedPresetIds?.expert;
    return s.selectedPresetIds?.advanced;
  }
  function selectedPreset() {
    const pid = activePresetId();
    return store.state?.presets?.find((p) => p.id === pid) || null;
  }
  function transportIcon(tr) {
    if (tr === "bluetooth") return "i-bt";
    if (tr === "displayPort" || tr === "hdmi") return "i-device";
    return "i-speaker";
  }
  function matchesSelected() {
    const s = store.state, p = selectedPreset();
    if (!s || !p) return false;
    const eq = (a, b) => Math.abs((a ?? 0) - (b ?? 0)) < 1e-6;
    if (s.activeMode === "basic") {
      const w = s.workingBasic || {}, b = p.basic || {};
      return eq(w.bass, b.bass) && eq(w.mid, b.mid) && eq(w.treble, b.treble);
    }
    if (s.activeMode === "advanced") {
      const w = s.workingAdvanced || {}, b = p.advanced || {};
      const wb = w.bands || [], pb = b.bands || [];
      return eq(w.global, b.global) && wb.length === pb.length && wb.every((v, i) => eq(v, pb[i]));
    }
    const wb = s.workingExpertBands || [], pb = p.expertBands || [];
    return eq(s.workingExpertGlobal, p.expertGlobal) && wb.length === pb.length &&
      wb.every((b, i) => b.filterType === pb[i].filterType && !!b.bypass === !!pb[i].bypass &&
        eq(b.frequency, pb[i].frequency) && eq(b.gain, pb[i].gain) && eq(b.bandwidthOct, pb[i].bandwidthOct));
  }
  // Edited = the working values differ from the selected preset. Without a preset ("Manual") the user's edits decide.
  function syncEdited() {
    if (selectedPreset()) store.edited = !matchesSelected();
  }
  function markEdited() {
    if (!store.state) return;
    store.edited = true;
    renderPresetRow();
    history.note();
  }

  // =========================================================================
  // UNDO / REDO: whole EQ settings (all modes, selected presets). One step = the edits until 400 ms of quiet.
  // =========================================================================
  const history = (() => {
    const LIMIT = 100;
    const undo = [], redo = []; // {mode, before, after}
    let cur = null, timer = null;
    const snap = () => {
      const s = store.state;
      return JSON.parse(JSON.stringify({
        basic: s.workingBasic, advanced: s.workingAdvanced, expertGlobal: s.workingExpertGlobal,
        expertBands: s.workingExpertBands, selectedPresetIds: s.selectedPresetIds,
      }));
    };
    // Numbers that went through Rust can differ in the last digit
    const key = (v) => JSON.stringify(v, (_, x) => (typeof x === "number" ? Number(x.toFixed(5)) : x));
    const eqKey = (v) => key([v.basic, v.advanced, v.expertGlobal, v.expertBands]);
    function flush() {
      clearTimeout(timer);
      timer = null;
      if (!store.state) return;
      const now = snap();
      // A new selected preset with the same values (just saved, for example) is no step of its own
      if (cur && eqKey(now) !== eqKey(cur)) {
        undo.push({ mode: store.state.activeMode, before: cur, after: now });
        if (undo.length > LIMIT) undo.shift();
        redo.length = 0;
      }
      cur = now;
    }
    function note() {
      if (!cur) { flush(); return; }
      clearTimeout(timer);
      timer = setTimeout(() => { if ([...drags].some((d) => d.eq)) note(); else flush(); }, 400);
    }
    function go(from, to, side) {
      if (!store.state) return;
      cancelEqDrags();
      flush();
      const step = from.pop();
      if (!step) return;
      to.push(step);
      cur = step[side];
      const c = JSON.parse(JSON.stringify(cur)), s = store.state;
      // At once, not only with the answer: a second undo may come before it
      s.activeMode = step.mode;
      s.workingBasic = c.basic; s.workingAdvanced = c.advanced; s.workingExpertGlobal = c.expertGlobal;
      s.workingExpertBands = c.expertBands; s.selectedPresetIds = c.selectedPresetIds;
      store.edited = false;
      syncEdited();
      postIpc("restoreEq", { mode: step.mode, ...cur });
      renderFullState();
    }
    return {
      note,
      undo: () => go(undo, redo, "before"),
      redo: () => go(redo, undo, "after"),
      can() { if (timer) flush(); return { undo: undo.length > 0, redo: redo.length > 0 }; },
    };
  })();
  document.addEventListener("keydown", (e) => {
    if (!(e.metaKey || e.ctrlKey) || e.altKey || e.key.toLowerCase() !== "z") return;
    if (e.target.matches?.("input, textarea") || dialogOpen()) return; // text fields have their own undo
    e.preventDefault();
    if (e.shiftKey) history.redo(); else history.undo();
  });

  // =========================================================================
  // TOP STRIP
  // =========================================================================
  $("#power").addEventListener("click", () => {
    if (!store.state) return;
    const next = !store.state.enabled;
    store.state.enabled = next;
    postIpc("setEnabled", { enabled: next });
    renderPower();
  });
  $("#status").addEventListener("click", () => postIpc("reconnect"));
  $("#openSettings").addEventListener("click", () => postIpc("openAudioCaptureSettings"));
  // "auto" follows macOS through the media query; the button always shows the result and leaves auto when pressed.
  const darkMq = matchMedia("(prefers-color-scheme: dark)");
  const themePref = () => (["dark", "auto"].includes(store.state?.theme) ? store.state.theme : "light");
  const themeNow = () => (themePref() === "auto" ? (darkMq.matches ? "dark" : "light") : themePref());
  darkMq.addEventListener("change", () => { if (themePref() === "auto") renderTheme(); });
  $("#theme").addEventListener("click", () => {
    if (!store.state) return;
    const next = themeNow() === "dark" ? "light" : "dark";
    store.state.theme = next;
    postIpc("setTheme", { theme: next });
    renderTheme();
  });
  $("#modes").addEventListener("click", (e) => {
    const btn = e.target.closest("button[data-mode]");
    if (btn) switchMode(btn.dataset.mode);
  });
  $("#modes").addEventListener("keydown", (e) => {
    const order = ["basic", "advanced", "expert"];
    let i = order.indexOf(store.state?.activeMode || "advanced");
    if (e.key === "ArrowRight" || e.key === "ArrowDown") i = (i + 1) % 3;
    else if (e.key === "ArrowLeft" || e.key === "ArrowUp") i = (i + 2) % 3;
    else return;
    e.preventDefault();
    switchMode(order[i]);
    $(`#modes [data-mode="${order[i]}"]`).focus();
  });
  function switchMode(next) {
    if (!store.state || next === store.state.activeMode) return;
    cancelEqDrags();
    store.state.activeMode = next;
    store.edited = false;
    syncEdited();
    postIpc("setMode", { mode: next });
    renderFullState();
  }

  function renderTheme() {
    const theme = themeNow(), pref = themePref();
    if (document.documentElement.dataset.theme === theme && $("#theme").dataset.theme === theme && $("#theme").dataset.pref === pref) return;
    document.documentElement.dataset.theme = theme;
    $("#theme").dataset.theme = theme;
    $("#theme").dataset.pref = pref;
    $("#theme").innerHTML = icon(theme === "dark" ? "i-sun" : "i-moon");
    const lab = (theme === "dark" ? "Light appearance" : "Dark appearance") + (pref === "auto" ? " (Auto is on)" : "");
    $("#theme").setAttribute("aria-label", lab);
    $("#theme").dataset.tip = lab;
    graph.themeChanged();
  }
  function renderPower() {
    const on = !!store.state?.enabled;
    $("#power").setAttribute("aria-checked", String(on));
    $("#eq").classList.toggle("is-off", !!store.state && !on);
  }
  function renderMode() {
    const mode = store.state?.activeMode || "advanced";
    document.body.dataset.mode = mode;
    $$("#modes button").forEach((b) => {
      const on = b.dataset.mode === mode;
      b.setAttribute("aria-checked", String(on));
      b.tabIndex = on ? 0 : -1;
    });
    $("#v-basic").hidden = mode !== "basic";
    $("#v-adv").hidden = mode !== "advanced";
    $("#v-exp").hidden = mode !== "expert";
  }

  // Connection status text and banner
  function renderStatus() {
    const conn = store.connection;
    let text = "Reconnecting…", st = "busy", perm = false;
    if (conn) {
      if (conn.kind === "connected") { text = fmtKhz(conn.sampleRate); st = "live"; }
      else if (conn.kind === "bypassed") { text = "Off"; st = "idle"; }
      else if (conn.kind === "permissionRequired") { text = "Needs access"; st = "warn"; perm = true; }
      else if (conn.kind === "noOutputDevice") { text = "No output"; st = "warn"; }
      else if (conn.kind === "error") { text = "Error"; st = "error"; }
    }
    const b = $("#status");
    b.dataset.state = st;
    setText($("#statusText"), text);
    b.setAttribute("aria-label", `Status: ${text}. Click to reconnect`);
    $("#banner").hidden = !perm;
    $("#shell").classList.toggle("has-banner", perm);
    if (perm) $("#bannerText").dataset.tip = conn.detail || "Enoia EQ needs System Audio Recording access.";
  }

  // =========================================================================
  // OUTPUT: device, volume (hardware volume + digital gain), mute, balance
  // =========================================================================
  menuTrigger($("#deviceBtn"), () => {
    const active = getActiveDevice();
    const items = store.devices.map((d) => ({
      id: d.uid, t: d.name, icon: transportIcon(d.transport), meta: fmtKhz(d.sampleRate), checked: d.uid === active?.uid,
    }));
    if (!items.length) return;
    menuList($("#deviceBtn"), [{ items }], (it) => postIpc("selectDevice", { uid: it.id }), { label: "Output device" });
  });

  let volCommitTimer = null;
  let volHold = 0, volHoldTimer = 0;
  // after the user's own wheel/key/double-click/release the slider is not repainted for a moment (echoes of the old level)
  function holdVol() {
    volHold = performance.now() + 400;
    clearTimeout(volHoldTimer);
    volHoldTimer = setTimeout(() => { volHold = 0; renderOutput(); }, 400);
  }
  function releaseVol() { volHold = 0; clearTimeout(volHoldTimer); }
  let latestHwVol = 0;
  let latestHwUid = null;
  const hwSender = frameSender(() => {
    if (latestHwUid) postIpc("setDeviceVolume", { uid: latestHwUid, volume: latestHwVol });
  });
  const volText = (total) => `${Math.round(total * 100)}%`;
  const volApi = initSlider($("#vol"), {
    min: 0, max: 1.5, origin: 0, notch: 1.0, def: 1.0, kstep: 0.01, wheel: 1.5 / 80, fromStart: true, value: 1.0,
    label: "Volume", text: volText, out: true, onUser: holdVol,
    // a push during the drag only restores the local gain; sending again would start a push/send loop
    reapply(total) {
      const dev = getActiveDevice();
      if (!dev || !store.state) return;
      const hasHw = dev.hardwareVolume !== null && dev.hardwareVolume !== undefined;
      store.state.devicePolicies = store.state.devicePolicies || {};
      store.state.devicePolicies[dev.uid] = { ...getDevicePolicy(dev), digitalGain: hasHw ? clamp(total, 1, 1.5) : clamp(total, 0, 1.5) };
    },
    onInput(total, commit) {
      setText($("#volVal"), volText(total));
      const vol = clamp(total, 0, 1);
      const boost = total > 1 ? clamp(total, 1, 1.5) : 1.0;
      const dev = getActiveDevice();
      if (!dev) return;
      const hasHwVol = dev.hardwareVolume !== null && dev.hardwareVolume !== undefined;
      if (hasHwVol) {
        latestHwVol = vol;
        latestHwUid = dev.uid;
        if (commit) hwSender.now(); else hwSender.schedule();
      }
      const policy = getDevicePolicy(dev);
      const targetDigital = hasHwVol ? boost : clamp(total, 0, 1.5);
      if (store.state) {
        store.state.devicePolicies = store.state.devicePolicies || {};
        store.state.devicePolicies[dev.uid] = { ...policy, digitalGain: targetDigital };
      }
      const send = () => { // the other fields are read when sending, not when the drag started
        const d = store.devices.find((x) => x.uid === dev.uid);
        if (!d) return;
        const p = getDevicePolicy(d);
        postIpc("updateDevicePolicy", { uid: d.uid, autoSelect: p.autoSelect, linkedPresetId: p.linkedPresetId, digitalGain: targetDigital });
      };
      clearTimeout(volCommitTimer);
      if (commit) send(); else volCommitTimer = setTimeout(send, 60);
    },
  });

  // "C" for centre: the word "Center" is wider than the 36 px value column
  const balText = (b) => (b === 0 ? "C" : b < 0 ? `L ${Math.round(-b * 100)}` : `R ${Math.round(b * 100)}`);
  const balSender = frameSender(() => store.state && postIpc("setBalance", { balance: store.state.balance ?? 0 }));
  const balApi = initSlider($("#bal"), {
    out: true, min: -1, max: 1, origin: 0, notch: 0, def: 0, kstep: 0.05, wheel: 2 / 80, value: 0, label: "Balance",
    text: (v) => (Math.abs(v) < 0.03 ? "center" : v < 0 ? `left ${Math.round(-v * 100)}` : `right ${Math.round(v * 100)}`),
    onInput(bal, commit) {
      if (Math.abs(bal) < 0.03) bal = 0; // dead zone around the centre, as before
      setText($("#balVal"), balText(bal));
      if (store.state) store.state.balance = bal;
      if (commit) balSender.now(); else balSender.schedule();
    },
  });

  const NO_MUTE = "This device has no mute. Drag the volume to 0 instead";
  $("#mute").addEventListener("click", () => {
    const dev = getActiveDevice();
    if (!dev) return;
    if (dev.canMute === false) { showToast(NO_MUTE, "warn"); return; }
    postIpc("setDeviceMute", { uid: dev.uid, muted: !dev.isMuted });
  });

  function renderOutput() {
    const dev = getActiveDevice();
    const name = dev ? dev.name : store.state || store.connection ? "No output device" : "Looking for devices…";
    setText($("#deviceName"), name);
    $("#deviceIcon").innerHTML = `<use href="#${transportIcon(dev?.transport)}"/>`;
    if (dev) {
      const policy = getDevicePolicy(dev);
      const hasHw = dev.hardwareVolume !== null && dev.hardwareVolume !== undefined;
      const hwVol = hasHw ? clamp(dev.hardwareVolume, 0, 1) : 1.0;
      const dig = clamp(policy.digitalGain ?? 1.0, 0, 1.5);
      const total = hasHw ? (hwVol >= 0.99 && dig > 1 ? dig : hwVol) : dig;
      if (performance.now() >= volHold && !volApi.dragging()) {
        volApi.setValue(total);
        setText($("#volVal"), volText(total));
      }
      const muted = !!dev.isMuted;
      const b = $("#mute");
      b.setAttribute("aria-pressed", String(muted));
      b.innerHTML = icon(muted ? "i-volume-off" : "i-volume");
      const lab = muted ? "Unmute" : "Mute";
      b.setAttribute("aria-label", lab);
      b.dataset.tip = dev.canMute === false ? NO_MUTE : lab;
      b.setAttribute("aria-disabled", String(dev.canMute === false));
      $(".out-vol").classList.toggle("is-muted", muted);
    }
    $("#mute").disabled = !dev;
  }
  function renderBalance() {
    const bal = clamp(store.state?.balance ?? 0, -1, 1);
    balApi.setValue(bal);
    if (!balApi.dragging()) setText($("#balVal"), balText(bal));
  }

  // =========================================================================
  // PRESET ROW
  // =========================================================================
  function renderPresetRow() {
    const s = store.state;
    if (!s) return;
    const sel = selectedPreset();
    setText($("#presetName"), sel?.name || "Manual");
    $("#edited").hidden = !store.edited;
  }
  function presetGroups(selId, allModes) {
    const s = store.state;
    const list = (s?.presets || []).filter((p) => allModes || p.mode === s.activeMode);
    const user = list.filter((p) => !p.isFactory);
    const factory = list.filter((p) => p.isFactory);
    const mk = (p) => ({ id: p.id, t: p.name, checked: p.id === selId, meta: allModes ? p.mode : undefined });
    return [
      { label: "Yours", items: user.map(mk) },
      { label: "Factory", items: factory.map(mk) },
    ];
  }
  menuTrigger($("#presetBtn"), () => {
    if (!store.state) return;
    menuList($("#presetBtn"), presetGroups(activePresetId(), false), (it) => {
      cancelEqDrags();
      store.edited = false;
      postIpc("selectPreset", { id: it.id });
    }, { label: "Preset" });
  });
  menuTrigger($("#presetMore"), () => {
    if (!store.state) return;
    const sel = selectedPreset();
    const can = history.can();
    const canEdit = Boolean(sel && !sel.isFactory);
    const items = [
      { id: "update", t: "Update preset", icon: "i-refresh", cmd: true, disabled: !(canEdit && store.edited), meta: sel && sel.isFactory ? "Factory preset" : "" },
      { id: "rename", t: "Rename", icon: "i-edit", cmd: true, disabled: !canEdit, meta: sel && sel.isFactory ? "Factory preset" : "" },
      { id: "zero", t: "Reset to 0 dB", icon: "i-reset", cmd: true },
    ];
    const del = [
      { id: "delete", t: "Delete", icon: "i-trash", cmd: true, danger: true, disabled: !canEdit, meta: sel && sel.isFactory ? "Factory preset" : "" },
    ];
    const steps = [
      { id: "undo", t: "Undo", cmd: true, disabled: !can.undo, meta: "⌘Z" },
      { id: "redo", t: "Redo", cmd: true, disabled: !can.redo, meta: "⇧⌘Z" },
    ];
    const io = [
      { id: "import", t: "Import…", cmd: true },
      { id: "export", t: "Export this preset…", cmd: true, disabled: !sel },
      { id: "exportAll", t: "Export all of yours…", cmd: true, disabled: !store.state.presets.some((p) => !p.isFactory) },
    ];
    menuList($("#presetMore"), [{ items: steps }, { items }, { items: io }, { items: del }], (it) => {
      if (it.id === "update") { store.edited = false; postIpc("updateSelectedPreset"); renderPresetRow(); }
      else if (it.id === "rename") { if (sel) openNameDialog("rename", sel.name, $("#presetMore")); }
      else if (it.id === "delete") { if (sel) postIpc("deletePreset", { id: sel.id }); }
      else if (it.id === "zero") resetFlat();
      else if (it.id === "undo") history.undo();
      else if (it.id === "redo") history.redo();
      else if (it.id === "import") openIo(null);
      else if (it.id === "export") { if (sel) openIo([sel]); }
      else if (it.id === "exportAll") openIo(store.state.presets.filter((p) => !p.isFactory));
    }, { label: "Preset actions", alignEnd: true });
  });
  $("#saveNew").addEventListener("click", () => openNameDialog("save", "", $("#saveNew")));

  function resetFlat() {
    const s = store.state;
    if (!s) return;
    const m = s.activeMode;
    cancelEqDrags();
    if (m === "basic") {
      s.workingBasic = { bass: 0, mid: 0, treble: 0 };
      postIpc("setBasicGains", { basic: s.workingBasic });
    } else if (m === "advanced") {
      s.workingAdvanced = { global: 0, bands: Array(10).fill(0) };
      postIpc("setAdvancedGains", { advanced: s.workingAdvanced });
    } else {
      s.workingExpertGlobal = 0;
      s.workingExpertBands.forEach((b) => { b.gain = 0; b.bypass = false; });
      postIpc("setExpert", { global: 0, bands: s.workingExpertBands });
    }
    markEdited();
    renderFullState();
  }

  // Import / export dialog. Import takes text exported here or a parametric EQ in the Equalizer APO format (AutoEq).
  const APO_TYPES = {
    PK: "peaking", PEQ: "peaking", MODAL: "peaking", LP: "lowPass", HP: "highPass", LPQ: "resonantLowPass", HPQ: "resonantHighPass",
    BP: "bandPass", NO: "notch", LS: "lowShelf", HS: "highShelf", LSC: "lowShelf", HSC: "highShelf",
  };
  function parseApo(text) {
    const bands = [];
    let preamp = 0, skipped = 0;
    for (const line of text.split(/\r?\n/)) {
      const pre = line.match(/^\s*Preamp\s*:\s*([-+\d.]+)\s*dB/i);
      if (pre) { preamp = parseFloat(pre[1]) || 0; continue; }
      const f = line.match(/^\s*Filter\s*\d*\s*:\s*(ON|OFF)\s+([A-Z]+)\b(.*)$/i);
      if (!f) continue;
      const num = (re) => { const m = f[3].match(re); return m ? parseFloat(m[1]) : NaN; };
      const fc = num(/\bFc\s+([\d.]+)/i), gain = num(/\bGain\s+([-+\d.]+)/i), q = num(/\bQ\s+([\d.]+)/i);
      const bw = num(/\bBW\s+Oct\s+([\d.]+)/i);
      if (f[2].toUpperCase() === "NONE") continue;
      let type = APO_TYPES[f[2].toUpperCase()];
      if (!type || !(fc > 0)) { skipped++; continue; }
      const width = q > 0 ? bwFromQ(q) : bw > 0 ? clamp(bw, 0.05, 5) : 1;
      if (q > 0 && type === "lowShelf") type = "resonantLowShelf"; // the plain shelves have a fixed Q
      if (q > 0 && type === "highShelf") type = "resonantHighShelf";
      bands.push({
        id: `band-${Date.now()}-${bands.length}`, frequency: clamp(fc, 20, 20000), gain: clamp(gain || 0, -24, 24),
        bandwidthOct: width, filterType: type, bypass: f[1].toUpperCase() === "OFF",
      });
    }
    return { bands, preamp, skipped };
  }
  function parseImport(text, title = "Imported EQ", taken = []) {
    const stamp = Date.now();
    if (/^\s*[[{]/.test(text)) {
      let data;
      try { data = JSON.parse(text); } catch { return { error: "The text is incomplete or damaged. Copy all of it and try again." }; }
      const list = (Array.isArray(data) ? data : [data]).filter((p) => p && typeof p === "object" && p.mode && p.basic && p.advanced && p.expertBands);
      if (!list.length) return { error: "No presets found in this text." };
      return { presets: list.map((p, i) => ({ ...p, id: `user-${stamp}-${i}`, isFactory: false })) };
    }
    const { bands, preamp, skipped } = parseApo(text);
    if (!bands.length) return { error: "No presets found. Paste text exported from Enoia EQ, or an AutoEq parametric EQ." };
    if (bands.length > MAX_BANDS) return { error: `This EQ has ${bands.length} filters. Enoia EQ can use up to ${MAX_BANDS}.` };
    if (skipped) return { error: `${skipped} of the filters are of a type that Enoia EQ doesn't have.` };
    const names = new Set([...(store.state?.presets || []), ...taken].map((p) => p.name));
    let name = title;
    for (let n = 2; names.has(name); n++) name = `${title} ${n}`;
    return { presets: [{
      id: `user-${stamp}-0`, name, mode: "expert", isFactory: false, basic: { bass: 0, mid: 0, treble: 0 },
      advanced: { global: 0, bands: Array(10).fill(0) }, expertGlobal: clamp(preamp, -24, 24), expertBands: bands,
    }] };
  }
  let ioExport = false;
  function openIo(presets) { // null = import
    ioExport = !!presets;
    setText($("#ioTitle"), !ioExport ? "Import presets" : presets.length === 1 ? "Export preset" : `Export ${presets.length} presets`);
    setText($("#ioLabel"), ioExport ? "Copy this text to keep or share it" : "Paste a preset or an AutoEq EQ");
    setText($("#ioOk"), ioExport ? "Copy" : "Import");
    setText($("#ioCancel"), ioExport ? "Close" : "Cancel");
    setText($("#ioErr"), "");
    const t = $("#ioText");
    t.readOnly = ioExport;
    t.placeholder = ioExport ? "" : "Preamp: -6.2 dB\nFilter 1: ON PK Fc 105 Hz Gain 5.5 dB Q 0.70\n…";
    t.value = ioExport ? JSON.stringify(presets, null, 1) : "";
    $("#ioOk").disabled = !ioExport;
    $("#ioScrim").hidden = false;
    t.focus();
    if (ioExport) t.select();
    t.scrollTop = 0;
  }
  function closeIo() {
    $("#ioScrim").hidden = true;
    $("#ioText").value = "";
    $("#presetMore").focus({ preventScroll: true });
  }
  function submitIo() {
    const t = $("#ioText");
    if (ioExport) {
      t.focus();
      t.select();
      if (!document.execCommand("copy")) { setText($("#ioErr"), "Couldn't copy. Press ⌘C instead."); return; }
      closeIo();
      showToast("Copied", "ok");
      return;
    }
    const r = parseImport(t.value);
    if (r.error) { setText($("#ioErr"), r.error); t.focus(); return; }
    closeIo();
    cancelEqDrags();
    postIpc("importPresetsJson", { json: JSON.stringify(r.presets) });
  }
  // Files dropped on the window: preset exports or parametric EQs, which take their name from the file.
  const hasFiles = (e) => [...(e.dataTransfer?.types || [])].includes("Files");
  const dropHint = (on) => $("#shell").classList.toggle("dropping", on);
  document.addEventListener("dragover", (e) => {
    e.preventDefault(); // without this the web view would open the file in place of the page
    if (hasFiles(e)) { e.dataTransfer.dropEffect = dialogOpen() ? "none" : "copy"; dropHint(!dialogOpen()); }
  });
  document.addEventListener("dragleave", (e) => { if (!e.relatedTarget) dropHint(false); });
  document.addEventListener("drop", async (e) => {
    e.preventDefault();
    dropHint(false);
    if (!hasFiles(e) || dialogOpen()) return;
    const presets = [];
    let problem = "";
    for (const f of [...e.dataTransfer.files]) {
      const title = f.name.replace(/\.[^.]*$/, "").replace(/[ _-]*ParametricEQ$/i, "").trim().slice(0, 60) || undefined;
      const r = f.size > 1e6 ? { error: "The file is too large for a preset." } : parseImport(await f.text().catch(() => ""), title, presets);
      if (r.error) problem = `${f.name}: ${r.error}`;
      else presets.push(...r.presets);
    }
    if (presets.length) {
      closeMenus(false);
      cancelEqDrags();
      postIpc("importPresetsJson", { json: JSON.stringify(presets.map((p, i) => ({ ...p, id: `user-${Date.now()}-${i}` }))) });
    }
    if (problem) showToast(problem, "warn");
  });
  $("#ioCancel").addEventListener("click", closeIo);
  $("#ioOk").addEventListener("click", submitIo);
  $("#ioText").addEventListener("input", () => { $("#ioOk").disabled = !ioExport && !$("#ioText").value.trim(); setText($("#ioErr"), ""); });
  $("#ioScrim").addEventListener("pointerdown", (e) => { if (e.target === $("#ioScrim") && (ioExport || !$("#ioText").value)) closeIo(); });
  document.addEventListener("keydown", (e) => {
    if ($("#ioScrim").hidden) return;
    if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); closeIo(); }
    else if (e.key === "Tab") {
      const f = [$("#ioText"), $("#ioCancel"), $("#ioOk")].filter((n) => !n.disabled);
      const i = f.indexOf(document.activeElement);
      e.preventDefault();
      f[(i + (e.shiftKey ? -1 : 1) + f.length) % f.length].focus();
    }
  }, true);

  // Name dialog (save new / rename)
  let nameMode = "save";
  let nameOpener = null;
  function openNameDialog(mode, initial, opener) {
    nameMode = mode;
    nameOpener = opener || document.activeElement;
    setText($("#nameTitle"), mode === "rename" ? "Rename preset" : "Save as new preset");
    $("#nameInput").value = initial;
    $("#nameOk").disabled = !initial.trim();
    $("#nameScrim").hidden = false;
    $("#nameInput").focus();
    $("#nameInput").select();
  }
  function closeNameDialog() {
    $("#nameScrim").hidden = true;
    nameOpener?.focus?.({ preventScroll: true });
  }
  function submitNameDialog() {
    const clean = $("#nameInput").value.trim();
    if (!clean) return;
    closeNameDialog();
    if (nameMode === "rename") postIpc("renameSelectedPreset", { name: clean });
    else { store.edited = false; postIpc("saveNewPreset", { name: clean }); renderPresetRow(); }
  }
  $("#nameCancel").addEventListener("click", closeNameDialog);
  $("#nameOk").addEventListener("click", submitNameDialog);
  $("#nameInput").addEventListener("input", () => { $("#nameOk").disabled = !$("#nameInput").value.trim(); });
  $("#nameScrim").addEventListener("pointerdown", (e) => { if (e.target === $("#nameScrim")) closeNameDialog(); });
  document.addEventListener("keydown", (e) => { // dialog open but focus outside it: Escape still closes the dialog
    if (e.key === "Escape" && !e.defaultPrevented && !$("#nameScrim").hidden) { e.preventDefault(); closeNameDialog(); }
  });
  $("#nameScrim").addEventListener("keydown", (e) => {
    if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); closeNameDialog(); }
    else if (e.key === "Enter" && e.target === $("#nameInput")) { e.preventDefault(); submitNameDialog(); }
    else if (e.key === "Tab") {
      const f = [$("#nameInput"), $("#nameCancel"), $("#nameOk")].filter((n) => !n.disabled);
      const i = f.indexOf(document.activeElement);
      e.preventDefault();
      f[(i + (e.shiftKey ? -1 : 1) + f.length) % f.length].focus();
    }
  });

  // =========================================================================
  // TOTAL GAIN + AUTO COMPENSATION
  // =========================================================================
  const globalSender = frameSender(commitGlobal);
  function commitGlobal() {
    const s = store.state;
    if (!s) return;
    if (s.activeMode === "expert") postIpc("setExpert", { global: s.workingExpertGlobal, bands: s.workingExpertBands });
    else postIpc("setAdvancedGains", { advanced: s.workingAdvanced });
  }
  const globalApi = initSlider($("#gain"), {
    min: -24, max: 24, origin: 0, notch: 0, def: 0, kstep: 0.5, value: 0, label: "Gain",
    quantize: (v) => snapDb(v, 0.15), text: fmtDbUnit,
    onInput(v, commit) {
      setText($("#gainVal"), fmtDbUnit(v));
      const s = store.state;
      if (!s) return;
      if (s.activeMode === "expert") { s.workingExpertGlobal = v; graph.requestStatic(); }
      else s.workingAdvanced.global = v;
      markEdited();
      if (commit) globalSender.now(); else globalSender.schedule();
    },
  });
  $("#auto").addEventListener("click", () => {
    if (!store.state) return;
    const next = !store.state.autoGainCompensate;
    store.state.autoGainCompensate = next;
    $("#auto").setAttribute("aria-checked", String(next));
    postIpc("setAutoGain", { enabled: next });
  });

  // =========================================================================
  // BASIC
  // =========================================================================
  const basicRefs = {};
  const basicSender = frameSender(() => store.state && postIpc("setBasicGains", { basic: store.state.workingBasic }));
  $$(".bblock").forEach((blk) => {
    const key = blk.dataset.b;
    const input = $(".bval", blk);
    const showVal = () => fmtDbShort(store.state?.workingBasic?.[key] ?? 0).replace("-", "\u2212");
    input.setAttribute("aria-label", `${BASIC_NAMES[key]}, gain in dB`);
    const api = initSlider($(".bsl", blk), {
      min: -12, max: 12, origin: 0, notch: 0, def: 0, kstep: 0.5, wheel: 24 / 80, value: 0, label: BASIC_NAMES[key],
      quantize: (v) => snapDb(v, 0.15), text: fmtDbUnit,
      onInput(v, commit) {
        if (!store.state) return;
        store.state.workingBasic[key] = v;
        field.sync();
        markEdited();
        if (commit) basicSender.now(); else basicSender.schedule();
      },
    });
    const commitNum = (n) => {
      if (!Number.isFinite(n) || !store.state) return;
      const clamped = clamp(n, -12, 12);
      store.state.workingBasic[key] = clamped;
      api.setValue(clamped);
      field.sync();
      markEdited();
      postIpc("setBasicGains", { basic: store.state.workingBasic });
    };
    const field = bindField(input, {
      show: showVal,
      edit: () => (store.state?.workingBasic?.[key] ?? 0).toFixed(1),
      commit: (raw) => commitNum(parseNum(raw)),
      step: (d) => commitNum((store.state?.workingBasic?.[key] ?? 0) + d * 0.5),
    });
    basicRefs[key] = { api, field };
    const help = $(".vh", blk);
    $(".bid", blk).dataset.tip = help.textContent; // on the label only: a tip over the slider would cover the next row
    api.el.setAttribute("aria-describedby", help.id);
  });

  // =========================================================================
  // ADVANCED
  // =========================================================================
  const advRefs = [];
  const advSender = frameSender(() => store.state && postIpc("setAdvancedGains", { advanced: store.state.workingAdvanced }));
  (function buildAdvanced() {
    const host = $("#v-adv");
    ADV_FREQS.forEach((hz, i) => {
      const col = el("div", "col");
      const input = el("input", "val");
      input.type = "text";
      input.inputMode = "decimal";
      input.autocomplete = "off";
      input.spellcheck = false;
      input.setAttribute("aria-label", `${ADV_LABELS[i]} Hz, gain in dB`);
      const f = el("div");
      const hzl = el("span", "hz");
      hzl.textContent = ADV_LABELS[i];
      hzl.setAttribute("aria-hidden", "true");
      col.append(input, f, hzl);
      host.appendChild(col);
      const api = initSlider(f, {
        vertical: true, min: -12, max: 12, origin: 0, notch: 0, def: 0, kstep: 0.5, wheel: 0.4, wheelShift: 0.1, value: 0,
        label: `${ADV_LABELS[i]} Hz`, quantize: (v) => snapDb(v, 0.1), text: fmtDbUnit,
        onInput(v, commit) {
          if (!store.state) return;
          store.state.workingAdvanced.bands[i] = v;
          field.sync();
          markEdited();
          if (commit) advSender.now(); else advSender.schedule();
        },
      });
      const commitNum = (n) => {
        if (!Number.isFinite(n) || !store.state) return;
        const clamped = clamp(n, -12, 12);
        store.state.workingAdvanced.bands[i] = clamped;
        api.setValue(clamped);
        field.sync();
        markEdited();
        postIpc("setAdvancedGains", { advanced: store.state.workingAdvanced });
      };
      const field = bindField(input, {
        show: () => fmtDbShort(store.state?.workingAdvanced?.bands?.[i] ?? 0),
        edit: () => (store.state?.workingAdvanced?.bands?.[i] ?? 0).toFixed(1),
        commit: (raw) => commitNum(parseNum(raw)),
        step: (d) => commitNum((store.state?.workingAdvanced?.bands?.[i] ?? 0) + d * 0.5),
      });
      advRefs.push({ api, field });
    });
  })();

  // =========================================================================
  // EXPERT: strips
  // =========================================================================
  const expertSender = frameSender(sendExpert);
  function sendExpert() {
    const s = store.state;
    if (s) postIpc("setExpert", { global: s.workingExpertGlobal, bands: s.workingExpertBands });
  }
  function commitExpertBands(commit = true) {
    if (!store.state) return;
    markEdited();
    if (commit) { expertSender.now(); graph.refresh(); } else { expertSender.schedule(); graph.requestStatic(); }
  }
  const bwUnit = () => store.state?.bandwidthUnit || "octaves";
  const qShown = (b) => (bwUnit() === "q" ? qFromBw(b.bandwidthOct) : b.bandwidthOct).toFixed(2);
  let strips = [];
  let stripsSig = "";

  function selectBand(i, reveal) {
    if (store.activeBandIdx !== i) {
      store.activeBandIdx = i;
      strips.forEach((r, k) => r.sb.classList.toggle("is-sel", k === i));
      graph.refresh(); // the selected handle is raised at once
    }
    if (reveal) revealStrip(i);
  }
  // Scroll the strip row (narrow layout) so band i is fully visible, clear of the fades at both ends.
  function revealStrip(i) {
    const box = $("#strips"), r = strips[i];
    if (!r || box.scrollWidth <= box.clientWidth) return;
    const b = box.getBoundingClientRect(), s = r.sb.getBoundingClientRect();
    if (s.left < b.left) box.scrollLeft += s.left - b.left - 2;
    else if (s.right > b.right) box.scrollLeft += s.right - b.right + 2;
    updateFades();
  }
  function updateFades() {
    const box = $("#strips");
    const max = box.scrollWidth - box.clientWidth;
    $("#fadeL").classList.toggle("on", box.scrollLeft > 1);
    $("#fadeR").classList.toggle("on", max > 1 && box.scrollLeft < max - 1);
  }
  $("#addBand").addEventListener("click", addBand);
  $("#strips").addEventListener("scroll", updateFades, { passive: true });
  new ResizeObserver(updateFades).observe($("#strips"));

  function buildStrips() {
    const host = $("#strips");
    strips.forEach((x) => x.slider.cancelDrag());
    host.replaceChildren();
    strips = [];
    const bands = store.state?.workingExpertBands || [];
    bands.forEach((_b0, i) => {
      // always read the live band: a state message replaces the band objects
      const id = _b0.id;
      const cur = () => store.state.workingExpertBands[i];
      const sb = el("div", "sb");
      sb.setAttribute("role", "group");
      sb.innerHTML =
        `<div class="sb-top"><button type="button" class="num-btn" aria-pressed="true"><span></span></button>` +
        `<button type="button" class="type" aria-haspopup="menu" aria-expanded="false"></button></div>` +
        `<input class="val g" type="text" inputmode="decimal" autocomplete="off" spellcheck="false">` +
        `<div class="gs"></div>` +
        `<input class="val f" type="text" inputmode="decimal" autocomplete="off" spellcheck="false">` +
        `<label class="qf"><input class="qi" type="text" inputmode="decimal" autocomplete="off" spellcheck="false"></label>` +
        `<button type="button" class="del" data-tip="Delete band" aria-label="Delete band ${i + 1}">${icon("i-trash")}</button>`;
      host.appendChild(sb);
      $(".num-btn span", sb).textContent = String(i + 1);
      const r = { sb, numBtn: $(".num-btn", sb), type: $(".type", sb), g: $(".g", sb), f: $(".f", sb), q: $(".qi", sb), qf: $(".qf", sb) };
      r.slider = initSlider($(".gs", sb), {
        vertical: true, min: -24, max: 24, origin: 0, notch: 0, def: 0, kstep: 0.5, wheel: 0.4, wheelShift: 0.1, value: cur().gain,
        label: `Band ${i + 1}, gain`, quantize: (v) => snapDb(v, 0.15), text: fmtDbUnit,
        valid: () => store.state?.workingExpertBands?.[i]?.id === id,
        onInput(v, commit) {
          cur().gain = v;
          syncStrip(i);
          commitExpertBands(commit);
        },
      });
      r.numBtn.addEventListener("click", () => { cur().bypass = !cur().bypass; syncStrip(i); commitExpertBands(true); });
      r.type.addEventListener("click", () => typeMenu(i));
      r.type.addEventListener("keydown", (e) => { if (e.key === "ArrowDown") { e.preventDefault(); typeMenu(i); } });
      $(".del", sb).addEventListener("click", (e) => removeBand(i, e.detail === 0 ? "del" : null));
      sb.addEventListener("pointerdown", () => selectBand(i));
      sb.addEventListener("focusin", () => selectBand(i));
      sb.addEventListener("keydown", (e) => { if (e.key === "Delete" && e.target.tagName !== "INPUT") { e.preventDefault(); removeBand(i, "num"); } });

      const gainNum = (n) => {
        if (!Number.isFinite(n)) return;
        cur().gain = clamp(n, -24, 24);
        syncStrip(i);
        commitExpertBands(true);
      };
      r.gF = bindField(r.g, {
        show: () => (filterMeta(cur().filterType).usesGain ? fmtDbShort(cur().gain) : "—"),
        edit: () => cur().gain.toFixed(1),
        commit: (raw) => gainNum(parseNum(raw)),
        step: (d) => gainNum(cur().gain + d * 0.5),
      });
      const freqNum = (hz) => {
        if (hz === null) return;
        cur().frequency = hz;
        syncStrip(i);
        commitExpertBands(true);
      };
      r.fF = bindField(r.f, {
        show: () => fmtHz(cur().frequency),
        edit: () => String(Math.round(cur().frequency)),
        commit: (raw) => freqNum(parseFreqInput(raw)),
        step: (d) => freqNum(clamp(cur().frequency * Math.pow(2, d / 12), 20, 20000)),
      });
      const qNum = (n) => {
        if (!Number.isFinite(n)) return;
        cur().bandwidthOct = bwUnit() === "q" ? bwFromQ(clamp(n, 0.1, 24)) : clamp(n, 0.05, 5.0);
        syncStrip(i);
        commitExpertBands(true);
      };
      r.qF = bindField(r.q, {
        show: () => qShown(cur()),
        edit: () => qShown(cur()),
        commit: (raw) => qNum(parseNum(raw)),
        step: (d) => qNum(parseFloat(qShown(cur())) + d * 0.1),
      });
      strips.push(r);
      syncStrip(i);
    });
    $$(".sb", host).forEach((n, k) => n.classList.toggle("is-sel", k === store.activeBandIdx));
    updateFades();
  }

  function syncStrip(i) {
    const band = store.state?.workingExpertBands?.[i];
    const r = strips[i];
    if (!band || !r) return;
    const m = filterMeta(band.filterType);
    r.sb.classList.toggle("is-off", !!band.bypass);
    r.sb.setAttribute("aria-label", `Band ${i + 1}, ${m.label}`);
    r.numBtn.setAttribute("aria-pressed", String(!band.bypass));
    r.numBtn.setAttribute("aria-label", `Band ${i + 1}, ${band.bypass ? "off" : "on"}`);
    r.type.setAttribute("aria-label", `Filter type: ${m.label}`);
    if (r.type.dataset.t !== band.filterType) {
      r.type.dataset.t = band.filterType;
      r.type.innerHTML = icon("f-" + band.filterType, "s");
    }
    r.g.setAttribute("aria-label", `Band ${i + 1}, gain in dB`);
    r.f.setAttribute("aria-label", `Band ${i + 1}, frequency in Hz`);
    r.q.setAttribute("aria-label", `Band ${i + 1}, ${bwUnit() === "q" ? "Q factor" : "bandwidth in octaves"}`);
    r.qf.dataset.tip = bwUnit() === "q" ? "Q factor" : "Bandwidth, octaves";
    r.g.disabled = !m.usesGain;
    r.q.disabled = !m.usesBw;
    r.slider.disable(!m.usesGain);
    r.slider.setValue(m.usesGain ? band.gain : 0);
    r.gF.sync();
    r.fF.sync();
    if (document.activeElement !== r.q) r.q.value = m.usesBw ? qShown(band) : "—";
  }

  function typeMenu(i) {
    const band = store.state?.workingExpertBands?.[i];
    const r = strips[i];
    if (!band || !r) return;
    const items = FILTER_TYPES.map((t) => ({ id: t.id, t: t.label, icon: "f-" + t.id, checked: t.id === band.filterType }));
    menuList(r.type, [{ items }], (it) => {
      const live = store.state?.workingExpertBands?.[i];
      if (!live) return;
      live.filterType = it.id;
      syncStrip(i);
      commitExpertBands(true);
    }, { label: "Filter type" });
  }
  function removeBand(idx, focusKind) {
    const bands = store.state?.workingExpertBands;
    if (!bands) return;
    if (bands.length <= 1) { showToast("Can't remove the last band", "warn"); return; }
    cancelDrags(); // a drag must never outlive the element it belongs to
    bands.splice(idx, 1);
    store.activeBandIdx = Math.min(store.activeBandIdx, bands.length - 1);
    ensureStrips(true);
    commitExpertBands(true);
    const k = Math.min(idx, strips.length - 1);
    if (focusKind === "handle") graph.focusHandle(k);
    else if (focusKind) {
      (focusKind === "del" ? $(".del", strips[k].sb) : strips[k].numBtn).focus({ preventScroll: true });
      revealStrip(k);
    }
  }
  function addBand() {
    const s = store.state;
    if (!s) return;
    if (s.workingExpertBands.length >= MAX_BANDS) { showToast("Maximum of 24 bands reached", "warn"); return; }
    s.workingExpertBands.push({
      id: `band-${Date.now()}`, frequency: 1000, gain: 0, bandwidthOct: 1.0, filterType: "peaking", bypass: false,
    });
    store.activeBandIdx = s.workingExpertBands.length - 1;
    ensureStrips(true);
    commitExpertBands(true);
    const nb = $$(".sb .num-btn", $("#strips")).pop();
    nb?.focus();
    $("#strips").scrollLeft = $("#strips").scrollWidth;
  }
  function ensureStrips(force) {
    const bands = store.state?.workingExpertBands || [];
    const sig = bands.map((b) => b.id).join("|");
    if (force || sig !== stripsSig || strips.length !== bands.length) {
      stripsSig = sig;
      buildStrips();
    } else {
      bands.forEach((_, i) => syncStrip(i));
    }
  }

  // =========================================================================
  // EXPERT: graph. Two canvases: the spectrum layer is drawn on telemetry, the static layer
  // (grid, band curves, total) only when bands, size, theme or selection change. Handles are DOM.
  // =========================================================================
  const graph = (() => {
    const box = $("#graph");
    const cvSpec = $("#cvSpec");
    const cvStat = $("#cvStatic");
    const handlesEl = $("#handles");
    const PAD = { l: 38, r: 12, t: 12, b: 22 };
    let W = 0, H = 0, dpr = 1;
    let colors = null;
    let lastSig = "";
    let needStatic = false;
    let statQueued = false;
    let specQueued = false;
    let lastPost = null, lastPre = null, specDrawn = false;
    let binX = null, binKey = "";
    let trig = null;
    let handles = [];

    const plotW = () => W - PAD.l - PAD.r;
    const plotH = () => H - PAD.t - PAD.b;
    const freqToX = (f) => PAD.l + clamp((Math.log10(clamp(f, 20, 20000)) - Math.log10(20)) / 3, 0, 1) * plotW();
    const xToFreq = (x) => Math.pow(10, Math.log10(20) + clamp((x - PAD.l) / plotW(), 0, 1) * 3);
    const dbToY = (db) => PAD.t + clamp((24 - db) / 48, 0, 1) * plotH();
    const yToDb = (y) => 24 - clamp((y - PAD.t) / plotH(), 0, 1) * 48;

    function readColors() {
      const cs = getComputedStyle(document.documentElement);
      const v = (n) => cs.getPropertyValue(n).trim();
      colors = {
        grid: v("--edge"), axis: v("--muted"), total: v("--ink"), after: v("--g-after"), before: v("--g-before"),
        band: v("--g-band"), pick: v("--g-pick"),
      };
    }

    function size() {
      const w = box.clientWidth, h = box.clientHeight;
      const d = window.devicePixelRatio || 1;
      if (w === W && h === H && d === dpr) return false;
      W = w; H = h; dpr = d;
      needStatic = true; // resizing a canvas clears it: the static layer must be redrawn too
      for (const c of [cvSpec, cvStat]) {
        c.width = Math.round(W * dpr);
        c.height = Math.round(H * dpr);
      }
      trig = null; binKey = ""; lastPost = lastPre = null;
      return true;
    }

    // Band magnitude; the coefficients match src/dsp/biquad.rs (computed once per band, not per point).
    function coeffsFor(band, fs) {
      if (band.bypass) return null;
      const f0 = clamp(band.frequency, 10, fs * 0.485);
      const w0 = (2 * Math.PI * f0) / fs;
      const c = Math.cos(w0), s = Math.sin(w0);
      const q = qFromBw(band.bandwidthOct);
      const t = band.filterType;
      const g = clamp(band.gain, -24, 24);
      const A = Math.pow(10, g / 40);
      switch (t) {
        case "peaking": {
          if (Math.abs(g) < 1e-4) return null;
          const al = s / (2 * q);
          return [1 + al * A, -2 * c, 1 - al * A, 1 + al / A, -2 * c, 1 - al / A];
        }
        case "lowPass": case "resonantLowPass": {
          const al = s / (2 * (t === "lowPass" ? Math.SQRT1_2 : q));
          return [(1 - c) / 2, 1 - c, (1 - c) / 2, 1 + al, -2 * c, 1 - al];
        }
        case "highPass": case "resonantHighPass": {
          const al = s / (2 * (t === "highPass" ? Math.SQRT1_2 : q));
          return [(1 + c) / 2, -(1 + c), (1 + c) / 2, 1 + al, -2 * c, 1 - al];
        }
        case "bandPass": { const al = s / (2 * q); return [al, 0, -al, 1 + al, -2 * c, 1 - al]; }
        case "notch": { const al = s / (2 * q); return [1, -2 * c, 1, 1 + al, -2 * c, 1 - al]; }
        case "lowShelf": case "resonantLowShelf": {
          if (Math.abs(g) < 1e-4 && t === "lowShelf") return null;
          const al = s / (2 * (t === "lowShelf" ? Math.SQRT1_2 : clamp(q, 0.25, 6)));
          const sq = 2 * Math.sqrt(A) * al;
          return [A * ((A + 1) - (A - 1) * c + sq), 2 * A * ((A - 1) - (A + 1) * c), A * ((A + 1) - (A - 1) * c - sq),
            (A + 1) + (A - 1) * c + sq, -2 * ((A - 1) + (A + 1) * c), (A + 1) + (A - 1) * c - sq];
        }
        case "highShelf": case "resonantHighShelf": {
          if (Math.abs(g) < 1e-4 && t === "highShelf") return null;
          const al = s / (2 * (t === "highShelf" ? Math.SQRT1_2 : clamp(q, 0.25, 6)));
          const sq = 2 * Math.sqrt(A) * al;
          return [A * ((A + 1) + (A - 1) * c + sq), -2 * A * ((A - 1) + (A + 1) * c), A * ((A + 1) + (A - 1) * c - sq),
            (A + 1) - (A - 1) * c + sq, 2 * ((A - 1) - (A + 1) * c), (A + 1) - (A - 1) * c - sq];
        }
        default: return null;
      }
    }
    function trigTable(fs) {
      const n = Math.max(32, Math.round(plotW() / 2));
      if (trig && trig.fs === fs && trig.n === n && trig.w === W) return trig;
      const t = { fs, n, w: W, xs: new Float64Array(n + 1), c1: new Float64Array(n + 1), s1: new Float64Array(n + 1), c2: new Float64Array(n + 1), s2: new Float64Array(n + 1) };
      for (let i = 0; i <= n; i++) {
        t.xs[i] = PAD.l + (i / n) * plotW();
        const f = clamp(xToFreq(t.xs[i]), 15, fs * 0.49);
        const w = (2 * Math.PI * f) / fs;
        t.c1[i] = Math.cos(w); t.s1[i] = Math.sin(w); t.c2[i] = Math.cos(2 * w); t.s2[i] = Math.sin(2 * w);
      }
      trig = t;
      return t;
    }
    function magDb(k, t, i) {
      const nr = k[0] + k[1] * t.c1[i] + k[2] * t.c2[i];
      const ni = -(k[1] * t.s1[i] + k[2] * t.s2[i]);
      const dr = k[3] + k[4] * t.c1[i] + k[5] * t.c2[i];
      const di = -(k[4] * t.s1[i] + k[5] * t.s2[i]);
      const m2 = (nr * nr + ni * ni) / Math.max(1e-24, dr * dr + di * di);
      return clamp(10 * Math.log10(Math.max(1e-12, m2)), -36, 36);
    }

    function signature() {
      const s = store.state;
      const bands = s?.workingExpertBands || [];
      return `${W}x${H}x${dpr}|${document.documentElement.dataset.theme}|${store.activeBandIdx}|${store.sampleRate}|${s?.workingExpertGlobal}|${s?.masterPreampDb}|` +
        bands.map((b) => `${b.filterType},${b.frequency},${b.gain},${b.bandwidthOct},${b.bypass ? 1 : 0}`).join(";");
    }

    function drawStatic() {
      const s = store.state;
      if (!s || s.activeMode !== "expert") return;
      size();
      needStatic = false;
      if (W < 40 || H < 40) return;
      if (!colors) readColors();
      const ctx = cvStat.getContext("2d");
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, W, H);
      ctx.lineWidth = 0.75;
      ctx.font = "10px Geist, system-ui, sans-serif";
      // grid: 0, 12, 24 dB each way
      ctx.textAlign = "right";
      for (const db of [24, 12, 0, -12, -24]) {
        const y = Math.round(dbToY(db)) + 0.5;
        ctx.strokeStyle = colors.grid;
        ctx.beginPath(); ctx.moveTo(PAD.l, y); ctx.lineTo(W - PAD.r, y); ctx.stroke();
        ctx.fillStyle = colors.axis;
        ctx.fillText(db > 0 ? `+${db}` : String(db), PAD.l - 8, y + 3.5);
      }
      for (const f of [100, 1000, 10000]) {
        const x = Math.round(freqToX(f)) + 0.5;
        ctx.strokeStyle = colors.grid;
        ctx.beginPath(); ctx.moveTo(x, PAD.t); ctx.lineTo(x, H - PAD.b); ctx.stroke();
      }
      for (const [f, l, a] of [[20, "20", "left"], [100, "100", "center"], [1000, "1k", "center"], [10000, "10k", "center"], [20000, "20k", "right"]]) {
        ctx.textAlign = a;
        ctx.fillStyle = colors.axis;
        ctx.fillText(l, freqToX(f), H - 6);
      }
      // band curves and total
      const fs = store.sampleRate || 48000;
      const t = trigTable(fs);
      const bands = s.workingExpertBands || [];
      const total = new Float64Array(t.n + 1).fill((s.workingExpertGlobal || 0) + (s.masterPreampDb || 0));
      const y0 = dbToY(0);
      bands.forEach((band, idx) => {
        const k = coeffsFor(band, fs);
        if (!k) return;
        ctx.save();
        ctx.fillStyle = idx === store.activeBandIdx ? colors.pick : colors.band; // the one to look at is darker
        ctx.beginPath();
        ctx.moveTo(t.xs[0], y0);
        for (let i = 0; i <= t.n; i++) {
          const db = magDb(k, t, i);
          total[i] += db;
          ctx.lineTo(t.xs[i], dbToY(db));
        }
        ctx.lineTo(t.xs[t.n], y0);
        ctx.closePath();
        ctx.fill();
        ctx.restore();
      });
      ctx.strokeStyle = colors.total;
      ctx.lineWidth = 2;
      ctx.lineJoin = "round";
      ctx.beginPath();
      for (let i = 0; i <= t.n; i++) {
        const y = dbToY(total[i]);
        if (i === 0) ctx.moveTo(t.xs[i], y); else ctx.lineTo(t.xs[i], y);
      }
      ctx.stroke();
      syncHandles();
    }

    function drawIfChanged() {
      if (store.state?.activeMode !== "expert") return;
      const sizeChanged = size();
      const sig = signature();
      if (sig === lastSig && !sizeChanged) return;
      lastSig = sig;
      drawStatic();
      if (sizeChanged) drawSpectrum();
    }
    // Coalesced: at most one redraw per frame while a drag or a message burst is going on.
    function requestStatic(force) {
      if (force) lastSig = "";
      if (statQueued) return;
      statQueued = true;
      nextFrame(() => { statQueued = false; drawIfChanged(); });
    }

    // spectrum layer
    function mapSpecY(db) {
      const c = clamp(db, -65, 20);
      return PAD.t + ((20 - c) / 85) * plotH();
    }
    function requestSpectrum() {
      if (specQueued) return;
      specQueued = true;
      nextFrame(() => { specQueued = false; drawSpectrum(); });
    }
    function clearSpectrum() {
      if (!specDrawn) return;
      cvSpec.getContext("2d").clearRect(0, 0, cvSpec.width, cvSpec.height);
      specDrawn = false;
      lastPost = lastPre = null;
    }
    function drawSpectrum() {
      const s = store.state, tel = store.telemetry, sf = store.spectrumFreqs;
      if (!s || s.activeMode !== "expert" || !s.spectrumEnabled || !tel || !Array.isArray(sf) || sf.length < 5 ||
        tel.postBins?.length !== sf.length) { clearSpectrum(); return; }
      size();
      if (needStatic && store.state?.activeMode === "expert") { lastSig = ""; drawIfChanged(); }
      if (W < 40 || H < 40) return;
      if (!colors) readColors();
      const key = `${W}|${sf.length}|${sf[0]}|${sf[sf.length - 1]}`;
      if (key !== binKey) { binKey = key; binX = sf.map((f) => freqToX(f)); lastPost = lastPre = null; }
      const n = sf.length;
      const diff = s.spectrumDiff && tel.preBins?.length === n;
      const post = new Float32Array(n);
      for (let i = 0; i < n; i++) post[i] = mapSpecY(tel.postBins[i]);
      let pre = null;
      if (diff) { pre = new Float32Array(n); for (let i = 0; i < n; i++) pre[i] = mapSpecY(tel.preBins[i]); }
      // skip when nothing moved by half a pixel
      let moved = !lastPost || (diff !== !!lastPre);
      if (!moved) {
        for (let i = 0; i < n && !moved; i++) {
          if (Math.abs(post[i] - lastPost[i]) > 0.5 || (pre && Math.abs(pre[i] - lastPre[i]) > 0.5)) moved = true;
        }
      }
      if (!moved) return;
      lastPost = post; lastPre = pre;
      const ctx = cvSpec.getContext("2d");
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, W, H);
      const base = H - PAD.b;
      ctx.beginPath();
      ctx.moveTo(binX[0], base);
      for (let i = 0; i < n; i++) ctx.lineTo(binX[i], post[i]);
      ctx.lineTo(binX[n - 1], base);
      ctx.closePath();
      ctx.fillStyle = colors.after;
      ctx.fill();
      if (pre) {
        ctx.beginPath();
        for (let i = 0; i < n; i++) { if (i === 0) ctx.moveTo(binX[i], pre[i]); else ctx.lineTo(binX[i], pre[i]); }
        ctx.strokeStyle = colors.before;
        ctx.lineWidth = 1;
        ctx.lineJoin = "round";
        ctx.stroke();
      }
      specDrawn = true;
    }

    // handles (DOM: focusable, keyboard-operable)
    function syncHandles() {
      const bands = store.state?.workingExpertBands || [];
      while (handles.length > bands.length) { const h = handles.pop(); h._cancel?.(); h.remove(); }
      bands.forEach((b, i) => {
        let n = handles[i];
        if (!n) {
          n = el("div", "hd");
          n.tabIndex = 0;
          n.setAttribute("role", "slider");
          n.setAttribute("aria-orientation", "horizontal");
          handlesEl.appendChild(n);
          bindHandle(n);
          handles.push(n);
        }
        n._i = i;
        if (n.textContent !== String(i + 1)) n.textContent = String(i + 1);
        n.classList.toggle("is-off", !!b.bypass);
        n.classList.toggle("is-sel", i === store.activeBandIdx);
        const m = filterMeta(b.filterType);
        n.style.transform = `translate(${freqToX(b.frequency).toFixed(1)}px, ${dbToY(m.usesGain ? b.gain : 0).toFixed(1)}px)`;
        n.setAttribute("aria-label", `Band ${i + 1}: frequency and gain`);
        n.setAttribute("aria-valuemin", "20");
        n.setAttribute("aria-valuemax", "20000");
        n.setAttribute("aria-valuenow", String(Math.round(b.frequency)));
        n.setAttribute("aria-valuetext", `${Math.round(b.frequency)} Hz${m.usesGain ? ", " + fmtDbUnit(b.gain) : ""}`);
      });
    }
    function bindHandle(n) {
      let hd = null;
      const apply = () => { // write the dragged band's local position into the current state; false if the band is gone or moved
        const band = store.state?.workingExpertBands?.[hd.idx];
        if (!band || band.id !== hd.id) return false;
        if (hd.freq !== undefined) {
          band.frequency = hd.freq;
          if (filterMeta(band.filterType).usesGain) band.gain = hd.gain;
        }
        syncStrip(hd.idx);
        commitExpertBands(false);
        return true;
      };
      const move = (e) => {
        const r = box.getBoundingClientRect();
        hd.freq = clamp(xToFreq(e.clientX - r.left), 20, 20000);
        hd.gain = Number(clamp(yToDb(e.clientY - r.top), -24, 24).toFixed(1));
        hd.moved = true;
        if (!apply()) hd.cancel();
      };
      function endHandle(commit) {
        if (!hd) return;
        const d = hd;
        hd = null;
        drags.delete(d);
        try { if (n.hasPointerCapture(d.pid)) n.releasePointerCapture(d.pid); } catch {}
        if (commit && d.moved) commitExpertBands(true); // a press without movement changes nothing
      }
      n._cancel = () => hd?.cancel();
      n.addEventListener("pointerdown", (e) => {
        if (e.button !== 0) return;
        if (hd) endHandle(true); // previous release was lost
        hd = {
          node: n, pid: e.pointerId, eq: true, idx: n._i, id: store.state?.workingExpertBands?.[n._i]?.id, moved: false,
          cancel() { endHandle(false); dropEqSends(); },
          reapply() { if (this.moved && !apply()) this.cancel(); else if (!this.moved && store.state?.workingExpertBands?.[this.idx]?.id !== this.id) this.cancel(); },
        };
        drags.add(hd);
        try { n.setPointerCapture(e.pointerId); } catch {}
        n.focus({ preventScroll: true });
        selectBand(n._i, true);
        e.preventDefault();
      });
      n.addEventListener("pointermove", (e) => { if (hd && e.pointerId === hd.pid && n.hasPointerCapture(e.pointerId)) move(e); });
      const end = (e) => { if (hd && e.pointerId === hd.pid) endHandle(true); };
      n.addEventListener("pointerup", end);
      n.addEventListener("pointercancel", end);
      n.addEventListener("lostpointercapture", end);
      n.addEventListener("keydown", (e) => {
        const i = n._i, b = store.state?.workingExpertBands?.[i];
        if (!b) return;
        const big = e.shiftKey ? 4 : 1;
        const gain = filterMeta(b.filterType).usesGain;
        if (e.key === "ArrowLeft") b.frequency = clamp(b.frequency * Math.pow(2, -big / 24), 20, 20000);
        else if (e.key === "ArrowRight") b.frequency = clamp(b.frequency * Math.pow(2, big / 24), 20, 20000);
        else if (e.key === "ArrowUp" && gain) b.gain = clamp(Number((b.gain + 0.5 * big).toFixed(1)), -24, 24);
        else if (e.key === "ArrowDown" && gain) b.gain = clamp(Number((b.gain - 0.5 * big).toFixed(1)), -24, 24);
        else if (e.key === "Delete" || e.key === "Backspace") { e.preventDefault(); removeBand(i, "handle"); return; }
        else return;
        e.preventDefault();
        selectBand(i, true);
        syncStrip(i);
        commitExpertBands(true);
      });
      n.addEventListener("focus", () => selectBand(n._i, true));
    }

    new ResizeObserver(() => { lastSig = ""; drawIfChanged(); }).observe(box);
    return {
      requestStatic,
      requestSpectrum,
      clearSpectrum,
      // synchronous: used when state arrives, so the first draw never waits for a frame
      refresh() { drawIfChanged(); drawSpectrum(); },
      focusHandle(i) { handles[i]?.focus({ preventScroll: true }); },
      redraw() { lastSig = ""; drawIfChanged(); },
      themeChanged() { colors = null; lastPost = lastPre = null; lastSig = ""; drawIfChanged(); drawSpectrum(); },
    };
  })();

  // =========================================================================
  // OPTIONS (popover, plus the side column in the wide Expert layout)
  // =========================================================================
  function policyPost(patch) {
    const dev = getActiveDevice();
    if (!dev) return;
    const pol = getDevicePolicy(dev);
    const next = { autoSelect: pol.autoSelect, linkedPresetId: pol.linkedPresetId, digitalGain: pol.digitalGain ?? 1.0, ...patch };
    postIpc("updateDevicePolicy", { uid: dev.uid, ...next });
    if (store.state) {
      store.state.devicePolicies = store.state.devicePolicies || {};
      store.state.devicePolicies[dev.uid] = { ...pol, ...next };
    }
  }
  const login = { status: null, external: false, busy: false }; // macOS's answer, never stored; null until asked
  // Spatial Audio: the three values always travel together. A state without these keys means off, Studio, 50.
  const SPACES = [["studio", "Studio"], ["livingRoom", "Living Room"], ["concertHall", "Concert Hall"], ["cathedral", "Cathedral"], ["surround", "Surround"]];
  const spatialOn = (s) => s.spatialEnabled === true;
  const spatialSpace = (s) => (SPACES.some(([id]) => id === s.spatialSpace) ? s.spatialSpace : "studio");
  const spatialAmount = (s) => (Number.isFinite(s.spatialAmount) ? clamp(s.spatialAmount, 0, 100) : 50);
  const spatialSender = frameSender(() => {
    const s = store.state;
    if (s) postIpc("setSpatial", { enabled: spatialOn(s), space: spatialSpace(s), amount: spatialAmount(s) });
  });
  let spApi = null; // the Amount slider of the open options panel
  const OPT = {
    spatial: {
      get: spatialOn,
      toggle(s) { s.spatialEnabled = !spatialOn(s); spatialSender.now(); },
    },
    limiter: {
      get: (s) => s.peakLimiter,
      toggle(s) { s.peakLimiter = !s.peakLimiter; postIpc("setPeakLimiter", { enabled: s.peakLimiter }); },
    },
    spectrum: {
      get: (s) => s.spectrumEnabled,
      toggle(s) { s.spectrumEnabled = !s.spectrumEnabled; postIpc("setSpectrumEnabled", { enabled: s.spectrumEnabled }); graph.clearSpectrum(); graph.requestSpectrum(); },
    },
    compare: {
      get: (s) => s.spectrumDiff,
      toggle(s) { s.spectrumDiff = !s.spectrumDiff; postIpc("setSpectrumDiff", { enabled: s.spectrumDiff }); graph.clearSpectrum(); graph.requestSpectrum(); },
    },
    autopick: {
      get: () => getDevicePolicy(getActiveDevice()).autoSelect,
      toggle() { policyPost({ autoSelect: !getDevicePolicy(getActiveDevice()).autoSelect }); },
    },
    login: {
      get: () => login.status === "on",
      toggle() { login.busy = true; postIpc("setOpenAtLogin", { enabled: login.status !== "on" }); },
    },
    popover: {
      get: (s) => s.popoverMode,
      toggle(s) { s.popoverMode = !s.popoverMode; postIpc("setPopoverMode", { enabled: s.popoverMode }); },
    },
    ontop: {
      get: (s) => s.alwaysOnTop,
      toggle(s) { s.alwaysOnTop = !s.alwaysOnTop; postIpc("setAlwaysOnTop", { enabled: s.alwaysOnTop }); },
    },
    wide: {
      get: () => store.twoCols,
      toggle() { store.twoCols = !store.twoCols; postIpc("setTwoColumns", { enabled: store.twoCols }); },
    },
  };
  // Segmented controls in the options popover: the value shown and what a click does.
  let optPage = "audio";
  const level = (v) => (["low", "high"].includes(v) ? v : "off");
  const OPTSEG = {
    voice: { get: (s) => level(s.clearVoice), set(s, v) { s.clearVoice = v; postIpc("setClearVoice", { level: v }); } },
    night: { get: (s) => level(s.nightMode), set(s, v) { s.nightMode = v; postIpc("setNightMode", { level: v }); } },
    bw: { get: (s) => s.bandwidthUnit, set(s, v) { s.bandwidthUnit = v; postIpc("setBandwidthUnit", { unit: v }); strips.forEach((_, i) => syncStrip(i)); } },
    page: { get: () => optPage, set(_, v) { showOptPage(v); } },
    theme: { get: () => themePref(), set(s, v) { s.theme = v; postIpc("setTheme", { theme: v }); renderTheme(); } },
  };
  window.__enoiaOnLoginItem = (p) => {
    const asked = login.busy;
    login.status = p?.status || "unavailable"; login.external = !!p?.external; login.busy = false;
    if (p?.error) showToast(`Couldn't change "Open at login": ${p.error}`, "warn");
    else if (asked && login.status === "approval") showToast("Turn on Enoia EQ in Login Items in System Settings", "warn");
    else if (asked && login.status === "on" && login.external) showToast("Turned on. The external drive must be connected at login", "warn");
    optSync();
  };
  const setHelp = (id, text) => { const l = $("#" + id); if (l) { l.dataset.tip = text; setText($(`#${id}-d`), text); } };
  const LOGIN_HELP = {
    normal: "Starts when you log in, without showing a window.",
    external: "Starts when you log in. The app is on an external drive, so the drive must be connected first.",
    approval: "macOS is blocking it. Turn on the switch to open Login Items in System Settings.",
    unavailable: "Only available when running from Enoia EQ.app.",
  };
  function optSync() {
    const s = store.state;
    if (!s) return;
    const hasDev = !!getActiveDevice();
    const off = { autopick: !hasDev, login: login.busy || !login.status || login.status === "unavailable", ontop: !!s.popoverMode };
    setHelp("o-top", s.popoverMode ? "The drop-down window is already on top while open." : "Keeps the window above other windows.");
    setHelp("o-login", LOGIN_HELP[login.status === "approval" ? "approval" : login.status === "unavailable" ? "unavailable" : login.external ? "external" : "normal"]);
    $$("[data-opt]").forEach((b) => {
      const o = OPT[b.dataset.opt];
      if (!o) return;
      b.setAttribute("aria-checked", String(!!o.get(s)));
      if (b.dataset.opt in off) b.setAttribute("aria-disabled", String(off[b.dataset.opt]));
    });
    $$("[data-optseg]").forEach((g) => $$("button", g).forEach((b) => {
      const on = b.dataset.v === OPTSEG[g.dataset.optseg].get(s);
      b.setAttribute("aria-checked", String(on));
      b.tabIndex = on ? 0 : -1;
    }));
    const spb = $("#spBtn"); // the same state as the switch on the Spatial page
    const spOn = spatialOn(s);
    spb.setAttribute("aria-pressed", String(spOn));
    spb.dataset.tip = spOn ? `Spatial Audio: on, ${SPACES.find(([id]) => id === spatialSpace(s))[1]}` : "Spatial Audio: off";
    const sp = $("#spaceTxt");
    if (sp) setText(sp, SPACES.find(([id]) => id === spatialSpace(s))[1]);
    if (spApi && !spApi.dragging()) {
      spApi.setValue(spatialAmount(s));
      setText($("#spAmtVal"), String(Math.round(spatialAmount(s))));
    }
    const link = $("#linkTxt");
    if (link) {
      const pid = getDevicePolicy(getActiveDevice()).linkedPresetId;
      const p = pid && s.presets?.find((x) => x.id === pid);
      setText(link, p ? p.name : "None");
    }
  }
  function optBind(scope) {
    $$("[data-opt]", scope).forEach((b) => b.addEventListener("click", () => {
      if (!store.state || b.getAttribute("aria-disabled") === "true") return;
      OPT[b.dataset.opt].toggle(store.state);
      optSync();
    }));
    $$("[data-optseg]", scope).forEach((g) => {
      g.addEventListener("click", (e) => {
        const b = e.target.closest("button");
        if (!b || !store.state) return;
        OPTSEG[g.dataset.optseg].set(store.state, b.dataset.v);
        optSync();
      });
      g.addEventListener("keydown", (e) => {
        const bs = $$("button", g);
        let i = bs.findIndex((b) => b.getAttribute("aria-checked") === "true");
        if (e.key === "ArrowRight" || e.key === "ArrowDown") i = (i + 1) % bs.length;
        else if (e.key === "ArrowLeft" || e.key === "ArrowUp") i = (i + bs.length - 1) % bs.length;
        else return;
        e.preventDefault();
        bs[i].click();
        bs[i].focus();
      });
    });
  }
  optBind(document);
  $("#spBtn").addEventListener("click", () => {
    if (!store.state) return;
    OPT.spatial.toggle(store.state);
    optSync();
  });

  let meterEls = {};
  function collectMeters() {
    meterEls = { in: $$('[data-meter="in"]'), out: $$('[data-meter="out"]'), gr: $$('[data-meter="gr"]') };
  }
  collectMeters();

  function optionsPanel() {
    const m = el("div", "menu opts");
    m.setAttribute("role", "dialog");
    m.setAttribute("aria-label", "Options");
    const lab = (id, text, help) => `<span class="lbl" id="${id}"${help ? ` data-tip="${help}"` : ""}>${text}</span>${help ? `<span class="vh" id="${id}-d">${help}</span>` : ""}`;
    const sw = (k, id, desc) => `<button type="button" class="switch" role="switch" aria-checked="false" aria-labelledby="${id}"${desc ? ` aria-describedby="${desc}"` : ""} data-opt="${k}"><span class="thumb"></span></button>`;
    const seg = (key, aria, items) => `<div class="seg sm" role="radiogroup" ${aria} data-optseg="${key}">` +
      items.map(([v, t]) => `<button type="button" role="radio" aria-checked="false" data-v="${v}"><span class="lbl">${t}</span></button>`).join("") + `</div>`;
    const LEVELS = [["off", "Off"], ["low", "Low"], ["high", "High"]];
    m.innerHTML =
      `<div class="g pages">` + seg("page", 'aria-label="Options pages"', [["audio", "Audio"], ["spatial", "Effects"], ["app", "App"]]) + `</div>` +
      `<div data-page="audio">` +
      `<div class="g">` +
      `<div class="orow">${lab("o-auto", "Auto-select when connected", "Lets macOS use this device as the output when it connects.")}${sw("autopick", "o-auto", "o-auto-d")}</div>` +
      `<div class="orow">${lab("o-link", "Preset for this device", "Applies this preset whenever this device is connected.")}<button type="button" class="menu-btn" id="linkBtn" aria-haspopup="menu" aria-expanded="false" aria-labelledby="o-link linkTxt" aria-describedby="o-link-d"><span class="txt" id="linkTxt"></span>${icon("i-chev", "s chev")}</button></div>` +
      `</div><div class="g">` +
      `<div class="orow">${lab("o-lim", "Peak limiter", "Keeps audio peaks below 0 dBFS.")}${sw("limiter", "o-lim", "o-lim-d")}</div>` +
      `<div class="orow"><span class="lbl" id="o-spec">Spectrum</span>${sw("spectrum", "o-spec")}</div>` +
      `<div class="orow"><span class="lbl" id="o-cmp">Compare before / after</span>${sw("compare", "o-cmp")}</div>` +
      `<div class="orow"><span class="lbl" id="o-bw">Bandwidth</span>${seg("bw", 'aria-labelledby="o-bw"', [["octaves", "Oct"], ["q", "Q"]])}</div>` +
      `</div><div class="g">` +
      `<button type="button" class="mi cmd act" id="reconnect">${icon("i-refresh", "s")}<span class="t">Reconnect</span></button>` +
      `</div><div class="g meters-g">` +
      `<div class="orow"><span class="lbl">Input peak</span><output class="num" data-meter="in">-∞ dB</output></div>` +
      `<div class="orow"><span class="lbl">Output peak</span><output class="num" data-meter="out">-∞ dB</output></div>` +
      `<div class="orow"><span class="lbl">Reduction</span><output class="num" data-meter="gr">0.0 dB</output></div>` +
      `</div>` +
      `</div>` +
      `<div data-page="spatial" hidden><div class="g">` +
      `<div class="orow">${lab("o-sp", "Spatial Audio", "Places the music in a room in front of you. Best with headphones; on speakers it only adds the room.")}${sw("spatial", "o-sp", "o-sp-d")}</div>` +
      `<div class="orow">${lab("o-space", "Space", "Surround adds virtual speakers beside, behind and above you. They need headphones; on speakers you only hear the room.")}<button type="button" class="menu-btn" id="spaceBtn" aria-haspopup="menu" aria-expanded="false" aria-labelledby="o-space spaceTxt"><span class="txt" id="spaceTxt"></span>${icon("i-chev", "s chev")}</button></div>` +
      `<div class="orow">${lab("o-amt", "Amount", "How much of the room you hear. Double-click for the default.")}<div id="spAmt"></div><output class="num" id="spAmtVal" for="spAmt"></output></div>` +
      `</div><div class="g">` +
      `<div class="orow">${lab("o-voice", "Clear voice", "Brings speech in films and podcasts forward. Works on speakers and headphones, also with Spatial Audio off.")}${seg("voice", 'aria-labelledby="o-voice" aria-describedby="o-voice-d"', LEVELS)}</div>` +
      `<div class="orow">${lab("o-night", "Night mode", "Raises quiet passages and lowers loud ones, for films at a low volume.")}${seg("night", 'aria-labelledby="o-night" aria-describedby="o-night-d"', LEVELS)}</div>` +
      `</div><div class="g"><p class="note">Effects are remembered for each output device.</p>` +
      `</div></div>` +
      `<div data-page="app" hidden>` +
      `<div class="g">` +
      `<div class="orow">${lab("o-theme", "Appearance", "Auto follows the light or dark setting of macOS.")}${seg("theme", 'aria-labelledby="o-theme" aria-describedby="o-theme-d"', [["auto", "Auto"], ["light", "Light"], ["dark", "Dark"]])}</div>` +
      `</div><div class="g">` +
      `<div class="orow">${lab("o-pop", "Drop-down window", "Opens right below the menu bar icon. Click outside it or press Esc to close.")}${sw("popover", "o-pop", "o-pop-d")}</div>` +
      `<div class="orow">${lab("o-top", "Always on top", "Keeps the window above other windows.")}${sw("ontop", "o-top", "o-top-d")}</div>` +
      `<div class="orow">${lab("o-wide", "Wide window", "Makes the window 800 wide instead of 416.")}${sw("wide", "o-wide", "o-wide-d")}</div>` +
      `</div><div class="g">` +
      `<div class="orow">${lab("o-login", "Open at login", LOGIN_HELP.normal)}${sw("login", "o-login", "o-login-d")}</div>` +
      `</div>` +
      `</div>`;
    return m;
  }
  const OPT_PLACE = { width: 300, alignEnd: true };
  function showOptPage(v) {
    const m = $(".menu.opts");
    if (!m) return;
    const nested = menus[menus.length - 1]?.m !== m;
    while (menus.length && menus[menus.length - 1].m !== m) closeTop(false); // a list opened from the old page
    optPage = v;
    $$("[data-page]", m).forEach((p) => { p.hidden = p.dataset.page !== v; });
    if (v === "app") postIpc("getLoginItem"); // ask macOS only when the page is shown; no timer
    m.style.maxHeight = ""; // placeMenu measures the new page; the old limit would make it scroll
    placeMenu(m, $("#optBtn"), OPT_PLACE);
    if (nested) $(`[data-optseg="page"] [data-v="${v}"]`, m)?.focus({ preventScroll: true });
  }
  function openOptions() {
    const trg = $("#optBtn");
    if (trg.getAttribute("aria-expanded") === "true") { closeMenus(true); return; }
    optPage = "audio";
    const m = optionsPanel();
    openMenuEl(trg, m, { ...OPT_PLACE, onClose() { spApi = null; collectMeters(); } });
    optBind(m);
    spApi = initSlider($("#spAmt", m), {
      min: 0, max: 100, origin: 0, notch: 50, def: 50, kstep: 5, fromStart: true, out: true,
      label: "Amount", quantize: Math.round, text: (v) => String(Math.round(v)),
      // a push during the drag only writes the local value back; the sender sends it at most once per frame
      reapply(v) { if (store.state) { store.state.spatialAmount = v; spatialSender.schedule(); } },
      onInput(v, commit) {
        setText($("#spAmtVal"), String(Math.round(v)));
        if (!store.state) return;
        store.state.spatialAmount = v;
        if (commit) spatialSender.now(); else spatialSender.schedule();
      },
    });
    optSync();
    collectMeters();
    renderMeters();
    $("#reconnect", m).addEventListener("click", () => { closeMenus(true); postIpc("reconnect"); });
    const spBtn = $("#spaceBtn", m);
    menuTrigger(spBtn, () => {
      if (!store.state) return;
      const cur = spatialSpace(store.state);
      menuList(spBtn, [{ items: SPACES.map(([id, t]) => ({ id, t, checked: id === cur })) }], (it) => {
        store.state.spatialSpace = it.id;
        spatialSender.now();
        optSync();
      }, { label: "Space", keep: true, stay: true });
    });
    const link = $("#linkBtn", m);
    menuTrigger(link, () => {
      const dev = getActiveDevice();
      if (!dev || !store.state) return;
      const cur = getDevicePolicy(dev).linkedPresetId || "__none__";
      const all = store.state.presets || [];
      const groups = [
        { items: [{ id: "__none__", t: "None", checked: cur === "__none__" }] },
        { label: "All presets", items: all.map((p) => ({ id: p.id, t: p.name, meta: p.mode, checked: p.id === cur })) },
      ];
      menuList(link, groups, (it) => policyPost({ linkedPresetId: it.id === "__none__" ? null : it.id }), { label: "Preset for this device", keep: true });
    });
    m.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && menus[menus.length - 1]?.m === m) { e.preventDefault(); e.stopPropagation(); closeTop(true); }
    });
    $(".switch", m).focus();
  }
  $("#optBtn").addEventListener("click", openOptions);
  $("#optBtn").addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown" && $("#optBtn").getAttribute("aria-expanded") !== "true") { e.preventDefault(); openOptions(); }
  });

  // The layout follows the window width through CSS (720 px); the switch only mirrors it.
  const wideMq = matchMedia("(min-width: 720px)");
  store.twoCols = wideMq.matches;
  wideMq.addEventListener("change", () => { store.twoCols = wideMq.matches; optSync(); });

  // =========================================================================
  // RENDER
  // =========================================================================
  function renderFullState() {
    const s = store.state;
    if (!s) return;
    renderTheme();
    renderPower();
    renderMode();
    const mode = s.activeMode || "advanced";
    // total gain + auto
    $("#auto").setAttribute("aria-checked", String(!!s.autoGainCompensate));
    const globVal = mode === "expert" ? s.workingExpertGlobal ?? 0 : s.workingAdvanced?.global ?? 0;
    globalApi.setValue(globVal);
    if (!$("#gain").classList.contains("is-drag")) setText($("#gainVal"), fmtDbUnit(globVal));
    if (s.workingBasic) for (const k of BASIC_KEYS) { basicRefs[k].api.setValue(s.workingBasic[k] ?? 0); basicRefs[k].field.sync(); }
    if (s.workingAdvanced?.bands) advRefs.forEach((r, i) => { r.api.setValue(s.workingAdvanced.bands[i] ?? 0); r.field.sync(); });
    if (mode === "expert") {
      ensureStrips(false);
      graph.refresh();
    }
    renderPresetRow();
    renderOutput();
    renderBalance();
    renderStatus();
    optSync();
  }

  function renderMeters() {
    const tel = store.telemetry;
    if (!tel) return;
    const fmt = (v) => (v > -85 ? `${v.toFixed(1)} dB` : "-∞ dB");
    meterEls.in.forEach((n) => setText(n, fmt(tel.inputPeakDb)));
    meterEls.out.forEach((n) => setText(n, fmt(tel.outputPeakDb)));
    meterEls.gr.forEach((n) => setText(n, `${Math.abs(tel.limiterReductionDb || 0).toFixed(1)} dB`));
  }

  // =========================================================================
  // CALLBACKS CALLED FROM RUST
  // =========================================================================
  document.fonts?.ready?.then(() => graph.redraw());

  // The active device changed: a volume drag must never set the level of the newly connected device.
  function deviceGuard(before) {
    if (getActiveDevice()?.uid === before) return;
    volApi.cancelDrag();
    releaseVol();
  }

  window.__enoiaOnState = (payload) => {
    if (!payload) return;
    const prev = store.state, devBefore = getActiveDevice()?.uid;
    const next = payload.state;
    if (prev && next && (next.activeMode !== prev.activeMode || activePresetId(next) !== activePresetId(prev))) cancelEqDrags();
    pruneDrags();
    store.state = next;
    store.devices = payload.devices || [];
    store.connection = payload.connection || null;
    store.sampleRate = payload.sampleRate || 48000;
    store.spectrumFreqs = payload.spectrumFreqs || [];
    deviceGuard(devBefore);
    for (const d of [...drags]) d.reapply?.(); // dragged controls keep their own value, the rest follows the push
    const key = `${store.state?.activeMode}|${activePresetId()}`;
    if (key !== store.presetKey) { store.presetKey = key; store.edited = false; }
    syncEdited();
    history.note();
    renderFullState();
  };

  window.__enoiaOnConnection = (payload) => {
    if (!payload) return;
    const devBefore = getActiveDevice()?.uid;
    store.devices = payload.devices || [];
    store.connection = payload.connection || null;
    deviceGuard(devBefore);
    const rate = store.connection?.kind === "connected" && store.connection.sampleRate;
    if (rate && rate !== store.sampleRate) { store.sampleRate = rate; graph.requestStatic(); }
    renderStatus();
    renderOutput();
    optSync();
  };

  window.__enoiaOnTelemetry = (tel) => {
    store.telemetry = tel;
    if (!tel) return;
    renderMeters();
    if (store.state?.activeMode === "expert") graph.requestSpectrum();
  };

  window.__enoiaOnToast = (payload) => {
    if (!payload?.message) return;
    showToast(payload.message, payload.kind || "info");
  };

  // Boot handshake
  postIpc("init");
})();
