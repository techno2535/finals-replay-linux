// Run with: node devtest/report-export.test.js
const assert = require("assert");
const R = require("../ui/report-export.js");

const st = (elims, deaths, assists, revives, combat, support, objective) => ({ elims, deaths, assists, revives, combat, support, objective });
const session = {
  started_ms: Date.UTC(2026, 10, 26, 18, 0), mode: "Ranked", map: "Monaco", tournament: true, private: false, result: "out",
  matches: [
    { label: "Round 1", end_kind: "advance", stats: st(8, 3, 2, 1, 4100, 900, 1200) },
    { label: "Round 2", end_kind: "out", stats: st(2, 0, 1, 0, null, null, null) },
  ],
  totals: st(10, 3, 3, 1, 4100, 900, 1200),
  ranked: { placement: 6, rs_before: 12300, rs_after: 12250, total: -50 },
};

const text = R.summaryText(session).split("\n");
assert.strictEqual(text[0], "Ranked Cashout · Monaco");
assert.ok(text[1].endsWith(" · 5th–6th place"), text[1]);
assert.strictEqual(text[2], "Round 1 · Advanced · 8 K / 3 D (2.67)");
assert.strictEqual(text[3], "Round 2 · Out · 2 K / 0 D (2.00)");
assert.strictEqual(text[4], "Total · 10 K / 3 D / 3 A / 1 R (K/D 3.33)");
assert.ok(text[5].startsWith("Ranked · ") && text[5].includes(" → ") && text[5].endsWith("RS (−50)"), text[5]);
assert.strictEqual(text.length, 6);

// Unranked: no RS line, result from the game; missing numbers stay out.
const plain = { ...session, mode: "Quick Cash", tournament: false, result: "victory", ranked: null, map: null };
const t2 = R.summaryText(plain).split("\n");
assert.strictEqual(t2[0], "Quick Cash");
assert.ok(t2[1].endsWith(" · Won"));
assert.ok(!t2.some((l) => l.startsWith("Ranked")));

// Ranked change with no readable start: just the change.
assert.ok(R.summaryText({ ...session, ranked: { total: 80 } }).endsWith("Ranked · +80 RS"));
// The model the picture draws from has a row per round and the RS change.
const m = R.model(session);
assert.strictEqual(m.rounds.length, 2);
assert.deepStrictEqual(m.rs, { before: 12300, after: 12250, change: -50 });
assert.strictEqual(R.model({ ...session, ranked: null }).rs, null);
// A seed shows in the summary and the model; without one nothing is added.
const seeded = R.summaryText({ ...session, ranked: { ...session.ranked, seed: 2, teams: 8 } }).split("\n");
assert.strictEqual(seeded[seeded.length - 1], "Seed · 2 of 8");
assert.strictEqual(R.model({ ...session, ranked: { ...session.ranked, seed: 2, teams: 8 } }).seed, 2);
assert.strictEqual(R.model(session).seed, null);

// The team scorecard: rows, the best per stat, the total, and the text.
const card = (name, own, [combat, objective, support, elims, assists, deaths, revives, objectives], best) => ({ name, own, level: 100, stats: { combat, objective, support, elims, assists, deaths, revives, objectives }, best });
const team = { source: "summary", cards: [
  card("PlayerTwo", false, [1764, 1700, 1559, 1, 1, 6, 0, 5], ["support", "deaths", "objectives"]),
  card("PlayerOne", true, [4018, 3200, 1140, 6, 2, 6, 1, 5], ["combat", "objective", "elims", "deaths", "objectives"]),
  card("PlayerThree", false, [3035, 1700, 571, 5, 3, 7, 2, 5], ["assists", "revives", "objectives"]),
] };
assert.strictEqual(R.model(session).team, null);
const tm = R.model({ ...session, team }).team;
assert.strictEqual(tm.rows.length, 3);
assert.deepStrictEqual([tm.total.combat, tm.total.objective, tm.total.support, tm.total.elims, tm.total.assists, tm.total.deaths, tm.total.revives, tm.total.objectives], [8817, 6600, 3270, 12, 6, 19, 3, 15]);
assert.ok(tm.rows[1].own && tm.rows[1].best.has("combat") && !tm.rows[0].best.has("combat"));
const tt = R.summaryText({ ...session, team }).split("\n");
const at = tt.indexOf("Team");
assert.ok(at > 0 && tt[at - 1] === "", tt.join("|"));
assert.strictEqual(tt[at + 1], "PlayerTwo · 1 K / 1 A / 6 D★ / 0 R · Combat 1,764 · Objective 1,700 · Support 1,559★ · Objectives 5★");
assert.strictEqual(tt[at + 2], "PlayerOne (you) · 6 K★ / 2 A / 6 D★ / 1 R · Combat 4,018★ · Objective 3,200★ · Support 1,140 · Objectives 5★");
assert.strictEqual(tt[at + 4], "Team total · 12 K / 6 A / 19 D / 3 R · Combat 8,817 · Objective 6,600 · Support 3,270 · Objectives 15");
assert.strictEqual(tt.length, at + 5);
// Built from the scoreboards, it says so; a missing stat stays a dash.
const sb = R.summaryText({ ...session, team: { source: "scoreboard", cards: [{ name: "A", own: true, stats: { elims: 2 }, best: [] }, { name: "B", stats: { elims: 1 } }] } }).split("\n");
assert.ok(sb.includes("Team (from scoreboard)"));
assert.strictEqual(sb[sb.length - 1], "Team total · 3 K / — A / — D / — R · Combat — · Objective — · Support — · Objectives —");
// Highlights follow the numbers whatever was stored; a gap leaves it to the colour; a card of zeros gets none.
const odd = R.model({ ...session, team: { source: "scoreboard", cards: [
  card("Zero", false, [0, 0, 0, 0, 0, 0, 0, 0], ["deaths", "combat"]),
  card("You", true, [4018, 3200, 1140, 6, 2, 6, 1, null], ["combat", "objective", "elims"]),
  card("Big", false, [12345, 10200, 9800, 0, 0, 0, 0, null], ["combat"]),
] } }).team;
assert.deepStrictEqual([...odd.rows[0].best], []);
assert.deepStrictEqual([...odd.rows[1].best].sort(), ["assists", "elims", "revives"]);
assert.deepStrictEqual([...odd.rows[2].best].sort(), ["combat", "deaths", "objective", "support"]);
const gap = R.model({ ...session, team: { source: "summary", cards: [card("A", false, [500, 1, 1, 1, 1, 1, 1, 1], ["combat"]), card("B", false, [900, 1, 1, 1, 1, 1, 1, 1], ["combat"]), card("C", false, [null, 1, 1, 1, 1, 1, 1, 1], ["combat"])] } }).team;
assert.deepStrictEqual(gap.rows.map((r) => r.best.has("combat")), [false, true, true]);
assert.strictEqual(R.model({ ...session, team: { source: "summary", cards: [card("Solo", true, [5, 5, 5, 5, 5, 5, 5, 5], ["combat"])] } }).team.rows[0].best.size, 0);
// The Discord message: mode, map, placement and RS change on one line.
const line = R.discordLine(session);
assert.ok(line.startsWith("Ranked Cashout · Monaco · 5th–6th place · ") && line.includes(" → ") && line.endsWith("RS (−50)"), line);
assert.strictEqual(R.discordLine({ ...session, ranked: null, map: null, mode: "Quick Cash", result: "victory", tournament: false }), "Quick Cash · Won");
assert.ok(R.discordLine({ ...session, ranked: { total: 80 } }).endsWith(" · +80 RS"));
console.log("report-export: ok");
