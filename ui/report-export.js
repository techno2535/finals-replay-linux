// A game's report without the video: the plain-text summary and the picture
// (drawn on a canvas). The model and the text are pure, so they run under
// node for the tests (report-export.test.js); only drawReportPng needs a page.

const ReportExport = (() => {
  const signed = (v) => (v > 0 ? "+" : v < 0 ? "−" : "±") + Math.abs(v).toLocaleString();
  const kdOf = (e, d) => (e / Math.max(d, 1)).toFixed(2);
  const ordinal = (n) => n + ({ 1: "st", 2: "nd", 3: "rd" }[n % 100 > 10 && n % 100 < 14 ? 0 : n % 10] || "th");
  // Ranked places 5-6 and 7-8 are shared (out in knockout round 1).
  const placeShort = (p) => (p === 5 || p === 6 ? "5th–6th" : p === 7 || p === 8 ? "7th–8th" : ordinal(p));

  function modeName(s) {
    const m = (s.mode === "Ranked" ? "Ranked Cashout" : s.mode) || (s.tournament ? "Tournament" : "Match");
    const tail = s.tournament && s.mode && !/tour|rank|cashout/i.test(s.mode) ? " · tournament" : "";
    if (!s.private) return m + tail;
    return "Private Match" + (s.mode && s.mode !== "Private Match" ? ` · ${m}${tail}` : "");
  }

  function resultText(s) {
    const p = s.ranked?.placement;
    if (p) return `${placeShort(p)} place`;
    const last = s.matches?.length ? s.matches[s.matches.length - 1] : null;
    switch (s.result) {
      case "victory": return "Won";
      case "out": return s.tournament ? `Out${last ? " · " + last.label : ""}` : "Lost";
      case "advance": return "Advanced";
      case "generic": return "Finished";
      default: return "";
    }
  }

  const roundResult = (m) => ({ victory: "Won", out: "Out", advance: "Advanced", generic: "Ended" }[m.end_kind] || "");

  function whenText(ms) {
    return new Date(ms).toLocaleString(undefined, { weekday: "short", day: "numeric", month: "short", year: "numeric", hour: "numeric", minute: "2-digit" });
  }

  // The ranked change as the report's RS box shows it: where it started, where
  // it ended and the gain. Null when the game wasn't ranked or has no change yet.
  function rsOf(r) {
    if (!r || r.total == null) return null;
    const before = r.rs_start ?? r.rs_before ?? r.rs_before_chained ?? null;
    return { before, after: r.rs_after ?? null, change: r.total };
  }

  // The team scorecard: the same eight stats the game's TEAM PERFORMANCE tab
  // shows (the in-game name for objective score is "Objective", the count of
  // objectives "Obj."), the team's best per stat marked, and the team total.
  const TEAM_COLS = [["Combat", "combat"], ["Objective", "objective"], ["Support", "support"], ["Elims", "elims"], ["Assists", "assists"], ["Deaths", "deaths"], ["Revives", "revives"], ["Obj.", "objectives"]];
  const num = (v) => (v == null ? "—" : v.toLocaleString());

  // The team's best per stat, as the numbers say: highest (lowest deaths),
  // ties all, and never a stat nobody scored in. The game's yellow (the
  // stored `best`) only counts where a value is missing and the numbers can't
  // decide, and then only for a card no other number rules out. A card of
  // zeros and gaps gets none.
  function settleBest(rows) {
    for (const [, k] of TEAM_COLS) {
      const vals = rows.map((r) => r.stats[k]), present = vals.filter((v) => v != null);
      const top = present.length ? (k === "deaths" ? Math.min(...present) : Math.max(...present)) : null;
      const decided = present.length === rows.length;
      rows.forEach((r, i) => {
        const v = vals[i];
        const on = rows.length < 2 ? false
          : decided ? v === top && !(top === 0 && k !== "deaths")
          : r.best.has(k) && (v == null || v === top) && !(v != null && top === 0 && k !== "deaths");
        if (on) r.best.add(k); else r.best.delete(k);
      });
    }
    for (const r of rows) if (TEAM_COLS.every(([, k]) => !r.stats[k])) r.best.clear();
  }

  function teamModel(t) {
    if (!t?.cards?.length) return null;
    const rows = t.cards.map((c) => ({
      name: c.name, own: !!c.own, tag: c.tag ?? null, level: c.level ?? null, stats: c.stats || {}, best: new Set(c.best || []),
      career: { wins: c.wins ?? null, elims: c.career_elims ?? null, revives: c.career_revives ?? null },
    }));
    settleBest(rows);
    const total = {};
    for (const [, k] of TEAM_COLS) {
      const v = rows.map((r) => r.stats[k]).filter((x) => x != null);
      total[k] = v.length ? v.reduce((a, b) => a + b, 0) : null;
    }
    return { rows, total, scoreboard: t.source === "scoreboard" };
  }

  function model(s) {
    const t = s.totals;
    return {
      mode: modeName(s),
      map: s.map || "",
      when: whenText(s.started_ms),
      result: resultText(s),
      rounds: s.matches.map((m) => ({
        label: m.label, result: roundResult(m),
        elims: m.stats.elims, deaths: m.stats.deaths, assists: m.stats.assists, revives: m.stats.revives,
        kd: kdOf(m.stats.elims, m.stats.deaths), combat: m.stats.combat, support: m.stats.support, objective: m.stats.objective,
      })),
      totals: { elims: t.elims, deaths: t.deaths, assists: t.assists, revives: t.revives, kd: kdOf(t.elims, t.deaths), combat: t.combat, support: t.support, objective: t.objective },
      rs: rsOf(s.ranked),
      seed: s.ranked?.seed ?? null,
      teams: s.ranked?.teams ?? null,
      team: teamModel(s.team),
    };
  }

  function summaryText(s) {
    const m = model(s);
    const lines = [m.map ? `${m.mode} · ${m.map}` : m.mode, m.result ? `${m.when} · ${m.result}` : m.when];
    for (const r of m.rounds) lines.push(`${r.label}${r.result ? " · " + r.result : ""} · ${r.elims} K / ${r.deaths} D (${r.kd})`);
    const t = m.totals;
    lines.push(`Total · ${t.elims} K / ${t.deaths} D / ${t.assists} A / ${t.revives} R (K/D ${t.kd})`);
    if (m.rs) lines.push(`Ranked · ${m.rs.before != null && m.rs.after != null ? `${m.rs.before.toLocaleString()} → ${m.rs.after.toLocaleString()} RS (${signed(m.rs.change)})` : `${signed(m.rs.change)} RS`}`);
    if (m.seed) lines.push(`Seed · ${m.seed}${m.teams ? ` of ${m.teams}` : ""}`);
    if (m.team) {
      // A star marks the team's best, as the game's yellow does.
      const one = (name, st, best) => {
        const v = (k, unit = "") => `${num(st[k])}${unit}${best?.has(k) ? "★" : ""}`;
        return `${name} · ${v("elims", " K")} / ${v("assists", " A")} / ${v("deaths", " D")} / ${v("revives", " R")} · Combat ${v("combat")} · Objective ${v("objective")} · Support ${v("support")} · Objectives ${v("objectives")}`;
      };
      lines.push("", `Team${m.team.scoreboard ? " (from scoreboard)" : ""}`);
      for (const r of m.team.rows) lines.push(one(r.own ? `${r.name} (you)` : r.name, r.stats, r.best));
      lines.push(one("Team total", m.team.total));
    }
    return lines.join("\n");
  }

  // The message a Discord post carries with the picture: mode, map, placement
  // and the RS change, on one line.
  function discordLine(s) {
    const m = model(s);
    const parts = [m.mode, m.map, m.result];
    if (m.rs) parts.push(m.rs.before != null && m.rs.after != null ? `${m.rs.before.toLocaleString()} → ${m.rs.after.toLocaleString()} RS (${signed(m.rs.change)})` : `${signed(m.rs.change)} RS`);
    return parts.filter(Boolean).join(" · ");
  }

  // ---- the picture
  const W = 960, PAD = 36, SCALE = 2;
  const TEAM_ROW = 30, TEAM_CARD_H = 64 + 8 * TEAM_ROW + 8, TEAM_TOTAL_H = 84;
  const TEAM_LABELS = ["Combat Score", "Objective Score", "Support Score", "Eliminations", "Assists", "Deaths", "Revives", "Objectives"];
  const COLS = [["Elims", "elims"], ["Deaths", "deaths"], ["Assists", "assists"], ["Revives", "revives"], ["K/D", "kd"], ["Combat", "combat"], ["Support", "support"], ["Objective", "objective"]];

  async function drawReportPng(s) {
    const m = model(s);
    const css = getComputedStyle(document.documentElement);
    const c = (name, fb) => css.getPropertyValue(name).trim() || fb;
    const col = { bg: c("--bg", "#1D1A20"), panel: c("--panel", "#25222a"), panel2: c("--panel-2", "#2c2832"), line: c("--line", "#37323e"), text: c("--text", "#F1F2F4"), muted: c("--muted", "#9a96a1"), fin: c("--fin", "#D21F3C"), elim: c("--elim", "#3fd38a"), death: c("--death", "#ff5d5d"), best: c("--bookmark", "#f2c14e") };
    const body = c("--font-body", "sans-serif"), disp = c("--font-display", "sans-serif");
    // The bundled faces load on first use; draw only once they're in.
    await Promise.all(['700 20px "FR Saira Condensed"', '500 20px "FR Saira Condensed"', 'italic 800 20px "FR Saira Extra Condensed"', 'italic 400 20px "FR Saira Extra Condensed"'].map((f) => document.fonts.load(f).catch(() => {})));

    const ROW = 40, headH = m.rs ? 168 : 128;
    const teamH = m.team ? 24 + 30 + TEAM_CARD_H + 14 + TEAM_TOTAL_H : 0;
    const H = headH + 44 + ROW * (m.rounds.length + 1) + 16 + 50 + teamH;
    const cv = document.createElement("canvas");
    cv.width = W * SCALE; cv.height = H * SCALE;
    const g = cv.getContext("2d");
    g.scale(SCALE, SCALE);
    g.fillStyle = col.bg; g.fillRect(0, 0, W, H);
    g.fillStyle = col.fin; g.fillRect(0, 0, W, 5);

    const text = (str, x, y, font, color, align = "left") => { g.font = font; g.fillStyle = color; g.textAlign = align; g.textBaseline = "alphabetic"; g.fillText(str, x, y); };
    text(m.mode.toUpperCase(), PAD, 62, `italic 800 38px ${disp}`, col.text);
    text([m.map, m.when, m.seed ? `Seed ${m.seed}` : ""].filter(Boolean).join("  ·  "), PAD, 90, `500 20px ${body}`, col.muted);
    if (m.result) text(m.result.toUpperCase(), W - PAD, 62, `italic 800 38px ${disp}`, col.fin, "right");
    if (m.rs) {
      const line = m.rs.before != null && m.rs.after != null ? `${m.rs.before.toLocaleString()} → ${m.rs.after.toLocaleString()} RS` : "Rank score";
      text(line, PAD, 142, `500 22px ${body}`, col.muted);
      text(signed(m.rs.change), W - PAD, 146, `700 40px ${body}`, m.rs.change >= 0 ? col.elim : col.death, "right");
    }

    // Table: round and result on the left, numbers right-aligned in columns.
    const top = headH + 8, x0 = PAD, x1 = W - PAD, numW = 78;
    const colX = (i) => x1 - (COLS.length - 1 - i) * numW;
    g.fillStyle = col.panel; g.fillRect(x0, top, x1 - x0, ROW * (m.rounds.length + 2));
    text("ROUND", x0 + 14, top + 27, `700 16px ${disp}`, col.muted);
    COLS.forEach(([h], i) => text(h.toUpperCase(), colX(i), top + 27, `700 16px ${disp}`, col.muted, "right"));
    const row = (r, i, strong) => {
      const y = top + ROW * (i + 1);
      g.fillStyle = col.line; g.fillRect(x0, y, x1 - x0, 1);
      const f = `${strong ? 700 : 500} 21px ${body}`;
      text(r.label, x0 + 14, y + 27, f, col.text);
      if (r.result) text(r.result, x0 + 200, y + 27, `500 19px ${body}`, col.muted);
      COLS.forEach(([, k], ci) => {
        const v = r[k];
        const color = k === "elims" ? col.elim : k === "deaths" ? col.death : col.text;
        text(v == null ? "—" : String(v), colX(ci), y + 27, f, color, "right");
      });
    };
    m.rounds.forEach((r, i) => row(r, i, false));
    row({ label: "Total", ...m.totals }, m.rounds.length, true);
    // The team under it, laid out like the game's TEAM PERFORMANCE tab: a
    // card per teammate (yours lifted and marked), the team's best in each
    // stat in the game's yellow, and the team total along the bottom.
    if (m.team) {
      const T = m.team, y0 = top + ROW * (m.rounds.length + 2) + 24, gap = 14, cw = (x1 - x0 - gap * 2) / 3;
      text(T.scoreboard ? "TEAM · FROM SCOREBOARD" : "TEAM", x0, y0 + 14, `700 16px ${disp}`, col.muted);
      const cx0 = x0 + ((3 - T.rows.length) * (cw + gap)) / 2, cy0 = y0 + 30;
      const fit = (str, maxW, font) => {
        g.font = font;
        if (g.measureText(str).width <= maxW) return str;
        while (str.length > 1 && g.measureText(str + "…").width > maxW) str = str.slice(0, -1);
        return str + "…";
      };
      T.rows.forEach((r, i) => {
        const x = cx0 + i * (cw + gap);
        g.fillStyle = r.own ? col.panel2 : col.panel; g.fillRect(x, cy0, cw, TEAM_CARD_H);
        g.fillStyle = r.own ? col.fin : col.line; g.fillRect(x, cy0, cw, r.own ? 4 : 2);
        const sub = [r.tag, r.level != null ? `LVL ${r.level}` : ""].filter(Boolean).join("  ·  ");
        text(fit(r.name, cw - 28 - (r.own ? 46 : 0), `italic 800 24px ${disp}`), x + 14, cy0 + 32, `italic 800 24px ${disp}`, col.text);
        if (r.own) {
          g.font = `700 13px ${disp}`; const tw = g.measureText("YOU").width;
          g.fillStyle = col.fin; g.fillRect(x + cw - 14 - tw - 12, cy0 + 15, tw + 12, 20);
          text("YOU", x + cw - 14 - tw / 2 - 6, cy0 + 30, `700 13px ${disp}`, col.text, "center");
        }
        if (sub) text(sub, x + 14, cy0 + 52, `500 14px ${body}`, col.muted);
        TEAM_COLS.forEach(([, k], ri) => {
          const y = cy0 + 64 + ri * TEAM_ROW, best = r.best.has(k), v = r.stats[k];
          if (best) { g.fillStyle = col.best + "22"; g.fillRect(x + 6, y + 2, cw - 12, TEAM_ROW - 4); g.fillStyle = col.best; g.fillRect(x + 6, y + 2, 3, TEAM_ROW - 4); }
          text(TEAM_LABELS[ri], x + 18, y + 22, `500 17px ${body}`, best ? col.best : col.muted);
          text(num(v), x + cw - 16, y + 22, `700 19px ${body}`, best ? col.best : col.text, "right");
        });
      });
      // Totals: one cell per stat.
      const ty = cy0 + TEAM_CARD_H + 14, tw = x1 - x0, cell = tw / TEAM_COLS.length;
      g.fillStyle = col.panel; g.fillRect(x0, ty, tw, TEAM_TOTAL_H);
      g.fillStyle = col.fin; g.fillRect(x0, ty, 4, TEAM_TOTAL_H);
      text("TEAM TOTAL", x0 + 16, ty + 20, `700 13px ${disp}`, col.fin);
      TEAM_COLS.forEach(([h, k], i) => {
        const cxm = x0 + cell * i + cell / 2 + 2;
        text(h.toUpperCase(), cxm, ty + 41, `700 13px ${disp}`, col.muted, "center");
        text(num(T.total[k]), cxm, ty + 68, `700 24px ${body}`, col.text, "center");
      });
    }
    text("Finals Replay", W - PAD, H - 20, `italic 400 18px ${disp}`, col.muted, "right");

    return new Promise((resolve, reject) => cv.toBlob((b) => (b ? resolve(b) : reject(new Error("couldn't draw the picture"))), "image/png"));
  }

  return { model, summaryText, discordLine, drawReportPng, signed, placeShort, TEAM_COLS };
})();

if (typeof module !== "undefined") module.exports = ReportExport;
