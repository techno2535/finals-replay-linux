"use strict";
// Finals Replay UI. Plain JS, no build step. Talks to the Rust side through
// Tauri commands (invoke) and events (listen). A mock backend kicks in when
// opened outside the app, for UI development in a normal browser.

const T = window.__TAURI__;
const invoke = T ? T.core.invoke : (cmd, args) => MockBackend.invoke(cmd, args);
const listen = T ? T.event.listen : (ev, cb) => MockBackend.listen(ev, cb);
// Filled in by boot() from the backend: the OS, and on Linux the local HTTP
// address footage is served from (WebKitGTK can't play custom-scheme URLs).
const platform = { os: "windows", mediaBase: null };
const onLinux = () => platform.os === "linux";
const fileSrc = T ? (p) => (platform.mediaBase ? platform.mediaBase + encodeURIComponent(p) : T.core.convertFileSrc(p, "media")) : (p) => p;

const state = {
  status: null,
  settings: null,
  sessions: null,
  report: null, // { view, matchIdx, filter, tab }
};

// ------------------------------------------------------------- helpers
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
const $ = (sel, el = document) => el.querySelector(sel);
const $$ = (sel, el = document) => [...el.querySelectorAll(sel)];
const pad = (n) => String(n).padStart(2, "0");
function clock(ms) {
  if (ms == null || !isFinite(ms)) return "--:--";
  const neg = ms < 0; ms = Math.abs(ms);
  const s = Math.floor(ms / 1000), m = Math.floor(s / 60), h = Math.floor(m / 60);
  const body = h ? `${h}:${pad(m % 60)}:${pad(s % 60)}` : `${m}:${pad(s % 60)}`;
  return (neg ? "-" : "") + body;
}
function when(ms) {
  const d = new Date(ms);
  const today = new Date(); const yest = new Date(Date.now() - 864e5);
  const day = d.toDateString() === today.toDateString() ? "Today" : d.toDateString() === yest.toDateString() ? "Yesterday"
    : d.toLocaleDateString(undefined, { weekday: "short", day: "numeric", month: "short" });
  return { day, time: d.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" }) };
}
const money = (v) => (v == null ? "—" : "$" + Number(v).toLocaleString());
const kd = (e, d) => (e / Math.max(d, 1)).toFixed(2);
const gb = (b) => (b < 1e9 ? Math.round(b / 1e6) + " MB" : (b / 1e9).toFixed(b > 1e10 ? 0 : 1) + " GB");

// ------------------------------------------------------------- ranked model
// Divisions are 2,500 RS wide: Bronze 4 starts at 0, Diamond 1 at 47,500.
// Ruby is the live Top 500 (above Diamond 1), so it has no fixed threshold.
const TIERS = ["Bronze", "Silver", "Gold", "Platinum", "Diamond"];
const DIV = 2500;
// Game modes the recorder can tell apart (settings: which games to record).
// Modes as the game's playlist menu groups them: [stored name, shown name].
// Private Match covers scrims on any ruleset.
const MODE_GROUPS = [
  ["Core modes", "core", [["Ranked", "Ranked Cashout"], ["Cashout", "Cashout"], ["Cashout (Bots)", "Cashout (Bots)"], ["Quick Cash (Bots)", "Quick Cash (Bots)"]]],
  ["Quickplay", "quick", [["Quick Cash", "Quick Cash"], ["Solo Showdown", "Solo Showdown"], ["Point Break", "Point Break"], ["Power Shift", "Power Shift"], ["Team Deathmatch", "Team Deathmatch"]]],
  ["Practice", "practice", [["Practice Range", "Practice Range"], ["Private Match", "Private Match"]]],
];
const MODE_ICONS = {
  core: `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 3.5l7.5 4.3v8.4L12 20.5l-7.5-4.3V7.8z" fill="none" stroke="currentColor" stroke-width="2"/><path d="M12 8.5v7M9.5 10.5h3.8a1.4 1.4 0 0 1 0 2.8h-2.6a1.4 1.4 0 0 0 0 2.8h3.8" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg>`,
  quick: `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M13.5 3.5L6 13.5h5.5l-1 7 7.5-10h-5.5z" fill="currentColor"/></svg>`,
  practice: `<svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="7.5" fill="none" stroke="currentColor" stroke-width="2"/><circle cx="12" cy="12" r="3" fill="currentColor"/></svg>`,
  private: `<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="6" y="10.5" width="12" height="9" rx="2" fill="currentColor"/><path d="M8.5 10.5V8a3.5 3.5 0 0 1 7 0v2.5" fill="none" stroke="currentColor" stroke-width="2"/></svg>`,
};
function rankAt(rs) {
  const i = Math.max(0, Math.min(19, Math.floor(rs / DIV)));
  const tier = TIERS[Math.floor(i / 4)], div = 4 - (i % 4);
  return { i, tier, div, name: `${tier} ${div}`, floor: i * DIV, icon: `img/ranks/League_${tier}_${div}.png` };
}
const RUBY = { name: "Ruby", icon: "img/ranks/League_Ruby.png", ruby: true };
const nextRank = (r) => (r.i === 19 ? RUBY : rankAt((r.i + 1) * DIV));
// Rank name for an RS, with Ruby from the live Top 500 cutoff when known.
const rankNameAt = (v, top) => (top?.cutoff != null && v >= top.cutoff ? "Ruby" : rankAt(v).name);
const fmt = (n) => Number(n).toLocaleString();
const signed = (v) => (v > 0 ? "+" : v < 0 ? "−" : "±") + fmt(Math.abs(v));
// RS after a ranked game, where known.
const rsAfter = (e) => e?.rs_after ?? (e?.rs_before != null && e?.total != null ? e.rs_before + e.total : null);
async function loadRanked() {
  try { state.ranked = (await invoke("ranked_history")) || []; } catch { state.ranked = []; }
  return state.ranked;
}
function currentRs() {
  const h = state.ranked || [];
  for (let i = h.length - 1; i >= 0; i--) { const v = rsAfter(h[i]) ?? h[i].rs_before; if (v != null) return v; }
  return null;
}
// Top 500: in Diamond 1, compare your RS with the public leaderboard (only the
// leaderboard is downloaded; nothing about you is sent). Cached for 30 minutes.
// Compact capture/encode cost line for the status panel.
function perfLine(s) {
  const p = s.perf;
  const eng = p.engine === "hardware" ? "Hardware" : "Standard";
  const fb = s.engine_fallback ? " (fallback)" : "";
  const ms = (us) => (us / 1000).toFixed(us < 10000 ? 1 : 0);
  let t = `${eng}${fb} · ${ms(p.cb_avg_us)} ms/frame`;
  if (p.engine !== "hardware") t += ` · wait ${ms(p.wait_avg_us)} ms`;
  t += ` · queue ${p.queue_avg.toFixed(1)}`;
  if (p.dropped || p.duplicated) t += ` · ${p.dropped} dropped`;
  return t;
}
function perfTitle(p) {
  return `${p.frames} frames this chunk\ncapture callback ${p.cb_avg_us} us avg, ${p.cb_max_us} us max\nGPU copy wait ${p.wait_avg_us} us avg, ${p.wait_max_us} us max\nencoder queue ${p.queue_avg.toFixed(1)} avg, ${p.queue_max} max\n${p.dropped} dropped, ${p.duplicated} duplicated`;
}

async function top500(rs) {
  if (rs == null || rs < 19 * DIV) return null;
  try { if ((await getSettingsCached()).top500 === false) return null; } catch {}
  const key = "fr.top500cache";
  try { const c = JSON.parse(sessionStorage.getItem(key) || "null"); if (c && Date.now() - c.at < 30 * 60e3) return place(c.scores, c.season); } catch {}
  function place(scores, season) {
    const position = scores.filter((v) => v > rs).length + 1;
    return { season, position, cutoff: scores[499] ?? null, ruby: position <= 500 };
  }
  try {
    // Latest season the leaderboard has.
    let season = Number(localStorage.getItem("fr.lbseason")) || 12, data = null;
    for (let n = season; n < season + 6; n++) {
      const r = await fetch(`https://api.the-finals-leaderboard.com/v1/leaderboard/s${n}/crossplay`);
      if (!r.ok) break;
      data = await r.json(); season = n;
    }
    if (!data) return null;
    localStorage.setItem("fr.lbseason", String(season));
    const scores = data.data.map((x) => x.rankScore).sort((a, b) => b - a);
    sessionStorage.setItem(key, JSON.stringify({ at: Date.now(), scores, season }));
    return place(scores, season);
  } catch { return null; }
}
async function getSettingsCached() { if (!state.settingsCache) state.settingsCache = await invoke("get_settings"); return state.settingsCache; }

// The rank readout, like the in-game one: current rank, progress to the next,
// and (for a game) the change it made. `before` highlights the delta; if the
// game crossed a division, the bar shows the new pair.
function rankWidget(rs, { before = null, top = null, size = "", placement = null } = {}) {
  if (rs == null) return "";
  // Bar segments are skewed parallelograms, so the edges between them are
  // slanted: filled parts meet with no gap, the empty track starts after a
  // small slanted gap. The bar clips the outer ends straight.
  const seg = (cls, from, to, gapBefore = 0) => {
    const l = from <= 0 ? "-12px" : `calc(${from}% + ${gapBefore}px)`;
    const w = to >= 100 ? `calc(${100 - Math.max(0, from)}% + 24px)` : from <= 0 ? `calc(${to}% + 12px)` : `calc(${to - from}% - ${gapBefore}px)`;
    return `<i class="${cls}" style="left:${l};width:${w}"></i>`;
  };
  const GAP = 4;
  const ruby = !!top?.ruby;
  const r = rankAt(rs);
  const nx = ruby ? null : nextRank(r);
  const span = ruby ? 1 : r.i === 19 ? Math.max(DIV, (top?.cutoff ?? 20 * DIV) - r.floor) : DIV;
  const pos = (v) => (ruby ? 100 : Math.max(0, Math.min(100, ((v - r.floor) / span) * 100)));
  let bar = "", tag = "";
  const p = pos(rs);
  if (before == null || before === rs || ruby) {
    bar = seg("f gold", 0, p) + (p < 100 ? seg("e", p, 100, GAP) : "");
  } else {
    const b = rankAt(before);
    if (b.i < r.i) {
      // Promoted: the new division's bar, all of it gained.
      bar = seg("f gold", 0, p) + seg("e", p, 100, GAP);
      tag = ` <span class="up">▲</span>`;
    } else if (b.i > r.i) {
      // Demoted: what's left, then the lost part to the end of the bar.
      bar = seg("f white", 0, p) + seg("f loss", p, 100);
      tag = ` <span class="down">▼</span>`;
    } else if (rs > before) {
      const q = pos(before);
      bar = seg("f white", 0, q) + seg("f gold", q, p) + seg("e", p, 100, GAP);
    } else {
      const q = pos(before);
      bar = seg("f white", 0, p) + seg("f loss", p, q) + seg("e", q, 100, GAP);
    }
  }
  const within = rs - r.floor;
  let label, value;
  if (before != null) {
    const d = rs - before;
    label = placement ? placeLabel(placement) : d >= 0 ? "Won" : "Lost";
    value = `<b class="${d >= 0 ? "gain" : "lossv"}">${signed(d)}</b>`;
  } else if (ruby) {
    label = "Rank score"; value = `<b class="gain">#${fmt(top.position)}</b>`;
  } else if (r.i === 19) {
    label = "Rank score";
    value = top?.cutoff != null ? `<b class="gain">${fmt(within)}</b> / ${fmt(span - 1)}` : `<b class="gain">${fmt(rs)}</b>`;
  } else {
    label = "Rank score"; value = `<b class="gain">${fmt(within)}</b> / ${fmt(DIV - 1)}`;
  }
  const rankName = ruby ? "Ruby" : r.name;
  const extra = !ruby && r.i === 19 && top ? ` • #${fmt(top.position)}` : "";
  const strip = `${esc(rankName)}${tag} • ${fmt(rs)} RS${extra}`;
  return `<div class="rankw ${size}">
    <img class="rb" src="${ruby ? RUBY.icon : r.icon}" alt="${esc(rankName)}" title="${esc(rankName)}">
    <div class="rp"><div class="rl">${label}</div><div class="rv">${value}</div>
      <div class="rbar">${bar}</div><div class="rstrip">${strip}</div></div>
    ${nx ? `<img class="rb" src="${nx.icon}" alt="${esc(nx.name)}" title="${esc(nx.name)}">` : `<span class="rb"></span>`}</div>`;
}

// Ranked: final placement replaces won/lost.
const ordinal = (n) => n + ({ 1: "st", 2: "nd", 3: "rd" }[n % 100 > 10 && n % 100 < 14 ? 0 : n % 10] || "th");
// Ranked places 5-6 and 7-8 are shared (out in knockout round 1).
const placeShort = (p) => (p === 5 || p === 6 ? "5th–6th" : p === 7 || p === 8 ? "7th–8th" : ordinal(p));
function placeLabel(p) { return `${placeShort(p)} place`; }
// RS change, gold for gains and grey for losses like the game. The breakdown
// (base + performance bonus) is on hover; while the bonus is unknown it's just
// the base change.
function rsHtml(r, big = false) {
  if (!r || r.total == null) return "";
  const sign = (v) => (v > 0 ? "+" : v < 0 ? "−" : "±") + Math.abs(v).toLocaleString();
  const parts = [];
  if (r.base != null) parts.push(`Base ${sign(r.base)}`);
  if (r.perf_bonus != null) parts.push(`Performance ${sign(r.perf_bonus)}`);
  const start = r.rs_start ?? r.rs_before ?? r.rs_before_chained;
  if (start != null && r.rs_after != null) parts.push(`${start.toLocaleString()} → ${r.rs_after.toLocaleString()} RS`);
  const tip = parts.join(" · ");
  const cls = r.total >= 0 ? "up" : "down";
  return big
    ? `<div class="total rs ${cls}" title="${tip}"><b>${sign(r.total)}</b><small>RS</small></div>`
    : `<span class="rs ${cls}" title="${tip}">${sign(r.total)} RS</span>`;
}
// Tournament seed (rank by team RS), once read: a chip for your own, and the
// teams' table. Nothing when the game has none (other modes, older reports).
function seedChip(seed, teams) {
  if (!seed) return "";
  return `<span class="badge seed" title="Your team's seed${teams ? ` of ${teams}` : ""}: rank by team RS going in">Seed ${seed}</span>`;
}
function seedLabel(t) {
  if (t.seed == null) return "—";
  return t.inferred ? `<span title="Inferred from RS order">${t.seed}*</span>` : `${t.seed}`;
}
function seedPanel(s) {
  const ts = (s.ranked?.team_seeds || []).filter((t) => t.seed != null || t.rs != null);
  if (ts.length < 2) return "";
  const mine = (t) => s.ranked.seed != null && t.seed === s.ranked.seed;
  const rows = ts.map((t) => `<tr class="${mine(t) ? "you" : ""}"><td class="seed-n">${seedLabel(t)}</td><td style="text-align:left">${esc(t.name)}${mine(t) ? ' <span class="note">your team</span>' : ""}</td><td>${t.rs != null ? t.rs.toLocaleString() + " RS" : "—"}</td></tr>`).join("");
  const guess = ts.some((t) => t.inferred);
  return `<div class="panel"><div class="row"><h2 style="margin:0">Tournament seeding</h2>${seedChip(s.ranked.seed, s.ranked.teams)}</div>
    <table class="stats compact seeds"><thead><tr><th>Seed</th><th style="text-align:left">Team</th><th>Team RS</th></tr></thead><tbody>${rows}</tbody></table>
    ${guess ? `<div class="note" style="margin-top:6px">* Worked out from the RS order; the game only shows a seed once a team is done.</div>` : ""}</div>`;
}
// Pre-game "RS REWARDS" table: base change by finish, before the performance
// bonus. A ranked game shows it from the start, with dashes until it's read.
// A report passes its own table and finish, which marks that row; a game whose
// table was never read shows nothing there.
function rsTable(g, place = null) {
  const t = g.rs_table || [];
  if (!t.length && !/rank/i.test(g.mode || "")) return "";
  const cells = [["1st", 0], ["2nd", 1], ["3rd", 2], ["4th", 3], ["5th–6th", 4], ["7th–8th", 6]].map(([n, i]) => {
    const v = t[i];
    const mine = place != null && place > i && place <= i + (i < 4 ? 1 : 2);
    return `<div class="${mine ? "you" : ""}"${mine ? ' title="Your finish"' : ""}><span>${n}</span><b class="${v == null ? "" : v >= 0 ? "up" : "down"}">${v == null ? "—" : signed(v)}</b></div>`;
  }).join("");
  return `<div class="rs-table"><div class="note">RS by finish, before performance bonus${t.length ? "" : " · not read yet"}</div><div class="rs-cells">${cells}</div></div>`;
}
function resultBadge(s, live) {
  if (live) return `<span class="badge live">In progress</span>`;
  const p = s.ranked?.placement;
  if (p) return `<span class="badge place ${p === 1 ? "first" : ""}">${placeShort(p)}</span>`;
  const last = s.matches?.length ? s.matches[s.matches.length - 1] : null;
  switch (s.result) {
    case "victory": return `<span class="badge win">Won</span>`;
    case "out": return s.tournament ? `<span class="badge out">Out${last ? " · " + esc(last.label) : ""}</span>` : `<span class="badge out">Lost</span>`;
    case "advance": return `<span class="badge">Advanced</span>`;
    case "generic": return `<span class="badge">Finished</span>`;
    default: return `<span class="badge">—</span>`;
  }
}
// A game's mode as the game names it. Private matches (scrims) lead with
// that, then the ruleset they were played on.
function modeName(s, full) {
  return esc((full && s.mode === "Ranked" ? "Ranked Cashout" : s.mode) || (s.tournament ? "Tournament" : "Match")) + (s.tournament && s.mode && !/tour|rank|cashout/i.test(s.mode) ? " · tournament" : "");
}
// In the games list: a private match's ruleset sits under it, small.
function modeOnly(s) {
  if (!s.private) return modeName(s);
  return `Private Match${s.mode && s.mode !== "Private Match" ? `<small class="rule">${modeName(s)}</small>` : ""}`;
}
function modeLabel(s) {
  const m = s.private ? `Private Match${s.mode && s.mode !== "Private Match" ? ` · ${modeName(s, true)}` : ""}` : modeName(s, true);
  return m + (s.map ? ` <span class="map">· ${esc(s.map)}</span>` : "");
}

// ------------------------------------------------------------- motion
// The shared animation helpers. Everything here moves with transform and
// opacity only (nothing reflows), never holds up input, and does nothing when
// the system asks for reduced motion. Durations and easings come from the CSS
// tokens (--dur-*, --ease-*), so the stylesheet and these stay in step.
const Motion = (() => {
  const mq = window.matchMedia("(prefers-reduced-motion: reduce)");
  const css = (name, fb) => getComputedStyle(document.documentElement).getPropertyValue(name).trim() || fb;
  const ms = (name, fb) => { const v = css(name, fb); return v.endsWith("ms") ? parseFloat(v) : parseFloat(v) * 1000; };
  const off = () => mq.matches;
  const dur = (k = "") => ms(`--dur${k ? "-" + k : ""}`, "200ms");
  const ease = (k = "out") => css(`--ease-${k}`, "cubic-bezier(.2,.7,.2,1)");
  const anim = (el, frames, opts = {}) => (off() || !el?.animate ? null : el.animate(frames, { duration: dur(), easing: ease(), ...opts }));
  const keyOf = (el) => el.dataset.fk;
  // A copy goes once its animation is done (it can start late when the
  // new view is heavy to draw), or after a while regardless.
  const dropWhen = (g, a) => { const t = setTimeout(() => g.remove(), dur() + 800); a?.finished.then(() => { clearTimeout(t); g.remove(); }, () => {}); if (!a) { clearTimeout(t); g.remove(); } };

  // A copy of what a container shows now, laid over the same spot once the
  // real one has changed. It sits next to the real element, so the same CSS
  // applies; it takes no input.
  function ghostOf(cap, el) {
    const g = cap.clone;
    g.removeAttribute("id"); for (const x of g.querySelectorAll("[id]")) x.removeAttribute("id");
    Object.assign(g.style, { position: "absolute", left: el.offsetLeft + "px", top: el.offsetTop + "px", width: cap.w + "px", height: cap.h + "px", margin: "0", pointerEvents: "none", zIndex: "3", minHeight: "0", maxHeight: "none" });
    el.after(g);
    g.scrollTop = cap.scroll;
    return g;
  }

  // What a container looks like before a change: a copy of it and where
  // each keyed ([data-fk]) element sits.
  function capture(sel, root = document) {
    const el = typeof sel === "string" ? root.querySelector(sel) : sel;
    if (!el || off()) return null;
    const rects = new Map();
    for (const x of el.querySelectorAll("[data-fk]")) rects.set(keyOf(x), x.getBoundingClientRect());
    const clone = el.cloneNode(true);
    // A copied <video> or <canvas> is blank: put in a still of what it shows.
    const src = [...el.querySelectorAll("video, canvas")], dst = [...clone.querySelectorAll("video, canvas")];
    src.forEach((v, i) => {
      const w = v.videoWidth || v.width, h = v.videoHeight || v.height, d = dst[i];
      if (!d || !w || !h || (v.tagName === "VIDEO" && v.readyState < 2)) return;
      const c = document.createElement("canvas"); c.width = w; c.height = h;
      try { c.getContext("2d").drawImage(v, 0, 0); } catch { return; }
      c.className = d.className; c.style.cssText = d.style.cssText + ";width:100%;height:100%;display:block;object-fit:contain;background:#000";
      d.replaceWith(c);
    });
    return { sel, el, rects, clone, w: el.offsetWidth, h: el.offsetHeight, scroll: el.scrollTop };
  }
  const find = (cap) => (typeof cap.sel === "string" ? document.querySelector(cap.sel) : cap.el);

  // FLIP: keyed elements still there glide from where they were; new ones
  // ease in; gone ones leave from a copy of the old view.
  function flip(cap, { enter = "up", exit = "fade" } = {}) {
    if (!cap) return;
    const el = find(cap); if (!el) return;
    const now = new Map();
    for (const x of el.querySelectorAll("[data-fk]")) now.set(keyOf(x), x);
    for (const [k, x] of now) {
      const was = cap.rects.get(k);
      if (was) {
        const r = x.getBoundingClientRect(), dx = was.left - r.left, dy = was.top - r.top;
        if (Math.abs(dx) > 0.5 || Math.abs(dy) > 0.5) anim(x, [{ transform: `translate(${dx}px, ${dy}px)` }, { transform: "none" }]);
      } else if (cap.rects.size) {
        anim(x, enter === "side" ? [{ opacity: 0, transform: "translateX(18px)" }, { opacity: 1, transform: "none" }] : [{ opacity: 0, transform: "translateY(4px)" }, { opacity: 1, transform: "none" }], { easing: ease(), duration: dur() });
      }
    }
    const gone = [...cap.rects.keys()].filter((k) => !now.has(k));
    if (!gone.length) return;
    const g = ghostOf(cap, el);
    g.style.visibility = "hidden"; g.style.background = "none"; g.style.border = "0"; g.style.boxShadow = "none";
    let last = null;
    for (const x of g.querySelectorAll("[data-fk]")) {
      if (now.has(keyOf(x))) continue;
      x.style.visibility = "visible";
      last = anim(x, exit === "side" ? [{ opacity: 1, transform: "none" }, { opacity: 0, transform: "translateX(-24px)" }] : [{ opacity: 1, transform: "none" }, { opacity: 0, transform: "scaleY(.6)" }], { duration: dur("fast"), fill: "forwards" }) || last;
    }
    dropWhen(g, last);
  }

  // Crossfade: the old view fades out on top of the new one, which is
  // there in full from the start (fading both would dip to the background
  // halfway). shift: the old view's offset (a page scrolled down).
  // opaque: the copy has the page's background (a whole page; parts keep
  // their own).
  function crossfade(cap, { opaque = false } = {}) {
    if (!cap) return;
    const el = find(cap); if (!el) return;
    const g = ghostOf(cap, el);
    // The copy covers what it sits on (old and new never show through each
    // other): the background of the nearest box that has one.
    if (opaque) { g.style.background = "var(--bg)"; g.style.zIndex = "60"; }
    else {
      let bg = "", x = el;
      while (x && x !== document.documentElement) { const c = getComputedStyle(x).backgroundColor; if (c && c !== "transparent" && !/rgba\([^)]*,\s*0\)$/.test(c)) { bg = c; break; } x = x.parentElement; }
      g.style.background = bg || "var(--bg)";
    }
    dropWhen(g, anim(g, [{ opacity: 1 }, { opacity: 0 }], { duration: dur(), easing: ease("inout"), fill: "forwards" }));
  }

  // Layout change (theatre): each element glides from its old box to its
  // new one. Scaled ones (the video) also grow or shrink into place.
  function layout(sels, change, scaled = []) {
    if (off()) { change(); return; }
    const els = sels.map((s) => document.querySelector(s)).filter(Boolean);
    const before = els.map((x) => x.getBoundingClientRect());
    // Panels that change size leave a copy where they were, fading out
    // (their old spot would otherwise clear in one frame).
    const copies = els.map((x) => (scaled.some((s) => x.matches(s)) ? null : x.cloneNode(true)));
    change();
    els.forEach((x, i) => {
      const a = before[i], b = x.getBoundingClientRect();
      if (!b.width || !b.height) return;
      const dx = a.left - b.left, dy = a.top - b.top;
      const sc = scaled.some((s) => x.matches(s));
      const resized = Math.abs(a.width - b.width) > 2 || Math.abs(a.height - b.height) > 2;
      const t0 = sc ? `translate(${dx}px, ${dy}px) scale(${a.width / b.width}, ${a.height / b.height})` : `translate(${dx}px, ${dy}px)`;
      if (Math.abs(dx) < 1 && Math.abs(dy) < 1 && !sc && !resized) return;
      if (!sc && resized && copies[i]) {
        const g = copies[i], op = x.offsetParent?.getBoundingClientRect() || { left: 0, top: 0 };
        g.removeAttribute("id"); for (const y of g.querySelectorAll("[id]")) y.removeAttribute("id");
        Object.assign(g.style, { position: "absolute", left: a.left - op.left + (x.offsetParent?.scrollLeft || 0) + "px", top: a.top - op.top + (x.offsetParent?.scrollTop || 0) + "px", width: a.width + "px", height: a.height + "px", margin: "0", pointerEvents: "none", zIndex: "3", gridColumn: "auto" });
        x.after(g);
        dropWhen(g, anim(g, [{ opacity: 1 }, { opacity: 0 }], { duration: dur(), fill: "forwards" }));
        anim(x, [{ transform: t0, opacity: 0 }, { transform: "none", opacity: 1 }], { duration: dur("slow") });
        return;
      }
      // Grows from its top-left corner (set on the element itself for the run).
      x.style.transformOrigin = "0 0";
      const g = anim(x, [{ transform: t0 }, { transform: "none" }], { duration: dur("slow") });
      if (g) g.finished.then(() => (x.style.transformOrigin = ""), () => (x.style.transformOrigin = "")); else x.style.transformOrigin = "";
    });
  }

  // A page or panel arriving.
  const enter = (el, y = 6) => anim(el, [{ opacity: 0, transform: `translateY(${y}px)` }, { opacity: 1, transform: "none" }], { duration: dur("slow") });

  // Numbers: tick from the old value to the new one.
  const readTicks = (root = document) => new Map([...root.querySelectorAll("[data-tick]")].map((x) => [x.dataset.tick, x.textContent]));
  function tick(prev, root = document) {
    if (!prev || off()) return;
    for (const x of root.querySelectorAll("[data-tick]")) {
      const was = prev.get(x.dataset.tick), to = x.textContent;
      if (was == null || was === to) continue;
      const a = parseFloat(was.replace(/[^\d.-]/g, "")), b = parseFloat(to.replace(/[^\d.-]/g, ""));
      if (!isFinite(a) || !isFinite(b)) continue;
      const dp = (to.split(".")[1] || "").replace(/\D/g, "").length, d = dur("slow"), t0 = performance.now();
      const step = (t) => {
        const k = Math.min(1, (t - t0) / d), e = 1 - Math.pow(1 - k, 3);
        x.textContent = k >= 1 ? to : (a + (b - a) * e).toFixed(dp);
        if (k < 1 && x.isConnected) requestAnimationFrame(step);
      };
      requestAnimationFrame(step);
      anim(x, [{ transform: "translateY(-2px)" }, { transform: "none" }], { duration: d });
    }
  }
  return { off, dur, ease, anim, capture, flip, crossfade, layout, enter, readTicks, tick };
})();

// The game page's export button text, following an export in progress.
function exportLabel(id) {
  const x = state.exporting;
  if (!x) return "Export video";
  return x.id === id ? `Exporting ${Math.round(x.p * 100)}%` : "Export video";
}
function toast(html, ms = 6000) {
  const t = $("#toast");
  t.innerHTML = html; t.hidden = false; t.classList.remove("out");
  clearTimeout(toast._t);
  toast._t = setTimeout(() => { t.classList.add("out"); setTimeout(() => { if (t.classList.contains("out")) t.hidden = true; }, Motion.dur("fast")); }, ms);
}
// A page arriving: the old one stays up until the new one is ready, then
// the new one eases in (never a blank frame between).
function setPage(html) {
  const app = $("#app"), main = document.querySelector("main");
  const cap = app.firstElementChild ? Motion.capture(app) : null, was = main.scrollTop;
  teardownReport();
  app.innerHTML = html;
  main.scrollTop = 0;
  if (cap) Motion.crossfade(cap, { opaque: true }); else Motion.enter(app.firstElementChild);
}

// ------------------------------------------------------------- status
function renderPill() {
  const p = $("#status-pill"); const s = state.status;
  let cls = "pill-idle", label = "Waiting for THE FINALS";
  if (s) {
    if (!s.game_running) { cls = "pill-idle"; label = "Waiting for THE FINALS"; }
    else if (s.recording) { cls = "pill-rec"; label = s.phase === "in_match" ? "Recording · in match" : s.live ? "Recording · between rounds" : "Recording"; }
    else { cls = "pill-ready"; label = s.phase === "menu" ? "Game detected · in menus" : "Game detected"; }
  }
  p.className = "pill " + cls;
  $(".label", p).textContent = label;
}

// ------------------------------------------------------------- routing
function route() {
  const h = location.hash || "#/";
  $$(".nav a").forEach((a) => a.classList.toggle("active", (h.startsWith("#/settings") && a.dataset.route === "settings") || (h.startsWith("#/clips") && a.dataset.route === "clips") || ((h === "#/" || h.startsWith("#/game")) && a.dataset.route === "dashboard")));
  if (h.startsWith("#/settings")) return renderSettings();
  if (h.startsWith("#/clips") && onLinux()) return renderClips(new URLSearchParams(h.split("?")[1] || "").get("open"));
  if (h.startsWith("#/ranked")) return renderRanked();
  const m = h.match(/^#\/game\/([^/?]+)/);
  if (m) return renderReport(decodeURIComponent(m[1]), Number(new URLSearchParams(h.split("?")[1] || "").get("t")) || null);
  return renderDashboard();
}
window.addEventListener("hashchange", () => { footage?.v.pause(); clipFbFlush?.(); route(); });

// ------------------------------------------------------------- dashboard
async function renderDashboard() {
  setPage(`<div class="page stack">
    <div id="dash-banner"></div>
    <div class="grid-2">
      <div class="panel" id="dash-status"></div>
      <div class="panel" id="dash-storage"></div>
    </div>
    <div id="dash-ranked"></div>
    <div id="dash-live"></div>
    <div>
      <div class="row" style="margin-bottom:10px"><h2 style="margin:0">Games</h2><span class="spacer"></span></div>
      <div id="dash-games"><div class="empty">${state.sessions ? "" : "Loading…"}</div></div>
    </div>
  </div>`);
  updateDashboardLive();
  drawDashRanked();
  await loadGames();
}

// Ranked progress on the home page: collapsible; click through to the dashboard.
async function drawDashRanked() {
  if (state.dashRankedHtml && $("#dash-ranked") && !$("#dash-ranked").innerHTML) { $("#dash-ranked").innerHTML = state.dashRankedHtml; const b = $("#rank-collapse"); if (b) b.onclick = () => { viewPrefs.set("rankCollapsed", !viewPrefs.get("rankCollapsed")); drawDashRanked(); }; }
  await loadRanked();
  const el = $("#dash-ranked"); if (!el) return;
  const rs = currentRs();
  if (rs == null) { el.innerHTML = ""; return; }
  const collapsed = viewPrefs.get("rankCollapsed");
  const r = rankAt(rs);
  const paint = (top) => {
    el.innerHTML = `<div class="panel rank-panel ${collapsed ? "collapsed" : ""}">
      <div class="row rank-head"><h2 style="margin:0">Ranked</h2>${collapsed ? `<a class="rank-mini" href="#/ranked"><img src="${top?.ruby ? RUBY.icon : r.icon}" alt=""> ${top?.ruby ? `Ruby #${fmt(top.position)}` : esc(r.name)} <span class="note">${fmt(rs)} RS</span></a>` : ""}<span class="spacer"></span>
        <button class="icon-btn" id="rank-collapse" title="${collapsed ? "Expand" : "Collapse"}">${collapsed ? "▾" : "▴"}</button></div>
      ${collapsed ? "" : `<a class="rank-link" href="#/ranked" title="Open the ranked dashboard">${rankWidget(rs, { top })}</a>`}</div>`;
    $("#rank-collapse").onclick = () => { viewPrefs.set("rankCollapsed", !collapsed); const cap = Motion.capture("#dash-ranked"); drawDashRanked().then(() => Motion.crossfade(cap)); };
    state.dashRankedHtml = el.innerHTML;
  };
  paint(null);
  if (rs >= 19 * DIV) { const top = await top500(rs); if (top && $("#dash-ranked")) paint(top); }
}

function updateDashboardLive() {
  if (!$("#dash-status")) return;
  const s = state.status;
  const banner = [];
  if (s?.player_name_missing) banner.push(`<div class="banner"><div><b>Set your in-game name.</b></div><span class="spacer"></span><a class="btn primary" href="#/settings">Open settings</a></div>`);
  if (s && !s.ocr_ok) banner.push(`<div class="banner err"><div><b>Text recognition unavailable.</b> <span class="sub">${onLinux() ? "The text recognition models couldn't be loaded. See the log in the config folder." : "Install the English language pack in Windows."}</span></div></div>`);
  if (s?.profile_warning) banner.push(`<div class="banner err"><div>${esc(s.profile_warning)}</div></div>`);
  $("#dash-banner").innerHTML = banner.join("");

  // Laid out like the Storage card beside it: heading, the state in big type,
  // a three-step track where the meter is, and one plain-language line.
  const stalled = !!(s?.capturing && s.last_frame_age_ms >= 10000);
  const capOk = !!(s?.capturing && !stalled);
  let icon = "", title, note, warn = false;
  if (!s) { title = "Starting up"; note = "Connecting to the recorder…"; }
  else if (!s.game_running) { title = "Waiting for THE FINALS"; note = "Launch the game and recording starts by itself."; }
  else if (stalled) { icon = "warn"; title = "No picture"; note = "No frames from the game. Is it minimised?"; warn = true; }
  else if (!s.capturing) { title = "Game found"; note = "Starting capture…"; }
  else if (s.recording) {
    icon = "rec"; title = s.live ? "Recording your game" : "Recording";
    const lv = s.live;
    note = lv ? [lv.mode || (lv.tournament ? "Tournament" : "Match"), `started ${new Date(lv.started_ms).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}`, lv.matches?.length > 1 ? `round ${lv.matches.length}` : ""].filter(Boolean).join(" · ") : "Saving footage in the background.";
  } else { icon = "ready"; title = "Ready"; note = "Recording starts when a match begins."; }
  if (s?.engine_fallback) { note = "Hardware engine unavailable, using Standard."; warn = true; }
  if (s?.overhead_test) { icon = "warn"; title = "Measuring overhead"; note = s.overhead_test; }
  // A game of a mode left out in settings: found, but not recorded.
  const skipped = s?.skipped_mode && !s?.overhead_test ? s.skipped_mode : null;
  if (skipped) { icon = ""; title = "Not recording"; note = `${skipped} isn't recorded`; }
  const step = (label, on, bad) => `<div class="st-step ${on ? "on" : ""} ${bad ? "bad" : ""}"><i></i><span>${label}</span></div>`;
  const lastFrame = capOk ? "receiving frames" : stalled ? "no frames (game minimised?)" : "not capturing";
  const nerr = s?.errors?.length || 0;
  $("#dash-status").innerHTML = `
    <div class="st-head"><h2>Status</h2>
      <button class="st-more ${state.statusMore ? "open" : ""}" title="Details" aria-label="Details" aria-expanded="${!!state.statusMore}">
        <svg viewBox="0 0 16 16" width="16" height="16"><circle cx="8" cy="8" r="6.5" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M8 7.2v4" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/><circle cx="8" cy="4.9" r="1" fill="currentColor"/></svg>
        ${nerr ? `<b class="st-badge">${nerr}</b>` : ""}
      </button></div>
    <div class="st-main"><span class="st-dot ${icon}"></span><span class="st-title">${title}</span></div>
    <div class="st-track">${step("Game", !!s?.game_running)}${step("Capture", capOk, stalled)}${step(skipped ? "Not recorded" : "Recording", !!s?.recording)}</div>
    <div class="note st-note ${warn ? "warn" : ""}">${esc(note)}${skipped ? ` · <a href="#/settings" class="st-link">Change</a>` : ""}</div>
    <div class="st-pop ${state.statusMore ? "open" : ""}">
      <div class="kv">
        <span>Capture</span><b>${esc(lastFrame)}</b>
        <span>Text recognition</span><b>${s ? (s.ocr_ok ? `${s.ocr_ms.toFixed(0)} ms per region` : "unavailable") : "—"}</b>
        ${s?.perf ? `<span>Encoder</span><b title="${esc(perfTitle(s.perf))}">${esc(perfLine(s))}</b>` : ""}
        ${s?.diagnostics ? `<span>Diagnostics</span><b>saving tuning captures</b>` : ""}
      </div>
      ${nerr ? `<div class="st-warns">${s.errors.map(esc).join("<br>")}</div>` : ""}
    </div>`;
  $("#dash-status .st-more").onclick = (e) => { e.stopPropagation(); state.statusMore = !state.statusMore; updateDashboardLive(); };
  $("#dash-status .st-pop").onclick = (e) => e.stopPropagation();
  if (!state.statusPopWired) {
    state.statusPopWired = true;
    document.addEventListener("click", () => { if (state.statusMore) { state.statusMore = false; updateDashboardLive(); } });
    document.addEventListener("keydown", (e) => { if (e.key === "Escape" && state.statusMore) { state.statusMore = false; updateDashboardLive(); } });
  }

  const used = s?.footage_gb ?? 0, cap = s?.cap_gb ?? state.settings?.storage_cap_gb ?? 40;
  const q = state.settings?.quality ?? "low";
  const perHour = { low: 1.2, medium: 2.3, high: 4.5, max: 18.1 }[q] ?? 1.2;
  $("#dash-storage").innerHTML = `<h2>Storage</h2>
    <div class="row"><span class="num" style="font-size:20px;font-weight:650">${gb(used * 1e9)}</span><span class="sub">of ${cap} GB</span></div>
    <div class="meter"><div style="width:${Math.min(100, (used / cap) * 100).toFixed(1)}%"></div></div>
    <div class="note" style="margin-top:10px">≈ ${Math.max(0, Math.floor(cap / perHour))} h of footage at ${esc(q)} quality</div>`;

  const live = s?.skipped_mode ? null : s?.live;
  $("#dash-live").innerHTML = live ? `<div class="panel">
      <div class="row"><h2 style="margin:0">Current game</h2><span class="badge live">Live</span><span class="sub">${modeLabel(live)} · started ${when(live.started_ms).time}</span>${seedChip(live.seed)}<span class="spacer"></span>
        <button class="btn small" id="btn-bookmark" title="Add a bookmark at the current moment">Bookmark now</button>
        <button class="btn small" id="btn-finish" title="Close this game and build the report now">End game now</button></div>
      <div class="live-rounds">${live.matches.map((m, i) => `<div class="live-round ${!m.ended ? "current" : ""}">
          <div class="t">${esc(m.label)}${!m.ended ? " · playing" : ""}</div>
          <div class="statline"><span class="e"><b>${m.stats.elims}</b>E</span><span class="d"><b>${m.stats.deaths}</b>D</span><span><b>${m.stats.assists}</b>A</span><span><b>${m.stats.revives}</b>R</span></div>
          <div class="note" style="margin-top:4px">${m.stats.team_cash != null ? "Team " + money(m.stats.team_cash) : ""}</div>
        </div>`).join("") || `<div class="note">Waiting for the first round to start…</div>`}</div>
      ${rsTable(live)}
      ${(live.team_seeds || []).filter((t) => t.seed != null).length > 1 ? `<div class="note" style="margin-top:8px">Seeds · ${live.team_seeds.filter((t) => t.seed != null).map((t) => `${t.inferred ? `<span title="Inferred from RS order">${t.seed}*</span>` : t.seed} ${esc(t.name.replace(/^The /, ""))}`).join(" · ")}</div>` : ""}
      ${live.recent.length ? `<div class="feed">${live.recent.map(([t, k, d]) => `<div><span class="num">${when(t).time}</span> · ${k === "elim" ? `<span style="color:var(--elim)">Elim</span>` : k === "death" ? `<span style="color:var(--death)">Death</span>` : k === "clip" ? "Clip" : "Bookmark"}${d && k !== "clip" ? " · " + esc(d) : ""}</div>`).join("")}</div>` : ""}
    </div>` : "";
  const fin = $("#btn-finish"); if (fin) fin.onclick = () => { invoke("finish_session"); toast("Ending the game and building the report…"); };
  const bm = $("#btn-bookmark"); if (bm) bm.onclick = () => { invoke("add_live_bookmark"); toast("Bookmark added"); };
}

// Map identity for the games list: the name as the loading screen shows it,
// the loading screen's block colour, and a still of its promo picture (grabbed
// from footage after each game; colours below are for maps not seen yet).
const MAP_TITLE = { "Nozomi Citadel": "Nozomi/Citadel", "Kyoto 1568": "Kyoto" };
const MAP_COLOUR = { "Fangwai City": [186, 23, 68], "Kyoto 1568": [186, 23, 68], "Galaxy Estates": [214, 127, 35], "Nozomi Citadel": [165, 99, 196] };
function mapLook(map, seed = "") {
  if (!map) return null;
  const art = state.mapArt?.[map];
  const rgb = art?.colour || MAP_COLOUR[map] || null;
  let img = null;
  if (art?.images?.length) {
    // Different games of a map show different stills (time of day, weather).
    let h = 0; for (const ch of seed) h = (h * 31 + ch.charCodeAt(0)) >>> 0;
    img = fileSrc(art.images[h % art.images.length]);
  }
  return { title: MAP_TITLE[map] || map, rgb, img };
}

// CSS variables for a map's colour and still (see .styled / .has-art).
function mapVars(look) {
  if (!look) return "";
  return `${look.rgb ? `--mc:rgb(${look.rgb.join(",")});` : ""}${look.img ? `--art:url('${look.img.replace(/'/g, "%27")}');` : ""}`;
}

// The player takes the footage's own shape (ultrawide, 16:10, 4:3...).
function setVideoAspect(v) {
  if (!v?.videoWidth || !v.videoHeight) return;
  const a = Math.min(4, Math.max(1.2, v.videoWidth / v.videoHeight));
  const root = document.documentElement;
  if (Math.abs((parseFloat(root.style.getPropertyValue("--va")) || 16 / 9) - a) < 0.01) return;
  const go = () => root.style.setProperty("--va", a.toFixed(4));
  if ($("#player")) Motion.layout(["#player"], go, ["#player"]); else go();
}

// The games list: the last list known draws straight away (no "Loading"
// pop-in on the way back to it); a fresh list redraws only if it differs.
async function loadGames() {
  if (state.sessions && $("#dash-games")?.querySelector(":scope > .empty")) paintGames();
  try { state.sessions = await invoke("list_sessions"); } catch (e) { state.sessions = []; }
  try { state.mapArt = (await invoke("map_art")) || {}; } catch { state.mapArt = {}; }
  paintGames();
}
function paintGames() {
  const el = $("#dash-games"); if (!el) return;
  const liveId = state.status?.live?.id;
  const key = JSON.stringify([state.sessions, Object.keys(state.mapArt || {}), liveId]);
  if (el._key === key && !el.querySelector(":scope > .empty")) return;
  const cap = el.querySelector(".game") ? Motion.capture(el) : null;
  el._key = key;
  if (!state.sessions.length) {
    el.innerHTML = `<div class="empty">No games yet. Play a match of THE FINALS with this app running and the report shows up here.</div>`;
    return;
  }
  el.innerHTML = `<div class="games-head"><span>Map</span><span>When</span><span>Mode</span><span>Result</span><span class="r">Elims</span><span class="r">Deaths</span><span class="r">Assists</span><span class="r">K/D</span><span class="r">Footage</span><span></span></div>
    <div class="games ${state.gamesShown ? "" : "stagger"}">${state.sessions.map((s, gi) => {
      const w = when(s.started_ms); const t = s.totals; const live = s.id === liveId;
      const dur = s.ended_ms ? clock(s.ended_ms - s.started_ms) : "";
      const look = mapLook(s.map, s.id);
      const vars = mapVars(look);
      return `<div class="game ${look?.rgb ? "styled" : ""} ${look?.img ? "has-art" : ""}" data-fk="${esc(s.id)}" data-id="${esc(s.id)}" style="${vars};--i:${Math.min(gi, 12)}">
        <div class="mapcell"><span class="mapname ${s.map ? "" : "none"}">${s.map ? esc(look.title) : "Unknown map"}</span><small>${s.matches} round${s.matches === 1 ? "" : "s"}${dur ? " · " + dur : ""}</small></div>
        <div class="when">${w.day}, ${w.time}</div>
        <div class="mode">${modeOnly(s)}</div>
        <div class="result">${resultBadge(s, live)}${rsHtml(s.ranked)}</div>
        <div class="stat" style="color:var(--elim)">${t.elims}</div>
        <div class="stat" style="color:var(--death)">${t.deaths}</div>
        <div class="stat">${t.assists}</div>
        <div class="stat">${kd(t.elims, t.deaths)}</div>
        <div class="stat">${s.footage_deleted ? `<span class="note">${s.footage_deleted_by_user ? "deleted" : "expired"}</span>` : gb(s.footage_bytes)}</div>
        <div><button class="icon-btn del" title="Delete this game">✕</button></div>
      </div>`;
    }).join("")}</div>`;
  // Measured again once the bundled fonts are in: until then the names are
  // laid out in the fallback face, which is wider.
  state.gamesShown = true;
  Motion.flip(cap);
  fitMapNames(el); document.fonts.ready.then(() => { if (el.isConnected) fitMapNames(el); });
  $$(".game", el).forEach((row) => {
    row.onclick = (e) => {
      if (e.target.closest(".del")) return;
      location.hash = "#/game/" + encodeURIComponent(row.dataset.id);
    };
    $(".del", row).onclick = async (e) => {
      e.stopPropagation();
      const id = row.dataset.id;
      const has = !state.sessions?.find((x) => x.id === id)?.footage_deleted;
      const pick = await askChoice({
        title: has ? "Delete this game?" : "Delete this game's report?",
        body: has ? "Footage only frees the space and keeps the report, stats and rank history. Everything also removes the report. This can't be undone." : "This removes the report. This can't be undone.",
        choices: [...(has ? [{ id: "footage", label: "Delete footage only" }] : []), { id: "all", label: "Delete everything", primary: true }],
      });
      if (!pick) return;
      try { await invoke(pick === "footage" ? "delete_footage" : "delete_session", { id }); } catch (err) { toast(esc(err)); }
      loadGames();
    };
  });
}

// A small dialog with a few choices; resolves to the chosen id, or null if cancelled.
function askChoice({ title, body, choices }) {
  return new Promise((resolve) => {
    const el = document.createElement("div");
    el.className = "setup-back";
    el.innerHTML = `<div class="setup ask-dlg" role="dialog" aria-modal="true" aria-labelledby="ask-title">
      <h1 id="ask-title">${esc(title)}</h1>
      <div class="sub from">${esc(body)}</div>
      <div class="row setup-actions"><button class="btn ghost" data-c="">Cancel</button><span class="spacer"></span>${choices.map((c) => `<button class="btn ${c.primary ? "primary" : "ghost"}" data-c="${esc(c.id)}">${esc(c.label)}</button>`).join("")}</div>
    </div>`;
    document.body.appendChild(el);
    const done = (v) => { document.removeEventListener("keydown", onKey, true); el.classList.add("out"); setTimeout(() => el.parentNode && el.parentNode.removeChild(el), 180); resolve(v || null); };
    const onKey = (e) => { if (e.key === "Escape") { e.stopPropagation(); done(null); } };
    document.addEventListener("keydown", onKey, true);
    el.addEventListener("click", (e) => { if (e.target === el) done(null); const b = e.target.closest("[data-c]"); if (b) done(b.dataset.c); });
    setTimeout(() => el.querySelector(".btn.ghost")?.focus(), 50);
  });
}

// WebKitGTK only offers the async clipboard to secure pages, so fall back to
// copying out of a hidden text box.
async function copyText(text) {
  if (navigator.clipboard?.writeText) { try { await navigator.clipboard.writeText(text); return; } catch { /* try the fallback */ } }
  const ta = document.createElement("textarea");
  ta.value = text; ta.setAttribute("readonly", ""); ta.style.cssText = "position:fixed;left:-9999px;top:0";
  document.body.appendChild(ta); ta.select();
  const ok = document.execCommand("copy");
  ta.remove();
  if (!ok) throw new Error("copy failed");
}

// ------------------------------------------------------------- report
let footage = null;
// Jumping to an event starts this long before it (Settings > Jump lead-in).
const LEAD = () => Math.round((state.settings?.lead_in_s ?? 5) * 1000);
const svg = (d, extra = "") => `<svg viewBox="0 0 20 20" aria-hidden="true" ${extra}>${d}</svg>`;
const ICON = {
  play: svg(`<path d="M5.6 4.2v11.6a.8.8 0 0 0 1.2.7l9.3-5.8a.8.8 0 0 0 0-1.4L6.8 3.5a.8.8 0 0 0-1.2.7z" fill="currentColor"/>`),
  plus: svg(`<path d="M10 4.5v11M4.5 10h11" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"/>`),
  pause: svg(`<rect x="5" y="4" width="3.6" height="12" rx="1" fill="currentColor"/><rect x="11.4" y="4" width="3.6" height="12" rx="1" fill="currentColor"/>`),
  prev: svg(`<rect x="4" y="4.5" width="2.2" height="11" rx="1" fill="currentColor"/><path d="M16 5.3v9.4a.7.7 0 0 1-1.1.6L8.4 10.6a.7.7 0 0 1 0-1.2l6.5-4.7a.7.7 0 0 1 1.1.6z" fill="currentColor"/>`),
  next: svg(`<rect x="13.8" y="4.5" width="2.2" height="11" rx="1" fill="currentColor"/><path d="M4 5.3v9.4a.7.7 0 0 0 1.1.6l6.5-4.7a.7.7 0 0 0 0-1.2L5.1 4.7a.7.7 0 0 0-1.1.6z" fill="currentColor"/>`),
  fs: svg(`<path d="M3.5 7.5v-4h4M12.5 3.5h4v4M16.5 12.5v4h-4M7.5 16.5h-4v-4" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>`),
  fsExit: svg(`<path d="M7.5 3.5v4h-4M16.5 7.5h-4v-4M12.5 16.5v-4h4M3.5 12.5h4v4" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>`),
  clip: svg(`<path d="M5 3.5h10a1 1 0 0 1 1 1v11a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1v-11a1 1 0 0 1 1-1zm3 3.2v6.6l5.5-3.3z" fill="currentColor"/>`),
  mark: svg(`<path d="M6 3.5h8a1 1 0 0 1 1 1v12l-5-3.2L5 16.5v-12a1 1 0 0 1 1-1z" fill="currentColor"/>`),
  pencil: svg(`<path d="M13.6 3.6a1.9 1.9 0 0 1 2.7 2.7l-8.6 8.6-3.6.9.9-3.6z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/><path d="M12 5.2l2.8 2.8" stroke="currentColor" stroke-width="1.6"/>`),
  vol: (lvl) => svg(`<path d="M3 7.6h2.6L9.4 4.5a.5.5 0 0 1 .8.4v10.2a.5.5 0 0 1-.8.4L5.6 12.4H3a.6.6 0 0 1-.6-.6V8.2a.6.6 0 0 1 .6-.6z" fill="currentColor"/>${lvl === 0 ? `<path d="M13 7.5l5 5M18 7.5l-5 5" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/>` : `<path d="M12.6 7.4a3.6 3.6 0 0 1 0 5.2" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/>${lvl > 1 ? `<path d="M14.9 5.1a6.8 6.8 0 0 1 0 9.8" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/>` : ""}`}`),
};

// Fullscreen the replay stage (video + timeline + controls). The Tauri window
// goes fullscreen too, so it covers the whole monitor.
async function toggleFullscreen() {
  const stage = document.querySelector(".stage"); if (!stage) return;
  const win = T?.window?.getCurrentWindow?.();
  if (!document.fullscreenElement) {
    try { await stage.requestFullscreen(); } catch {}
    try { await win?.setFullscreen(true); } catch {}
  } else {
    try { await document.exitFullscreen(); } catch {}
    try { await win?.setFullscreen(false); } catch {}
  }
}
document.addEventListener("fullscreenchange", () => {
  Motion.anim(document.querySelector(".stage"), [{ opacity: 0.55, transform: "scale(.985)" }, { opacity: 1, transform: "none" }], { duration: Motion.dur("slow") });
  const fs = document.querySelector("#b-fs"); if (fs) fs.innerHTML = document.fullscreenElement ? ICON.fsExit : ICON.fs;
  if (!document.fullscreenElement) { try { T?.window?.getCurrentWindow?.().setFullscreen(false); } catch {} }
});
// Bring a row into view inside its own list only: scrollIntoView also
// scrolls the page and every scrolling parent under the user.
function revealIn(list, row) {
  if (!list || !row) return;
  const lr = list.getBoundingClientRect(), rr = row.getBoundingClientRect();
  if (rr.top < lr.top) list.scrollTop -= lr.top - rr.top;
  else if (rr.bottom > lr.bottom) list.scrollTop += rr.bottom - lr.bottom;
}
function closeWhoPop() { const p = document.getElementById("who-pop"); if (p) p.parentNode.removeChild(p); }
function teardownReport() {
  closeWhoPop();
  if (footage) { footage.destroy(); footage = null; }
  const st = state.report?._stash; if (st) { st.footage.destroy(); state.report._stash = null; }
  document.onkeydown = null;
}

class Footage {
  constructor(video, chunks, onTime, onGap) {
    this.v = video;
    this.chunks = chunks.filter((c) => c.exists).sort((a, b) => a.start_ms - b.start_ms);
    this.cur = -1; this.pending = null; this.onTime = onTime; this.onGap = onGap; this.wantPlay = false;
    this._h = {
      meta: () => { setVideoAspect(this.v); if (this.pending != null) { this.v.currentTime = Math.max(0, this.pending / 1000); this.pending = null; } if (this.wantPlay) this.v.play().catch(() => {}); },
      time: () => this.onTime(this.abs()),
      ended: () => this.next(),
      error: () => { this.onGap("This footage file couldn't be played."); },
    };
    if (!video._shown) {
      video.style.opacity = "0";
      const show = () => { video.removeEventListener("seeked", show); video.removeEventListener("loadeddata", show); video._shown = true; video.style.opacity = ""; Motion.anim(video, [{ opacity: 0 }, { opacity: 1 }], { duration: Motion.dur() }); };
      video.addEventListener("seeked", show); video.addEventListener("loadeddata", show);
      setTimeout(show, 3000);
    }
    video.addEventListener("loadedmetadata", this._h.meta);
    video.addEventListener("timeupdate", this._h.time);
    video.addEventListener("ended", this._h.ended);
    video.addEventListener("error", this._h.error);
    this.raf = () => { if (!this.v.paused) this.onTime(this.abs()); this._r = requestAnimationFrame(this.raf); };
    this._r = requestAnimationFrame(this.raf);
  }
  destroy() {
    cancelAnimationFrame(this._r); this._hold?.remove(); this._hold = null;
    this.v.pause();
    this.v.removeAttribute("src"); this.v.load();
  }
  abs() { return this.cur < 0 ? null : this.chunks[this.cur].start_ms + this.v.currentTime * 1000; }
  span() { return this.chunks.length ? [this.chunks[0].start_ms, this.chunks[this.chunks.length - 1].end_ms] : null; }
  // Moving to another file blanks a <video> until the new one decodes: a
  // still of the current frame covers it until then.
  hold() {
    const v = this.v;
    if (v.readyState < 2 || !v.videoWidth || !v.parentNode) return;
    this.unhold();
    const c = document.createElement("canvas");
    c.width = v.videoWidth; c.height = v.videoHeight; c.className = "hold";
    try { c.getContext("2d").drawImage(v, 0, 0); } catch { return; }
    v.after(c); this._hold = c;
    // Every file switch ends in a seek (to the offset, even 0): its frame is decoded by "seeked".
    const done = () => { v.removeEventListener("seeked", done); if (this._hold === c) this.unhold(); };
    v.addEventListener("seeked", done);
    clearTimeout(this._holdT); this._holdT = setTimeout(done, 2000);
  }
  // The still fades out over the new frame rather than cutting to it.
  unhold() {
    const c = this._hold; if (!c) return;
    this._hold = null;
    const a = Motion.anim(c, [{ opacity: 1 }, { opacity: 0 }], { duration: Motion.dur("fast"), fill: "forwards" });
    if (a) a.finished.then(() => c.remove(), () => c.remove()); else c.remove();
  }
  load(i, offsetMs, play) {
    this.wantPlay = play;
    if (i !== this.cur) {
      if (this.cur >= 0) this.hold();
      this.cur = i; this.pending = offsetMs;
      this.v.src = fileSrc(this.chunks[i].path);
    } else if (this.v.readyState < 1) {
      // Still loading this file: seek once it's ready.
      this.pending = offsetMs;
    } else {
      this.v.currentTime = Math.max(0, offsetMs / 1000);
      if (play) this.v.play().catch(() => {});
    }
    this.onGap(null);
  }
  seek(abs, play = !this.v.paused) {
    if (!this.chunks.length) { this.onGap("No footage for this game."); return; }
    let i = this.chunks.findIndex((c) => abs >= c.start_ms && abs < c.end_ms);
    if (i < 0) {
      i = this.chunks.findIndex((c) => c.start_ms > abs);
      if (i < 0) { this.onGap("No footage at this point (after the recording ended)."); return; }
      abs = this.chunks[i].start_ms;
    }
    this.load(i, abs - this.chunks[i].start_ms, play);
  }
  next() {
    if (this.cur + 1 < this.chunks.length) this.load(this.cur + 1, 0, true);
  }
  toggle() { if (this.cur < 0) return; this.v.paused ? this.v.play().catch(() => {}) : this.v.pause(); }
}

async function renderReport(id, at = null) {
  const app = $("#app");
  // "Loading" only if it's slow; otherwise the last page holds until the report is ready.
  const slow = setTimeout(() => setPage(`<div class="page"><div class="empty">Loading report…</div></div>`), 400);
  let view;
  if (!state.mapArt) { try { state.mapArt = (await invoke("map_art")) || {}; } catch { state.mapArt = {}; } }
  try { view = await invoke("get_session", { id }); }
  catch (e) { clearTimeout(slow); setPage(`<div class="page"><div class="empty">Couldn't load this game: ${esc(e)}</div></div>`); return; }
  clearTimeout(slow);
  const prev = state.report && state.report.view.session.id === id ? state.report : null;
  state.report = { view, matchIdx: prev ? prev.matchIdx : (view.session.matches.length === 1 ? 0 : -1), filter: prev && prev.filter === "team" ? "team" : "key", tab: prev ? prev.tab : "replay" };
  // Opened from a clip: the round it was in, and the footage at that moment.
  if (at != null) {
    const mi = view.session.matches.findIndex((m) => at >= m.started_ms && (m.ended_ms == null || at <= m.ended_ms + 30000));
    if (mi >= 0 && state.report.matchIdx >= 0) state.report.matchIdx = mi;
    state.report.tab = "replay";
  }
  state.clips = null;
  if (onLinux()) { try { state.clips = await invoke("list_clips"); } catch {} }
  drawReport();
  if (at != null && footage) footage.seek(at, true);
  alignReport(id);
}

// After a game, deaths are lined up with the footage (the death screen's red
// banner) in the background; the page updates in place when that's done.
async function alignReport(id) {
  let v = null;
  try { v = await invoke("align_session", { id }); } catch { return; }
  const r = state.report;
  if (!v || !r || r.view.session.id !== id || !location.hash.includes(encodeURIComponent(id))) return;
  const t = footage?.abs(); const playing = footage && !footage.v.paused;
  r.view = v;
  if (!drawReport("edit") && t != null) footage.seek(t, playing);
}

function reportRange() {
  const { view, matchIdx } = state.report; const s = view.session;
  const chunkEnd = view.chunks.length ? view.chunks[view.chunks.length - 1].end_ms : null;
  if (matchIdx >= 0 && s.matches[matchIdx]) {
    const m = s.matches[matchIdx];
    const end = m.ended_ms ?? s.ended_ms ?? chunkEnd ?? Date.now();
    return [m.started_ms - 15000, end + 10000, m.started_ms];
  }
  const end = s.ended_ms ?? chunkEnd ?? Date.now();
  return [s.started_ms - 15000, end + 10000, s.started_ms];
}

// Team colours are fixed in THE FINALS (your team is always blue), so the
// palette is too; a colour measured off the screen can be thrown by lighting.
const DEFAULT_TEAM = { blue: [26, 140, 185], orange: [211, 116, 28], pink: [208, 58, 150], purple: [140, 82, 214] };
function teamRgbArr(slot) { return DEFAULT_TEAM[slot] || null; }
function teamRgb(slot) { const c = teamRgbArr(slot); return c ? `rgb(${c[0]},${c[1]},${c[2]})` : "#9a96a1"; }
// Lighter variant for text on the dark background.
function teamText(slot) {
  const c = teamRgbArr(slot); if (!c) return "var(--text)";
  const m = (v) => Math.round(v + (255 - v) * 0.28);
  return `rgb(${m(c[0])},${m(c[1])},${m(c[2])})`;
}
const nameHtml = (n, slot) => (n ? `<b class="tn" style="color:${teamText(slot)}">${esc(n)}</b>` : `<span class="note">someone</span>`);
const tIcon = (kind, slot, cls = "") => `<span class="ti ${kind} ${cls}" style="color:${teamRgb(slot)}"></span>`;
const teamLabel = (m, slot) => {
  const t = m?.lobby?.teams?.find((x) => x.slot === slot);
  return t?.name || (slot ? slot[0].toUpperCase() + slot.slice(1) + " team" : "A team");
};

// Replay view options, remembered between games.
const viewPrefs = {
  get(k) { try { return localStorage.getItem("fr." + k) === "1"; } catch { return false; } },
  set(k, v) { try { localStorage.setItem("fr." + k, v ? "1" : "0"); } catch {} },
};
// Long map names (LAS VEGAS STADIUM) in the games list: the colour block
// keeps its fixed width, so the name gets smaller until it sits inside the
// block, clear of its slanted edge.
function fitMapNames(root) {
  for (const row of $$(".game.styled", root)) {
    const name = $(".mapname", row);
    if (!name) continue;
    name.style.fontSize = "";
    name.style.maxWidth = "";
    const box = row.getBoundingClientRect(), r = name.getBoundingClientRect();
    if (!r.width) continue;
    const bw = parseFloat(getComputedStyle(row).getPropertyValue("--bw")) || 214;
    // The edge leans 15° over the row's height; keep the text left of it.
    const slant = box.height * Math.tan((15 * Math.PI) / 180);
    const room = Math.floor(bw - (r.left - box.left) - slant - 6);
    name.style.maxWidth = `${room}px`;
    let size = parseFloat(getComputedStyle(name).fontSize);
    while (name.scrollWidth > room && size > 16) {
      size -= 1;
      name.style.fontSize = `${size}px`;
    }
  }
}
addEventListener("resize", () => { const g = document.querySelector(".games"); if (g) fitMapNames(g.parentElement); });

// Removed by hand, or the same event read twice.
const gone = (e) => e.status === "removed" || e.status === "duplicate" || e.status === "misread";

// After a match ends the scoreboard has settled every reading: doubtful and
// removed ones are hidden unless "show everything" is on. During a live match
// they stay visible so they can be corrected as you go.
function solid(e) {
  if (viewPrefs.get("showAll")) return true;
  return !(gone(e) || (e.status === "disputed" && e.match.ended_ms));
}
function playerName(m) { return m.lobby?.players?.find((p) => p.is_player)?.name || state.report.view.session.player_name || ""; }
// Who a revive involves, from your side: "you" revived someone, someone
// revived "me", or two teammates ("mate").
function reviveSide(k, m) {
  const me = playerName(m);
  if (k.killer && k.killer === me) return "you";
  if (k.victim && k.victim === me) return "me";
  return "mate";
}

// The teammate kill an assist belongs to: the closest one within a few seconds.
function assistKill(e, m) {
  if (!m) return null;
  return (m.kills || [])
    .filter((k) => !k.revive && !k.team_wipe && !k.duplicate && k.killer_team === "blue" && !k.player_involved && Math.abs(k.t_ms - e.t_ms) <= 6000)
    .sort((x, y) => Math.abs(x.t_ms - e.t_ms) - Math.abs(y.t_ms - e.t_ms))[0] || null;
}
// Legend key for an item (what a legend button toggles / highlights).
function itemKey(it) {
  if (it.type === "mine") return it.status === "inferred" ? "missed" : it.kind;
  if (it.type === "kill") return it.k.revive ? (reviveSide(it.k, it.match) === "mate" ? "materez" : "rez") : "mates";
  return it.le.kind === "wipe" ? "wipe" : "joins";
}
// Stat-bar keys an item answers to (hovering a stat highlights these).
function itemStats(it) {
  if (it.type === "mine") return it.status === "inferred" ? [] : it.kind === "elim" ? ["elim"] : it.kind === "death" ? ["death"] : it.kind === "assist" ? ["assist"] : [];
  if (it.type === "kill") {
    const out = [];
    if (it.k.revive && !it.k.no_credit && reviveSide(it.k, it.match) === "you") out.push("revive");
    if (!it.k.revive && it.match.events.some((e) => e.kind === "assist" && solid({ ...e, match: it.match }) && assistKill(e, it.match) === it.k)) out.push("assist");
    return out;
  }
  return [];
}
// Legend toggles. Wipes, joins and missed-footage bands start off; everything
// else starts on. Unset keys fall back to these defaults (and reset clears them).
const LEGEND_DEFAULT_OFF = ["wipe", "joins", "missed"];
const LEGEND_KEYS = ["elim", "death", "mates", "rez", "materez", "wipe", "joins", "missed"];
const legendOn = (k) => {
  let v = null;
  try { v = localStorage.getItem("fr.lg." + k); } catch {}
  return v == null ? !LEGEND_DEFAULT_OFF.includes(k) : v === "1";
};
const setLegendOn = (k, v) => viewPrefs.set("lg." + k, v);
const resetLegend = () => { for (const k of LEGEND_KEYS) { try { localStorage.removeItem("fr.lg." + k); } catch {} } };

// Everything listed for the selected range: your own events, team fights and
// lobby changes, as one time-ordered list.
function rangeItems(filter = state.report.filter) {
  const { view, matchIdx } = state.report; const s = view.session;
  const ms = matchIdx >= 0 ? [s.matches[matchIdx]] : s.matches;
  const out = [];
  for (const m of ms) {
    for (const e of m.events) {
      const key = e.kind === "elim" || e.kind === "death" || e.kind === "bookmark" || e.kind === "assist" || e.kind === "clip";
      if (!key) continue;
      const it = { type: "mine", ...e, match: m };
      if (!solid(it)) continue;
      out.push(it);
    }
    for (const k of m.kills || []) {
      if (k.team_wipe || k.duplicate) continue;
      // Your own kills/deaths are already listed as your events.
      if (k.player_involved && !k.revive) continue;
      const show = filter === "team" && k.team_involved;
      if (!show) continue;
      out.push({ type: "kill", t_ms: k.t_ms, k, match: m });
    }
    for (const le of m.lobby?.events || []) {
      // Wipes and leavers/joiners: each behind its own toggle (off by default).
      const show = filter === "team" && legendOn(le.kind === "wipe" ? "wipe" : "joins");
      if (!show) continue;
      out.push({ type: "lobby", t_ms: le.t_ms, le, match: m });
    }
  }
  return out.sort((a, b) => a.t_ms - b.t_ms);
}

function rangeStats() {
  const { view, matchIdx } = state.report; const s = view.session;
  return matchIdx >= 0 ? s.matches[matchIdx].stats : s.totals;
}

// The saved clip a report's clip event refers to (its id is the event's detail).
const clipFor = (e) => (state.clips || []).find((c) => c.id === e.detail) || null;

function evLabel(e, origin) {
  const who = e.detail && !/^(Missed|Added|Manual)/.test(e.detail) ? e.detail : "";
  const range = e.status === "inferred" && e.range_start_ms != null ? `${clock(e.range_start_ms - origin)}–${clock(e.t_ms - origin)}` : "";
  switch (e.kind) {
    case "elim": return e.status === "inferred" ? `Missed elim <small>Scoreboard shows one between ${range}</small>` : `You eliminated ${who ? nameHtml(who, e.team) : "someone"}`;
    case "death":
      if (e.status === "inferred") return `Missed death <small>Scoreboard shows one between ${range}</small>`;
      if (e.team === "blue" && who && who === playerName(e.match || state.report?.view?.session?.matches?.[0] || {})) return `You eliminated yourself`;
      return `${who ? nameHtml(who, e.team) : "Someone"} eliminated you`;
    case "assist": { const k = assistKill(e, e.match); return k ? `Assist <span class="arrow">·</span> ${nameHtml(k.killer, k.killer_team)} <span class="arrow">›</span> ${nameHtml(k.victim, k.victim_team)}` : "Assist"; }
    case "revive": return "Revive";
    case "bookmark": return esc(e.detail || "Bookmark");
    case "clip": { const c = clipFor(e); return c ? `Clip <small>${esc(c.name)} · ${clock(c.duration_ms)}</small>` : `Clip <small>no longer saved</small>`; }
    default: return esc(e.kind);
  }
}
function itemIcon(it) {
  if (it.type === "mine") {
    if (it.kind === "elim") return it.status === "inferred" ? `<span class="ico inferred"></span>` : tIcon("elim", it.team);
    if (it.kind === "death") return it.status === "inferred" ? `<span class="ico inferred"></span>` : tIcon("death", it.team);
    return `<span class="ico ${it.kind}"></span>`;
  }
  if (it.type === "kill") return it.k.revive ? (reviveSide(it.k, it.match) === "mate" ? `<span class="rv">✚</span>` : `<span class="rzi">✚</span>`) : tIcon(it.k.victim_team === "blue" ? "death" : "elim", it.k.victim_team === "blue" ? it.k.killer_team : it.k.victim_team);
  if (it.le.kind === "wipe") return `<span class="wp" style="background:${teamRgb(it.le.team)}">W</span>`;
  return `<span class="lv">${it.le.kind === "left" ? "⇠" : "⇢"}</span>`;
}
function itemLabel(it, origin) {
  if (it.type === "mine") return evLabel(it, origin);
  if (it.type === "kill") {
    const k = it.k;
    if (k.revive) {
      const side = reviveSide(k, it.match);
      const nc = "";
      if (side === "me") return `${nameHtml(k.killer, k.killer_team)} revived you${nc}`;
      if (side === "you") return `You revived ${nameHtml(k.victim, k.victim_team)}${nc}`;
      return `${nameHtml(k.killer, k.killer_team)} revived ${nameHtml(k.victim, k.victim_team)}${nc}`;
    }
    if (k.self_kill) return `${nameHtml(k.victim, k.victim_team)} eliminated themselves`;
    return `${nameHtml(k.killer, k.killer_team)} <span class="arrow">›</span> ${nameHtml(k.victim, k.victim_team)}`;
  }
  const le = it.le;
  if (le.kind === "wipe") {
    const wiped = `<b class="tn" style="color:${teamText(le.team)}">${esc(teamLabel(it.match, le.team))}</b>`;
    const by = le.by_team ? ` by <b class="tn" style="color:${teamText(le.by_team)}">${esc(teamLabel(it.match, le.by_team))}</b>` : "";
    return `${le.team === "blue" ? "Your team" : wiped} ${le.team === "blue" ? "was" : "was"} wiped${by}`;
  }
  return `${nameHtml(le.player, le.team)} ${le.kind === "left" ? "left the match" : "joined the match"} <small>from ${esc(le.source)}</small>`;
}
// A feed row's identity across redraws (for its motion).
function evKey(it) {
  if (it.type === "mine") return "m" + it.id;
  if (it.type === "kill") return `k${it.k.t_ms}${it.k.killer || ""}>${it.k.victim || ""}`;
  return `l${it.le.t_ms}${it.le.kind}${it.le.player || it.le.team || ""}`;
}
// Player names an item involves (for hover highlighting).
function itemPlayers(it) {
  if (it.type === "mine") return it.detail && !/^(Missed|Added|Manual)/.test(it.detail) ? [it.detail] : [];
  if (it.type === "kill") return [it.k.killer, it.k.victim].filter(Boolean);
  return it.le.player ? [it.le.player] : [];
}
function legendHtml(filter) {
  const b = (k, inner, tip = "") => `<button class="lg ${legendOn(k) ? "" : "off"}" data-k="${k}" ${tip ? `title="${tip}"` : ""}>${inner}</button>`;
  const inf = b("missed", `<i style="background:repeating-linear-gradient(45deg,var(--inferred) 0 2px,transparent 2px 4px)"></i>Missed`);
  const mine = b("elim", `${tIcon("elim", "orange")} Your elims`) + b("death", `${tIcon("death", "pink")} Your deaths`);
  const mates = b("mates", `<i class="dotk" style="background:${teamRgb("orange")}"></i><i class="dotk" style="background:${teamRgb("pink")}"></i>Teammates`);
  const rez = b("rez", `<span class="rzi">✚</span> Revives`, "Top row: you revived a teammate. Bottom row: a teammate revived you.");
  const mrez = b("materez", `<i class="dotk" style="background:var(--rez)"></i>Teammate revived`);
  const wipe = b("wipe", `<span class="wp sm" style="background:${teamRgb("pink")}">W</span> Wipes`);
  const lobby = b("joins", `<i style="background:#c9ced6;border-radius:50%"></i>Joins`);
  const reset = `<button class="lg-reset" title="Reset to the default view">↺</button>`;
  return ({ key: mine + inf, team: mine + mates + rez + mrez + wipe + lobby + inf }[filter] || "") + reset;
}
const srcLabel = { popup: "elim popup", killfeed: "killfeed", death_screen: "death screen", merged: "several sources", scoreboard: "scoreboard", manual: "you" };

// Redraws the report. Within the same game on the Replay tab, the <video>
// and its Footage carry over untouched (no black frame, no lost position):
// only what changed is redrawn, and it moves or crossfades into place.
// hint: "round" (round chips), "tab", "edit" (a change to the data), or none.
// Returns true when the player carried over.
function drawReport(hint) {
  const r = state.report; const { view, tab } = r; const s = view.session;
  const t = s.totals; const w = when(s.started_ms);
  const look = mapLook(s.map, s.id);
  const same = r._drawnId === s.id && $("#app .report-head");
  // Replay to Stats: the player is set aside (paused) and comes back as it
  // was, frame and all, on the way back.
  if (same && tab !== "replay" && r._drawnTab === "replay" && footage && $("#player")) {
    footage.v.pause(); r._stash = { player: $("#player"), footage }; footage = null;
  }
  const back = same && tab === "replay" && r._drawnTab !== "replay" && r._stash ? r._stash : null;
  if (back) r._stash = null;
  const keep = back || (same && tab === "replay" && r._drawnTab === "replay" && footage && $("#player") ? { player: $("#player"), footage, chips: $(".stage > .chips") } : null);
  // Before: what's on screen, for the motion afterwards.
  const main = document.querySelector("main"), scroll = main.scrollTop;
  const evScroll = $("#events")?.scrollTop ?? 0;
  const ticks = same ? Motion.readTicks() : null;
  const caps = {};
  if (keep && !back && hint === "round") { for (const k of ["#tl", "#events", "#side-stats", "#legend"]) caps[k] = Motion.capture(k); caps.board = Motion.capture("#board"); }
  else if (keep && !back) { caps.events = Motion.capture("#events"); caps.board = Motion.capture("#board"); }
  else if (same && hint === "tab") caps.body = Motion.capture("#tab-body");
  const ind = $(".tabs .tab-ind")?.style.transform;
  const pageCap = !same && $("#app").firstElementChild ? Motion.capture($("#app")) : null;
  if (keep) { closeWhoPop(); document.onkeydown = null; }
  else if (same && r._stash) { const st = r._stash; r._stash = null; teardownReport(); r._stash = st; } // the set-aside player stays
  else teardownReport();
  // Ranked game: the readout with this game's change highlighted.
  if (s.ranked) setTimeout(async () => {
    await loadRanked();
    const e = (state.ranked || []).find((x) => x.id === s.id);
    const after = rsAfter(e), before = e?.rs_before ?? null;
    const el = $("#rank-strip"); if (!el || after == null) return;
    const top = after >= 19 * DIV ? await top500(after) : null;
    const html = `<a class="rank-strip" href="#/ranked" title="Open the ranked dashboard">${rankWidget(after, { before, top, size: "feed", placement: e?.placement })}</a>`;
    state.rankStrip = { id: s.id, html };
    if (el.innerHTML !== html) el.innerHTML = html;
  });
  $("#app").innerHTML = `<div class="page" style="max-width:1500px">
    <div class="report-head ${look?.rgb ? "styled" : ""} ${look?.img ? "has-art" : ""}" style="${mapVars(look)}">
      <a class="btn ghost" href="#/">← Games</a>
      <div><h1>${modeLabel(s)}</h1>
        <div class="sub">${resultBadge(s, view.live)} ${seedChip(s.ranked?.seed, s.ranked?.teams)} &nbsp;${w.day}, ${w.time} · ${s.matches.length} round${s.matches.length === 1 ? "" : "s"}${s.ended_ms ? " · " + clock(s.ended_ms - s.started_ms) : ""}</div></div>
      <div class="totals">
        ${s.ranked && !view.live ? `<button class="rs-edit" id="rs-edit" title="Edit RS">${rsHtml(s.ranked, true) || `<div class="total rs"><b>?</b><small>RS</small></div>`}</button>` : rsHtml(s.ranked, true)}
        <div class="total e"><b data-tick="h-e">${t.elims}</b><small>Elims</small></div>
        <div class="total d"><b data-tick="h-d">${t.deaths}</b><small>Deaths</small></div>
        <div class="total"><b data-tick="h-a">${t.assists}</b><small>Assists</small></div>
        <div class="total"><b data-tick="h-r">${t.revives}</b><small>Revives</small></div>
        <div class="total"><b data-tick="h-kd">${kd(t.elims, t.deaths)}</b><small>K/D</small></div>
      </div>
    </div>
    ${s.ranked && !view.live ? rsEditor(s) : ""}
    ${s.ranked?.table?.length ? rsTable({ rs_table: s.ranked.table }, view.live ? null : s.ranked.placement) : ""}
    <div class="tabs">
      <button class="tab ${tab === "replay" ? "active" : ""}" data-tab="replay">Replay</button>
      <button class="tab ${tab === "stats" ? "active" : ""}" data-tab="stats">Stats</button>
      <span class="tab-ind"></span>
      ${!view.live ? `<span class="export-grp"><button class="btn small ghost" id="copy-summary">Copy summary</button><button class="btn small ghost" id="save-image">Save image</button>${state.settings?.discord_webhook ? `<button class="btn small ghost" id="send-discord">Send to Discord</button>` : ""}${view.chunks.some((c) => c.exists) ? `<button class="btn small export-btn" id="export-btn" data-id="${esc(s.id)}">${exportLabel(s.id)}</button>` : ""}</span>` : ""}
    </div>
    <div id="tab-body"></div>
  </div>`;
  // The colour block only spans the title (like the games list), leaving the
  // picture clear on the right.
  const head = $(".report-head.styled");
  const fitHead = () => {
    if (!head?.isConnected) return;
    const title = head.children[1].getBoundingClientRect(), box = head.getBoundingClientRect();
    if (title.width) head.style.setProperty("--bw", `${Math.ceil(title.right - box.left + 44)}px`);
  };
  fitHead(); document.fonts.ready.then(fitHead);
  $$(".tab").forEach((b) => (b.onclick = () => { if (state.report.tab === b.dataset.tab) return; state.report.tab = b.dataset.tab; drawReport("tab"); }));
  const exp = $("#export-btn");
  if (exp) exp.onclick = async () => {
    if (state.exporting) return;
    state.exporting = { id: s.id, p: 0 };
    exp.textContent = exportLabel(s.id); exp.disabled = true;
    try { await invoke("export_game", { id: s.id }); }
    catch (e) { state.exporting = null; exp.textContent = exportLabel(s.id); exp.disabled = false; toast(esc(e)); }
  };
  const copy = $("#copy-summary");
  if (copy) copy.onclick = async () => {
    try { await copyText(ReportExport.summaryText(s)); toast("Copied."); }
    catch { toast("Couldn't copy the summary."); }
  };
  const img = $("#save-image");
  if (img) img.onclick = async () => {
    if (img.disabled) return;
    img.disabled = true;
    try {
      const blob = await ReportExport.drawReportPng(s);
      const path = await invoke("save_report_png", new Uint8Array(await blob.arrayBuffer()), { headers: { "x-session-id": s.id } });
      toast(`Image saved. <button class="btn small primary" id="export-show">Show in folder</button>`, 15000);
      const b = $("#export-show"); if (b) b.onclick = () => invoke("reveal_file", { path });
    } catch (e) { toast(`Couldn't save the image: ${esc(e)}`, 10000); }
    img.disabled = false;
  };
  const dc = $("#send-discord");
  if (dc) {
    invoke("discord_posted", { ids: [s.id] }).then((done) => { const b = $("#send-discord"); if (b && done.includes(s.id) && !b.disabled) b.textContent = "Sent to Discord ✓"; }).catch(() => {});
    dc.onclick = async () => {
      if (dc.disabled) return;
      dc.disabled = true; dc.textContent = "Sending…";
      let ok = false;
      try { await sendToDiscord(s); ok = true; toast("Sent to Discord."); }
      catch (e) { toast(`Couldn't send to Discord: ${esc(e)}`, 10000); }
      const b = $("#send-discord");
      if (b) { b.disabled = false; b.textContent = ok ? "Sent to Discord ✓" : "Send to Discord"; }
    };
  }
  if (tab === "replay") drawReplay(keep, hint); else drawStats();
  if (s.ranked && !view.live) wireRsEditor(s);
  // After: put things back where they were and move them on.
  main.scrollTop = scroll;
  placeTabInd(same ? ind : null);
  if (keep && !back) {
    const ev = $("#events"); if (ev && hint !== "round") ev.scrollTop = evScroll;
    if (hint === "round") { for (const k of ["#tl", "#events", "#side-stats", "#legend"]) Motion.crossfade(caps[k]); Motion.flip(caps.board, { enter: "side", exit: "side" }); }
    else { Motion.flip(caps.events); Motion.flip(caps.board, { enter: "side", exit: "side" }); }
  } else if (caps.body) Motion.crossfade(caps.body, { opaque: true });
  else if (!same) { if (pageCap) { main.scrollTop = 0; Motion.crossfade(pageCap, { opaque: true }); } else Motion.enter($("#app").firstElementChild); }
  Motion.tick(ticks);
  r._drawnId = s.id; r._drawnTab = tab;
  return !!keep;
}
// The bar under the active tab slides between tabs.
function placeTabInd(from) {
  const bar = $(".tabs"), ind = $(".tabs .tab-ind"), act = $(".tabs .tab.active");
  if (!bar || !ind || !act) return;
  const to = `translateX(${act.offsetLeft}px) scaleX(${act.offsetWidth / 100})`;
  if (from && from !== to && !Motion.off()) {
    ind.style.transition = "none"; ind.style.transform = from;
    void ind.offsetWidth;
    ind.style.transition = "";
  }
  ind.style.transform = to;
}

// Theatre layout: the video across the full width, the feed beside the
// scoreboard below. Narrow windows always use it; wider ones by choice.
const NARROW = window.matchMedia("(max-width: 1280px)");
function applyTheatre() {
  const rep = $(".replay"); if (!rep) return;
  const forced = NARROW.matches, on = forced || viewPrefs.get("theatre");
  rep.classList.toggle("theatre", on);
  const tab = $("#b-theatre"); if (!tab) return;
  tab.hidden = forced;
  tab.title = on ? "Feed beside the video" : "Wide video, feed below";
  tab.innerHTML = `<svg viewBox="0 0 16 16" width="14" height="14"><path d="${on ? "M10 3 5 8l5 5" : "M6 3l5 5-5 5"}" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>`;
}
NARROW.addEventListener("change", () => Motion.layout(["#player", "#b-theatre", ".hud", "#board", ".feedbox", ".stage > .chips"], applyTheatre, ["#player"]));

function drawReplay(keep = null, hint = null) {
  closeWhoPop();
  const r = state.report; const { view } = r; const s = view.session;
  const body = $("#tab-body");
  const roundChips = s.matches.length > 1 ? [`<button class="chip ${r.matchIdx === -1 ? "active" : ""}" data-m="-1">Whole game</button>`, ...s.matches.map((m, i) => `<button class="chip ${r.matchIdx === i ? "active" : ""}" data-m="${i}">${esc(m.label)}</button>`)].join("") : "";
  body.innerHTML = `<div class="replay">
    <div class="stage">
      ${roundChips ? `<div class="chips" style="margin-bottom:10px">${roundChips}</div>` : ""}
      <div class="pwrap"><div class="player" id="player"><video id="vid" preload="metadata"></video><div class="overlay" id="gap" hidden></div><div class="flash" id="flash" hidden></div></div>
        <button class="theatre-tab" id="b-theatre"></button></div>
      <div class="hud" id="hud">
      <div class="timeline" id="tl"></div>
      <div class="legend" id="legend"></div>
      <div class="filters" id="filters" hidden></div>
      <div class="controls">
        <button class="pc-btn ev-step" id="b-prev" title="Previous event (P)">${ICON.prev}</button>
        <button class="pc-play" id="b-play" title="Play/pause (Space)">${ICON.play}</button>
        <button class="pc-btn ev-step" id="b-next" title="Next event (N)">${ICON.next}</button>
        <span class="pc-time" id="time"><b>--:--</b></span>
        <span class="spacer"></span>
        <span class="menu-wrap"><button class="pc-btn" id="b-add" title="Add at the playhead" ${view.live ? "disabled" : ""}>${ICON.plus}</button>
          <div class="pc-menu pc-adds" id="add-menu" hidden>
            <button id="a-elim"><span class="ti elim" style="color:var(--elim)"></span>Add elim</button>
            <button id="a-death"><span class="ti death" style="color:var(--death)"></span>Add death</button>
            <button id="a-mark">${ICON.mark}Bookmark</button>
          </div></span>
        <span class="vol"><button class="pc-btn" id="b-mute" title="Mute (M)"></button><input type="range" id="vol" min="0" max="1" step="0.05" title="Volume"></span>
        <span class="menu-wrap"><button class="pc-btn pc-speed" id="speed" title="Playback speed ([ and ])">1x</button>
          <div class="pc-menu" id="speed-menu" hidden>${[2, 1.5, 1, 0.5].map((x) => `<button data-v="${x}">${x}x</button>`).join("")}</div></span>
        <button class="pc-btn" id="b-fs" title="Fullscreen (F, or double-click the video)">${ICON.fs}</button>
      </div>
      </div>
      <div id="board"></div>
    </div>
    <div class="side panel feedbox">
      <div class="row fb-head"><h2>Feed</h2>
        <span class="chips viewbar">${["key:You", "team:Team"].map((x) => { const [k, l] = x.split(":"); return `<button class="chip ${r.filter === k ? "active" : ""}" data-f="${k}">${l}</button>`; }).join("")}</span>
        <span class="spacer"></span>
        <span class="menu-wrap"><button class="icon-btn" id="view-menu-btn" title="More options">⋯</button>
          <div class="menu" id="view-menu" hidden>
            <label><input type="checkbox" id="pref-showall" ${viewPrefs.get("showAll") ? "checked" : ""}> Show doubtful and removed readings</label>
          </div></span>
      </div>
      <div id="rank-strip">${state.rankStrip?.id === s.id ? state.rankStrip.html : ""}</div>
      <div class="side-stats" id="side-stats"></div>
      <div class="events" id="events"></div>
    </div>
  </div>`;

  // The same <video> goes back in, in the same task, so it never pauses or blanks.
  if (keep) $("#player").replaceWith(keep.player);
  if (keep?.chips && $(".stage > .chips")) {
    $(".stage > .chips").replaceWith(keep.chips);
    void keep.chips.offsetWidth; // its current look first, so the change animates
    $$(".chip[data-m]", keep.chips).forEach((c) => c.classList.toggle("active", Number(c.dataset.m) === r.matchIdx));
  }
  const [a, b, origin] = reportRange();
  const video = $("#vid"); const gap = $("#gap");
  video._off?.(); // listeners from the last draw
  applyTheatre();
  $("#b-theatre").onclick = (e) => {
    e.stopPropagation();
    // The player grows or shrinks into its new place; the panels glide with it.
    Motion.layout(["#player", "#b-theatre", ".hud", "#board", ".feedbox", ".stage > .chips"], () => { viewPrefs.set("theatre", !viewPrefs.get("theatre")); applyTheatre(); }, ["#player"]);
  };
  $("#b-theatre").ondblclick = (e) => e.stopPropagation();
  // Volume and mute, remembered between games.
  {
    let vol = 1; try { const v = parseFloat(localStorage.getItem("fr.volume")); if (!isNaN(v)) vol = v; } catch {}
    video.volume = vol; video.muted = viewPrefs.get("muted");
    const icon = () => {
      const m = video.muted || video.volume === 0;
      $("#b-mute").innerHTML = ICON.vol(m ? 0 : video.volume < 0.5 ? 1 : 2);
      const v = video.muted ? 0 : video.volume;
      $("#vol").value = v; $("#vol").style.setProperty("--v", v * 100 + "%");
    };
    $("#b-mute").onclick = () => { video.muted = !video.muted; if (!video.muted && video.volume === 0) video.volume = 0.5; viewPrefs.set("muted", video.muted); icon(); };
    $("#vol").oninput = (e) => { video.volume = Number(e.target.value); video.muted = video.volume === 0; viewPrefs.set("muted", video.muted); try { localStorage.setItem("fr.volume", String(video.volume)); } catch {} icon(); };
    icon();
  }
  for (const ev of ["wheel", "pointerdown", "touchstart"]) $("#events").addEventListener(ev, () => ($("#events")._touched = Date.now()), { passive: true });
  const items = () => rangeItems();
  // Filters pick what Prev/Next step through: an event that matches any of
  // them. The feed shows only matches; the timeline still draws what the
  // legend allows, dimming the rest. The legend decides what's drawn,
  // filters what's navigated.
  // Two kinds: the feed's stat buttons (Elims, Deaths...) and picks from the
  // scoreboard (a team, a player, your elims on / deaths to a player).
  // Clicking adds to the same kind and replaces the other kind; right-click
  // keeps only that one.
  r.filters ||= [];
  const match1 = (f, it) =>
    f.type === "stat" ? itemStats(it).includes(f.val)
    : f.type === "player" ? itemPlayers(it).includes(f.val)
    : f.type === "team" ? itemPlayers(it).some((p) => f.members.includes(p))
      || (it.type === "lobby" && it.le.kind === "wipe" && it.match === s.matches[f.mi] && (it.le.team === f.slot || it.le.by_team === f.slot))
    : it.type === "mine" && it.kind === f.kind && it.detail === f.val && it.status !== "inferred";
  // No filter: everything in the current view (You or Team) passes.
  const passes = (it) => !r.filters.length || r.filters.some((f) => match1(f, it));
  const feedItems = () => items().filter(passes);
  const sameFilter = (x, y) => x.type === y.type && x.val === y.val && x.kind === y.kind;
  const tier = (x) => (x.type === "stat" ? "stat" : "who");
  const whoOf = (x) => (x.type === "team" ? x.members : [x.val]);
  // A pick that covers the same player as another replaces it (a player's
  // row vs their elim count, a team vs one of its players). Your elims on and
  // deaths to the same player sit side by side.
  const overlaps = (x, f) => tier(x) === "who" && tier(f) === "who"
    && !(x.type === "vs" && f.type === "vs")
    && whoOf(x).some((p) => whoOf(f).includes(p));
  function toggleFilter(f) {
    const had = r.filters.some((x) => sameFilter(x, f));
    if (had) r.filters = r.filters.filter((x) => !sameFilter(x, f));
    else r.filters = [...r.filters.filter((x) => tier(x) === tier(f) && !overlaps(x, f)), f];
    refilter();
  }
  function soloFilter(f) {
    const only = r.filters.length === 1 && sameFilter(r.filters[0], f);
    r.filters = only ? [] : [f];
    refilter();
  }
  const filterOn = (f) => r.filters.some((x) => sameFilter(x, f));
  function refilter() {
    markPinned(); drawFilters();
    const cap = Motion.capture("#events");
    drawEvents(); drawTimeline(); applyFocus(); restoreSpot();
    Motion.flip(cap);
    $("#events").scrollTop = 0;
    drawBoard();
  }
  const STAT_NAME = { elim: "Elims", death: "Deaths", assist: "Assists", revive: "Revives" };
  function filterLabel(f) {
    if (f.type === "stat") return STAT_NAME[f.val] || f.val;
    if (f.type === "player") return esc(f.val);
    if (f.type === "team") return `Team ${esc(f.val)}`;
    return `${f.kind === "elim" ? "Your elims on" : "Deaths to"} ${esc(f.val)}`;
  }
  function drawFilters() {
    const el = $("#filters"); if (!el) return;
    if (!r.filters.length) { el.hidden = true; el.innerHTML = ""; $("#b-prev").title = "Previous event (P)"; $("#b-next").title = "Next event (N)"; return; }
    el.hidden = false;
    el.innerHTML = `<span class="fl-lab">Prev / Next through</span>${r.filters.map((f, i) => `<button class="fchip" data-i="${i}" title="Click to remove. Right-click to keep only this one">${filterLabel(f)}<span>✕</span></button>`).join("")}<button class="fclear" title="Back to stepping through everything shown">Clear</button>`;
    $$(".fchip", el).forEach((b) => {
      b.onclick = () => { r.filters.splice(Number(b.dataset.i), 1); refilter(); };
      b.oncontextmenu = (ev) => { ev.preventDefault(); soloFilter(r.filters[Number(b.dataset.i)]); };
    });
    $(".fclear", el).onclick = () => { r.filters = []; refilter(); };
    $("#b-prev").title = "Previous filtered event (P)"; $("#b-next").title = "Next filtered event (N)";
  }
  let nowAbs = keep ? keep.footage.abs() : null;
  const onTime = (abs) => { nowAbs = abs; updatePlayhead(abs); };
  const onGap = (msg) => { gap.hidden = !msg; gap.textContent = msg || ""; };
  if (keep) { footage = keep.footage; footage.onTime = onTime; footage.onGap = onGap; }
  else footage = new Footage(video, view.chunks, onTime, onGap);
  const playIcon = () => { $("#b-play").innerHTML = video.paused ? ICON.play : ICON.pause; };
  video.onplay = playIcon; video.onpause = playIcon; playIcon();

  // side stats
  const st = rangeStats();
  $("#side-stats").innerHTML = `<div class="e" data-s="elim"><b data-tick="s-e">${st.elims}</b><small>Elims</small></div><div class="d" data-s="death"><b data-tick="s-d">${st.deaths}</b><small>Deaths</small></div><div data-s="assist"><b data-tick="s-a">${st.assists}</b><small>Assists</small></div><div data-s="revive"><b data-tick="s-r">${st.revives}</b><small>Revives</small></div>`;
  // With filters applied, the timeline dims what they don't match (markers
  // carry data-f="1" when they do); otherwise nothing is dimmed.
  function restoreSpot() {
    const on = r.filters.length > 0;
    tl.classList.toggle("spot", on); $("#events").classList.remove("spot");
    for (const el of $$("#tl .mk, #tl .inf")) el.classList.toggle("lit", on && el.dataset.f === "1");
    for (const el of $$("#events .ev")) el.classList.remove("lit");
  }
  const markPinned = () => $$("#side-stats [data-s]").forEach((cell) => cell.classList.toggle("pinned", filterOn({ type: "stat", val: cell.dataset.s })));
  $$("#side-stats [data-s]").forEach((el) => {
    el.title = "Click to step through these. Right-click to step through only these";
    el.onmouseenter = () => spotlight("s", el.dataset.s, !r.filters.length);
    el.onmouseleave = restoreSpot;
    el.onclick = () => toggleFilter({ type: "stat", val: el.dataset.s });
    el.oncontextmenu = (ev) => { ev.preventDefault(); soloFilter({ type: "stat", val: el.dataset.s }); };
  });
  // timeline: shows exactly what the list on the right shows.
  const tl = $("#tl"); const span = b - a;
  const pct = (t) => Math.max(0, Math.min(100, ((t - a) / span) * 100));
  function drawTimeline() {
    const parts = [`<div class="track"></div>`];
    for (const c of view.chunks.filter((c) => c.exists && c.end_ms > a && c.start_ms < b)) parts.push(`<div class="footage" style="left:${pct(c.start_ms)}%;width:${pct(c.end_ms) - pct(c.start_ms)}%"></div>`);
    parts.push(`<div class="played" id="played"></div>`);
    if (r.matchIdx === -1 && s.matches.length > 1) for (const m of s.matches) parts.push(`<div class="round-div" style="left:${pct(m.started_ms)}%"><span>${esc(m.label)}</span></div>`);
    for (const it of items()) {
      const lk = itemKey(it);
      if (!legendOn(lk)) continue;
      const dp = `data-p="${esc(itemPlayers(it).join("|"))}" data-k="${lk}" data-s="${itemStats(it).join(" ")}" data-f="${r.filters.length && passes(it) ? 1 : 0}"`;
      if (it.type === "mine") {
        const e = it;
        if (gone(e)) continue;
        const tip = `${clock(e.t_ms - origin)} ${e.kind}${e.detail && !/^(Missed|Added)/.test(e.detail) ? " · " + esc(e.detail) : ""}`;
        if (e.status === "inferred" && e.range_start_ms != null) {
          parts.push(`<div class="inf ${e.kind}" data-k="missed" style="left:${pct(e.range_start_ms)}%;width:${Math.max(0.4, pct(e.t_ms) - pct(e.range_start_ms))}%" title="${e.kind === "elim" ? "Missed elim" : "Missed death"} somewhere in this window"></div>`);
        } else if (e.kind === "elim" || e.kind === "death") {
          parts.push(`<div class="mk ti ${e.kind} me ${e.status}" ${dp} style="left:${pct(e.t_ms)}%;color:${teamRgb(e.team)}" data-t="${e.t_ms}" title="${tip}"></div>`);
        } else if (e.kind === "bookmark") {
          parts.push(`<div class="mk bookmark" style="left:${pct(e.t_ms)}%" data-t="${e.t_ms}" title="${tip}"></div>`);
        } else if (e.kind === "clip") {
          // The span the clip holds, and its marker at the key press; clicking jumps to the clip's start.
          const c = clipFor(e), from = e.range_start_ms ?? e.t_ms;
          parts.push(`<div class="clipband" style="left:${pct(from)}%;width:${Math.max(0.4, pct(e.t_ms) - pct(from))}%"></div>`);
          parts.push(`<div class="mk clip" data-clip="${esc(e.detail || "")}" style="left:${pct(e.t_ms)}%" data-t="${from}" title="${clock(from - origin)} Clip${c ? ": " + esc(c.name) : " (no longer saved)"}. Click to jump here; double-click to open it">${ICON.clip}</div>`);
        }
      } else if (it.type === "kill") {
        const k = it.k;
        if (k.revive) {
          // Yours: a blue cross on your rows (top = you revived someone, bottom =
          // you were revived). Teammates': a small blue dot on the bottom row.
          const side = reviveSide(k, it.match);
          const tip = `${clock(k.t_ms - origin)} ${side === "you" ? "You revived " + esc(k.victim || "?") : side === "me" ? esc(k.killer || "?") + " revived you" : esc(k.killer || "?") + " revived " + esc(k.victim || "?")}`;
          if (side === "mate") parts.push(`<div class="mk tdot death" ${dp} style="left:${pct(k.t_ms)}%;background:var(--rez);color:var(--rez)" data-t="${k.t_ms}" title="${tip}"></div>`);
          else parts.push(`<div class="mk rz ${side === "you" ? "up" : "down"}" ${dp} style="left:${pct(k.t_ms)}%" data-t="${k.t_ms}" title="${tip}">✚</div>`);
          continue;
        }
        const tip = k.self_kill ? `${clock(k.t_ms - origin)} ${esc(k.victim || "?")} eliminated themselves` : `${clock(k.t_ms - origin)} ${esc(k.killer || "?")} › ${esc(k.victim || "?")}`;
        if (k.team_involved) {
          // Teammates: small dots either side of the line, so your own
          // (on-video) markers stand out. Same rows as yours: elims top, deaths bottom.
          const ourKill = k.killer_team === "blue";
          parts.push(`<div class="mk tdot ${ourKill ? "elim" : "death"}" ${dp} style="left:${pct(k.t_ms)}%;background:${teamRgb(ourKill ? k.victim_team : k.killer_team)};color:${teamRgb(ourKill ? k.victim_team : k.killer_team)}" data-t="${k.t_ms}" title="${tip}"></div>`);
        }
      } else {
        const le = it.le; const m = it.match;
        if (le.kind === "wipe") parts.push(`<div class="mk wipe" data-k="wipe" style="left:${pct(le.t_ms)}%;border-color:${teamRgb(le.team)}" data-t="${le.t_ms}" title="${clock(le.t_ms - origin)} ${esc(teamLabel(m, le.team))} wiped"><span style="background:${teamRgb(le.team)}">W</span></div>`);
        else parts.push(`<div class="mk lobbydot" ${dp} style="left:${pct(le.t_ms)}%" data-t="${le.t_ms}" title="${clock(le.t_ms - origin)} ${esc(le.player || "")} ${le.kind}"></div>`);
      }
    }
    parts.push(`<div class="head" id="head"></div><div class="hover" id="hov" hidden></div>`);
    tl.innerHTML = parts.join("");
    $("#legend").innerHTML = legendHtml(r.filter);
    const relegend = () => { const cap = Motion.capture("#events"); drawEvents(); drawTimeline(); applyFocus(); Motion.flip(cap); };
    $("#legend .lg-reset").onclick = () => { resetLegend(); relegend(); };
    $$("#legend .lg").forEach((btn) => {
      const k = btn.dataset.k;
      // Left-click: hide/show just this. Right-click: show only this.
      btn.onclick = () => { setLegendOn(k, !legendOn(k)); relegend(); };
      btn.oncontextmenu = (ev) => {
        ev.preventDefault();
        for (const b of $$("#legend .lg")) setLegendOn(b.dataset.k, b.dataset.k === k);
        relegend();
      };
      btn.onmouseenter = () => spotlight("k", k);
      btn.onmouseleave = restoreSpot;
    });
    updatePlayhead(nowAbs);
  }
  const tAt = (ev) => { const rc = tl.getBoundingClientRect(); return a + ((ev.clientX - rc.left) / rc.width) * span; };
  tl.onmousemove = (ev) => { const h = $("#hov"); h.hidden = false; h.style.left = ((ev.clientX - tl.getBoundingClientRect().left)) + "px"; h.textContent = clock(tAt(ev) - origin); };
  tl.onmouseleave = () => ($("#hov").hidden = true);
  tl.onclick = (ev) => { const mk = ev.target.closest(".mk"); footage.seek(mk ? Number(mk.dataset.t) - (mk.dataset.clip != null ? 0 : LEAD()) : tAt(ev)); };
  tl.ondblclick = (ev) => { const mk = ev.target.closest(".mk.clip"); if (mk && clipFor({ detail: mk.dataset.clip })) location.hash = "#/clips?open=" + encodeURIComponent(mk.dataset.clip); };

  function updatePlayhead(abs) {
    if (abs == null || !$("#head")) return;
    if (boardRound(abs) !== boardShown) { const cap = Motion.capture("#board"); drawBoard(abs); Motion.flip(cap, { enter: "side", exit: "side" }); }
    const p = pct(abs);
    $("#head").style.left = p + "%";
    $("#played").style.width = p + "%";
    $("#time").innerHTML = `<b>${clock(abs - origin)}</b> / ${clock(b - 10000 - origin)}`;
    // highlight the latest event at/just before the playhead
    let best = null;
    for (const row of $$("#events .ev")) { const t = Number(row.dataset.t); if (t <= abs + 500) best = row; row.classList.remove("now"); }
    // Follow playback in the feed, but leave it alone while the mouse is on it
    // or it was just scrolled by hand.
    const feed = $("#events");
    if (best && best !== updatePlayhead._last && !footage.v.paused && !document.getElementById("who-pop") && !feed.matches(":hover") && Date.now() - (feed._touched || 0) > 8000) revealIn(feed, best);
    updatePlayhead._last = best;
    if (best) best.classList.add("now");
    // The highlight glides to the current row.
    const ind = $("#events .now-ind");
    if (ind) {
      ind.hidden = !best;
      if (best) { ind.style.height = best.offsetHeight + "px"; ind.style.transform = `translateY(${best.offsetTop}px)`; }
    }
  }

  // events list
  function drawEvents() {
    const list = feedItems(); const el = $("#events");
    if (!list.length) { el.innerHTML = `<div class="empty" style="border:0">${r.filters.length ? "Nothing matches these filters." : "Nothing here for this view."}</div>`; return; }
    let html = ""; let lastMatch = null;
    list.forEach((it, idx) => {
      if (r.matchIdx === -1 && it.match !== lastMatch) { html += `<div class="ev-round">${esc(it.match.label)}</div>`; lastMatch = it.match; }
      let stTag = "", acts = "", cls = it.type, title = "", whoBtn = "";
      if (it.type === "mine") {
        const e = it;
        stTag = e.status === "confirmed" ? "" : e.status === "inferred" ? `<span class="st inferred">scoreboard</span>` : e.status === "disputed" ? `<span class="st disputed" title="The scoreboard shows fewer than detected; this one probably isn't real">doubtful</span>` : gone(e) ? (e.status === "duplicate" ? `<span class="st removed" title="The same one read twice">duplicate</span>` : e.status === "misread" ? `<span class="st removed" title="A teammate's revive read as an elimination">misread</span>` : `<span class="st removed">removed</span>`) : "";
        acts = e.status === "inferred" ? "" : gone(e) ? `<button class="icon-btn" data-act="restore" title="Restore">↺</button>` : `<button class="icon-btn" data-act="remove" title="Not real: remove">✕</button>`;
        // Elims and deaths: name the other player by hand. Always shown when
        // nobody is named; on hover otherwise (to correct a name).
        if ((e.kind === "elim" || e.kind === "death") && e.status !== "inferred" && !gone(e) && !view.live) {
          if (!e.team) whoBtn = `<button class="who-btn" data-who="1" title="Who was it?">${ICON.pencil}</button>`;
          else acts = `<button class="icon-btn pen" data-who="1" title="Change who it was">${ICON.pencil}</button>` + acts;
        }
        if (e.kind === "clip") acts = (clipFor(e) ? `<button class="btn small ghost" data-clip="${esc(e.detail || "")}" title="Open this clip in Clips">Open clip</button>` : "");
        cls += " " + e.status;
        title = `Detected via ${srcLabel[e.source] || e.source}, ${(e.confidence * 100).toFixed(0)}% confidence`;
      }
      html += `<div class="ev ${cls}" data-fk="${evKey(it)}" data-t="${it.t_ms}" data-i="${idx}" data-p="${esc(itemPlayers(it).join("|"))}" data-k="${itemKey(it)}" data-s="${itemStats(it).join(" ")}" ${it.type === "mine" ? `data-id="${it.id}"` : ""} title="${esc(title)}">
        <span class="t">${clock(it.t_ms - origin)}</span><span class="icw">${itemIcon(it)}</span>
        <span class="what">${itemLabel(it, origin)}${whoBtn}${stTag}</span><span class="acts">${view.live ? "" : acts}</span></div>`;
    });
    el.innerHTML = html + `<div class="now-ind" hidden></div>`;
    updatePlayhead._last = null;
    $$(".ev", el).forEach((row) => {
      row.onclick = async (ev) => {
        const who = ev.target.closest("[data-who]");
        if (who) { ev.stopPropagation(); openWho(row, list[Number(row.dataset.i)]); return; }
        const clip = ev.target.closest("[data-clip]");
        if (clip) { ev.stopPropagation(); location.hash = "#/clips?open=" + encodeURIComponent(clip.dataset.clip); return; }
        const act = ev.target.closest("[data-act]");
        if (act) {
          ev.stopPropagation();
          try { r.view = await invoke("update_event", { sessionId: s.id, eventId: Number(row.dataset.id), action: act.dataset.act }); }
          catch (err) { toast(esc(err)); return; }
          const t = footage?.abs(); if (!drawReport("edit") && t) footage.seek(t, false);
          return;
        }
        const it = list[Number(row.dataset.i)];
        const t = it.type === "mine" && (it.status === "inferred" || it.kind === "clip") && it.range_start_ms ? it.range_start_ms : it.t_ms;
        footage.seek(it.type === "mine" && it.kind === "clip" ? t : t - LEAD(), true);
      };
    });
  }
  // Who-was-it picker: the players it can have been (the other teams; for a
  // death, also yourself: the map, your own explosives). Opening it plays the
  // moment so it can be watched.
  function openWho(row, e) {
    closeWho();
    const m = e.match || s.matches.find((x) => x.events.some((y) => y.id === e.id));
    const me = playerName(m);
    const teams = (m?.lobby?.teams || []).filter((t) => !t.own);
    const isCur = (n) => e.detail === n && !!e.team;
    const pick = (n, slot) => `<button class="wp-p ${isCur(n) ? "cur" : ""}" data-n="${esc(n)}"><i style="background:${teamRgb(slot)}"></i>${esc(n)}</button>`;
    let html = teams.map((t) => `<div class="wp-team"><div class="wp-th" style="color:${teamText(t.slot)}">${esc(t.name || teamLabel(m, t.slot))}</div>${t.players.map((n) => pick(n, t.slot)).join("")}</div>`).join("");
    if (!teams.length) html = `<div class="note" style="padding:8px">No players were read for this round.</div>`;
    const self = e.kind === "death" && me ? `<button class="wp-p wp-self ${isCur(me) ? "cur" : ""}" data-n="${esc(me)}"><i style="background:${teamRgb("blue")}"></i>Myself</button>` : "";
    const auto = e.user_who ? `<button class="wp-auto" data-auto="1">Back to automatic</button>` : "";
    const pop = document.createElement("div");
    pop.className = "who-pop"; pop.id = "who-pop";
    pop.innerHTML = `<div class="wp-head">${e.kind === "elim" ? "Who did you eliminate?" : "Who eliminated you?"}</div><div class="wp-grid">${html}</div>${self || auto ? `<div class="wp-foot">${self}<span class="spacer"></span>${auto}</div>` : ""}`;
    document.body.appendChild(pop);
    const rb = row.getBoundingClientRect(), pw = pop.offsetWidth, ph = pop.offsetHeight;
    pop.style.left = Math.max(8, Math.min(innerWidth - pw - 8, rb.right - pw)) + "px";
    pop.style.top = (rb.bottom + ph + 8 < innerHeight ? rb.bottom + 4 : Math.max(8, rb.top - ph - 4)) + "px";
    row.classList.add("editing");
    pop.onclick = async (ev) => {
      ev.stopPropagation();
      const b = ev.target.closest("[data-n], [data-auto]"); if (!b) return;
      const name = b.dataset.auto ? null : b.dataset.n;
      closeWho();
      try { r.view = await invoke("set_event_who", { sessionId: s.id, eventId: e.id, who: name }); }
      catch (err) { toast(esc(err)); return; }
      const t = footage?.abs(); const playing = footage && !footage.v.paused;
      if (!drawReport("edit") && t != null) footage.seek(t, playing);
    };
    setTimeout(() => document.addEventListener("click", closeWho, { once: true }));
    // It's placed against the row: anything scrolling under it closes it.
    const onScroll = (ev) => { if (!pop.contains(ev.target)) { closeWho(); removeEventListener("scroll", onScroll, true); } };
    addEventListener("scroll", onScroll, true);
    footage.seek(e.t_ms - LEAD(), true);
  }
  function closeWho() { closeWhoPop(); $$("#events .ev.editing").forEach((x) => x.classList.toggle("editing", false)); }
  drawEvents();
  drawTimeline();
  drawBoard();
  markPinned(); drawFilters(); restoreSpot();

  // Post-match scoreboard for the selected round (the last one for the whole
  // game). Hovering a player highlights everything involving them.
  let focus = null;
  function spotlight(attr, val, scroll = true) {
    const on = (el) => attr && (el.dataset[attr] || "").split(" ").includes(val);
    for (const box of [tl, $("#events")]) box.classList.toggle("spot", !!attr);
    for (const el of $$("#tl .mk, #tl .inf, #events .ev")) el.classList.toggle("lit", !!attr && on(el));
    if (attr && scroll) { const first = $("#events .ev.lit"); if (first) revealIn($("#events"), first); }
  }
  function applyFocus() {
    const on = (el) => focus != null && (el.dataset.p || "").split("|").includes(focus);
    tl.classList.toggle("focus", focus != null);
    $("#events").classList.toggle("focus", focus != null);
    for (const el of $$("#tl .mk, #events .ev")) el.classList.toggle("hl", on(el));
  }
  // The round shown in the scoreboard: the selected one, or in "Whole game"
  // the round under the playhead (the last round before playback starts).
  function boardRound(abs) {
    if (r.matchIdx >= 0) return r.matchIdx;
    if (abs == null) return s.matches.length - 1;
    let i = 0;
    s.matches.forEach((m, k) => { if (abs >= m.started_ms - 5000) i = k; });
    return i;
  }
  var boardShown = -1; // var: read by updatePlayhead before this line runs
  // Rounds have different numbers of teams (4 in knockouts, 2 in a final):
  // the panel keeps the height of the largest round so the page doesn't jump.
  var boardMinH = null;
  function drawBoard(abs = footage?.abs?.()) {
    const el = $("#board"); if (!el) return;
    if (boardMinH == null && s.matches.length > 1) {
      boardMinH = 0;
      el.style.minHeight = "";
      s.matches.forEach((_, k) => { paintBoard(k); boardMinH = Math.max(boardMinH, el.offsetHeight); });
    }
    paintBoard(boardRound(abs));
    if (boardMinH) el.style.minHeight = boardMinH + "px";
  }
  function paintBoard(idx) {
    boardShown = idx;
    const m = s.matches[boardShown];
    const el = $("#board");
    if (!m || !m.lobby?.teams?.length) { el.innerHTML = ""; return; }
    const mine = m.events.filter((e) => !gone(e) && e.status !== "inferred" && e.status !== "disputed");
    const vs = (n) => ({ e: mine.filter((e) => e.kind === "elim" && e.detail === n).length, d: mine.filter((e) => e.kind === "death" && e.detail === n).length });
    // Like the in-game scoreboard: your team first, then the rest by cash.
    const teams = [...m.lobby.teams].sort((x, y) => (y.own - x.own) || ((y.cash ?? -1) - (x.cash ?? -1)));
    const teamF = (t) => ({ type: "team", val: t.name || teamLabel(m, t.slot), slot: t.slot, mi: idx, members: [...t.players] });
    const rows = teams.map((t, ti) => {
      // Builds can't change mid-match in Ranked and World Tour, so they're worth showing there.
      const fixedBuilds = /rank|world tour|cashout/i.test(s.mode || "") && !/quick/i.test(s.mode || "");
      const head = `<tr class="bt ${filterOn(teamF(t)) ? "picked" : ""}" data-fk="t:${esc(t.name || t.slot)}" data-ti="${ti}" title="Click to step through everything involving this team. Right-click for only this team" style="--tc:${teamRgb(t.slot)}"><td colspan="9"><b style="color:${teamText(t.slot)}">${esc(t.name || teamLabel(m, t.slot))}</b>${t.own ? ' <span class="note">your team</span>' : ""}<span class="bt-r">${t.cash != null ? money(t.cash) : ""}</span></td></tr>`;
      const ps = t.players.map((n) => {
        const p = m.lobby.players.find((x) => x.name === n) || {}; const st = p.stats || {};
        // On the scoreboard, an unread cell is a 0 (lone zeros are often
        // missed); "—" only means the player was never on a scoreboard read.
        const v = (x) => (x == null ? (p.stats ? 0 : "—") : x);
        const c = vs(n);
        const relOn = (kind) => filterOn({ type: "vs", kind, val: n }) ? " on" : "";
        const rel = p.is_player ? "" : `${c.e ? `<span class="rel${relOn("elim")}" data-vs="elim" title="You eliminated them ${c.e}×. Click to step through these, right-click for only these">${tIcon("elim", t.slot)}${c.e}</span>` : ""}${c.d ? `<span class="rel${relOn("death")}" data-vs="death" title="They eliminated you ${c.d}×. Click to step through these, right-click for only these">${tIcon("death", t.slot)}${c.d}</span>` : ""}`;
        const picked = filterOn({ type: "player", val: n });
        const flags = `${p.left_ms ? `<span class="st removed">left ${clock(p.left_ms - m.started_ms)}</span>` : ""}${p.joined_ms ? `<span class="st inferred">joined ${clock(p.joined_ms - m.started_ms)}</span>` : ""}`;
        return `<tr class="bp ${p.is_player ? "you" : ""} ${picked ? "picked" : ""} ${p.left_ms ? "gone" : ""}" data-fk="p:${esc(n)}" data-p="${esc(n)}" title="Click to step through everything involving ${esc(n)}. Right-click for only them" style="--tc:${teamRgb(t.slot)}"><td class="nm">${fixedBuilds && p.build ? `<span class="bld" title="${{ L: "Light", M: "Medium", H: "Heavy" }[p.build]}">${p.build}</span>` : ""}${nameHtml(n, t.slot)}${p.is_player ? ' <span class="note">you</span>' : ""} ${flags}</td><td class="rl">${rel}</td><td>${v(st.elims)}</td><td>${v(st.assists)}</td><td>${v(st.deaths)}</td><td>${v(st.revives)}</td><td>${v(st.combat)}</td><td>${v(st.support)}</td><td>${v(st.objective)}</td></tr>`;
      }).join("");
      return head + ps;
    }).join("");
    el.innerHTML = `<div class="panel board"><div class="row"><h2 style="margin:0">Scoreboard</h2><span class="note">${s.matches.length > 1 ? esc(m.label) + " · " : ""}${m.map ? esc(m.map) : ""}</span></div>
      <table class="stats compact sb"><colgroup><col class="c-nm"><col class="c-vs"><col span="4" class="c-n"><col span="3" class="c-s"></colgroup><thead><tr><th>Player</th><th title="Your elims on / deaths to this player">You vs</th><th>E</th><th>A</th><th>D</th><th>R</th><th>Combat</th><th>Support</th><th>Objective</th></tr></thead><tbody>${rows}</tbody></table></div>`;
    $$(".bp", el).forEach((row) => {
      row.onmouseenter = () => { focus = row.dataset.p; row.classList.add("on"); applyFocus(); };
      row.onmouseleave = () => { focus = null; row.classList.remove("on"); applyFocus(); };
      const pick = (ev) => {
        const vs = ev.target.closest("[data-vs]");
        return vs ? { type: "vs", kind: vs.dataset.vs, val: row.dataset.p } : { type: "player", val: row.dataset.p };
      };
      row.onclick = (ev) => toggleFilter(pick(ev));
      row.oncontextmenu = (ev) => { ev.preventDefault(); soloFilter(pick(ev)); };
    });
    $$(".bt", el).forEach((row) => {
      const f = teamF(teams[Number(row.dataset.ti)]);
      row.onmouseenter = () => { for (const r2 of $$(".bp", el)) if (f.members.includes(r2.dataset.p)) r2.classList.add("on"); };
      row.onmouseleave = () => { for (const r2 of $$(".bp.on", el)) r2.classList.remove("on"); };
      row.onclick = () => toggleFilter(f);
      row.oncontextmenu = (ev) => { ev.preventDefault(); soloFilter(f); };
    });
  }

  const jumpEvent = (dir, kind) => {
    const cur = footage.abs() ?? a;
    // Only what's showing on the timeline (legend toggles apply). A missed
    // band jumps to the start of its window.
    const at = (e) => (e.type === "mine" && e.status === "inferred" && e.range_start_ms ? e.range_start_ms : e.t_ms);
    const list = (kind ? rangeItems("key").filter((e) => e.kind === kind) : items().filter((it) => legendOn(itemKey(it)) && passes(it)))
      .filter((e) => !gone(e))
      .sort((x, y) => at(x) - at(y));
    const target = dir > 0 ? list.find((e) => at(e) - LEAD() > cur + 800) : [...list].reverse().find((e) => at(e) - LEAD() < cur - 1500);
    if (target) footage.seek(at(target) - LEAD(), true);
  };
  $("#b-play").onclick = () => { if (footage.cur < 0) footage.seek(origin - 5000, true); else footage.toggle(); };
  $("#b-next").onclick = () => jumpEvent(1);
  $("#b-prev").onclick = () => jumpEvent(-1);
  // Speed: a small menu above the button.
  const setSpeed = (x) => {
    video.playbackRate = x; $("#speed").textContent = `${x}x`; $("#speed").classList.toggle("on", x !== 1);
    $$("#speed-menu button").forEach((b) => b.classList.toggle("active", Number(b.dataset.v) === x));
  };
  setSpeed(video.playbackRate || 1);
  $("#speed").onclick = (ev) => { ev.stopPropagation(); $("#add-menu").hidden = true; $("#speed-menu").hidden = !$("#speed-menu").hidden; };
  $$("#speed-menu button").forEach((b) => (b.onclick = (ev) => { ev.stopPropagation(); setSpeed(Number(b.dataset.v)); $("#speed-menu").hidden = true; }));
  // Click the video to play/pause (single click waits briefly so a double
  // click can mean fullscreen instead).
  let clickTimer = null;
  const flash = (txt) => { const f = $("#flash"); f.innerHTML = txt; f.hidden = false; f.classList.remove("go"); void f.offsetWidth; f.classList.add("go"); clearTimeout(flash._t); flash._t = setTimeout(() => (f.hidden = true), 600); };
  $("#player").onclick = (ev) => {
    if (ev.detail > 1) return;
    clearTimeout(clickTimer);
    clickTimer = setTimeout(() => { $("#b-play").click(); flash(video.paused ? ICON.pause : ICON.play); }, 220);
  };
  $("#player").ondblclick = () => { clearTimeout(clickTimer); toggleFullscreen(); };
  $("#b-fs").onclick = () => toggleFullscreen();
  $("#b-fs").innerHTML = document.fullscreenElement ? ICON.fsExit : ICON.fs;
  // Fullscreen: the timeline and controls float over the video and fade out
  // after a moment without the mouse moving (while playing).
  {
    const stage = $(".stage"); let idleT = null;
    const wake = () => {
      stage.classList.remove("idle"); clearTimeout(idleT);
      idleT = setTimeout(() => { if (document.fullscreenElement === stage && !video.paused && !stage.querySelector(".hud:hover")) stage.classList.add("idle"); }, 2500);
    };
    stage.addEventListener("mousemove", wake);
    video.addEventListener("pause", wake);
    video.addEventListener("play", wake);
    video._off = () => { video.removeEventListener("pause", wake); video.removeEventListener("play", wake); clearTimeout(idleT); };
  }
  const addAt = async (kind) => {
    const t = footage.abs(); if (t == null) { toast("Start playback first, then add at the playhead."); return; }
    try { r.view = await invoke("add_event", { sessionId: s.id, tMs: Math.round(t), kind }); } catch (err) { toast(esc(err)); return; }
    if (!drawReport("edit")) footage.seek(t, false);
  };
  $("#b-add").onclick = (ev) => { ev.stopPropagation(); $("#speed-menu").hidden = true; $("#add-menu").hidden = !$("#add-menu").hidden; };
  for (const [id, kind] of [["#a-elim", "elim"], ["#a-death", "death"], ["#a-mark", "bookmark"]]) $(id).onclick = (ev) => { ev.stopPropagation(); $("#add-menu").hidden = true; addAt(kind); };
  $$(".chip[data-m]").forEach((c) => (c.onclick = () => { const i = Number(c.dataset.m); if (i === r.matchIdx) return; r.matchIdx = i; drawReport("round"); }));
  const redraw = () => { const cap = Motion.capture("#events"); drawEvents(); drawTimeline(); applyFocus(); Motion.flip(cap); };
  $$(".chip[data-f]").forEach((c) => (c.onclick = () => { r.filter = c.dataset.f; $$(".chip[data-f]").forEach((x) => x.classList.toggle("active", x === c)); redraw(); }));
  $("#view-menu-btn").onclick = (ev) => { ev.stopPropagation(); $("#view-menu").hidden = !$("#view-menu").hidden; };
  $("#view-menu").onclick = (ev) => ev.stopPropagation();
  document.addEventListener("click", () => { for (const id of ["#view-menu", "#speed-menu", "#add-menu"]) { const m = $(id); if (m) m.hidden = true; } });
  $("#pref-showall").onchange = (ev) => { viewPrefs.set("showAll", ev.target.checked); redraw(); };

  document.onkeydown = (e) => {
    if (e.target.matches("input, select, textarea")) return;
    const step = e.shiftKey ? 1000 : 5000;
    const speeds = [0.5, 1, 1.5, 2];
    switch (e.key) {
      case " ": e.preventDefault(); $("#b-play").click(); break;
      case "ArrowRight": e.preventDefault(); footage.seek((footage.abs() ?? a) + step); break;
      case "ArrowLeft": e.preventDefault(); footage.seek((footage.abs() ?? a) - step); break;
      case "n": case "N": jumpEvent(1); break;
      case "p": case "P": jumpEvent(-1); break;
      case "e": case "E": jumpEvent(1, "elim"); break;
      case "d": case "D": jumpEvent(1, "death"); break;
      case "f": case "F": toggleFullscreen(); break;
      case "m": case "M": $("#b-mute").click(); break;
      case "]": case "[": {
        let i = speeds.indexOf(video.playbackRate); i = Math.max(0, Math.min(speeds.length - 1, i + (e.key === "]" ? 1 : -1)));
        setSpeed(speeds[i]); break;
      }
    }
  };

  // Initial position: start of the selected range (or first event). A kept
  // player stays put unless the new round doesn't include where it is.
  if (keep) {
    const t = footage.abs();
    if (hint === "round" && (t == null || t < a || t > b)) footage.seek(origin - 5000, !video.paused);
    else if (t != null) updatePlayhead(t);
  } else if (view.chunks.some((c) => c.exists)) footage.seek(origin - 5000, false);
  else gap.hidden = false, gap.textContent = view.session.footage_deleted ? "Footage for this game was removed. Stats are still here." : "No footage was recorded for this game.";
}

function lobbyPanel(s) {
  const blocks = s.matches.filter((m) => m.lobby && m.lobby.teams && m.lobby.teams.length).map((m) => {
    const teams = m.lobby.teams.map((t) => {
      const players = t.players.map((n) => {
        const p = m.lobby.players.find((x) => x.name === n) || {};
        const st = p.stats || {};
        const v = (x) => (x == null ? (p.stats ? 0 : "—") : x);
        const badges = `${p.left_ms ? `<span class="st removed" title="Left at ${clock(p.left_ms - m.started_ms)}">left ${clock(p.left_ms - m.started_ms)}</span>` : ""}${p.joined_ms ? `<span class="st inferred" title="Joined at ${clock(p.joined_ms - m.started_ms)}">joined ${clock(p.joined_ms - m.started_ms)}</span>` : ""}${p.confirmed ? "" : `<span class="st" title="Only seen in the killfeed so far">unconfirmed</span>`}`;
        return `<tr><td style="text-align:left">${nameHtml(n, t.slot)}${p.is_player ? ' <span class="note">(you)</span>' : ""} ${badges}</td><td>${v(st.elims)}</td><td>${v(st.assists)}</td><td>${v(st.deaths)}</td><td>${v(st.revives)}</td><td>${v(st.combat)}</td><td>${v(st.support)}</td><td>${v(st.objective)}</td></tr>`;
      }).join("");
      return `<div class="team-card" style="border-left-color:${teamRgb(t.slot)}">
        <div class="row"><b style="color:${teamText(t.slot)}">${esc(t.name || teamLabel(m, t.slot))}</b>${t.own ? '<span class="note">your team</span>' : ""}<span class="spacer"></span>
          <span class="note">${t.cash != null ? money(t.cash) + " · " : ""}${t.kills} kills · ${t.deaths} deaths · ${t.wipes} wipe${t.wipes === 1 ? "" : "s"}</span></div>
        <table class="stats compact"><thead><tr><th>Player</th><th>E</th><th>A</th><th>D</th><th>R</th><th>Combat</th><th>Support</th><th>Objective</th></tr></thead><tbody>${players}</tbody></table>
      </div>`;
    }).join("");
    return `${s.matches.length > 1 ? `<div class="note" style="margin:6px 0">${esc(m.label)}</div>` : ""}<div class="teams-grid">${teams}</div>`;
  }).join("");
  if (!blocks) return "";
  return `<div class="panel"><h2>Lobby</h2>${blocks}</div>`;
}

// The whole team's tournament stats (the game's TEAM PERFORMANCE tab, or the
// scoreboards when that was never opened): your row bold, the team's best in
// each stat in gold, a total row. Career figures are in the name's tooltip.
function teamPanel(s) {
  const T = ReportExport.model(s).team;
  if (!T) return "";
  const n = (v) => (v == null ? "—" : fmt(v));
  const cells = (st, best) => ReportExport.TEAM_COLS.map(([, k]) => `<td class="${best?.has(k) ? "best" : ""}">${n(st[k])}</td>`).join("");
  const rows = T.rows.map((r) => {
    const c = r.career, tip = [r.level != null ? `Level ${r.level}` : "", c.wins != null ? `${fmt(c.wins)} wins` : "", c.elims != null ? `${fmt(c.elims)} eliminations` : "", c.revives != null ? `${fmt(c.revives)} revives` : ""].filter(Boolean);
    const sub = [r.tag, r.level != null ? `Lv ${r.level}` : ""].filter(Boolean).join(" · ");
    return `<tr class="${r.own ? "own" : ""}"><td title="${esc(tip.length > 1 ? tip[0] + " · career: " + tip.slice(1).join(", ") : tip.join(""))}">${esc(r.name)}${sub ? `<small>${esc(sub)}</small>` : ""}</td>${cells(r.stats, r.best)}</tr>`;
  }).join("");
  return `<div class="panel"><h2>Team${T.scoreboard ? ` <span class="note">from scoreboard</span>` : ""}</h2>
    <table class="stats team"><thead><tr><th>Player</th>${ReportExport.TEAM_COLS.map(([h]) => `<th>${h}</th>`).join("")}</tr></thead>
    <tbody>${rows}<tr class="total"><td>Team total</td>${cells(T.total)}</tr></tbody></table></div>`;
}

function drawStats() {
  const s = state.report.view.session; const body = $("#tab-body");
  const rows = s.matches.map((m) => {
    const st = m.stats; const dur = m.ended_ms ? clock(m.ended_ms - m.started_ms) : "—";
    const res = { victory: "Won", out: "Out", advance: "Advanced", generic: "Ended" }[m.end_kind] || "—";
    return `<tr><td>${esc(m.label)}</td><td>${res}</td><td>${dur}</td><td class="e">${st.elims}</td><td class="d">${st.deaths}</td><td>${st.assists}</td><td>${st.revives}</td><td>${kd(st.elims, st.deaths)}</td>
      <td>${st.combat ?? "—"}</td><td>${st.support ?? "—"}</td><td>${st.objective ?? "—"}</td><td>${money(st.team_cash)}</td><td>${st.calibrated ? st.scoreboard_reads : "—"}</td></tr>`;
  }).join("");
  const t = s.totals;
  const mini = (m) => {
    const end = m.ended_ms ?? (m.events.length ? m.events[m.events.length - 1].t_ms : m.started_ms + 1);
    const span = Math.max(1, end - m.started_ms); const x = (tt) => (((tt - m.started_ms) / span) * 1000).toFixed(1);
    const marks = m.events.filter((e) => !gone(e) && e.status !== "disputed").map((e) => {
      const jump = `class="jump" data-t="${e.status === "inferred" ? e.range_start_ms ?? e.t_ms : e.t_ms}"`;
      const tip = `<title>${clock(e.t_ms - m.started_ms)} ${esc(e.kind)}${e.detail && e.team ? " · " + esc(e.detail) : ""}</title>`;
      if (e.status === "inferred") return `<rect ${jump} x="${x(e.range_start_ms ?? e.t_ms)}" y="${e.kind === "elim" ? 4 : 22}" width="${Math.max(3, x(e.t_ms) - x(e.range_start_ms ?? e.t_ms))}" height="6" fill="var(--inferred)" opacity=".45">${tip}</rect>`;
      // A wider invisible strip around each mark makes it easy to hit.
      if (e.kind === "elim") return `<g ${jump}>${tip}<rect x="${x(e.t_ms) - 6}" y="0" width="16" height="16" fill="transparent"/><rect x="${x(e.t_ms)}" y="2" width="4" height="12" rx="1" fill="var(--elim)"/></g>`;
      if (e.kind === "death") return `<g ${jump}>${tip}<rect x="${x(e.t_ms) - 6}" y="18" width="16" height="16" fill="transparent"/><rect x="${x(e.t_ms)}" y="20" width="4" height="12" rx="1" fill="var(--death)"/></g>`;
      return "";
    }).join("");
    return `<svg class="mini" viewBox="0 0 1004 34" preserveAspectRatio="none"><rect x="0" y="16" width="1004" height="2" fill="var(--line-2)"/>${marks}</svg>`;
  };
  body.innerHTML = `<div class="stack">
    <div class="panel"><table class="stats">
      <thead><tr><th>Round</th><th>Result</th><th>Length</th><th>Elims</th><th>Deaths</th><th>Assists</th><th>Revives</th><th>K/D</th><th>Combat</th><th>Support</th><th>Objective</th><th>Team cash</th><th>Scoreboard</th></tr></thead>
      <tbody>${rows}<tr class="total"><td>Game</td><td></td><td>${s.ended_ms ? clock(s.ended_ms - s.started_ms) : ""}</td><td class="e">${t.elims}</td><td class="d">${t.deaths}</td><td>${t.assists}</td><td>${t.revives}</td><td>${kd(t.elims, t.deaths)}</td><td>${t.combat ?? "—"}</td><td>${t.support ?? "—"}</td><td>${t.objective ?? "—"}</td><td>${money(t.team_cash)}</td><td>${t.scoreboard_reads || "—"}</td></tr></tbody>
    </table></div>
    <div class="panel"><h2>Timeline</h2>
      ${s.matches.map((m) => `<div style="margin-bottom:12px"><div class="row note"><b style="color:var(--text)">${esc(m.label)}</b><span class="spacer"></span><span>${clock(0)}</span>–<span>${m.ended_ms ? clock(m.ended_ms - m.started_ms) : "…"}</span></div>${mini(m)}</div>`).join("")}
      <div class="legend"><span><i style="background:var(--elim)"></i>Elim (top)</span><span><i style="background:var(--death)"></i>Death (bottom)</span><span><i style="background:var(--inferred)"></i>Missed by detection</span></div>
    </div>
    ${teamPanel(s)}
    ${seedPanel(s)}
    ${lobbyPanel(s)}
    <div class="panel"><h2>How these numbers were worked out</h2>
      ${s.notes?.length ? `<ul class="note">${s.notes.map((n) => `<li>${esc(n)}</li>`).join("")}</ul>` : ""}
    </div>
    <div class="panel"><h2>Event log</h2><table class="stats"><thead><tr><th>Round</th><th>Time</th><th>Event</th><th>Detail</th><th>Source</th><th>Confidence</th><th>Status</th></tr></thead><tbody>
      ${s.matches.flatMap((m) => m.events.map((e) => `<tr class="jump" data-t="${e.status === "inferred" ? e.range_start_ms ?? e.t_ms : e.t_ms}"><td>${esc(m.label)}</td><td>${clock(e.t_ms - m.started_ms)}</td><td>${esc(e.kind)}</td><td style="text-align:left">${esc(e.detail || "")}</td><td>${esc(srcLabel[e.source] || e.source)}</td><td>${(e.confidence * 100).toFixed(0)}%</td><td>${esc(e.status)}</td></tr>`)).join("") || `<tr><td colspan="7" class="note">No events.</td></tr>`}
    </tbody></table></div>
  </div>`;
  // Timeline marks and log rows open the replay at that moment.
  $$(".jump", body).forEach((el) => (el.onclick = () => {
    const t = Number(el.dataset.t), r = state.report;
    if (r.matchIdx >= 0) { let i = 0; s.matches.forEach((m, k) => { if (t >= m.started_ms - 5000) i = k; }); r.matchIdx = i; }
    r.tab = "replay"; drawReport();
    footage?.seek(t - LEAD(), true);
  }));
}

// ------------------------------------------------------------- settings
// ------------------------------------------------------------- ranked dashboard
async function renderRanked() {
  const app = $("#app");
  const slow = setTimeout(() => setPage(`<div class="page stack"><div class="empty">Loading…</div></div>`), 400);
  const hist = await loadRanked();
  clearTimeout(slow);
  const rs = currentRs();
  if (rs == null) {
    setPage(`<div class="page stack"><div class="row"><a class="btn ghost" href="#/">← Games</a><h1 style="margin:0 0 0 12px">Ranked</h1></div><div class="empty">No ranked games yet.</div></div>`);
    return;
  }
  const pts = hist.map((e) => ({ e, v: rsAfter(e) })).filter((p) => p.v != null);
  const draw = (top) => {
    const first = !app.querySelector(".ranked-page");
    const pageCap = first && app.firstElementChild ? Motion.capture(app) : null, was = document.querySelector("main").scrollTop;
    teardownReport();
    app.innerHTML = `<div class="page stack ranked-page">
      <div class="row"><a class="btn ghost" href="#/">← Games</a><h1 style="margin:0 0 0 12px">Ranked</h1></div>
      <div class="panel rank-hero">${rankWidget(rs, { top, size: "big" })}</div>
      <div class="panel"><div class="row rchart-head"><h2>Rank score</h2><span class="spacer"></span>
        <div class="seg small" id="rs-scale" role="radiogroup" aria-label="Graph scale">${[["fit", "Fit"], ["full", "Full ladder"]].map(([k, l]) => `<button type="button" data-k="${k}" role="radio" aria-checked="${(k === "full") === viewPrefs.get("rsFull")}" class="${(k === "full") === viewPrefs.get("rsFull") ? "active" : ""}">${l}</button>`).join("")}</div></div>
        <div class="rchart" id="rchart"></div></div>
      <div class="panel"><h2>Ranked games</h2>
        <table class="stats rtable"><thead><tr><th>When</th><th>Map</th><th>Placement</th><th>Change</th><th>Rank score</th></tr></thead><tbody>
        ${[...hist].reverse().map((e) => { const w = when(e.started_ms); const a = rsAfter(e); const cls = (e.total ?? 0) >= 0 ? "up" : "down";
          return `<tr class="${e.has_report ? "link" : ""}" data-id="${esc(e.id)}"><td>${w.day}, ${w.time}</td><td>${esc(e.map || "Unknown map")}</td><td>${e.placement ? `<span class="badge place ${e.placement === 1 ? "first" : ""}">${placeShort(e.placement)}</span>` : "—"}</td>
            <td>${e.total != null ? `<span class="rs ${cls}" title="${e.base != null ? `Base ${signed(e.base)}` : ""}${e.perf_bonus != null ? ` · Performance ${signed(e.perf_bonus)}` : ""}">${signed(e.total)}</span>` : "—"}</td>
            <td>${a != null ? `${fmt(a)} <span class="note">${esc(rankNameAt(a, top))}</span>` : "—"}</td></tr>`; }).join("")}
        </tbody></table></div></div>`;
    if (first) { document.querySelector("main").scrollTop = 0; if (pageCap) Motion.crossfade(pageCap, { opaque: true }); else Motion.enter(app.firstElementChild); }
    $$(".rtable tr.link").forEach((tr) => (tr.onclick = () => (location.hash = "#/game/" + encodeURIComponent(tr.dataset.id))));
    drawRankChart($("#rchart"), pts, top);
    $$("#rs-scale button").forEach((b) => (b.onclick = () => {
      viewPrefs.set("rsFull", b.dataset.k === "full");
      $$("#rs-scale button").forEach((x) => { x.classList.toggle("active", x === b); x.setAttribute("aria-checked", String(x === b)); });
      { const cap = Motion.capture("#rchart"); drawRankChart($("#rchart"), pts, top); Motion.crossfade(cap); }
    }));
  };
  draw(null);
  if (rs >= 19 * DIV) { const top = await top500(rs); if (top && location.hash.startsWith("#/ranked")) draw(top); }
}

// RS over ranked games: one series, so no legend. Left axis: rank score on
// round steps; right edge: division boundaries. "Fit" zooms to the games,
// "Full" shows the whole ladder from 0. Solid line where one game led
// straight into the next; dotted where RS changed between recorded games;
// hollow points where the RS after a game was worked out, not read.
function drawRankChart(el, pts, top = null) {
  if (!el) return;
  if (pts.length < 2) { el.innerHTML = `<div class="empty" style="border:0">The graph appears after two ranked games.</div>`; return; }
  const full = viewPrefs.get("rsFull");
  const W = Math.max(480, el.clientWidth), H = 300, L = 58, R = 84, T = 14, B = 30;
  const vs = pts.map((p) => p.v);
  const dataLo = Math.min(...vs), dataHi = Math.max(...vs);
  // Round steps for the left axis, about five of them.
  const niceStep = (span) => [100, 250, 500, 1000, 2500, 5000, 10000].find((s) => span / s <= 6) || 10000;
  let lo, hi, step;
  if (full) {
    lo = 0; hi = Math.max(20 * DIV, Math.ceil(dataHi / DIV) * DIV); step = 5000;
  } else {
    const pad = Math.max(150, (dataHi - dataLo) * 0.12);
    step = niceStep(dataHi - dataLo + 2 * pad);
    lo = Math.max(0, Math.floor((dataLo - pad) / step) * step);
    hi = Math.ceil((dataHi + pad) / step) * step;
  }
  const x = (i) => L + (i * (W - L - R)) / (pts.length - 1);
  const y = (v) => T + (1 - (v - lo) / (hi - lo)) * (H - T - B);
  const px = (n) => n.toFixed(1);

  // Tier bands (Bronze, Silver, ...) as faint alternating backgrounds.
  let bands = "";
  for (let t = 0; t < 5; t++) {
    const a = t * 4 * DIV, b = (t + 1) * 4 * DIV;
    if (b <= lo || a >= hi || t % 2 === 0) continue;
    bands += `<rect x="${L}" width="${W - L - R}" y="${px(y(Math.min(b, hi)))}" height="${px(y(Math.max(a, lo)) - y(Math.min(b, hi)))}" class="band"/>`;
  }
  // Left axis: round rank-score steps.
  let axis = "";
  for (let v = lo; v <= hi + 1; v += step) {
    axis += `<line x1="${L}" x2="${W - R}" y1="${px(y(v))}" y2="${px(y(v))}" class="g"/><text x="${L - 8}" y="${px(y(v) + 4)}" class="gl" text-anchor="end">${fmt(v)}</text>`;
  }
  // Right edge: division boundaries, labelled where there's room.
  let divs = "";
  const room = (H - T - B) / ((hi - lo) / DIV);
  // Diamond 1 has no upper division: above it only the live Ruby cutoff.
  for (let d = Math.ceil(lo / DIV) * DIV; d < hi && d <= 19 * DIV; d += DIV) {
    const r = rankAt(d), tierStart = r.div === 4;
    if (!tierStart && room < 14) continue;
    divs += `<line x1="${W - R}" x2="${W - R + 6}" y1="${px(y(d))}" y2="${px(y(d))}" class="tick"/><line x1="${L}" x2="${W - R}" y1="${px(y(d))}" y2="${px(y(d))}" class="${tierStart ? "dv major" : "dv"}"/><text x="${W - R + 10}" y="${px(y(d) + 4)}" class="gl dl">${esc(r.name)}</text>`;
  }
  if (top?.cutoff != null && top.cutoff > lo && top.cutoff < hi) {
    const c = top.cutoff;
    divs += `<line x1="${W - R}" x2="${W - R + 6}" y1="${px(y(c))}" y2="${px(y(c))}" class="tick"/><line x1="${L}" x2="${W - R}" y1="${px(y(c))}" y2="${px(y(c))}" class="dv major"/><text x="${W - R + 10}" y="${px(y(c) + 4)}" class="gl dl"><title>Top 500 cutoff, ${fmt(c)} RS</title>Ruby</text>`;
  }
  // The line: one segment per pair of games.
  const before = (p) => p.e.rs_before;
  let segs = "";
  for (let i = 1; i < pts.length; i++) {
    const a = pts[i - 1], b = pts[i];
    const joined = before(b) == null || Math.abs(before(b) - a.v) <= 1;
    const cls = b.v >= a.v ? "up" : "down";
    segs += `<line x1="${px(x(i - 1))}" y1="${px(y(a.v))}" x2="${px(x(i))}" y2="${px(y(b.v))}" class="ln ${cls} ${joined ? "" : "gap"}"/>`;
  }
  // Filled area under the line (fades out, so a zoomed axis doesn't read as magnitude).
  const area = `M${px(x(0))},${px(y(pts[0].v))}` + pts.slice(1).map((p, i) => `L${px(x(i + 1))},${px(y(p.v))}`).join("") + `L${px(x(pts.length - 1))},${px(H - B)}L${px(x(0))},${px(H - B)}Z`;
  // Where you are now.
  const now = pts[pts.length - 1].v;
  const nowLine = `<line x1="${L}" x2="${W - R}" y1="${px(y(now))}" y2="${px(y(now))}" class="now"/>`;
  const dots = pts.map((p, i) => {
    const gain = (p.e.total ?? 0) >= 0;
    const read = p.e.rs_after != null;
    return `<circle cx="${px(x(i))}" cy="${px(y(p.v))}" r="4" class="pt ${gain ? "up" : "down"} ${read ? "" : "est"}"/>`;
  }).join("");
  // Bottom axis: dates, first, last and a few between.
  const every = Math.max(1, Math.ceil(pts.length / 6));
  let xl = `<line x1="${L}" x2="${W - R}" y1="${H - B}" y2="${H - B}" class="axis"/>`;
  let lastLbl = "";
  pts.forEach((p, i) => {
    if (i % every === 0 || i === pts.length - 1) {
      const lbl = new Date(p.e.started_ms).toLocaleDateString(undefined, { day: "numeric", month: "short" });
      xl += `<line x1="${px(x(i))}" x2="${px(x(i))}" y1="${H - B}" y2="${H - B + 4}" class="tick"/>`;
      if (lbl !== lastLbl) xl += `<text x="${px(x(i))}" y="${H - 9}" class="gl" text-anchor="${i === pts.length - 1 ? "end" : i === 0 ? "start" : "middle"}">${lbl}</text>`;
      lastLbl = lbl;
    }
  });
  el.innerHTML = `<svg viewBox="0 0 ${W} ${H}" width="100%" height="${H}" class="rsvg" role="img" aria-label="Rank score after each ranked game">
    <defs><linearGradient id="rsfill" x1="0" x2="0" y1="0" y2="1"><stop offset="0" stop-color="var(--rs-gain)" stop-opacity="${full ? 0.22 : 0.16}"/><stop offset="1" stop-color="var(--rs-gain)" stop-opacity="0"/></linearGradient></defs>
    ${bands}${axis}${divs}<path d="${area}" fill="url(#rsfill)"/>${nowLine}${segs}${dots}${xl}
    <line class="xh" y1="${T}" y2="${H - B}" x1="0" x2="0" visibility="hidden"/><circle class="hp" r="6" visibility="hidden"/></svg><div class="rtip" hidden></div>`;
  const svg = el.querySelector("svg"), tip = el.querySelector(".rtip"), xh = svg.querySelector(".xh"), hp = svg.querySelector(".hp");
  svg.onmousemove = (ev) => {
    const bx = svg.getBoundingClientRect(); const mx = ((ev.clientX - bx.left) / bx.width) * W;
    let best = 0; pts.forEach((p, i) => { if (Math.abs(x(i) - mx) < Math.abs(x(best) - mx)) best = i; });
    const p = pts[best], cx = x(best), cy = y(p.v);
    xh.setAttribute("x1", cx); xh.setAttribute("x2", cx); xh.setAttribute("visibility", "visible");
    hp.setAttribute("cx", cx); hp.setAttribute("cy", cy); hp.setAttribute("visibility", "visible");
    const w = when(p.e.started_ms);
    const prev = best > 0 ? pts[best - 1].v : null;
    const between = prev != null && p.e.rs_before != null && Math.abs(p.e.rs_before - prev) > 1 ? `<br><span class="note">${signed(p.e.rs_before - prev)} between games</span>` : "";
    tip.innerHTML = `<b>${fmt(p.v)} RS</b> <span class="note">${esc(rankNameAt(p.v, top))}${p.e.rs_after == null ? " · worked out" : ""}</span><br>${w.day}, ${w.time}<br>${esc(p.e.map || "Unknown map")}${p.e.placement ? ` · ${placeShort(p.e.placement)}` : ""}${p.e.total != null ? ` · <span class="rs ${p.e.total >= 0 ? "up" : "down"}">${signed(p.e.total)}</span>` : ""}${between}`;
    tip.hidden = false;
    const left = (cx / W) * bx.width;
    tip.style.left = Math.min(bx.width - tip.offsetWidth - 4, Math.max(4, left + 12)) + "px";
    tip.style.top = Math.max(4, (cy / H) * bx.height - tip.offsetHeight - 10) + "px";
  };
  svg.onmouseleave = () => { tip.hidden = true; xh.setAttribute("visibility", "hidden"); hp.setAttribute("visibility", "hidden"); };
  svg.onclick = () => { const vis = !tip.hidden; if (vis) { /* nearest point's game */ } };
  clearTimeout(drawRankChart._t);
  window.onresize = () => { clearTimeout(drawRankChart._t); drawRankChart._t = setTimeout(() => { if (document.body.contains(el)) drawRankChart(el, pts); }, 150); };
}

// The default device, the microphones present, and the chosen one even while
// it's unplugged (by the name it had when chosen).
function micOptions(list, chosen, chosenName) {
  const opts = [["", "Default"], ...list.map((d) => [d.id, d.name])];
  if (chosen && !list.some((d) => d.id === chosen)) opts.push([chosen, chosenName || chosen]);
  return opts.map(([id, name]) => `<option value="${esc(id)}" ${id === (chosen || "") ? "selected" : ""}>${esc(name)}</option>`).join("");
}

// Settings: one column of numbered sections with a sticky index that follows
// the scroll. Every change saves at once (text and number fields when they're
// committed, so a half-typed storage limit never deletes footage). Controls
// that depend on a toggle sit nested under it and fold away when it's off.
const QUALITIES = [["low", "Low", "720p30", 1.2], ["medium", "Medium", "900p30", 2.3], ["high", "High", "1080p60", 4.5], ["max", "Max", "1440p120", 18]];
const SET_ICONS = {
  play: `<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M8 5.5v13l10-6.5z" fill="currentColor" stroke="none"/></svg>`,
  stop: `<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><rect x="7" y="7" width="10" height="10" rx="1.5" fill="currentColor" stroke="none"/></svg>`,
  chev: `<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M9 6l6 6-6 6"/></svg>`,
  check: `<svg viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12.5l4.5 4.5L19 7.5"/></svg>`,
};

// The clip key in Settings (Linux, Hyprland): the app writes a bind file and
// reloads Hyprland (linux/hotkey.rs). `save` stores the setting afterwards.
let clipFbFlush = null; // set while a typed fallback waits to apply
async function clipKeyUi(save) {
  const ctl = $("#hk-ctl"), fbRow = $(".hk-fb"), fb = $("#f-clipfb");
  fbRow.hidden = true;
  let st;
  try { st = await invoke("hotkey_status"); } catch (e) { ctl.textContent = String(e); return; }
  if (!document.body.contains(ctl)) return;
  const note = (html) => { ctl.innerHTML = `<span class="hk-note">${html}</span>`; };
  if (!st.hyprland) return note(`Not running under Hyprland. Bind <code class="bind-line">finals-replay-clip</code> to a key in your compositor instead.`);
  if (!st.lua_config) return note(`This needs a Lua Hyprland config (hyprland.lua). Bind <code class="bind-line">finals-replay-clip</code> to a key yourself.`);
  fbRow.hidden = false;
  const cur = () => state.settings.clip_key || "F8";

  // Warns when another binding has the key, then writes and reloads.
  async function apply(key, fallback, installLoader) {
    if (installLoader || key !== cur()) {
      let other = null;
      try { other = await invoke("hotkey_conflict", { key }); } catch { /* hyprctl missing: applying reports it */ }
      if (other) {
        const pick = await askChoice({ title: "That key is already bound", body: `${key} already runs "${other}" in Hyprland. If you continue, both run when you press it.`, choices: [{ id: "go", label: "Use it anyway", primary: true }] });
        if (!pick) return false;
      }
    }
    try { await invoke("hotkey_apply", { key, fallback, installLoader }); }
    catch (e) { apply.err = String(e); toast(`Hyprland reported a problem, so nothing was changed: ${esc(e)}`, 15000); return false; }
    state.settings = { ...state.settings, clip_key: key, clip_fallback: fallback };
    await save();
    st.loader = true;
    draw();
    toast(`Clip key is ${esc(key)}`);
    return true;
  }

  // Resolves to the next combination pressed, or null on Esc or when the page goes.
  const capture = () => new Promise((resolve) => {
    note("Press the new key combination (Esc cancels)");
    let finished = false;
    const finish = (v) => { if (finished) return; finished = true; document.removeEventListener("keydown", onKey, true); resolve(v); };
    const onKey = async (e) => {
      e.preventDefault(); e.stopPropagation();
      if (!document.body.contains(ctl) || e.code === "Escape") return finish(null);
      try {
        const k = await invoke("hotkey_from_event", { code: e.code, sup: e.metaKey, shift: e.shiftKey, ctrl: e.ctrlKey, alt: e.altKey });
        if (k) finish(k);
      } catch (err) { toast(esc(err)); }
    };
    document.addEventListener("keydown", onKey, true);
  });

  function draw() {
    ctl.innerHTML = `<code class="bind-line">${esc(cur())}</code>${st.loader ? `<button class="btn" id="hk-change">Change</button>` : `<button class="btn primary" id="hk-setup">Set up</button>`}`;
    const change = $("#hk-change"), setup = $("#hk-setup");
    if (change) change.onclick = async () => {
      const key = await capture();
      if (key) await apply(key, state.settings.clip_fallback || "", false);
      draw();
    };
    if (setup) setup.onclick = async () => {
      const pick = await askChoice({
        title: "Set up the clip key",
        body: `Finals Replay will add one line to the end of ~/.config/hypr/hyprland.lua, after saving a backup next to it (hyprland.lua.bak.<time>). The line loads ~/.config/hypr/finals-replay.lua, a file the app writes, which binds ${cur()} to finals-replay-clip. Nothing else in your Hyprland config is changed. Hyprland reloads, and if it reports an error the change is undone.`,
        choices: [{ id: "go", label: "Add the line", primary: true }],
      });
      if (pick) await apply(cur(), (fb.value || "").trim(), true);
    };
  }
  draw();
  // Applies on a pause in typing (reloading Hyprland is not free), on Enter and
  // on blur. `last` is the value already applied or in flight, so the same
  // text never applies twice; runs are queued so two never overlap.
  const stat = document.createElement("span");
  stat.className = "hk-note";
  stat.style.marginLeft = "10px";
  fb.after(stat);
  let last = state.settings.clip_fallback || "", timer = null, queue = Promise.resolve(), gone;
  const say = (text, ms) => { stat.textContent = text; clearTimeout(gone); if (ms) gone = setTimeout(() => { stat.textContent = ""; }, ms); };
  const commit = () => {
    clearTimeout(timer); timer = null; clipFbFlush = null;
    const v = fb.value.trim();
    if (v === last) return queue;
    const before = last;
    last = v;
    return queue = queue.then(async () => {
      let ok;
      if (!st.loader) { state.settings = { ...state.settings, clip_fallback: v }; await save(); ok = true; }
      else ok = await apply(cur(), v, false);
      if (ok) return say("Saved", 2000);
      last = before;
      say(apply.err || "Not saved");
      // Leave the text alone if the user has gone on typing.
      if (fb.value.trim() === v) fb.value = before;
    });
  };
  fb.oninput = () => { clearTimeout(timer); say(""); clipFbFlush = commit; timer = setTimeout(commit, 800); };
  fb.onkeydown = (e) => { if (e.key === "Enter") commit(); };
  fb.onblur = commit;
  fb.onchange = null;
}

async function renderSettings() {
  const s = (state.settings = await invoke("get_settings"));
  const sw = (id, on, label) => `<label class="switch"><input type="checkbox" id="${id}" ${on ? "checked" : ""} aria-label="${esc(label)}"/></label>`;
  const row = (k, c, cls = "") => `<div class="srow ${cls}">${k}<div class="c">${c}</div></div>`;
  const key = (label, sub, forId) => `<${forId ? `label for="${forId}"` : "span"} class="k">${label}${sub ? `<small>${sub}</small>` : ""}</${forId ? "label" : "span"}>`;
  const sec = (id, no, title, body) => `<section class="ssec" id="s-${id}"><div class="ssec-h"><span class="no">${no}</span><h2>${title}</h2></div>${body}</section>`;
  const rf = s.record_filter || "all", vol = s.mic_volume ?? 100;
  let discordAuto = s.discord_auto !== false;
  const sections = [
    sec("rec", "01", "Recording", `<div class="slist">
      ${row(key("In-game name", "", "f-name"), `<input id="f-name" type="text" placeholder="Name#1234" value="${esc(s.player_name)}"/>`)}
      <div class="srow stack">${key("Quality")}<div class="qlist" role="radiogroup" aria-label="Quality">${QUALITIES.map(([v, l, res, gb]) => `<label><input type="radio" name="f-q" value="${v}" ${s.quality === v ? "checked" : ""}/><span class="n">${l}</span><span>${res}${v === "max" ? `<span class="w" id="f-qwarn" ${s.quality === "max" ? "" : "hidden"}>FPS cost, very large files</span>` : ""}</span><span class="gb">~${gb} GB/h</span></label>`).join("")}</div></div>
      <div class="srow stack"><div class="srow-top">${key("Games to record")}<div class="seg" id="f-rf" role="radiogroup" aria-label="Games to record">${["all", "ranked", "custom"].map((v) => `<button type="button" data-rf="${v}" role="radio" aria-checked="${rf === v}" class="${rf === v ? "active" : ""}">${{ all: "All", ranked: "Ranked only", custom: "Custom" }[v]}</button>`).join("")}</div></div>
        <div class="modes" id="f-modes" ${rf === "custom" ? "" : "hidden"}>${MODE_GROUPS.map(([title, kind, modes]) => `<div class="mgroup ${kind}"><div class="mg-h">${title}</div>${modes.map(([v, l]) => `<label class="mpick"><span class="mi">${MODE_ICONS[v === "Private Match" ? "private" : kind]}</span><span class="mn">${esc(l)}</span><input type="checkbox" value="${esc(v)}" ${(s.record_modes || ["Ranked", "Cashout"]).some((m) => m === v || (v === "Cashout" && m === "World Tour")) ? "checked" : ""}/><span class="mc" aria-hidden="true"></span></label>`).join("")}</div>`).join("")}</div></div>
    </div>`),
    sec("audio", "02", "Audio", `<div class="slist">
      ${row(key("Game audio"), sw("f-audio", s.record_audio, "Game audio"))}
      <div class="kids" id="k-audio"><div>
        ${row(key("Microphone"), sw("f-mic", s.record_mic, "Microphone"))}
        <div class="kids" id="k-mic"><div>
          ${row(key("Device", "", "f-mic-dev"), `<select id="f-mic-dev">${micOptions([], s.mic_device, s.mic_device_name)}</select>`)}
          ${row(key("Volume", "", "f-mic-vol"), `<input type="range" class="rng" id="f-mic-vol" min="0" max="200" step="5" value="${vol}"/><output id="f-mic-pct">${vol}%</output>`, "mvol")}
          ${row(key("Test"), `<button class="btn" id="mic-test" aria-expanded="false"></button>`)}
          <div class="mon" id="mic-mon"><div><div class="mon-in"><canvas id="mic-wave" role="img" aria-label="Microphone level"></canvas><div class="pk"><b id="mic-pk">0%</b>Peak</div></div></div></div>
        </div></div>
      </div></div>
    </div>`),
    sec("storage", "03", "Storage", `<div class="slist">
      ${row(key("Storage limit", "", "f-cap"), `<input id="f-cap" class="num-in" type="number" min="2" step="5" value="${s.storage_cap_gb}"/><span class="unit">GB</span>`)}
      <div class="srow usage-row"><div class="usage"><div class="bar"><i id="f-ubar"></i></div><div class="lab"><span id="f-ulab"></span><span id="f-uhrs"></span></div></div></div>
      ${row(key("Recordings folder", "", "f-dir"), `<input id="f-dir" type="text" value="${esc(s.recordings_dir)}"/><button class="btn" id="open-dir">Open</button>`)}
    </div>`),
    sec("reports", "04", "Reports", `<div class="slist">
      ${row(key("Top 500", "Diamond 1 RS vs. public leaderboard"), sw("f-top500", s.top500 !== false, "Top 500"))}
      ${row(key("Discord webhook", "Posts the report picture to a channel", "f-discord"), `<input id="f-discord" type="password" autocomplete="off" spellcheck="false" placeholder="https://discord.com/api/webhooks/…" value="${esc(s.discord_webhook || "")}" style="width:260px"/><button class="btn small ghost" id="discord-test">Send test message</button>`)}
      ${row(key("Discord posting", "Only ranked games post automatically. Any game can be sent from its report"), `<div class="seg" id="f-dauto" role="radiogroup" aria-label="Discord posting">${[[true, "Automatic"], [false, "Manual"]].map(([v, l]) => `<button type="button" data-v="${v}" role="radio" aria-checked="${discordAuto === v}" class="${discordAuto === v ? "active" : ""}">${l}</button>`).join("")}</div>`)}
      ${row(key("Jump lead-in", "", "f-lead"), `<input id="f-lead" class="num-in" type="number" min="0" max="30" step="1" value="${s.lead_in_s ?? 5}"/><span class="unit">s</span>`)}
      ${row(key("Diagnostics captures", "Screenshots and text-recognition logs"), sw("f-diag", s.diagnostics, "Diagnostics captures"))}
    </div>`),
    sec("app", "05", "App", `<div class="slist">
      ${row(key(onLinux() ? "Start on login" : "Start with Windows", "In the tray"), sw("f-startup", s.start_with_windows, onLinux() ? "Start on login" : "Start with Windows"))}
      ${row(key("Close to tray", "Keeps recording; reopens on your last game"), sw("f-tray", s.close_to_tray, "Close to tray"))}
      ${onLinux() ? row(key("Clip length", "Counted back from the key press; it starts at the keyframe before that", "f-clip"), `<input id="f-clip" class="num-in" type="number" min="10" max="120" step="5" value="${s.clip_seconds ?? 30}"/><span class="unit">s</span>`) : ""}
      ${onLinux() ? row(key("Clip key", "Also marks the match timeline. Works while the game has focus"), `<span class="hk" id="hk-ctl"></span>`) : ""}
      ${onLinux() ? row(key("Clip fallback", "When no match is being recorded, run:", "f-clipfb"), `<input id="f-clipfb" type="text" data-nosave placeholder="e.g. clip-save" value="${esc(s.clip_fallback || "")}" style="width:220px"/>`, "hk-fb") : ""}
      ${row(`<span class="k">About<small>Based on Finals Replay by QuentinSoftpaw</small></span>`, "")}
      ${onLinux()
        ? row(`<span class="k">Version<small id="f-version"></small></span>`, "")
        : row(`<span class="k">Check for updates<small id="f-version"></small></span>`, `<button class="btn small ghost" id="check-update">Check now</button>${sw("f-updates", s.check_updates !== false, "Check for updates")}`)}
    </div>`),
    sec("adv", "06", "Advanced", `<button class="disc" id="adv-disc" aria-expanded="false" aria-controls="adv">${SET_ICONS.chev}<span id="adv-l">Show</span></button>
      <div class="slist" id="adv" hidden>
        ${row(key("Game executable", "", "f-proc"), `<input id="f-proc" type="text" value="${esc(s.game_process)}" style="width:200px"/>`)}
        ${row(key("Chunk length", "", "f-chunk"), `<input id="f-chunk" class="num-in" type="number" min="30" max="600" step="30" value="${s.chunk_seconds}"/><span class="unit">s</span>`)}
        ${row(key("Capture engine"), `<div class="seg" id="f-engine" role="radiogroup" aria-label="Capture engine">${[["hardware", "Hardware"], ["standard", "Standard"]].map(([v, l]) => `<button type="button" data-v="${v}" role="radio" aria-checked="${(s.capture_engine === "standard" ? "standard" : "hardware") === v}" class="${(s.capture_engine === "standard" ? "standard" : "hardware") === v ? "active" : ""}">${l}</button>`).join("")}</div>`)}
        ${row(key("Detection profile"), `<button class="btn" id="open-cfg">Open config folder</button>`)}
        ${row(key("Overhead", "About 11 min in game"), `<button class="btn" id="run-overhead">Measure overhead</button>`)}
      </div>`),
  ];
  setPage(`<div class="page sc"><div class="sc-head"><h1>Settings</h1></div>
    <nav class="sidx" aria-label="Settings sections"><div class="sidx-in" id="sidx">${[["rec", "Recording"], ["audio", "Audio"], ["storage", "Storage"], ["reports", "Reports"], ["app", "App"], ["adv", "Advanced"]].map(([id, l], i) => `<a href="#s-${id}" class="${i ? "" : "on"}">${l}</a>`).join("")}<span class="ind" id="sidx-ind"></span></div><span class="saved-tag" id="saved" role="status"></span></nav>
    ${sections.join("")}</div>`);

  // Saving: the whole form, whenever anything is committed.
  let quality = s.quality, recordFilter = rf, engine = s.capture_engine === "standard" ? "standard" : "hardware";
  const savedTag = $("#saved");
  const flash = (html, err) => { savedTag.innerHTML = html; savedTag.classList.toggle("err", !!err); savedTag.classList.add("show"); clearTimeout(flash.t); if (!err) flash.t = setTimeout(() => savedTag.classList.remove("show"), 1600); };
  const collect = () => {
    const dev = $("#f-mic-dev");
    return { ...state.settings, player_name: $("#f-name").value.trim(), quality, storage_cap_gb: Number($("#f-cap").value) || 40, recordings_dir: $("#f-dir").value.trim(), record_audio: $("#f-audio").checked, record_mic: $("#f-mic").checked, mic_device: dev.value, mic_device_name: dev.value ? dev.selectedOptions[0]?.textContent || "" : "", mic_volume: Number($("#f-mic-vol").value), diagnostics: $("#f-diag").checked, close_to_tray: $("#f-tray").checked, start_with_windows: $("#f-startup").checked, check_updates: $("#f-updates") ? $("#f-updates").checked : state.settings.check_updates, top500: $("#f-top500").checked, discord_webhook: $("#f-discord").value.trim(), discord_auto: discordAuto, lead_in_s: Math.max(0, Math.min(30, Number($("#f-lead").value) || 0)), game_process: $("#f-proc").value.trim() || "Discovery*.exe", chunk_seconds: Number($("#f-chunk").value) || 120, clip_seconds: $("#f-clip") ? Math.max(10, Math.min(120, Number($("#f-clip").value) || 30)) : (state.settings.clip_seconds ?? 30), capture_engine: engine, record_filter: recordFilter, record_modes: $$("#f-modes input:checked").map((i) => i.value) };
  };
  // Saves run one at a time, the latest form winning.
  let saving = null, again = false;
  const save = async () => {
    if (saving) { again = true; return; }
    saving = (async () => {
      do {
        again = false;
        try {
          state.settings = await invoke("save_settings", { settings: collect() });
          flash(`${SET_ICONS.check}<span>Saved</span>`);
        } catch (e) { flash(`<span>${esc(e)}</span>`, true); }
      } while (again);
    })();
    await saving; saving = null;
  };
  const page = $(".sc");
  page.addEventListener("change", (e) => { if (e.target.matches("input, select") && !e.target.closest(".qlist, [data-nosave]")) save(); });
  if (onLinux()) clipKeyUi(save);

  // Section index: follows the scroll; clicking jumps.
  const main = document.querySelector("main"), links = $$("#sidx a"), secs = links.map((a) => $(a.getAttribute("href")));
  const mark = (a) => { links.forEach((x) => x.classList.toggle("on", x === a)); const ind = $("#sidx-ind"); ind.style.width = a.offsetWidth + "px"; ind.style.transform = `translateX(${a.offsetLeft}px)`; };
  const spy = () => {
    if (!document.body.contains(page)) { main.removeEventListener("scroll", spy); window.removeEventListener("resize", spy); return; }
    const top = main.getBoundingClientRect().top + 120;
    let cur = secs[0];
    secs.forEach((x) => { if (x.getBoundingClientRect().top <= top) cur = x; });
    if (main.scrollTop + main.clientHeight >= main.scrollHeight - 4) cur = secs[secs.length - 1];
    mark(links[secs.indexOf(cur)]);
  };
  main.addEventListener("scroll", spy, { passive: true }); window.addEventListener("resize", spy);
  links.forEach((a) => (a.onclick = (e) => { e.preventDefault(); const x = $(a.getAttribute("href")); main.scrollTo({ top: main.scrollTop + x.getBoundingClientRect().top - main.getBoundingClientRect().top - 48, behavior: "smooth" }); }));
  requestAnimationFrame(spy);

  // Recording.
  $$(".qlist input").forEach((i) => (i.onchange = () => { quality = i.value; $("#f-qwarn").hidden = quality !== "max"; usage(); save(); }));
  $$("#f-rf button").forEach((b) => (b.onclick = () => {
    recordFilter = b.dataset.rf;
    $$("#f-rf button").forEach((x) => { x.classList.toggle("active", x === b); x.setAttribute("aria-checked", String(x === b)); });
    $("#f-modes").hidden = recordFilter !== "custom";
    save();
  }));
  $$("#f-dauto button").forEach((b) => (b.onclick = () => {
    const v = b.dataset.v === "true";
    if (discordAuto === v) return;
    discordAuto = v;
    $$("#f-dauto button").forEach((x) => { x.classList.toggle("active", x === b); x.setAttribute("aria-checked", String(x === b)); });
    save();
  }));
  $("#discord-test").onclick = async () => {
    const b = $("#discord-test"); b.disabled = true;
    try { await invoke("test_discord", { webhook: $("#f-discord").value.trim() }); toast("Test message sent. Check your Discord channel."); }
    catch (e) { toast(`Couldn't send the test message: ${esc(e)}`, 10000); }
    b.disabled = false;
  };
  $$("#f-engine button").forEach((b) => (b.onclick = () => {
    if (engine === b.dataset.v) return;
    engine = b.dataset.v;
    $$("#f-engine button").forEach((x) => { x.classList.toggle("active", x === b); x.setAttribute("aria-checked", String(x === b)); });
    save();
  }));

  // Audio: the mic folds away under game audio; its device, volume and test
  // under the mic. Test plays the mic back at the chosen volume.
  const cv = $("#mic-wave"), ctx = cv.getContext("2d"), hist = [];
  let peak = 0;
  const drawWave = () => {
    const dpr = devicePixelRatio || 1, w = cv.clientWidth, h = cv.clientHeight;
    if (!w) return;
    if (cv.width !== Math.round(w * dpr)) { cv.width = Math.round(w * dpr); cv.height = Math.round(h * dpr); }
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0); ctx.clearRect(0, 0, w, h);
    const bw = 3, gap = 2, n = Math.floor(w / (bw + gap));
    while (hist.length > n) hist.shift();
    ctx.fillStyle = "rgba(255,255,255,.06)"; ctx.fillRect(0, h / 2 - 0.5, w, 1);
    hist.forEach((v, i) => {
      const bh = Math.max(2, v * h), x = w - (hist.length - i) * (bw + gap);
      ctx.fillStyle = v > 0.9 ? "#ff5d5d" : v > 0.7 ? "#e9c53b" : "#3fd38a";
      ctx.globalAlpha = 0.35 + 0.65 * (i / hist.length);
      ctx.fillRect(x, (h - bh) / 2, bw, bh);
    });
    ctx.globalAlpha = 1;
  };
  const micTest = {
    on: false, last: 0,
    async start() {
      try { await invoke("mic_test_start", { device: $("#f-mic-dev").value, volume: Number($("#f-mic-vol").value) }); } catch (e) { toast(esc(e)); return; }
      if (!this.on) { hist.length = 0; peak = 0; $("#mic-pk").textContent = "0%"; }
      this.on = true; this.ui(); this.tick();
    },
    stop() {
      if (!this.on) return;
      this.on = false; invoke("mic_test_stop").catch(() => {});
      this.ui();
    },
    ui() {
      const b = $("#mic-test"); if (!b) return;
      b.innerHTML = this.on ? `${SET_ICONS.stop}Stop` : `${SET_ICONS.play}Test`;
      b.classList.toggle("live", this.on); b.setAttribute("aria-expanded", String(this.on));
      $("#mic-mon").classList.toggle("open", this.on);
    },
    async tick() {
      if (!this.on) return;
      // Stops once the Settings page is gone.
      if (!document.body.contains(cv)) { this.stop(); return; }
      const now = performance.now();
      if (now - this.last >= 50) {
        this.last = now;
        const l = await invoke("mic_test_level").catch(() => null);
        if (!this.on) return;
        if (l == null) { this.stop(); return; }
        hist.push(l); peak = Math.max(peak, l);
        $("#mic-pk").textContent = `${Math.round(peak * 100)}%`;
        drawWave();
      }
      requestAnimationFrame(() => this.tick());
    },
  };
  const micSync = () => {
    const a = $("#f-audio").checked, m = $("#f-mic").checked;
    $("#k-audio").classList.toggle("fold", !a);
    $("#k-mic").classList.toggle("fold", !m);
    // Folded controls leave the tab order.
    $("#k-audio").inert = !a; $("#k-mic").inert = !a || !m;
    if (!a || !m) micTest.stop();
  };
  $("#f-audio").addEventListener("change", micSync); $("#f-mic").addEventListener("change", micSync); micSync(); micTest.ui();
  $("#mic-test").onclick = () => (micTest.on ? micTest.stop() : micTest.start());
  const volFill = () => { const v = $("#f-mic-vol"); v.style.setProperty("--v", `${v.value / 2}%`); $("#f-mic-pct").textContent = `${v.value}%`; return Number(v.value); };
  volFill();
  $("#f-mic-vol").oninput = () => { const v = volFill(); if (micTest.on) invoke("mic_test_volume", { volume: v }).catch(() => {}); };
  $("#f-mic-dev").addEventListener("change", () => { if (micTest.on) micTest.start(); });
  invoke("list_mics").then((list) => { const sel = $("#f-mic-dev"); if (sel && list) { const v = sel.value, name = sel.selectedOptions[0]?.textContent || ""; sel.innerHTML = micOptions(list, v, name); } }).catch(() => {});

  // Storage: footage held against the limit, and about how many hours fit.
  const usage = () => {
    if (!document.body.contains(page)) return;
    const cap = Math.max(2, Number($("#f-cap").value) || 0), used = state.status?.footage_gb ?? 0, gb = QUALITIES.find((x) => x[0] === quality)?.[3] || 1.2;
    $("#f-ubar").style.width = `${Math.min(100, (used / cap) * 100)}%`;
    $("#f-ulab").textContent = `${used.toFixed(1)} of ${cap} GB used`;
    $("#f-uhrs").textContent = `≈ ${Math.floor(cap / gb)} h at ${QUALITIES.find((x) => x[0] === quality)?.[1] || ""}`;
  };
  $("#f-cap").addEventListener("input", usage); usage();
  $("#open-dir").onclick = () => invoke("open_path", { path: $("#f-dir").value });

  // Advanced.
  $("#adv-disc").onclick = () => { const o = $("#adv").hidden; $("#adv").hidden = !o; $("#adv-disc").setAttribute("aria-expanded", String(o)); $("#adv-l").textContent = o ? "Hide" : "Show"; spy(); };
  $("#open-cfg").onclick = () => invoke("open_config_dir");
  $("#run-overhead").onclick = async () => {
    try { await invoke("start_overhead_test"); toast("Measuring overhead for the next 11 minutes."); } catch (err) { toast(esc(err)); }
  };

  invoke("app_version").then((v) => { if (v && $("#f-version")) $("#f-version").textContent = `Version ${v}`; }).catch(() => {});
  if ($("#check-update")) $("#check-update").onclick = async (e) => {
    const b = e.currentTarget; b.disabled = true;
    try { const u = await invoke("check_update"); setUpdate(u); if (u) showUpdate(); else toast("Finals Replay is up to date."); }
    catch (err) { toast(esc(err)); }
    b.disabled = false;
  };
}

// ------------------------------------------------------------- updates
// A newer release shows as a button in the top bar; it opens the release's
// notes and installs it (the app closes and the new version starts).
function setUpdate(u) {
  state.update = u || null;
  renderUpdateBtn();
}
function renderUpdateBtn() {
  const b = $("#update-btn"); if (!b) return;
  const u = state.update, p = state.updateP;
  b.hidden = !u;
  if (!u) return;
  b.classList.toggle("busy", p != null);
  b.querySelector("span").textContent = p != null ? `Updating ${Math.round(p * 100)}%` : `Update ${u.version}`;
  b.title = `Finals Replay ${u.version}`;
}
function showUpdate() {
  const u = state.update; if (!u || $(".update-dlg")) return;
  const el = document.createElement("div");
  el.className = "setup-back";
  el.innerHTML = `<div class="setup update-dlg" role="dialog" aria-modal="true" aria-labelledby="upd-title">
    <h1 id="upd-title">Finals Replay ${esc(u.version)}</h1>
    <div class="sub from">Installed: ${esc(u.current)}</div>
    ${u.notes && u.notes.trim() ? `<div class="update-notes">${esc(u.notes.trim())}</div>` : ""}
    <div class="row setup-actions"><button class="btn ghost" id="upd-notes">Release notes</button><span class="spacer"></span><button class="btn ghost" id="upd-later">Later</button><button class="btn primary" id="upd-go">Update now</button></div>
  </div>`;
  document.body.appendChild(el);
  const close = () => { el.classList.add("out"); setTimeout(() => el.parentNode && el.parentNode.removeChild(el), 180); };
  const go = $("#upd-go");
  const busy = () => { const p = state.updateP; go.disabled = p != null; go.textContent = p == null ? "Update now" : p >= 1 ? "Restarting…" : `Downloading ${Math.round(p * 100)}%`; };
  showUpdate.refresh = () => { if (go.isConnected) busy(); };
  busy();
  $("#upd-notes").onclick = () => invoke("open_release_notes", { version: u.version }).catch(() => {});
  $("#upd-later").onclick = close;
  el.addEventListener("keydown", (e) => { if (e.key === "Escape") close(); });
  el.addEventListener("click", (e) => { if (e.target === el && state.updateP == null) close(); });
  go.onclick = async () => {
    state.updateP = 0; busy(); renderUpdateBtn();
    try { await invoke("install_update"); state.updateP = 1; }
    catch (err) { state.updateP = null; toast(esc(err)); }
    busy(); renderUpdateBtn();
  };
  setTimeout(() => go.focus(), 50);
}

// ------------------------------------------------------------- first-run setup
// Shown once on a new install. Every choice has a default, so Skip keeps them.
function showSetup() {
  const s = state.settings;
  const perHour = { low: 1.2, medium: 2.3, high: 4.5, max: 18.1 };
  const pick = { quality: s.quality || "low", filter: s.record_filter === "ranked" ? "ranked" : "all" };
  const seg = (id, key, opts) => `<div class="seg" id="${id}" role="radiogroup">${opts.map(([v, l, sub]) => `<button type="button" role="radio" data-v="${v}" aria-checked="${pick[key] === v}" class="${pick[key] === v ? "active" : ""}">${l}${sub ? `<small>${sub}</small>` : ""}</button>`).join("")}</div>`;
  const el = document.createElement("div");
  el.className = "setup-back";
  el.innerHTML = `<div class="setup" role="dialog" aria-modal="true" aria-labelledby="setup-title">
    <h1 id="setup-title">Welcome to Finals Replay</h1>
    <div class="form">
      <label class="k" for="su-name">In-game name</label>
      <div><input id="su-name" type="text" placeholder="e.g. Name#1234" value="${esc(s.player_name || "")}"/></div>
      <label class="k">Recording quality</label>
      <div>${seg("su-q", "quality", [["low", "Low", "720p30"], ["medium", "Medium", "900p30"], ["high", "High", "1080p60"], ["max", "Max", "1440p120"]])}
        <div class="q-warn" id="su-qwarn" ${pick.quality === "max" ? "" : "hidden"}>Not recommended: very large files, and it can cost in-game FPS.</div></div>
      <label class="k">Games to record</label>
      <div>${seg("su-rf", "filter", [["all", "All"], ["ranked", "Ranked only"]])}</div>
      <label class="k" for="su-cap">Storage limit</label>
      <div><div class="row"><input id="su-cap" type="number" min="2" step="5" value="${s.storage_cap_gb ?? 40}" style="width:110px"/><span class="sub">GB</span><span class="sub" id="su-est"></span></div></div>
      <label class="k">Startup</label>
      <div><label class="switch"><input type="checkbox" id="su-startup" ${s.start_with_windows !== false ? "checked" : ""}/> <span>${onLinux() ? "Start on login, in the tray" : "Start with Windows, in the tray"}</span></label></div>
    </div>
    <div class="row setup-actions"><button class="btn ghost" id="su-skip">Skip</button><span class="spacer"></span><button class="btn primary" id="su-done">Done</button></div>
  </div>`;
  document.body.appendChild(el);
  const est = () => { const cap = Number($("#su-cap").value) || 0; $("#su-est").textContent = `≈ ${Math.max(0, Math.floor(cap / perHour[pick.quality]))} h of footage`; };
  const wire = (id, key) => $$(`#${id} button`).forEach((b) => (b.onclick = () => {
    pick[key] = b.dataset.v;
    $$(`#${id} button`).forEach((x) => { x.classList.toggle("active", x === b); x.setAttribute("aria-checked", String(x === b)); });
    $("#su-qwarn").hidden = pick.quality !== "max";
    est();
  }));
  wire("su-q", "quality"); wire("su-rf", "filter");
  $("#su-cap").oninput = est; est();
  const finish = async (next) => {
    try { state.settings = await invoke("save_settings", { settings: { ...s, ...next, setup_done: true } }); state.settingsCache = null; }
    catch (e) { toast(esc(e)); return; }
    el.classList.add("out");
    setTimeout(() => el.parentNode && el.parentNode.removeChild(el), 180);
    route();
  };
  $("#su-skip").onclick = () => finish({});
  $("#su-done").onclick = () => finish({
    player_name: $("#su-name").value.trim(),
    quality: pick.quality,
    record_filter: pick.filter,
    storage_cap_gb: Math.max(2, Number($("#su-cap").value) || 40),
    start_with_windows: $("#su-startup").checked,
  });
  el.addEventListener("keydown", (e) => { if (e.key === "Escape") finish({}); });
  setTimeout(() => $("#su-name").focus(), 50);
}


// ------------------------------------------------------------- clips
// Clips saved with the clip key (`finals-replay --clip`), newest first. Each is
// its own video file; the list comes from the app, which keeps the files.
async function loadClips() {
  try { state.clips = await invoke("list_clips"); state.clipsError = null; }
  catch (e) {
    // Not "No clips yet": the list didn't load, and the page says so.
    console.error("list_clips failed:", e);
    state.clips = state.clips || [];
    state.clipsError = String(e);
    toast(`Couldn't load clips: ${esc(e)}`);
  }
  if (!state.sessions) { try { state.sessions = await invoke("list_sessions"); } catch { state.sessions = []; } }
}
async function renderClips(open = null) {
  setPage(`<div class="page stack">
    <div class="row" style="margin-bottom:2px"><h2 style="margin:0">Clips</h2><span class="note" id="clips-note"></span><span class="spacer"></span><button class="btn small ghost" id="clips-folder">Open folder</button></div>
    <div id="clips-list"><div class="empty">${state.clips ? "" : "Loading…"}</div></div>
  </div>`);
  $("#clips-folder").onclick = async () => { const f = state.clips?.[0]?.path; try { await invoke(f ? "reveal_file" : "open_path", { path: f || (state.settings?.recordings_dir || "") + "/clips" }); } catch (e) { toast(esc(e)); } };
  if (state.clips) paintClips(open);
  await loadClips();
  paintClips(open);
}
function clipMeta(c) {
  const w = when(c.press_ms);
  const bits = [c.mode, c.map, c.round].filter(Boolean).map(esc);
  return `${bits.length ? bits.join(" · ") + " · " : ""}${w.day}, ${w.time}`;
}
function paintClips(open = null) {
  const el = $("#clips-list"); if (!el) return;
  const list = state.clips || [];
  const total = list.reduce((a, c) => a + (c.size_bytes || 0), 0);
  $("#clips-note").textContent = state.clipsError ? `Couldn't load clips: ${state.clipsError}` : list.length ? `${list.length} clip${list.length === 1 ? "" : "s"} · ${gb(total)}` : "";
  if (state.clipsError && !list.length) {
    el.innerHTML = `<div class="empty">Couldn't load clips: ${esc(state.clipsError)}</div>`;
    return;
  }
  if (!list.length) {
    el.innerHTML = `<div class="empty">No clips yet. While a match is being recorded, press your clip key to keep the last ${state.settings?.clip_seconds ?? 30} seconds. The key is set up in Settings.</div>`;
    return;
  }
  const games = new Set((state.sessions || []).map((x) => x.id));
  el.innerHTML = `<div class="clips">${list.map((c) => {
    const game = c.session_id && games.has(c.session_id);
    return `<div class="clip" data-id="${esc(c.id)}">
      <div class="clip-pic" title="Play">${c.thumb_path ? `<img src="${esc(fileSrc(c.thumb_path))}" alt="" />` : `<span class="clip-none"></span>`}<span class="clip-len">${clock(c.duration_ms)}</span><span class="clip-go">${ICON.play}</span></div>
      <div class="clip-body">
        <div class="clip-name" title="Click to rename">${esc(c.name)}</div>
        <div class="clip-meta">${clipMeta(c)}${c.size_bytes ? ` · ${gb(c.size_bytes)}` : ""}</div>
        <div class="clip-acts">
          ${game ? `<a class="btn small ghost" href="#/game/${encodeURIComponent(c.session_id)}?t=${Math.max(0, c.start_ms)}">Open game</a>` : ""}
          <button class="btn small ghost" data-a="rename">Rename</button>
          <button class="btn small ghost" data-a="export" title="Copy into your exports folder">Export</button>
          <button class="btn small ghost" data-a="show">Show in folder</button>
          <span class="spacer"></span>
          <button class="btn small ghost danger" data-a="delete">Delete</button>
        </div>
      </div></div>`;
  }).join("")}</div>`;
  const find = (card) => state.clips.find((c) => c.id === card.dataset.id);
  const play = (card) => {
    const c = find(card), pic = $(".clip-pic", card);
    if (!c || pic.querySelector("video")) return;
    pic.innerHTML = `<video controls autoplay preload="metadata" src="${esc(fileSrc(c.path))}"></video>`;
    pic.classList.add("playing");
    const v = pic.querySelector("video");
    v.onerror = () => { pic.classList.remove("playing"); pic.innerHTML = `<span class="clip-none"></span><span class="clip-len">Can't play this clip</span>`; };
  };
  const rename = (card) => {
    const c = find(card), nm = $(".clip-name", card);
    if (!c || nm.querySelector("input")) return;
    nm.innerHTML = `<input type="text" class="clip-edit" maxlength="120" value="${esc(c.name)}" />`;
    const inp = nm.querySelector("input"); inp.focus(); inp.select();
    let done = false;
    const finish = async (save) => {
      if (done) return; done = true;
      const v = inp.value.trim();
      if (save && v && v !== c.name) {
        try { Object.assign(c, await invoke("rename_clip", { id: c.id, name: v })); } catch (e) { toast(esc(e)); }
      }
      paintClips();
    };
    inp.onkeydown = (e) => { e.stopPropagation(); if (e.key === "Enter") finish(true); else if (e.key === "Escape") finish(false); };
    inp.onblur = () => finish(true);
  };
  $$(".clip", el).forEach((card) => {
    $(".clip-pic", card).onclick = () => play(card);
    $(".clip-name", card).onclick = () => rename(card);
    $$("[data-a]", card).forEach((b) => b.onclick = async () => {
      const c = find(card); if (!c) return;
      switch (b.dataset.a) {
        case "rename": rename(card); break;
        case "show": try { await invoke("reveal_file", { path: c.path }); } catch (e) { toast(esc(e)); } break;
        case "export": {
          b.disabled = true;
          try {
            const path = await invoke("export_clip", { id: c.id });
            toast(`Clip copied to your exports folder. <button class="btn small primary" id="clip-show">Show in folder</button>`, 12000);
            const sb = $("#clip-show"); if (sb) sb.onclick = () => invoke("reveal_file", { path });
          } catch (e) { toast(`Couldn't export the clip: ${esc(e)}`, 10000); }
          b.disabled = false; break;
        }
        case "delete": {
          const pick = await askChoice({ title: "Delete this clip?", body: `"${c.name}" is deleted from your disk. The game's footage and report are not affected. This can't be undone.`, choices: [{ id: "delete", label: "Delete clip", primary: true }] });
          if (pick !== "delete") break;
          try { await invoke("delete_clip", { id: c.id }); } catch (e) { toast(esc(e)); }
          await loadClips(); paintClips(); break;
        }
      }
    });
  });
  if (open) {
    const card = $$(".clip", el).find((x) => x.dataset.id === open);
    if (card) { card.scrollIntoView({ block: "center" }); card.classList.add("flash-in"); play(card); }
  }
}

// ------------------------------------------------------------- ranked refresh
// A game was saved or changed (a late RS reading, a heal of earlier games):
// the dashboard's Ranked panel and the ranked page read the history again and
// redraw in place. Events often come in bursts, so they are folded into one
// redraw, and the page keeps its scroll position.
let rankedTimer = null;
function refreshRanked() {
  if (rankedTimer) return;
  rankedTimer = setTimeout(async () => {
    rankedTimer = null;
    if (document.hidden) { state.rankedStale = true; return; }
    state.rankedStale = false;
    // Nothing to redraw if the history reads the same.
    const before = JSON.stringify(state.ranked);
    if (JSON.stringify(await loadRanked()) === before) return;
    const main = document.querySelector("main"), was = main ? main.scrollTop : 0;
    if ($("#dash-ranked")) await drawDashRanked();
    if (location.hash.startsWith("#/ranked") && $(".ranked-page")) { await renderRanked(); if (main) main.scrollTop = was; }
  }, 400);
}
// Draws skipped while tucked away in the tray catch up when the window shows.
document.addEventListener("visibilitychange", () => { if (!document.hidden && state.rankedStale) refreshRanked(); });

// ------------------------------------------------------------- Discord
// The report picture, drawn here and posted by the app (the webhook never
// reaches the page's own network access).
async function sendToDiscord(s) {
  const blob = await ReportExport.drawReportPng(s);
  await invoke("post_discord", new Uint8Array(await blob.arrayBuffer()), { headers: { "x-session-id": s.id, "x-content": encodeURIComponent(ReportExport.discordLine(s)) } });
}
// Games the app queued for automatic posting (ranked games whose report is
// final), now and at startup, one at a time. A failure is toasted when the
// window is showing; the game stays queued for the next start.
let discordBusy = false, discordAgain = false;
async function drainDiscord() {
  if (discordBusy) { discordAgain = true; return; }
  discordBusy = true;
  try {
    do {
      discordAgain = false;
      let ids = [];
      try { ids = await invoke("discord_take_pending"); } catch { break; }
      for (const id of ids) {
        try {
          const v = await invoke("get_session", { id });
          await sendToDiscord(v.session);
          if (!document.hidden) toast("Posted to Discord.");
        } catch (e) {
          console.warn("discord post failed", id);
          if (!document.hidden) toast(`Couldn't post to Discord: ${esc(e)}`, 10000);
        }
      }
    } while (discordAgain);
  } finally { discordBusy = false; }
}

// ------------------------------------------------------------- boot

async function boot() {
  try { const i = await invoke("app_info"); platform.os = i.os; platform.mediaBase = i.media_base; } catch {}
  try { state.settings = await invoke("get_settings"); } catch {}
  try { state.status = await invoke("get_status"); } catch {}
  renderPill();
  if (onLinux()) $("#nav-clips").hidden = false;
  route();
  if (state.settings && state.settings.setup_done === false) showSetup();
  invoke("take_open_game").then((id) => { if (id) location.hash = `#/game/${encodeURIComponent(id)}`; }).catch(() => {});
  if (!onLinux()) invoke("get_update").then(setUpdate).catch(() => {});
  listen("update-available", (e) => setUpdate(e.payload));
  listen("update-progress", (e) => { if (state.updateP == null) return; state.updateP = e.payload; renderUpdateBtn(); showUpdate.refresh?.(); });
  // While tucked away in the tray, keep the status but draw nothing.
  listen("status", (e) => { state.status = e.payload; if (!document.hidden) { renderPill(); updateDashboardLive(); } });
  document.addEventListener("visibilitychange", () => { if (!document.hidden) { renderPill(); updateDashboardLive(); } });
  listen("discord-pending", () => drainDiscord());
  drainDiscord();
  // THE FINALS closed while we were in the tray: open its last game.
  listen("open-game", (e) => { location.hash = `#/game/${encodeURIComponent(e.payload)}`; });
  // Exporting a game as one video: progress on its button, then a toast.
  listen("export", (e) => {
    const ev = e.payload, btn = $("#export-btn");
    const done = ev.path != null || ev.error != null;
    state.exporting = done ? null : { id: ev.id, p: ev.progress };
    if (btn && btn.dataset.id === ev.id) { btn.textContent = exportLabel(ev.id); btn.disabled = !done; }
    if (ev.path) {
      toast(`Video saved. <button class="btn small primary" id="export-show">Show in folder</button>`, 15000);
      const b = $("#export-show"); if (b) b.onclick = () => invoke("reveal_file", { path: ev.path });
    } else if (ev.error) toast(`Couldn't export the video: ${esc(ev.error)}`, 10000);
  });
  // A clip was saved (the key was pressed while recording): the list, and the
  // open report's marker for it, catch up.
  listen("clips-changed", async () => {
    await loadClips();
    if ($("#clips-list")) paintClips();
    const r = state.report;
    if (r && location.hash.startsWith("#/game/")) {
      let v; try { v = await invoke("get_session", { id: r.view.session.id }); } catch { return; }
      const t = footage?.abs(); const playing = footage && !footage.v.paused;
      r.view = v;
      if (!drawReport("edit") && t != null) footage.seek(t, playing);
    }
  });
  listen("session-saved", (e) => {
    const id = e.payload;
    toast(`Game report ready. <a class="btn small primary" href="#/game/${encodeURIComponent(id)}">View</a>`, 15000);
    if ($("#dash-games")) loadGames();
    refreshRanked();
  });
  // Post-match work finished (deaths lined up, map art saved).
  listen("session-updated", async (e) => {
    const id = e.payload;
    if ($("#dash-games")) loadGames();
    refreshRanked();
    const r = state.report;
    if (r && r.view.session.id === id && location.hash.includes(encodeURIComponent(id))) {
      let v; try { v = await invoke("get_session", { id }); } catch { return; }
      const t = footage?.abs(); const playing = footage && !footage.v.paused;
      r.view = v;
      if (!drawReport("edit") && t != null) footage.seek(t, playing);
    }
  });
}

// ------------------------------------------------------------- mock backend (browser-only UI dev)
var MockBackend = (() => {
  const now = Date.now();
  const mockListeners = {};
  let mockMic = null;
  const mockPosted = new Set();
  const mkEv = (id, t, kind, status, detail, source = "killfeed", extra = {}) => ({ id, t_ms: t, kind, status, detail, source, confidence: 0.8, range_start_ms: null, user_locked: false, ...extra });
  const s0 = now - 3 * 3600e3;
  const st = (e, d, a, r, cal, cash) => ({ elims: e, deaths: d, assists: a, revives: r, combat: cal ? 3120 : null, support: cal ? 900 : null, objective: cal ? 1500 : null, team_cash: cash, calibrated: cal, ocr_elims: e, ocr_deaths: d, scoreboard_reads: cal ? 2 : 0 });
  const session = {
    schema: 1, id: "2026-11-26_11-00-00", started_ms: s0, ended_ms: s0 + 26 * 60e3, mode: "Ranked", tournament: true, result: "out", player_name: "Ranger", footage_deleted: false, notes: [], next_event_id: 20,
    matches: [
      { index: 1, label: "Round 1", started_ms: s0, ended_ms: s0 + 12 * 60e3, end_kind: "advance", events: [mkEv(1, s0 + 60e3, "elim", "confirmed", "VICTIM99"), mkEv(2, s0 + 150e3, "death", "confirmed", "BADGUY", "merged"), mkEv(3, s0 + 300e3, "elim", "inferred", "Missed", "scoreboard", { range_start_ms: s0 + 200e3 }), mkEv(4, s0 + 420e3, "elim", "disputed", "GHOST", "popup"), mkEv(5, s0 + 500e3, "assist", "unverified", null, "popup")], scoreboards: [], stats: st(4, 1, 2, 1, true, 18500) },
      { index: 2, label: "Round 2", started_ms: s0 + 13 * 60e3, ended_ms: s0 + 26 * 60e3, end_kind: "out", events: [mkEv(6, s0 + 14 * 60e3, "elim", "unverified", "SOMEONE"), mkEv(7, s0 + 20 * 60e3, "death", "unverified", null, "death_screen"), mkEv(8, s0 + 21 * 60e3, "bookmark", "confirmed", "Manual bookmark", "manual"), mkEv(9, s0 + 23 * 60e3, "clip", "confirmed", "c1", "manual", { range_start_ms: s0 + 23 * 60e3 - 30e3, user_locked: true, confidence: 1 }), mkEv(10, s0 + 25 * 60e3, "clip", "confirmed", "gone", "manual", { range_start_ms: s0 + 25 * 60e3 - 30e3, user_locked: true, confidence: 1 })], scoreboards: [], stats: st(1, 1, 0, 0, false, null) },
    ],
    chunks: [], totals: st(5, 2, 2, 1, true, 18500),
  };
  const rk = (placement, perf, table = [1200, 800, -100, -400], before = 21000) => ({ table, placement, base: table[placement - 1], perf_bonus: perf, total: table[placement - 1] + (perf || 0), rs_before: before, rs_after: perf == null ? null : before + table[placement - 1] + perf });
  const mockStart = Number(new URLSearchParams(location.search).get("rs")) || 27300;
  session.ranked = rk(2, 45, [1200, 800, 370, 60, -400, -400, -730, -730], mockStart);
  // Seeds as the final tab shows them: four read, four worked out from RS.
  Object.assign(session.ranked, { seed: 2, teams: 8, team_seeds: [
    { name: "The Overdogs", seed: 1, rs: 110676 }, { name: "The Socialites", seed: 2, rs: 105135 }, { name: "The Mighty", seed: 3, rs: 102882 }, { name: "The Live Wires", seed: 4, rs: 102768 },
    { name: "The Boundless", seed: 5, rs: 101346, inferred: true }, { name: "The Tough Shells", seed: 6, rs: 94865, inferred: true }, { name: "The Steamrollers", seed: 7, rs: 94247, inferred: true }, { name: "The Big Splash", seed: 8, rs: 93821, inferred: true }] });
  // A run of earlier ranked games for the dashboard graph.
  const history = [];
  { let v = mockStart - 2600; const seq = [2, 3, 1, 4, 2, 2, 3, 1, 2, 4, 3, 2, 1, 3, 2, 2, 4, 1];
    seq.forEach((p, i) => { const t = [1200, 800, -100, -400][p - 1] + (p <= 2 ? 30 + (i * 37) % 90 : 0); history.push({ id: "h" + i, started_ms: s0 - (seq.length - i) * 5 * 3600e3, map: ["Monaco", "Kyoto 1568", "Seoul", "Galaxy Estates", "Las Vegas"][i % 5], mode: "Ranked", placement: p, rs_before: v, total: t, base: [1200, 800, -100, -400][p - 1], perf_bonus: p <= 2 ? t - [1200, 800, -100, -400][p - 1] : null, rs_after: v + t, has_report: false }); v += t; });
    const last = history[history.length - 1].rs_after; session.ranked.rs_before = last; session.ranked.rs_after = last + session.ranked.total;
    history.push({ id: session.id, started_ms: s0, map: "Monaco", mode: "Ranked", placement: 2, rs_before: last, total: session.ranked.total, base: 800, perf_bonus: 45, rs_after: last + session.ranked.total, has_report: true }); }
  session.map = "Monaco";
  const summaries = [{ id: session.id, started_ms: s0, ended_ms: session.ended_ms, mode: "Ranked", tournament: true, result: "out", matches: 2, totals: session.totals, footage_deleted: false, footage_bytes: 7.3e8, ranked: session.ranked, map: "Nozomi Citadel" },
    { id: "2026-11-26_10-55-00", started_ms: s0 - 0.6 * 3600e3, ended_ms: s0 - 0.6 * 3600e3 + 24 * 60e3, mode: "Ranked", private: true, tournament: true, result: "victory", matches: 2, totals: st(11, 5, 4, 2, true, 30000), footage_deleted: false, footage_bytes: 6.4e8, map: "Monaco" },
    { id: "2026-11-26_10-10-00", started_ms: s0 - 1 * 3600e3, ended_ms: s0 - 1 * 3600e3 + 14 * 60e3, mode: "Quick Cash", tournament: false, result: "defeat", matches: 1, totals: st(10, 13, 2, 1, true, 12000), footage_deleted: false, footage_bytes: 4.1e8, map: "Fangwai City" },
    { id: "2026-11-26_10-40-00", started_ms: s0 - 1.5 * 3600e3, ended_ms: s0 - 1.5 * 3600e3 + 16 * 60e3, mode: "Quick Cash", tournament: false, result: "victory", matches: 1, totals: st(12, 8, 5, 3, true, 20000), footage_deleted: false, footage_bytes: 4.9e8, map: "Galaxy Estates" },
    { id: "2026-11-26_09-30-00", started_ms: s0 - 2 * 3600e3, ended_ms: s0 - 2 * 3600e3 + 31 * 60e3, mode: "Ranked", tournament: true, result: "victory", matches: 3, totals: st(14, 6, 5, 3, true, 41000), footage_deleted: false, footage_bytes: 9.1e8, ranked: rk(1, 120), map: "Kyoto 1568" },
    { id: "2026-11-26_08-50-00", started_ms: s0 - 3 * 3600e3, ended_ms: s0 - 3 * 3600e3 + 18 * 60e3, mode: "Ranked", tournament: true, result: "out", matches: 2, totals: st(6, 7, 1, 0, true, 9000), footage_deleted: false, footage_bytes: 5.2e8, ranked: rk(3, null), map: "Seoul" },
    { id: "2026-11-25_20-00-00", started_ms: now - 30 * 3600e3, ended_ms: now - 30 * 3600e3 + 14 * 60e3, mode: "Quick Cash", tournament: false, result: "victory", matches: 1, totals: st(9, 3, 4, 2, true, 7000), footage_deleted: true, footage_bytes: 0 }];
  // Clips (`?os=linux` shows the Clips page in a browser).
  let clips = [
    { id: "c1", file: "Ranked - Monaco - Round 2 - a.mp4", name: "Ranked - Monaco - Round 2 - 2026-11-26 11-23-00", session_id: session.id, mode: "Ranked", map: "Monaco", round: "Round 2", start_ms: s0 + 23 * 60e3 - 31e3, end_ms: s0 + 23 * 60e3, press_ms: s0 + 23 * 60e3, duration_ms: 31000, size_bytes: 41e6, thumb: null, path: "/mock/clips/a.mp4", thumb_path: null },
    { id: "c2", file: "Ace on the roof.mp4", name: "Ace on the roof", session_id: "2026-11-01_10-00-00", mode: "Quick Cash", map: "Seoul", round: null, start_ms: s0 - 86400e3 * 3, end_ms: s0 - 86400e3 * 3 + 30e3, press_ms: s0 - 86400e3 * 3 + 30e3, duration_ms: 30000, size_bytes: 38e6, thumb: null, path: "/mock/clips/b.mp4", thumb_path: null },
  ];
  let settings = { player_name: "", quality: "low", record_audio: true, record_mic: false, mic_device: "", mic_device_name: "", mic_volume: 100, recordings_dir: "C:\\Users\\you\\Videos\\Finals Replay", storage_cap_gb: 40, game_process: "Discovery*.exe", diagnostics: true, diagnostics_cap_gb: 3, chunk_seconds: 120, close_to_tray: true, start_with_windows: true, check_updates: true, setup_done: !new URLSearchParams(location.search).has("setup") };
  const status = { game_running: true, capturing: true, recording: true, phase: "in_match", errors: [], footage_gb: 3.4, cap_gb: 40, frames_encoded: 1000, perf: { engine: "hardware", frames: 3600, cb_avg_us: 210, cb_max_us: 1900, wait_avg_us: 0, wait_max_us: 0, queue_avg: 0.4, queue_max: 3, duplicated: 0, dropped: 0 }, engine_fallback: false, ocr_ms: 22, ocr_ok: true, player_name_missing: true, diagnostics: true, last_frame_age_ms: 30, profile_warning: null,
    live: { id: "live", started_ms: now - 9 * 60e3, mode: "Ranked", tournament: true, rs_table: [1353, 1045, 613, 305, -136, -136, -468, -468], matches: [{ label: "Round 1", ended: true, stats: st(3, 1, 1, 0, true, 12000) }, { label: "Round 2", ended: false, stats: st(1, 0, 0, 1, false, null) }], totals: st(4, 1, 1, 1, true, 12000), recent: [[now - 60e3, "elim", "VICTIM99"], [now - 200e3, "death", "BADGUY"]], seed: 2, team_seeds: [{ name: "The Socialites", seed: 2, rs: 105135 }] } };
  return {
    invoke: async (cmd, args) => {
      switch (cmd) {
        case "get_settings": return settings;
        case "app_info": return { os: new URLSearchParams(location.search).get("os") || "windows", media_base: null };
        case "list_clips": return clips.map((c) => ({ ...c }));
        case "rename_clip": { const c = clips.find((x) => x.id === args.id); if (!c) throw "That clip is gone."; c.name = args.name; c.file = args.name + ".mp4"; return { ...c }; }
        case "delete_clip": clips = clips.filter((x) => x.id !== args.id); return null;
        case "export_clip": return "/home/you/Videos/Finals Replay/exports/" + (clips.find((x) => x.id === args.id)?.file || "clip.mp4");
        case "reveal_file": return null;
        case "save_settings": settings = args.settings; status.player_name_missing = !settings.player_name; return settings;
        case "hotkey_status": return { hyprland: !new URLSearchParams(location.search).has("nohypr"), lua_config: true, loader: new URLSearchParams(location.search).has("loader") };
        case "hotkey_from_event": {
          if (/^(Shift|Control|Alt|Meta)/.test(args.code)) return null;
          const mods = [args.sup && "SUPER", args.shift && "SHIFT", args.ctrl && "CTRL", args.alt && "ALT"].filter(Boolean);
          const n = /^F\d+$/.test(args.code) ? args.code : args.code.replace(/^(Key|Digit)/, "");
          if (/^(Key|Digit)/.test(args.code) && !mods.length) throw "A letter or digit needs a modifier (Super, Ctrl, Alt or Shift), or typing would break.";
          return [...mods, n].join(" + ");
        }
        case "hotkey_conflict": return args.key === "F8" ? "Save game clip" : null;
        case "hotkey_apply": return null;
        case "get_status": return status;
        case "take_open_game": return null;
        case "app_version": return "0.2.0";
        case "mic_test_start": mockMic = { volume: args.volume, t0: performance.now() }; return null;
        case "mic_test_stop": mockMic = null; return null;
        case "mic_test_volume": if (mockMic) mockMic.volume = args.volume; return null;
        case "mic_test_level": { if (!mockMic) return null; const t = (performance.now() - mockMic.t0) / 1000, talk = Math.max(0, Math.sin(t * 2.3)) * (0.6 + 0.4 * Math.sin(t * 17)); return Math.min(1, talk * mockMic.volume / 100 * 0.85); }
        case "list_mics": return [{ id: "{0.0.1.00000000}.{mic-array}", name: "Microphone Array (Realtek Audio)" }, { id: "{0.0.1.00000000}.{headset}", name: "Headset Microphone (USB Audio)" }];
        case "get_update": case "check_update":
          return new URLSearchParams(location.search).has("update") ? { version: "0.3.0", current: "0.2.0", notes: "- Update from inside the app\n- Faster exports" } : null;
        case "install_update": {
          let p = 0;
          await new Promise((done) => { const t = setInterval(() => { p = Math.min(1, p + 0.25); (mockListeners["update-progress"] || []).forEach((cb) => cb({ payload: p })); if (p >= 1) { clearInterval(t); done(); } }, 300); });
          return null;
        }
        case "export_game": {
          let p = 0;
          const emit = (payload) => (mockListeners.export || []).forEach((cb) => cb({ payload }));
          const t = setInterval(() => {
            p = Math.min(1, p + 0.2);
            if (p < 1) emit({ id: args.id, progress: p, path: null, error: null });
            else { clearInterval(t); emit({ id: args.id, progress: 1, path: `C:\\Users\\you\\Videos\\Finals Replay\\exports\\${args.id}.mp4`, error: null }); }
          }, 300);
          return null;
        }
        case "list_sessions": return summaries;
        case "post_discord": mockPosted.add(window.__mockView?.session?.id || "x"); return null;
        case "test_discord": if (!/^https:\/\/discord(app)?\.com\/api\/webhooks\//.test(args.webhook || "")) throw "That isn't a Discord webhook address."; return null;
        case "discord_take_pending": return [];
        case "discord_posted": return (args.ids || []).filter((i) => mockPosted.has(i));
        case "save_report_png": return "/home/you/Videos/Finals Replay/exports/report.png";
        case "delete_footage": { const x = summaries.find((v) => v.id === args.id); if (x) { x.footage_deleted = true; x.footage_deleted_by_user = true; x.footage_bytes = 0; } return null; }
        case "delete_session": { const i = summaries.findIndex((v) => v.id === args.id); if (i >= 0) summaries.splice(i, 1); return null; }
        case "ranked_history": return history;
        case "map_art": return Object.fromEntries([["Fangwai City", "2026-11-27_19-08-07", [186, 23, 68]], ["Galaxy Estates", "2026-11-26_16-06-38", [214, 127, 35]], ["Kyoto 1568", "2026-11-26_15-31-37", [186, 23, 68]], ["Nozomi Citadel", "2026-11-27_11-40-48", [165, 99, 196]]]
          .map(([m, f, c]) => [m, { images: [`/devtest/maps/${m}/${f}.jpg`], colour: c }]));
        case "get_session": {
          // Dev hook: ?real=<served recordings dir> loads a real report + chunks over HTTP.
          const real = new URLSearchParams(location.search).get("real");
          if (real) {
            const s = await fetch(`${real}/sessions/${args.id}.json`).then((r) => r.json());
            window.__mockView = { session: s, chunks: s.chunks.map((c) => ({ ...c, path: `${real}/chunks/${c.file}`, exists: true })), live: false };
            return window.__mockView;
          }
          return (window.__mockView = { session, chunks: [], live: false });
        }
        case "update_event": {
          const v = window.__mockView;
          for (const m of v.session.matches) for (const e of m.events) if (e.id === args.eventId) e.status = args.action === "remove" ? "removed" : "unverified";
          return v;
        }
        case "add_event": {
          const v = window.__mockView, m = [...v.session.matches].reverse().find((x) => x.started_ms <= args.tMs) || v.session.matches[0];
          m.events.push({ id: Date.now() % 1e9, t_ms: args.tMs, kind: args.kind, detail: "Added manually", source: "manual", confidence: 1, status: "unverified", range_start_ms: null, user_locked: true });
          m.events.sort((a, b) => a.t_ms - b.t_ms);
          return v;
        }
        case "set_event_who": {
          const v = window.__mockView;
          for (const m of v.session.matches) for (const e of m.events) if (e.id === args.eventId) {
            e.user_who = args.who || undefined;
            if (args.who) { e.detail = args.who; e.team = m.lobby?.players?.find((p) => p.name === args.who)?.team || null; }
          }
          return v;
        }
        case "set_ranked_rs": {
          const v = window.__mockView, r = (v.session.ranked ||= {});
          r.rs_before_manual = args.before; r.rs_after_manual = args.after;
          const st = r.rs_before_manual ?? r.rs_start ?? r.rs_before, en = r.rs_after_manual ?? r.rs_after;
          r.rs_start = st; r.rs_after = en; if (st != null && en != null) r.total = en - st;
          return v;
        }
        default: return null;
      }
    },
    listen: (ev, cb) => { (mockListeners[ev] ||= []).push(cb); },
  };
})();

// Native-feeling window: our top bar is the title bar (drag to move,
// double-click to maximise), with our own window buttons. No browser
// context menu or browser shortcuts.
(() => {
  const win = T?.window?.getCurrentWindow?.();
  const b = (id, f) => { const el = document.getElementById(id); if (el) el.onclick = f; };
  b("w-min", () => win?.minimize());
  b("w-max", () => win?.toggleMaximize());
  b("w-close", () => invoke("close_window").catch(() => win?.close()));
  b("update-btn", () => { if (state.updateP == null) showUpdate(); });
  document.addEventListener("contextmenu", (e) => { if (!e.target.closest("input, textarea, [contenteditable]")) e.preventDefault(); });
  document.addEventListener("keydown", (e) => {
    const k = e.key.toLowerCase();
    if (e.key === "F5" || e.key === "F7" || ((e.ctrlKey || e.metaKey) && ["r", "p", "f", "g", "j", "u", "s"].includes(k))) e.preventDefault();
  }, true);
})();

boot();

// ------------------------------------------------------- RS entered by hand
// Where the RS going in can be seen in the footage: your row on the first
// scoreboard read that showed it (any scoreboard read otherwise).
function rsMoments(s) {
  const reads = s.matches.flatMap((m) => m.roster_reads || []);
  const withRs = reads.filter((r) => r.rows.some((x) => x.own && x.rs != null)).map((r) => r.t_ms);
  const boards = [...reads.map((r) => r.t_ms), ...s.matches.flatMap((m) => (m.scoreboards || []).map((x) => x.t_ms))].sort((a, b) => a - b);
  const before = withRs[0] ?? boards[0] ?? (s.matches[0] ? s.matches[0].started_ms + 30000 : null);
  return { before };
}
function rsEditor(s) {
  const r = s.ranked;
  const start = r.rs_start ?? r.rs_before ?? r.rs_before_chained;
  // Only the RS going in is on screen during the game (your scoreboard row).
  const field = (id, label, manual, shown, find) => `<label>${label}
      <input type="number" id="${id}" min="0" max="200000" step="1" value="${manual ?? ""}" placeholder="${shown != null ? shown : "?"}">
      ${find ? `<button class="btn small" data-find="${id}" title="Show it in the video">▶</button>` : ""}</label>`;
  return `<div class="rs-pop panel" id="rs-pop" hidden>
    ${field("rs-b", "RS before", r.rs_before_manual, start, true)}
    ${field("rs-a", "RS after", r.rs_after_manual, r.rs_after, false)}
    <button class="btn small primary" id="rs-save">Save</button>
    <button class="btn small ghost" id="rs-cancel">Cancel</button>
  </div>`;
}
function wireRsEditor(s) {
  const r0 = s.ranked || {};
  const pop = $("#rs-pop"), btn = $("#rs-edit"); if (!pop || !btn) return;
  btn.onclick = () => { pop.hidden = !pop.hidden; if (!pop.hidden) $("#rs-b").focus(); };
  $("#rs-cancel").onclick = () => (pop.hidden = true);
  const at = rsMoments(s);
  $$("[data-find]", pop).forEach((b) => {
    b.onclick = (ev) => {
      ev.preventDefault();
      const t = at.before;
      if (t == null) { toast("No footage for this game."); return; }
      const go = () => { footage?.seek(t, false); };
      if (state.report.tab !== "replay") { state.report.tab = "replay"; drawReport(); $("#rs-pop").hidden = false; setTimeout(go, 50); } else go();
    };
  });
  const num = (id) => { const v = $(id).value.trim(); return v === "" ? null : Math.round(Number(v)); };
  $("#rs-save").onclick = async () => {
    const before = num("#rs-b"), after = num("#rs-a");
    // Name the field at fault. A value far from the other one (or with a
    // different digit count) is most likely a slipped key.
    const fields = [["#rs-b", "RS before", before, after ?? r0.rs_after], ["#rs-a", "RS after", after, before ?? r0.rs_start ?? r0.rs_before]];
    for (const el of ["#rs-b", "#rs-a"]) $(el).classList.remove("invalid");
    for (const [id, label, v, other] of fields) {
      let msg = null;
      if (v != null && (isNaN(v) || v < 0 || v > 200000)) msg = `${label} must be a number from 0 to 200,000.`;
      else if (v != null && other != null && (Math.abs(v - other) > 5000 || String(v).length !== String(other).length)) msg = `${v.toLocaleString("en-US")} looks like a typo (${label}); the other value is ${other.toLocaleString("en-US")}.`;
      if (msg) { $(id).classList.add("invalid"); $(id).focus(); toast(msg); return; }
    }
    try { state.report.view = await invoke("set_ranked_rs", { sessionId: s.id, before, after }); } catch (err) { toast(esc(err)); return; }
    state.ranked = null;
    const t = footage?.abs?.();
    if (!drawReport("edit") && t != null) footage?.seek(t, false);
  };
  for (const id of ["#rs-b", "#rs-a"]) $(id).onkeydown = (e) => { e.stopPropagation(); if (e.key === "Enter") $("#rs-save").click(); if (e.key === "Escape") pop.hidden = true; };
}
