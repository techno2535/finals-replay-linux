//! Turns OCR observations into game signals. Pure logic: no Windows APIs, so the
//! whole thing is unit-testable and can be replayed over saved diagnostics.
//!
//! Elim/death candidates are held briefly (`MERGE_HOLD_MS`) so that the same
//! event seen in several places (popup + killfeed + death screen) is merged into
//! one signal with higher confidence instead of being double-counted.

use std::collections::HashMap;

use crate::hud::{HudProfile, any_match};
use crate::text::{best_name_match, name_similarity, norm_alnum, parse_cell, parse_int, same_team_colour};
use crate::types::{EndKind, Observation, OcrLine, OcrWord, ScoreRow, Signal, Source};

// Killfeed entries can show up a few seconds after the popup, so hold
// candidates long enough to merge them.
const MERGE_HOLD_MS: i64 = 8_000;
/// The same team seeds read again within this are not reported again.
const SEEDS_REPEAT_MS: i64 = 3_000;
/// Confidence of an elim or death from your killfeed row read once, and
/// read again.
const KILLFEED_ONE_READ: f32 = 0.7;
const KILLFEED_REREAD: f32 = 0.8;
const ELIM_MERGE_WINDOW_MS: i64 = 6_000;
const DEATH_MERGE_WINDOW_MS: i64 = 9_000;
const DEATH_CLEAR_MS: i64 = 5_000;
/// Popups this long after your death are a spectated teammate's.
const SPECTATE_AFTER_MS: i64 = 3_000;
/// A death keeps you on the respawn screen for a while (often 20-30 s); don't
/// start a new death before this, whatever the screen shows in between.
const DEAD_MIN_MS: i64 = 15_000;
/// Revive/respawn prompts within this long of a death's start are that death.
const DEATH_CONTINUE_MS: i64 = 45_000;
/// A teammate's revive takes at least this long after the death.
const REVIVE_MIN_MS: i64 = 3_000;
/// The death screen fades out for a moment after the revive row appears.
const REVIVE_SETTLE_MS: i64 = 3_500;
const KILLFEED_MEMORY_MS: i64 = 15_000;
/// A killfeed entry not read for this long has left the feed.
const KILLFEED_GONE_MS: i64 = 2_500;
const POPUP_MEMORY_MS: i64 = 3_000;
/// A second row reading at least this like the first is a twin, not a garble.
const TWIN_SIMILARITY: f32 = 0.85;

/// A killfeed row with no killer, waiting to prove it's a self-elimination.
#[derive(Debug, Clone)]
struct SelfCand {
    key: String,
    name: String,
    rgb: Option<[u8; 3]>,
    first: i64,
    last: i64,
    reads: u32,
    done: bool,
}

#[derive(Debug, Clone)]
struct Pending {
    sig: Signal,
}

pub struct Detector {
    prof: HudProfile,
    player: String,
    latest_t: i64,
    pending: Vec<Pending>,
    // de-duplication memory
    /// (player is the killer?, other name, last seen)
    /// (you are the killer, other name, last seen, copies on screen at once)
    killfeed_seen: Vec<(bool, String, i64, Copies)>,
    /// All killfeed entries: (killer key, victim key, last seen)
    /// (killer, victim, last seen, copies on screen at once)
    feed_seen: Vec<(String, String, i64, Copies)>,
    chat_seen: Vec<(String, i64)>,
    last_own_wipe: i64,
    last_roster: i64,
    popup_seen: Vec<(String, i64)>,
    dead: bool,
    dead_last_seen: i64,
    /// Last respawn countdown read: (time, seconds shown).
    respawn_timer: Option<(i64, i32)>,
    dead_since: i64,
    last_inmatch: i64,
    last_assist: i64,
    last_revive: i64,
    /// When a teammate last revived the player (killfeed "+" row, first sight
    /// of each row): ends the current death, so dying again soon after is a
    /// new death rather than more of the old one.
    revived_at: i64,
    revive_rows: Vec<(String, i64)>,
    last_round: (String, i64),
    /// Ranked readings: candidate own RS awaiting a second agreeing read, and
    /// the last time each ranked screen was reported.
    rs_pending: Option<(i32, i64)>,
    /// E/A/D/R digits from the strip crop of the same frame, as words placed
    /// at the real column positions (merged into the full-screen read).
    sb_core: Option<(i64, Vec<OcrLine>)>,
    self_cands: Vec<SelfCand>,
    /// When a killer-less row naming the player settled (their own elimination).
    self_kill_at: Option<i64>,
    /// The last full-screen read while a scoreboard was up (for a strip crop
    /// that arrives just after it).
    last_full: Option<(i64, Vec<OcrLine>)>,
    last_player_rs: (i32, i64),
    last_table_t: i64,
    /// PORT: the RS table's values as its own crop read them: (values, times
    /// read, last read at).
    table_reads: Vec<(Vec<i32>, u32, i64)>,
    last_place_t: i64,
    last_menu_rs: (i32, i64),
    last_mode: (String, i64),
    /// When a private-match screen was last read.
    last_private: i64,
    last_map: (String, i64),
    last_end: HashMap<&'static str, i64>,
    last_menu: i64,
    last_menu_emit: i64,
    sb_last_read: Option<(ScoreRow, i64)>,
    sb_last_emitted: Option<ScoreRow>,
    sb_headers_seen: i64,
    /// Last row-by-row scoreboard read (`sb_rows`): while those come in, the
    /// full-screen read only adds the team labels and cash.
    last_rows_t: i64,
    /// Team labels and cash from the last full-screen read, and your team's cash.
    last_teams: (i64, Vec<crate::lobby::RosterTeam>, Option<i64>),
    /// Post-match overview: a read awaiting a second agreeing one, and the
    /// last one reported.
    overview_pending: Option<(ScoreRow, i64)>,
    overview_sent: Option<(ScoreRow, i64)>,
    team: crate::team::Reader,
    /// The last full-screen read's board was the post-match tab.
    board_post: (i64, bool),
    last_final_board: i64,
    last_rs_update: ((Option<i32>, Option<i32>, Option<i32>), i64),
    rs_update_sent: (Option<i32>, Option<i32>, Option<i32>),
    /// The finishing-position figure's colour, as last read this panel.
    rs_loss: Option<bool>,
    /// The team seeds last reported, and when (the same read repeats every
    /// frame on the result tab).
    last_seeds: (Vec<crate::seeds::SeedRead>, i64),
}

impl Detector {
    pub fn new(prof: HudProfile, player_name: &str) -> Self {
        Self {
            prof,
            player: player_name.trim().to_string(),
            latest_t: 0,
            pending: Vec::new(),
            killfeed_seen: Vec::new(),
            feed_seen: Vec::new(),
            chat_seen: Vec::new(),
            last_own_wipe: i64::MIN / 2,
            last_roster: i64::MIN / 2,
            popup_seen: Vec::new(),
            dead: false,
            dead_last_seen: 0,
            respawn_timer: None,
            dead_since: i64::MIN / 2,
            last_inmatch: i64::MIN / 2,
            last_assist: i64::MIN / 2,
            last_revive: i64::MIN / 2,
            revived_at: i64::MIN / 2,
            revive_rows: Vec::new(),
            last_round: (String::new(), i64::MIN / 2),
            rs_pending: None,
            sb_core: None,
            last_rows_t: 0,
            last_teams: (0, Vec::new(), None),
            overview_pending: None,
            overview_sent: None,
            team: Default::default(),
            board_post: (0, false),
            last_final_board: 0,
            last_rs_update: ((None, None, None), 0),
            rs_update_sent: (None, None, None),
            rs_loss: None,
            last_seeds: (Vec::new(), i64::MIN / 2),
            self_cands: Vec::new(),
            self_kill_at: None,
            last_full: None,
            last_player_rs: (0, i64::MIN / 2),
            last_table_t: i64::MIN / 2,
            table_reads: Vec::new(),
            last_place_t: i64::MIN / 2,
            last_menu_rs: (0, i64::MIN / 2),
            last_mode: (String::new(), i64::MIN / 2),
            last_private: i64::MIN / 2,
            last_map: (String::new(), i64::MIN / 2),
            last_end: HashMap::new(),
            last_menu: i64::MIN / 2,
            last_menu_emit: i64::MIN / 2,
            sb_last_read: None,
            sb_last_emitted: None,
            sb_headers_seen: i64::MIN / 2,
        }
    }

    pub fn set_player_name(&mut self, name: &str) {
        self.player = name.trim().to_string();
    }

    pub fn profile(&self) -> &HudProfile {
        &self.prof
    }

    /// True while a scoreboard was seen in the last 2 seconds (OCR thread speeds up).
    pub fn scoreboard_active(&self, now: i64) -> bool {
        now - self.sb_headers_seen < 2_000
    }

    fn in_regions(list: &[String], region: &str) -> bool {
        list.iter().any(|r| r == region)
    }

    /// Process one observation; returns signals that are ready.
    pub fn feed(&mut self, obs: &Observation) -> Vec<Signal> {
        let t = obs.t_ms;
        self.latest_t = self.latest_t.max(t);
        let mut out = Vec::new();
        let region = obs.region.as_str();
        let lines: Vec<OcrLine> = obs
            .lines
            .iter()
            .map(|l| {
                let mut l = l.clone();
                let fix = |t: &str| t.split(' ').map(crate::text::caps_l_to_i).collect::<Vec<_>>().join(" ");
                l.text = fix(&l.text).to_uppercase().trim().to_string();
                for w in &mut l.words {
                    w.text = fix(&w.text).to_uppercase();
                }
                l
            })
            .collect();

        let rules = self.prof.def.rules.clone();

        if region == "sb_rows" {
            // The post-match tab: the game's final rows.
            let post = self.board_post.1 && (t - self.board_post.0).abs() < 3_000;
            if post {
                if let Some(rows) = parse_rows(&self.prof, &self.player, &lines) {
                    if t - self.last_final_board >= 1_500 {
                        self.last_final_board = t;
                        out.push(Signal::FinalBoard { t, rows });
                    }
                }
                return out;
            }
            if let Some(rows) = parse_rows(&self.prof, &self.player, &lines) {
                self.last_rows_t = t;
                let fresh = (t - self.last_teams.0).abs() < 3_000;
                let teams = if fresh { self.last_teams.1.clone() } else { Vec::new() };
                if let Some(own) = rows.iter().find(|r| r.own) {
                    let mut row = own.stats.clone();
                    if fresh {
                        row.team_cash = self.last_teams.2;
                    }
                    self.sb_headers_seen = t;
                    if let Some(sig) = self.accept_own_row(t, row) {
                        out.push(sig);
                    }
                    if let Some(rs) = own.rs {
                        self.player_rs_read(t, rs, &mut out);
                    }
                }
                if t - self.last_roster >= 1_000 {
                    self.last_roster = t;
                    out.push(Signal::Roster { t, rows, teams });
                }
            }
            return out;
        }
        if region == "sb_core" {
            let extra = core_words(&rules.scoreboard_columns, &lines);
            // A full-screen read just before this (replays from saved frames):
            // read the scoreboard again with the digits added.
            if let Some((ft, full)) = self.last_full.clone() {
                if (t - ft).abs() < 1_500 && !extra.is_empty() {
                    let merged: Vec<OcrLine> = full.into_iter().chain(extra.iter().cloned()).collect();
                    if let Some(sig) = self.detect_scoreboard(t, &merged) {
                        out.push(sig);
                    }
                }
            }
            self.sb_core = Some((t, extra));
            return out;
        }
        // The full-screen read misses lone digits; add the strip crop's.
        let lines = if region == "full" {
            match &self.sb_core {
                Some((ct, extra)) if (t - *ct).abs() < 1_500 && !extra.is_empty() => lines.iter().cloned().chain(extra.iter().cloned()).collect(),
                _ => lines,
            }
        } else {
            lines
        };

        if Self::in_regions(&rules.match_timer_regions, region) {
            let timer = lines.iter().any(|l| {
                self.prof.match_timer.is_match(&l.text) || l.words.iter().any(|w| self.prof.match_timer.is_match(&w.text))
            });
            if timer && t - self.last_inmatch >= 1_000 {
                self.last_inmatch = t;
                // The clock's value, only from its own place (a second timer
                // sits just below it).
                let clock = lines.iter().filter(|l| in_zone(Claim::MatchClock, l)).find_map(|l| {
                    l.words.iter().find(|w| self.prof.match_timer.is_match(&w.text)).and_then(|w| parse_clock(&w.text))
                });
                out.push(Signal::InMatch { t, clock });
            }
        }

        if Self::in_regions(&rules.elim_popup_regions, region) {
            self.detect_popups(t, &lines);
        }

        if Self::in_regions(&rules.death_screen_regions, region) {
            for (i, l) in lines.iter().enumerate() {
                if any_match(&self.prof.death_screen, &l.text) && in_zone(Claim::DeathScreen, l) {
                    // "GETTING REVIVED" / "RESPAWN AVAILABLE IN" only happen
                    // during a death: soon after one, they're still that death.
                    // The respawn countdown tells them apart: a count that
                    // carries on from the last one is the same death.
                    let u = l.text.to_uppercase();
                    let timer = if u.contains("AVAI") { trailing_number(&u) } else { None };
                    // "GETTING REVIVED" lingers a moment after the revive row.
                    if self.revived_at > self.dead_since && t - self.revived_at < REVIVE_SETTLE_MS {
                        continue;
                    }
                    let revived = self.revived_at > self.dead_since;
                    if revived && self.dead {
                        self.dead = false;
                    }
                    let continuing = !self.dead
                        && !revived
                        && self.dead_since > 0
                        && t - self.dead_since < DEATH_CONTINUE_MS
                        && match timer {
                            Some(n) => self.respawn_timer.map(|(lt, ln)| (n - (ln - ((t - lt) / 1000) as i32)).abs() <= 3).unwrap_or(false),
                            None => u.contains("REVIV") && t - self.dead_last_seen < 12_000,
                        };
                    // A countdown that jumps back up is a new death, even if
                    // the last one never visibly ended (scoreboard open, etc.).
                    let restarted = match (timer, self.respawn_timer) {
                        (Some(n), Some((lt, ln))) => n >= 15 && n > ln - ((t - lt) / 1000) as i32 + 5,
                        _ => false,
                    };
                    if let Some(n) = timer {
                        self.respawn_timer = Some((t, n));
                    }
                    if restarted && self.dead && t - self.dead_since > 5_000 {
                        self.dead = false;
                    }
                    if continuing {
                        self.dead = true;
                        self.dead_last_seen = t;
                        continue;
                    }
                    let feed: Vec<String> = self.feed_seen.iter().flat_map(|(a, b, ..)| [a.clone(), b.clone()]).collect();
                    let named = self.extract_killer(&lines, i);
                    // The player's own name only counts as the killer when the
                    // text says "Eliminated by" before it (their own grenade,
                    // a fall), not a label elsewhere on the respawn screen.
                    // Same line, or a name line right under the heading: not a
                    // label elsewhere on the screen that follows it in the read.
                    let heading = named.is_some()
                        && (self.prof.death_killer.is_match(&lines[i].text) || lines.get(i + 1).is_some_and(|n| (n.bbox().1 - lines[i].bbox().1).abs() <= 0.06));
                    let killer = named.or_else(|| card_candidates(&obs.lines, rules.death_card_rect, &feed).into_iter().next());
                    self.death_seen(t, killer, Source::DeathScreen, 0.8, region == "card", heading);
                }
            }
        }

        if matches!(region, "full" | "top") {
            self.detect_ranked_screens(t, &lines, &mut out);
        }
        if region == "rewards" {
            self.detect_rewards_table(t, &lines, true, &mut out);
        }
        if matches!(region, "full" | "center") {
            self.detect_seeds(t, &lines, &mut out);
        }
        if region == "full" {
            if let Some(row) = parse_overview(&lines) {
                let agreed = self.overview_pending.as_ref().is_some_and(|(r, pt)| *r == row && t - pt < 10_000);
                let sent = self.overview_sent.as_ref().is_some_and(|(r, st)| *r == row && t - st < 300_000);
                if agreed && !sent {
                    self.overview_sent = Some((row.clone(), t));
                    out.push(Signal::FinalStats { t, row: row.clone() });
                }
                self.overview_pending = Some((row, t));
            }
        }
        if region == "full" {
            if let Some(cards) = self.team.feed(t, &lines) {
                out.push(Signal::TeamCards { t, cards });
            }
        }
        if region == "sb_rs" && self.scoreboard_active(t) {
            self.detect_player_rs(t, &lines, &mut out);
        }

        if region == "killfeed" {
            // Original casing: killfeed names are shown mixed-case.
            self.detect_killfeed(t, &obs.lines, &mut out);
        }
        if Self::in_regions(&rules.chat_regions, region) {
            self.detect_chat(t, &obs.lines, &mut out);
        }
        if matches!(region, "center" | "full" | "bar") && lines.iter().any(|l| any_match(&self.prof.own_team_wipe, &l.text) && in_zone(Claim::TeamWipe, l)) {
            if t - self.last_own_wipe > 30_000 {
                out.push(Signal::OwnTeamWiped { t });
            }
            self.last_own_wipe = t;
        }

        if matches!(region, "killfeed" | "full" | "top") {
            if let Some(name) = detect_map(&self.prof.def.rules.maps, &lines) {
                if !(self.last_map.0 == name && t - self.last_map.1 < 60_000) {
                    out.push(Signal::Map { t, name: name.clone() });
                }
                self.last_map = (name, t);
            }
        }

        // Main-menu frames show playlist tiles with mode names: don't read those
        // as the current mode/round.
        let menu_now = region == "full" && self.detect_menu(t, &lines, &mut out);
        if region == "full" || region == "center" {
            self.detect_private(t, &lines, &mut out);
        }
        if (region == "full" || region == "center") && !menu_now && t - self.last_menu > 2_500 {
            self.detect_banners(t, &lines, &mut out);
        }
        if Self::in_regions(&rules.match_end_regions, region) && !menu_now {
            self.detect_match_end(t, &lines, &mut out);
        }
        // While the row-by-row read works, the full-screen read only gives the
        // team labels and cash.
        if region == "full" {
            if let Some(l) = BoardLayout::measure(&rules, &lines) {
                self.board_post = (t, l.post);
            }
        }
        let rows_live = self.last_rows_t > 0 && t - self.last_rows_t < 2_500;
        if region == "full" && !menu_now && rows_live {
            if count_headers(&self.prof, &lines) >= self.prof.def.rules.scoreboard_min_headers {
                self.sb_headers_seen = t;
            }
            if let Some((_, teams)) = parse_roster(&self.prof, &self.player, &lines) {
                let own_cash = own_team_cash(&self.prof, &lines).or_else(|| parse_scoreboard(&self.prof, &self.player, &lines).and_then(|r| r.team_cash));
                self.last_teams = (t, teams, own_cash);
            }
        }
        if region == "full" && !menu_now && !rows_live {
            if let Some(sig) = self.detect_scoreboard(t, &lines) {
                out.push(sig);
            }
            // After the read above, so a scoreboard's first frame counts.
            if self.scoreboard_active(t) {
                self.last_full = Some((t, lines.clone()));
            }
            if let Some((rows, teams)) = parse_roster(&self.prof, &self.player, &lines) {
                let own_cash = parse_scoreboard(&self.prof, &self.player, &lines).and_then(|r| r.team_cash);
                self.last_teams = (t, teams.clone(), own_cash);
                if t - self.last_roster >= 2_000 {
                    self.last_roster = t;
                    out.push(Signal::Roster { t, rows, teams });
                }
            }
        }

        // Death state clears once the death screen has been gone a while.
        if self.dead && t - self.dead_last_seen > DEATH_CLEAR_MS && t - self.dead_since > DEAD_MIN_MS {
            self.dead = false;
        }

        self.killfeed_seen.retain(|e| t - e.2 < KILLFEED_MEMORY_MS);
        self.feed_seen.retain(|e| t - e.2 < KILLFEED_MEMORY_MS);
        self.chat_seen.retain(|(_, ts)| t - *ts < 60_000);
        self.popup_seen.retain(|(_, ts)| t - *ts < POPUP_MEMORY_MS);

        out.extend(self.flush(t));
        out
    }

    /// Emit pending elim/death candidates older than the merge hold. Pass
    /// `i64::MAX` to flush everything (end of session).
    pub fn flush(&mut self, now: i64) -> Vec<Signal> {
        let mut ready = Vec::new();
        let mut keep = Vec::new();
        for p in self.pending.drain(..) {
            if now == i64::MAX || now - p.sig.t() >= MERGE_HOLD_MS {
                ready.push(p.sig);
            } else {
                keep.push(p);
            }
        }
        self.pending = keep;
        ready.sort_by_key(|s| s.t());
        ready
    }

    // ---------------------------------------------------------------- popups

    /// Dead and watching a teammate: the game shows their popups ("ELIMINATED
    /// PLAYER_FOXTROT" for their kill, Skyway 2026-12-01), which aren't yours. A
    /// popup right after your death can still be your trade, and once the
    /// respawn countdown has run out you're back.
    fn spectating(&self, t: i64) -> bool {
        let revived = self.revived_at > self.dead_since;
        let counting = self.respawn_timer.map(|(lt, n)| n as i64 * 1000 - (t - lt) > -500).unwrap_or(true);
        self.dead && !revived && t - self.dead_since >= SPECTATE_AFTER_MS && t - self.dead_last_seen <= 4_000 && counting
    }

    fn detect_popups(&mut self, t: i64, lines: &[OcrLine]) {
        if self.spectating(t) {
            return;
        }
        for (i, l) in lines.iter().enumerate() {
            let text = &l.text;
            if any_match(&self.prof.elim_popup, text) && !any_match(&self.prof.elim_popup_exclude, text) && in_zone(Claim::ElimPopup, l) {
                // The real popup is two lines: "ELIMINATED <victim>" (stylised,
                // often misread) over "ELIMINATION +250" (the score line, which
                // never names anyone).
                let victim = if text.starts_with("ELIMINATION") {
                    None
                } else {
                    let _ = i;
                    clean_name(&strip_keywords(text, &["YOU ELIMINATED", "ELIMINATED"])).filter(|v| plausible_name(v))
                };
                if !self.player.is_empty() {
                    if let Some(v) = &victim {
                        if name_similarity(&self.player, v) >= self.prof.def.name_similarity {
                            continue; // our own name: not an elim popup
                        }
                    }
                }
                let key = victim.as_deref().map(norm_alnum).unwrap_or_default();
                // Any popup sighting shortly after another is the same popup,
                // unless both name clearly different victims.
                let mut named_late = false;
                if let Some(seen) = self.popup_seen.iter_mut().find(|(k, _)| {
                    k.is_empty() || key.is_empty() || name_similarity(k, &key) >= 0.5
                }) {
                    if seen.0.is_empty() && !key.is_empty() {
                        seen.0 = key.clone();
                        named_late = true;
                    }
                    seen.1 = t; // same popup still on screen
                    if !named_late {
                        continue;
                    }
                }
                if named_late {
                    // The popup's first reads had no name (the stylised word
                    // misread); a later one has.
                    if let Some(v) = &victim {
                        self.name_nameless_popup_elim(t, v);
                    }
                    continue;
                }
                self.popup_seen.push((key, t));
                self.add_elim(t, victim, Source::Popup, 0.7, false);
            }
            if any_match(&self.prof.assist_popup, text) {
                // The popup stays up ~3-4 s: one popup is one assist.
                if t - self.last_assist > 2_500 {
                    self.pending.push(Pending { sig: Signal::Assist { t } });
                }
                self.last_assist = t;
            }
            if any_match(&self.prof.revive_popup, text)
                && !any_match(&self.prof.revive_popup_exclude, text)
                && t - self.last_revive > 4_000
            {
                self.last_revive = t;
                self.pending.push(Pending { sig: Signal::Revive { t } });
            }
        }
    }

    fn extract_killer(&self, lines: &[OcrLine], i: usize) -> Option<String> {
        if let Some(c) = self.prof.death_killer.captures(&lines[i].text) {
            if let Some(m) = c.get(1) {
                return clean_name(m.as_str());
            }
        }
        // "ELIMINATED BY" on one line, name on the next
        if lines[i].text.ends_with(" BY") || lines[i].text == "ELIMINATED BY" {
            // (Not the card's level number, the next line of the card's own read.)
            if let Some(n) = lines.get(i + 1).filter(|n| n.text.chars().any(|c| c.is_alphabetic())) {
                return clean_name(&n.text);
            }
        }
        None
    }

    // -------------------------------------------------------------- killfeed

    fn detect_killfeed(&mut self, t: i64, lines: &[OcrLine], out: &mut Vec<Signal>) {
        let thr = self.prof.def.name_similarity;
        // Identical rows on screen at once are separate kills (an instant
        // revive, then the same kill again): count copies per frame.
        let mut frame_copies: Vec<usize> = vec![0; self.feed_seen.len()];
        let mut extra: Vec<Option<Signal>> = vec![None; self.feed_seen.len()];
        // Every entry, for the team-fight / lobby model.
        for row in &regroup_rows(lines) {
            // "> Victim" with nothing before the arrow: a self-elimination
            // (zipline into the void, own explosives). Recorded with an empty
            // killer; the lobby model rejects it if another read of the same
            // entry names a killer (a name OCR just missed).
            if let Some(right) = victim_only(&row.words) {
                if let Some((vname, vrgb)) = side_name(&right).filter(|(_, rgb)| rgb.is_some()) {
                    // A killer name OCR hasn't read yet looks identical, so
                    // only a row that stays killer-less is a self-elimination.
                    let vk = norm_alnum(&vname);
                    match self.self_cands.iter_mut().find(|c| name_similarity(&c.key, &vk) >= 0.6 && t - c.last < 15_000) {
                        Some(c) => {
                            c.last = t;
                            c.reads += 1;
                        }
                        None => self.self_cands.push(SelfCand { key: vk, name: vname, rgb: vrgb, first: t, last: t, reads: 1, done: false }),
                    }
                    continue;
                }
            }
            let Some((left, right)) = split_at_arrow(&row.words).or_else(|| split_at_icon_gap(&row.words)) else { continue };
            let (Some((kname, krgb)), Some((vname, vrgb))) = (side_name(&left), side_name(&right)) else { continue };
            // Killfeed names are always in team colours; HUD text that strays
            // into the region (map info, scoreboard headers) is white/grey.
            if krgb.is_none() && vrgb.is_none() {
                continue;
            }
            // The bracket and loading screens run table headers and the
            // map's time of day through this region, in red/blue like names.
            if hud_table_text(&kname) || hud_table_text(&vname) {
                continue;
            }
            let (kk, vk) = (norm_alnum(&kname), norm_alnum(&vname));
            for c in self.self_cands.iter_mut().filter(|c| name_similarity(&c.key, &vk) >= 0.6 && t - c.last < 15_000) {
                c.done = true; // named after all: not a self-elimination
            }
            match self.feed_seen.iter().position(|(a, b, ..)| name_similarity(a, &kk) >= 0.6 && name_similarity(b, &vk) >= 0.6) {
                Some(i) => {
                    frame_copies[i] += 1;
                    self.feed_seen[i].2 = t;
                    if frame_copies[i] > self.feed_seen[i].3.n {
                        extra[i] = Some(Signal::Kill { t, killer: kname, victim: vname, killer_rgb: krgb, victim_rgb: vrgb, second: true });
                    }
                }
                None => {
                    self.feed_seen.push((kk, vk, t, Copies::new(t)));
                    frame_copies.push(1);
                    extra.push(None);
                    out.push(Signal::Kill { t, killer: kname, victim: vname, killer_rgb: krgb, victim_rgb: vrgb, second: false });
                }
            }
        }
        for (i, e) in self.feed_seen.iter_mut().enumerate() {
            if e.3.settle(frame_copies[i], t) {
                out.extend(extra[i].take());
            }
        }
        // Settle self-elimination candidates: seen 3+ times over 1.5 s, never named.
        for c in self.self_cands.iter_mut() {
            if !c.done && c.reads >= 3 && c.last - c.first >= 1_500 {
                c.done = true;
                if !self.player.is_empty() && name_similarity(&self.player, &c.key) >= thr {
                    // Your own elimination: the death it belongs to (already
                    // seen, or about to be) names you as its killer.
                    self.self_kill_at = Some(c.first);
                    for p in &mut self.pending {
                        if let Signal::Death { t: pt, killer: pk @ None, .. } = &mut p.sig
                            && (c.first - *pt).abs() <= DEATH_MERGE_WINDOW_MS
                        {
                            *pk = Some(self.player.clone());
                        }
                    }
                }
                out.push(Signal::Kill { t: c.first, killer: String::new(), victim: c.name.clone(), killer_rgb: None, victim_rgb: c.rgb, second: false });
            }
        }
        self.self_cands.retain(|c| t - c.last < 30_000);
        if self.player.is_empty() {
            return;
        }
        // Real format: "[TAG] Killer <weapon icon> > [TAG] Victim". Windows OCR
        // splits rows into pieces, so rebuild rows from word positions, then
        // split at the ">" separator. Revives use the same format with a "+"
        // icon; the reviver is in your team colour.
        let rows = regroup_rows(lines);
        let mut frame_copies: Vec<usize> = vec![0; self.killfeed_seen.len()];
        // A second identical row of yours: (you are the killer, other name).
        let mut extra: Vec<Option<(bool, String)>> = vec![None; self.killfeed_seen.len()];
        for row in &rows {
            let Some((left, right)) = split_at_arrow(&row.words).or_else(|| split_at_icon_gap(&row.words)) else { continue };
            let lw: Vec<&str> = left.iter().map(|w| w.text.as_str()).collect();
            let rw: Vec<&str> = right.iter().map(|w| w.text.as_str()).collect();
            let (ls, li, lj) = best_name_match(&self.player, &lw);
            let (rs, ri, rj) = best_name_match(&self.player, &rw);
            if (ls < thr && rs < thr) || (ls >= thr && rs >= thr) {
                continue;
            }
            let player_is_killer = ls >= thr && ls > rs;
            let (me, mi, mj, other) = if player_is_killer { (&left, li, lj, &right) } else { (&right, ri, rj, &left) };
            let Some((other_name, other_rgb)) = side_name(other) else { continue };
            // Both names in the same team colour: a revive, not a kill.
            // Colour of your name itself (not a grey club-tag box before it).
            let my_rgb = me.get(mi..mj).and_then(|ws| ws.iter().find_map(|w| w.rgb)).or_else(|| me.iter().filter_map(|w| w.rgb).find(|c| crate::text::hsv(*c).1 > 0.3));
            if let (Some(a), Some(b)) = (my_rgb, other_rgb) {
                let (ha, sa, _) = crate::text::hsv(a);
                let (hb, sb, _) = crate::text::hsv(b);
                let dh = (ha - hb).abs().min(360.0 - (ha - hb).abs());
                if sa > 0.3 && sb > 0.3 && dh < 25.0 {
                    if !player_is_killer {
                        self.revive_row(t, &other_name);
                    }
                    continue;
                }
            }
            let other_name = other_name.to_uppercase();
            let key = norm_alnum(&other_name);
            let revived_at = self.revived_at;
            // A teammate's name in your colour next to yours: they revived you.
            let revive_of_me = !player_is_killer && {
                let my_colour = me[mi..mj].iter().find_map(|w| w.rgb);
                // Not a distance marker's colour (yellow, "30m").
                let their_colour = other.iter().filter(|w| !is_icon_noise(&w.text) && !crate::text::is_distance(&w.text)).find_map(|w| w.rgb);
                matches!((my_colour, their_colour), (Some(a), Some(b)) if same_team_colour(a, b))
            };
            if let Some(i) = self.killfeed_seen.iter().position(|(dir, k, ..)| *dir == player_is_killer && name_similarity(k, &key) >= 0.6) {
                frame_copies[i] += 1;
                if frame_copies[i] > self.killfeed_seen[i].3.n && !revive_of_me {
                    extra[i] = Some((player_is_killer, other_name.clone()));
                }
                let e = &mut self.killfeed_seen[i];
                // Same entry still on screen (or re-read with OCR noise) -
                // unless it had left the feed and you were revived since: the
                // same enemy killing you again.
                // The death screen hides the feed, so the old row comes back
                // with the revive row: a new kill needs time after the revive.
                let again = !player_is_killer && revived_at > e.2 && t - e.2 >= KILLFEED_GONE_MS && t - revived_at >= REVIVE_SETTLE_MS;
                e.2 = t;
                if !again {
                    if !revive_of_me {
                        self.reread(player_is_killer, &other_name);
                    }
                    continue;
                }
            } else {
                self.killfeed_seen.push((player_is_killer, key, t, Copies::new(t)));
                frame_copies.push(1);
                extra.push(None);
            }
            if player_is_killer {
                self.add_elim(t, Some(other_name), Source::Killfeed, KILLFEED_ONE_READ, false);
            } else if revive_of_me {
                self.revive_row(t, &other_name); // a teammate revived you
            } else {
                self.death_seen(t, Some(other_name), Source::Killfeed, KILLFEED_ONE_READ, false, false);
            }
        }
        // A second identical row next to the first (held for two reads): the
        // same player eliminated again right after an instant revive.
        let mut confirmed = Vec::new();
        for (i, e) in self.killfeed_seen.iter_mut().enumerate() {
            if e.3.settle(frame_copies[i], t) {
                confirmed.extend(extra[i].take());
            }
        }
        for (killer, name) in confirmed {
            if killer {
                self.add_elim(t, Some(name), Source::Killfeed, KILLFEED_REREAD, true);
            } else {
                self.death_seen(t, Some(name), Source::Killfeed, KILLFEED_REREAD, false, false);
            }
        }
    }

    fn detect_chat(&mut self, t: i64, lines: &[OcrLine], out: &mut Vec<Signal>) {
        for l in lines {
            let upper = l.text.to_uppercase();
            for (kind, rs) in [(crate::lobby::ChatKind::Left, &self.prof.chat_left), (crate::lobby::ChatKind::Joined, &self.prof.chat_joined)] {
                let Some(m) = rs.iter().find_map(|r| r.find(&upper)) else { continue };
                // Name: the text before the phrase, minus a [CLUB] tag.
                let before = l.text[..m.start().min(l.text.len())].trim();
                let before = before.rsplit(']').next().unwrap_or(before).trim();
                let Some(name) = clean_name(before).filter(|n| plausible_name(n)) else { continue };
                let key = format!("{kind:?}:{}", norm_alnum(&name));
                if self.chat_seen.iter().any(|(k, _)| name_similarity(k, &key) >= 0.8) {
                    continue;
                }
                self.chat_seen.push((key, t));
                out.push(Signal::Chat { t, kind, name });
            }
        }
    }

    // ------------------------------------------------------ merge + pending

    /// `copy`: a second identical row confirmed on screen, which matched its
    /// entry only loosely (>= 0.6). A garbled read of the row already counted
    /// (compression, a stretched feed) is that same kill, so it folds into a
    /// held elim of a similar name; a twin that reads as the same name
    /// (>= `TWIN_SIMILARITY`) is the instant-revive second kill.
    fn add_elim(&mut self, t: i64, victim: Option<String>, source: Source, conf: f32, copy: bool) {
        for p in &mut self.pending {
            if let Signal::Elim { t: pt, victim: pv, source: ps, confidence } = &mut p.sig {
                if (*pt - t).abs() > ELIM_MERGE_WINDOW_MS {
                    continue;
                }
                let sim = match (pv.as_deref(), victim.as_deref()) {
                    (Some(a), Some(b)) => Some(name_similarity(a, b)),
                    _ => None,
                };
                let garbled_copy = copy && matches!(sim, Some(s) if (0.6..TWIN_SIMILARITY).contains(&s));
                if *ps == source && !garbled_copy {
                    continue;
                }
                let compatible = match sim {
                    Some(s) => s >= 0.7 || garbled_copy,
                    None => true,
                };
                if compatible {
                    *pt = (*pt).min(t);
                    if pv.is_none() {
                        *pv = victim;
                    }
                    if *ps != source {
                        *ps = Source::Merged;
                        *confidence = (confidence.max(conf) + 0.2).min(1.0);
                    } else {
                        *confidence = confidence.max(conf);
                    }
                    return;
                }
            }
        }
        self.pending.push(Pending { sig: Signal::Elim { t, victim, source, confidence: conf } });
    }

    /// A popup read that names the victim of an elim already held without
    /// one (from the same popup's earlier, unreadable frames).
    fn name_nameless_popup_elim(&mut self, t: i64, victim: &str) {
        for p in &mut self.pending {
            if let Signal::Elim { t: pt, victim: pv @ None, source: Source::Popup | Source::Merged, .. } = &mut p.sig
                && (*pt - t).abs() <= POPUP_MEMORY_MS
            {
                *pv = Some(victim.to_string());
                return;
            }
        }
    }

    /// Your killfeed row read again while its elim or death is still held:
    /// a row read once may be two rows run together mid-animation (Bernal:
    /// your name from the revive row under "reuby > BEN.YEDDER"); a row read
    /// again is there. The calibration disputes the least sure first.
    fn reread(&mut self, killer: bool, name: &str) {
        for p in &mut self.pending {
            match &mut p.sig {
                Signal::Elim { victim: Some(v), source: Source::Killfeed, confidence, .. } if killer && name_similarity(v, name) >= 0.6 => {
                    *confidence = confidence.max(KILLFEED_REREAD);
                }
                Signal::Death { killer: Some(k), source: Source::Killfeed, confidence, .. } if !killer && name_similarity(k, name) >= 0.6 => {
                    *confidence = confidence.max(KILLFEED_REREAD);
                }
                _ => {}
            }
        }
    }

    /// A killfeed row of a teammate reviving the player. Rows stay on screen
    /// for several seconds; only the first sight of each counts.
    fn revive_row(&mut self, t: i64, reviver: &str) {
        let key = norm_alnum(reviver);
        self.revive_rows.retain(|(_, ts)| t - *ts < KILLFEED_MEMORY_MS);
        if let Some(e) = self.revive_rows.iter_mut().find(|(k, _)| name_similarity(k, &key) >= 0.6) {
            e.1 = t;
            return;
        }
        self.revive_rows.push((key, t));
        // A revive takes a few seconds: a "+" row right after the death is
        // someone else's (or a misread).
        if self.dead_since > 0 && t - self.dead_since >= REVIVE_MIN_MS {
            self.revived_at = t;
            self.dead = false;
            self.respawn_timer = None;
        }
    }

    /// `card`: the killer is from the card's own read (cut whole from the
    /// screen edge it's pinned to), which beats the fragment of it that the
    /// full read gets on frames wider than the menu box.
    fn death_seen(&mut self, t: i64, killer: Option<String>, source: Source, conf: f32, card: bool, own_ok: bool) {
        // The respawn screen also shows the player's own label ("TAG
        // PLAYERONE"), which the card read can pick up when there's no
        // "Eliminated by" card: not a killer.
        let killer = killer.filter(|k| own_ok || self.player.is_empty() || name_similarity(&self.player, k) < self.prof.def.name_similarity);
        // A killer-less killfeed row naming you just settled: you eliminated yourself.
        let killer = killer.or_else(|| self.self_kill_at.filter(|a| (t - a).abs() <= DEATH_MERGE_WINDOW_MS).map(|_| self.player.clone()));
        if self.dead && t - self.dead_last_seen > DEATH_CLEAR_MS && t - self.dead_since > DEAD_MIN_MS {
            self.dead = false;
        }
        if self.dead && self.revived_at > self.dead_since {
            self.dead = false;
        }
        let revived_at = self.revived_at;
        // Names on the killfeed right now: a killer read that matches one is
        // surer than one that doesn't.
        let feed: Vec<String> = self.feed_seen.iter().flat_map(|(a, b, ..)| [a.clone(), b.clone()]).collect();
        let on_feed = |n: &str| {
            let k = norm_alnum(n);
            feed.iter().any(|f| name_similarity(f, &k) >= 0.7)
        };
        // Merge into a recent pending death (screen persists, killfeed lags),
        // unless the player was revived in between.
        for p in &mut self.pending {
            if let Signal::Death { t: pt, killer: pk, source: ps, confidence } = &mut p.sig {
                let revive_between = revived_at > (*pt).min(t) && revived_at <= (*pt).max(t);
                if (t - *pt).abs() <= DEATH_MERGE_WINDOW_MS && !revive_between {
                    // The first read of the card is often a fragment ("NP" for
                    // "PLAYER_JULIET"): a later one on the killfeed wins.
                    let better = match (pk.as_deref(), killer.as_deref()) {
                        (None, Some(_)) => true,
                        (Some(old), Some(new)) => (!on_feed(old) && on_feed(new)) || (card && old != new && !(on_feed(old) && !on_feed(new))),
                        _ => false,
                    };
                    if better {
                        *pk = killer.clone();
                    }
                    if *ps != source && *ps != Source::Merged {
                        *ps = Source::Merged;
                        *confidence = (confidence.max(conf) + 0.15).min(1.0);
                    }
                    self.dead = true;
                    self.dead_last_seen = t;
                    return;
                }
            }
        }
        if self.dead {
            // Still on the same death (already emitted).
            self.dead_last_seen = t;
            return;
        }
        self.dead = true;
        self.dead_last_seen = t;
        self.dead_since = t;
        self.pending.push(Pending { sig: Signal::Death { t, killer, source, confidence: conf } });
    }

    // ---------------------------------------------------- banners and modes

    /// Private-match screens (its lobby, loading screen, results header),
    /// menus included: the lobby is one. The playlist menu's own entry (down
    /// the left edge) and the home screen's selected-playlist box are only
    /// what you might play.
    fn detect_private(&mut self, t: i64, lines: &[OcrLine], out: &mut Vec<Signal>) {
        for l in lines {
            let Some(w) = l.words.first() else { continue };
            let playlist_box = w.x > 0.68 && w.y > 0.74 && w.y < 0.88;
            let mode_list = w.x < 0.12 && w.y > 0.1 && w.y < 0.95;
            if playlist_box || mode_list || !self.prof.private_match.is_match(&l.text) || ["PLAY AGAIN", "CHANGE"].iter().any(|k| l.text.contains(k)) {
                continue;
            }
            if t - self.last_private >= 60_000 {
                out.push(Signal::Mode { t, name: crate::session::PRIVATE_MATCH.into(), tournament: false });
            }
            self.last_private = t;
            return;
        }
    }

    /// The round a line names, if it reads like a round banner.
    fn round_label(&self, l: &OcrLine) -> Option<(String, Option<u8>)> {
        let header = l.words.first().map(|w| w.x < 0.12 && w.y < 0.1).unwrap_or(false);
        let skip = l.text.contains('/') || l.text.contains("RESULT") || l.text.contains("ROUNDS") || l.text.contains(':')
            || (l.text.contains("FINAL") && !header);
        if skip {
            return None;
        }
        self.prof.round_banner.iter().find_map(|r| r.captures(&l.text)).map(|c| {
            let g = c.get(1).map(|m| m.as_str().to_string()).unwrap_or_default();
            match g.parse::<u8>() {
                Ok(n) => (format!("Round {n}"), Some(n)),
                Err(_) => (title_case(&g), None),
            }
        })
    }

    fn detect_banners(&mut self, t: i64, lines: &[OcrLine], out: &mut Vec<Signal>) {
        // The tournament bracket screen lists every round ("KNOCKOUT ROUND 2",
        // "KNOCKOUT ROUND 1", ...) with the current one only in the top-left
        // header. A banner is a single round, so when a frame names several,
        // only the header counts; otherwise the labels would flip back and
        // forth on every frame.
        // The header is the glowing title, and it gets misread there ("DUT
        // ROUND 7" for "KNOCKOUT ROUND 1"): on this screen it counts only
        // when the list shows the same round.
        let mut seen: Vec<String> = Vec::new();
        let mut listed: Vec<String> = Vec::new();
        for l in lines {
            let Some((label, _)) = self.round_label(l) else { continue };
            if !seen.contains(&label) {
                seen.push(label.clone());
            }
            if !l.words.first().is_some_and(|w| w.x < 0.12 && w.y < 0.1) {
                listed.push(label);
            }
        }
        let bracket = seen.len() > 1;
        for l in lines {
            let first = l.words.first();
            let header = first.map(|w| w.x < 0.12 && w.y < 0.1).unwrap_or(false);
            if let Some((label, number)) = self.round_label(l).filter(|(label, _)| if bracket { header && listed.contains(label) } else { true }) {
                if !(self.last_round.0 == label && t - self.last_round.1 < 60_000) {
                    out.push(Signal::RoundBanner { t, label: label.clone(), number });
                }
                self.last_round = (label, t);
            }
            // Mode names also appear in progress/button text on summary screens
            // ("WORLD TOUR BADGE: 14/24", "PLAY AGAIN - QUICK CASH"): ignore those.
            let u = &l.text;
            // The home screen's selected-playlist box (bottom right, above
            // "CHANGE GAMEMODE") and recent menu frames: what you might queue
            // for, not what you're playing.
            let playlist_box = l.words.first().is_some_and(|w| w.x > 0.68 && w.y > 0.74 && w.y < 0.88);
            let in_menu = t - self.last_menu < 5_000;
            // The playlist menu lists every mode down the left edge.
            let mode_list = l.words.first().is_some_and(|w| w.x < 0.12 && w.y > 0.1 && w.y < 0.95);
            // The results header names the mode: "WINNERS QUICKCASH / MONACO".
            if header && u.contains('/') {
                if let Some((name, tournament)) = header_mode(u) {
                    if !(self.last_mode.0 == name && t - self.last_mode.1 < 60_000) {
                        out.push(Signal::Mode { t, name: name.clone(), tournament });
                    }
                    self.last_mode = (name, t);
                    continue;
                }
            }
            let noisy = playlist_box || mode_list || in_menu || u.contains(':') || u.chars().any(|c| c.is_ascii_digit() && !u.contains("CA5H")) || ["BADGE", "SCORE", "PLAY AGAIN", "CHANGE", "LEADERBOARD"].iter().any(|k| u.contains(k));
            let mode = if noisy || self.prof.private_match.is_match(u) { None } else { self
                .prof
                .tournament_mode
                .iter()
                .find_map(|r| r.find(&l.text).map(|m| (m.as_str().to_string(), true)))
                .or_else(|| self.prof.other_mode.iter().find_map(|r| r.find(&l.text).map(|m| (m.as_str().replace("CA5H", "CASH"), false)))) };
            if let Some((name, tournament)) = mode {
                let name = canonical_mode(&name);
                if !(self.last_mode.0 == name && t - self.last_mode.1 < 60_000) {
                    out.push(Signal::Mode { t, name: name.clone(), tournament });
                }
                self.last_mode = (name, t);
            }
        }
    }

    /// Team labels with a tournament seed. Repeats are held back for a few
    /// seconds; the session counts reads, so a few per screen are enough.
    fn detect_seeds(&mut self, t: i64, lines: &[OcrLine], out: &mut Vec<Signal>) {
        let reads = crate::seeds::parse_reads(&self.prof.def.rules.team_names, lines);
        if reads.is_empty() || (reads == self.last_seeds.0 && t - self.last_seeds.1 < SEEDS_REPEAT_MS) {
            return;
        }
        self.last_seeds = (reads.clone(), t);
        out.push(Signal::TeamSeeds { t, reads });
    }

    /// The pre-game RS table: values under the "RS REWARDS" header, top to
    /// bottom. PORT: its own crop (`own_crop`, "rewards") is read several times
    /// while the table is up, so there the same values must come twice (four
    /// times with a row missing) before they count.
    fn detect_rewards_table(&mut self, t: i64, lines: &[OcrLine], own_crop: bool, out: &mut Vec<Signal>) {
        let Some((hx, hy)) = rewards_header(lines) else { return };
        let mut vals: Vec<(f32, i32)> = lines
            .iter()
            .filter(|l| l.cy() > hy + 0.01 && l.cy() < hy + 0.32 && l.words.first().map(|w| w.x > hx - 0.05).unwrap_or(false))
            .filter_map(|l| signed_rs(&l.text).map(|v| (l.cy(), v)))
            .collect();
        vals.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        let v: Vec<i32> = vals.into_iter().map(|x| x.1).collect();
        // 1, 2, 3, 4, 5-6, 7-8: descending, gains then losses.
        let ok = (5..=6).contains(&v.len()) && v.windows(2).all(|w| w[0] > w[1]) && v[0] > 0 && v[v.len() - 1] < 0;
        if !ok || t - self.last_table_t <= 60_000 {
            return;
        }
        if own_crop {
            // Counted per reading, so one misread in between costs nothing.
            self.table_reads.retain(|(_, _, seen)| t - seen < 60_000);
            let n = match self.table_reads.iter_mut().find(|(x, _, _)| *x == v) {
                Some(r) => {
                    r.1 += 1;
                    r.2 = t;
                    r.1
                }
                None => {
                    self.table_reads.push((v.clone(), 1, t));
                    1
                }
            };
            if n < if v.len() == 6 { 2 } else { 4 } {
                return;
            }
            self.table_reads.clear();
        }
        let rows = table_rows(&v);
        let table = vec![rows[0], rows[1], rows[2], rows[3], rows[4], rows[4], rows[5], rows[5]];
        let skill = lines.iter().find_map(|l| {
            let n: String = l.text.chars().filter(|c| c.is_alphanumeric()).collect();
            let i = n.find("RAN")?;
            let rest = &n[i + 3..];
            ["WIDE", "NARROW", "MEDIUM", "BALANCED"].iter().find(|k| rest.contains(*k)).map(|k| title_case(k))
        });
        out.push(Signal::RankedTable { t, table, skill });
        self.last_table_t = t;
    }

    /// Ranked screens: the round-intro RS table, the final placement, and the
    /// menu's rank-score readout.
    fn detect_ranked_screens(&mut self, t: i64, lines: &[OcrLine], out: &mut Vec<Signal>) {
        // Final placement: "2ND PLACE IN THE TOURNAMENT" (often "2NDPUCINWfTOURNAMfNT").
        for l in lines {
            let n: String = l.text.chars().filter(|c| c.is_alphanumeric()).collect();
            let tourn = ["TOURN", "MFNT", "PLAC", "PUCIN"].iter().any(|k| n.contains(k));
            if !tourn || n.len() < 8 {
                continue;
            }
            let b = n.as_bytes();
            if b[0].is_ascii_digit() && (b'1'..=b'8').contains(&b[0]) && (n[1..].starts_with("ST") || n[1..].starts_with("ND") || n[1..].starts_with("RD") || n[1..].starts_with("TH")) {
                let place = b[0] - b'0';
                if t - self.last_place_t > 60_000 {
                    out.push(Signal::Placement { t, place });
                }
                self.last_place_t = t;
            }
        }
        self.detect_rewards_table(t, lines, false, out);
        // Won the tournament: "TOURNAMENT WINNERS" (no "1ST PLACE" line).
        if lines.iter().any(|l| tournament_winners(&l.text)) {
            if t - self.last_place_t > 60_000 {
                out.push(Signal::Placement { t, place: 1 });
            }
            self.last_place_t = t;
        }
        // After the tournament: "RANK SCORE UPDATE" over FINISHING POSITION,
        // TEAMMATE ABANDONS and PERFORMANCE BONUS (label, words, RS), with
        // the new RS to the right, counting up before it settles. The heading
        // is stylised and often unread; the FINISHING POSITION label sits at
        // a fixed place under it.
        let heading = lines.iter().find(|l| {
            let n: String = l.text.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_ascii_uppercase();
            n.contains("SCOREUPDATE") || n.contains("SCORFUPDATE") || (n.contains("UPDAT") && (n.contains("RANK") || n.contains("SCOR")))
        });
        let finishing = lines.iter().find(|l| {
            let n: String = l.text.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_ascii_uppercase();
            n.starts_with("FINISHING") && l.bbox().0 < 0.3 && l.cy() > 0.6
        });
        let panel = match (heading, finishing) {
            (Some(h), _) => Some((h.bbox().0, h.bbox().2, h.cy())),
            (None, Some(f)) => Some((f.bbox().0 + PANEL_HEADING_DX, PANEL_HEADING_W, f.cy() - PANEL_HEADING_DY)),
            _ => None,
        };
        if let Some((hx, hw, hy)) = panel {
            let label_y = |keys: &[&str]| {
                lines.iter().find(|l| l.bbox().0 < hx - 0.1 && l.cy() > hy && l.cy() < hy + 0.2 && keys.iter().any(|k| l.text.to_ascii_uppercase().contains(k))).map(|l| l.cy())
            };
            let value_line = |y: f32| lines.iter().find(|l| (l.cy() - y).abs() < 0.012 && l.bbox().0 > hx + 0.02 && l.bbox().0 < hx + 0.11);
            let value_at = |y: f32| value_line(y).and_then(|l| rs_amount(&l.text));
            let base_y = label_y(&["FINISHING", "POSITION"]);
            let base = base_y.and_then(value_at);
            // The number's colour survives a lost minus sign: losses are
            // pink-red, gains yellow.
            if base.is_some() && let Some(loss) = base_y.and_then(value_line).and_then(|l| l.words.iter().find_map(|w| w.rgb)).and_then(loss_colour) {
                self.rs_loss = Some(loss);
            }
            let perf = label_y(&["BONUS", "PERFORMANCE"]).and_then(value_at);
            let rs = lines
                .iter()
                .filter(|l| l.bbox().0 > hx + hw * 0.9 && l.cy() > hy + 0.05 && l.cy() < hy + 0.16)
                .find_map(|l| l.text.split_whitespace().rev().find_map(rs_value));
            let read = (base, perf, rs);
            // A new panel (the next game's): nothing carries over from the last.
            if t - self.last_rs_update.1 > RS_PANEL_GAP_MS {
                self.rs_update_sent = (None, None, None);
                self.rs_loss = None;
                self.last_rs_update = ((None, None, None), 0);
            }
            // The breakdown is printed as it stands; the new RS counts up
            // first, so it counts only once read the same twice running.
            let recent = t - self.last_rs_update.1 < 4_000;
            let (_, _, pr) = self.last_rs_update.0;
            let (sent_b, sent_p, sent_r) = self.rs_update_sent;
            let settled_rs = if recent && rs.is_some() && rs == pr { rs } else { sent_r };
            let settled = (base.or(sent_b), perf.or(sent_p), settled_rs);
            if settled != self.rs_update_sent {
                out.push(Signal::RsUpdate { t, base: settled.0, perf: settled.1, rs: settled.2, loss: self.rs_loss });
                self.rs_update_sent = settled;
            }
            self.last_rs_update = (read, t);
        }
        // Menu: "RANK SCORE" over "314 / 2,499".
        if let Some(i) = lines.iter().position(|l| l.text.contains("RANK SCORE") && !l.text.contains("TEAM")) {
            let near = lines.iter().filter(|l| (l.cy() - lines[i].cy()).abs() < 0.06).find_map(|l| {
                let (a, b) = l.text.split_once('/')?;
                let within: i32 = a.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().ok()?;
                let top: String = b.chars().filter(|c| c.is_ascii_digit()).collect();
                (top == "2499" && within <= 2499).then_some(within)
            });
            if let Some(within) = near {
                if !(self.last_menu_rs.0 == within && t - self.last_menu_rs.1 < 120_000) {
                    out.push(Signal::MenuRs { t, within });
                }
                self.last_menu_rs = (within, t);
            }
        }
    }

    /// Your RS: the top value in the scoreboard's RS column (your row is always
    /// first). Needs two agreeing reads.
    fn detect_player_rs(&mut self, t: i64, lines: &[OcrLine], out: &mut Vec<Signal>) {
        let mut ls: Vec<&OcrLine> = lines.iter().collect();
        ls.sort_by(|a, b| a.cy().partial_cmp(&b.cy()).unwrap());
        let Some(top) = ls.first() else { return };
        let Some(rs) = top.text.split_whitespace().last().and_then(rs_value) else { return };
        self.player_rs_read(t, rs, out);
    }

    /// A reading of your RS, emitted once two agree.
    fn player_rs_read(&mut self, t: i64, rs: i32, out: &mut Vec<Signal>) {
        match self.rs_pending {
            Some((v, pt)) if v == rs && t - pt < 15_000 => {
                if !(self.last_player_rs.0 == rs && t - self.last_player_rs.1 < 120_000) {
                    out.push(Signal::PlayerRs { t, rs });
                }
                self.last_player_rs = (rs, t);
            }
            _ => self.rs_pending = Some((rs, t)),
        }
    }

    fn detect_match_end(&mut self, t: i64, lines: &[OcrLine], out: &mut Vec<Signal>) {
        let kinds: [(&'static str, EndKind); 4] = [
            ("victory", EndKind::Victory),
            ("out", EndKind::Out),
            ("advance", EndKind::Advance),
            ("generic", EndKind::Generic),
        ];
        for l in lines {
            // End banners are a word or two; longer lines are rules/tips text
            // such as "VICTORY: FIRST TO REACH CASH GOAL WINS" on loading screens.
            if l.text.split_whitespace().count() > 4 || l.text.contains(':') {
                continue;
            }
            for (key, kind) in kinds {
                let claim = if kind == EndKind::Generic { Claim::Summary } else { Claim::Result };
                if !in_zone(claim, l) {
                    continue;
                }
                let rs = match kind {
                    EndKind::Victory => &self.prof.end_victory,
                    EndKind::Out => &self.prof.end_out,
                    EndKind::Advance => &self.prof.end_advance,
                    EndKind::Generic => &self.prof.end_generic,
                };
                if any_match(rs, &l.text) {
                    let last = self.last_end.get(key).copied().unwrap_or(i64::MIN / 2);
                    if t - last >= 30_000 {
                        out.push(Signal::MatchEnd { t, kind, text: l.text.clone() });
                    }
                    self.last_end.insert(key, t);
                }
            }
        }
    }

    /// Returns true if this frame looks like the main menu.
    fn detect_menu(&mut self, t: i64, lines: &[OcrLine], out: &mut Vec<Signal>) -> bool {
        let words: std::collections::HashSet<String> =
            lines.iter().flat_map(|l| l.words.iter().map(|w| norm_alnum(&w.text))).collect();
        let joined: String = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join(" | ");
        let hits = self
            .prof
            .def
            .rules
            .menu_keywords
            .iter()
            .filter(|k| if k.contains(' ') { joined.contains(k.as_str()) } else { words.contains(k.as_str()) })
            .count();
        let is_menu = hits >= self.prof.def.rules.menu_min_hits;
        if is_menu {
            if t - self.last_menu_emit >= 1_000 {
                self.last_menu_emit = t;
                out.push(Signal::Menu { t });
            }
            self.last_menu = t;
        }
        is_menu
    }

    // ------------------------------------------------------------ scoreboard

    fn detect_scoreboard(&mut self, t: i64, lines: &[OcrLine]) -> Option<Signal> {
        let row = parse_scoreboard(&self.prof, &self.player, lines);
        let headers_present = row.is_some() || count_headers(&self.prof, lines) >= self.prof.def.rules.scoreboard_min_headers;
        if headers_present {
            self.sb_headers_seen = t;
        }
        let row = row?;
        self.accept_own_row(t, row)
    }

    /// Your scoreboard row as read: emitted once two reads agree (or a single
    /// complete one).
    fn accept_own_row(&mut self, t: i64, row: ScoreRow) -> Option<Signal> {
        // Isolated digits are often dropped by OCR, so partial rows are fine as
        // long as two consecutive reads agree on every field both contain.
        if row.core_count() < 1 || row_field_count(&row) < 2 {
            return None;
        }
        let merged = match &self.sb_last_read {
            Some((prev, pt)) if t - pt < 4_000 && rows_compatible(prev, &row) => Some(merge_rows(prev, &row)),
            _ => None,
        };
        match merged {
            Some(m) => {
                self.sb_last_read = Some((m.clone(), t));
                if self.sb_last_emitted.as_ref() != Some(&m) {
                    self.sb_last_emitted = Some(m.clone());
                    return Some(Signal::Scoreboard { t, row: m });
                }
            }
            None => {
                // A complete row (every core stat plus two of the score
                // columns) is trustworthy on its own: a quick glance at the
                // scoreboard may only be caught once.
                let complete = row.core_count() == 4 && [row.combat, row.support, row.objective].iter().filter(|v| v.is_some()).count() >= 2;
                self.sb_last_read = Some((row.clone(), t));
                if complete && self.sb_last_emitted.as_ref() != Some(&row) {
                    self.sb_last_emitted = Some(row.clone());
                    return Some(Signal::Scoreboard { t, row });
                }
            }
        }
        None
    }

    /// Reset per-match memory (called by the session manager at match boundaries).
    pub fn reset_match(&mut self) {
        self.sb_last_emitted = None;
        self.sb_last_read = None;
        self.dead = false;
    }
}

const ROW_FIELDS: [&str; 8] = ["elims", "assists", "deaths", "revives", "combat", "support", "objective", "team_cash"];

fn row_field_count(r: &ScoreRow) -> usize {
    ROW_FIELDS.iter().filter(|k| r.get(k).is_some()).count()
}

/// Every field present in both rows is equal, and they share a core stat.
fn rows_compatible(a: &ScoreRow, b: &ScoreRow) -> bool {
    let mut shared_core = 0;
    for k in ROW_FIELDS {
        if let (Some(x), Some(y)) = (a.get(k), b.get(k)) {
            if x != y {
                return false;
            }
            if matches!(k, "elims" | "assists" | "deaths" | "revives") {
                shared_core += 1;
            }
        }
    }
    shared_core >= 1
}

fn merge_rows(a: &ScoreRow, b: &ScoreRow) -> ScoreRow {
    let mut m = a.clone();
    for k in ROW_FIELDS {
        if m.get(k).is_none() {
            if let Some(v) = b.get(k) {
                m.set(k, v);
            }
        }
    }
    m
}

/// Rebuild visual rows from OCR words: words whose vertical centres line up are
/// one row, ordered left to right.
pub fn regroup_rows(lines: &[OcrLine]) -> Vec<OcrLine> {
    let mut words: Vec<OcrWord> = lines.iter().flat_map(|l| l.words.iter().cloned()).collect();
    words.sort_by(|a, b| a.cy().partial_cmp(&b.cy()).unwrap_or(std::cmp::Ordering::Equal));
    let mut rows: Vec<Vec<OcrWord>> = Vec::new();
    for w in words {
        let fits = rows.last().map(|r| {
            let cy = r.iter().map(|x| x.cy()).sum::<f32>() / r.len() as f32;
            let h = r.iter().map(|x| x.h).fold(w.h, f32::max);
            (w.cy() - cy).abs() < h * 0.5
        });
        match fits {
            Some(true) => rows.last_mut().unwrap().push(w),
            _ => rows.push(vec![w]),
        }
    }
    rows.into_iter()
        .map(|mut r| {
            r.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
            OcrLine::from_words(r)
        })
        .collect()
}

/// Split a killfeed row at the ">" separator (it may be glued to a name).
fn split_at_arrow(words: &[OcrWord]) -> Option<(Vec<OcrWord>, Vec<OcrWord>)> {
    let i = words.iter().position(|w| w.text.contains('>'))?;
    let mut left = words[..i].to_vec();
    let mut right = words[i + 1..].to_vec();
    let txt = &words[i].text;
    let pos = txt.find('>')?;
    let before = txt[..pos].trim();
    let after = txt[pos + 1..].trim();
    if !before.is_empty() {
        left.push(OcrWord { text: before.to_string(), ..words[i].clone() });
    }
    if !after.is_empty() {
        right.insert(0, OcrWord { text: after.to_string(), ..words[i].clone() });
    }
    // Further arrows belong to a second entry merged into this row: cut there.
    if let Some(j) = right.iter().position(|w| w.text.contains('>')) {
        right.truncate(j);
    }
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left, right))
}

/// "> Victim" with nothing readable before the arrow (a self-elimination):
/// the words after the arrow.
fn victim_only(words: &[OcrWord]) -> Option<Vec<OcrWord>> {
    let i = words.iter().position(|w| w.text.contains('>'))?;
    let txt = &words[i].text;
    let pos = txt.find('>')?;
    if words[..i].iter().any(|w| w.text.chars().any(|c| c.is_alphanumeric())) || txt[..pos].chars().any(|c| c.is_alphanumeric()) {
        return None;
    }
    let mut right = words[i + 1..].to_vec();
    let after = txt[pos + 1..].trim();
    if !after.is_empty() {
        right.insert(0, OcrWord { text: after.to_string(), ..words[i].clone() });
    }
    if let Some(j) = right.iter().position(|w| w.text.contains('>')) {
        right.truncate(j);
    }
    (!right.is_empty()).then_some(right)
}

/// Fallback when OCR misses the ">": split at the widest gap between words
/// (the weapon icon), if it is clearly wider than a space.
fn split_at_icon_gap(words: &[OcrWord]) -> Option<(Vec<OcrWord>, Vec<OcrWord>)> {
    let mut ws: Vec<OcrWord> = words.iter().filter(|w| !is_icon_noise(&w.text)).cloned().collect();
    ws.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
    if ws.len() < 2 {
        return None;
    }
    let (i, gap) = (0..ws.len() - 1)
        .map(|i| (i, ws[i + 1].x - (ws[i].x + ws[i].w)))
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))?;
    if gap < 0.018 {
        return None;
    }
    let right = ws.split_off(i + 1);
    Some((ws, right))
}

/// The player name on one side of a killfeed row and its text colour. Drops
/// icon fragments and a leading club tag like "FFOLK" / "[JFE]".
fn side_name(words: &[OcrWord]) -> Option<(String, Option<[u8; 3]>)> {
    let mut ws: Vec<&OcrWord> = words.iter().filter(|w| !is_icon_noise(&w.text) && !crate::text::is_distance(w.text.trim())).collect();
    if ws.len() >= 2 {
        let first = ws[0].text.trim_matches(|c: char| !c.is_alphanumeric());
        let looks_tag = ws[0].text.contains('[') || ws[0].text.contains(']')
            || (first.len() <= 6 && first.chars().all(|c| c.is_uppercase() || c.is_ascii_digit()) && ws[1].text.chars().filter(|c| c.is_alphanumeric()).count() >= 3);
        if looks_tag {
            ws.remove(0);
        }
    }
    let text = ws.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
    let text = text.rsplit(']').next().unwrap_or(&text).to_string();
    let name = clean_name(&text).filter(|v| plausible_name(v))?;
    let rgb = ws.iter().find_map(|w| w.rgb);
    Some((name, rgb))
}

/// Every player row of a scoreboard (names, team colours, stats) plus team
/// labels and cash. Requires the wide anchor headers.
/// Where the scoreboard sits on screen. The game draws it full width, or
/// squeezed to the left when pinned contracts take the right side. The stat
/// columns stretch together (same order, same relative spacing) and the team
/// block and names on the left move as one piece, so three numbers describe
/// it: a scale and offset for the columns, a shift for the left part.
/// Measured on every read from the COMBAT/SUPPORT/OBJECTIVE headings and the
/// team labels; `REFERENCE` is the full-width board the profile describes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoardLayout {
    pub scale: f32,
    pub offset: f32,
    pub shift: f32,
    /// The post-match scoreboard tab: drawn lower, with no respawn column
    /// (E/A/D/R spread wider).
    pub post: bool,
}

/// Headings lower than this are the post-match board's (live board ~0.165,
/// post-match ~0.193).
const POST_HEADER_Y: f32 = 0.178;

/// Centre of the team block (name and cash) on the full-width board.
const REF_TEAM_CX: f32 = 0.1346;
/// How far the left part moves per unit of column squeeze, for a board whose
/// team labels weren't read (measured on the contracts layout).
const SHIFT_PER_SQUEEZE: f32 = 0.104;

impl BoardLayout {
    pub const REFERENCE: Self = Self { scale: 1.0, offset: 0.0, shift: 0.0, post: false };

    /// A stat column's x, from its x on the full-width board.
    pub fn stat(&self, x: f32) -> f32 {
        self.scale * x + self.offset
    }

    /// A left-part x (team block, build letter, tag, name), from its x on the
    /// full-width board.
    pub fn left(&self, x: f32) -> f32 {
        x + self.shift
    }

    pub fn measure(rules: &crate::hud::RulesDef, lines: &[OcrLine]) -> Option<Self> {
        let mut pts: Vec<(f32, f32, f32)> = Vec::new();
        for a in &rules.scoreboard_anchors {
            let Some(&rx) = rules.scoreboard_columns.get(&a.to_lowercase()) else { continue };
            let hit = lines
                .iter()
                .flat_map(|l| l.words.iter())
                .filter(|w| norm_alnum(&w.text).eq_ignore_ascii_case(a))
                .min_by(|p, q| p.y.partial_cmp(&q.y).unwrap());
            if let Some(w) = hit {
                pts.push((rx, w.cx(), w.cy()));
            }
        }
        if pts.len() < 2 {
            return None;
        }
        let n = pts.len() as f32;
        let mx = pts.iter().map(|p| p.0).sum::<f32>() / n;
        let my = pts.iter().map(|p| p.1).sum::<f32>() / n;
        let sxx: f32 = pts.iter().map(|p| (p.0 - mx).powi(2)).sum();
        let sxy: f32 = pts.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
        if sxx < 1e-6 {
            return None;
        }
        let scale = sxy / sxx;
        if !(0.4..=1.3).contains(&scale) {
            return None;
        }
        let offset = my - scale * mx;
        // Every heading must sit on that line: ones read out of order or from
        // somewhere else aren't a scoreboard's.
        if pts.iter().any(|p| (scale * p.0 + offset - p.1).abs() > 0.012) {
            return None;
        }
        let header_y = pts.iter().map(|p| p.2).sum::<f32>() / n;
        let first = rules.scoreboard_columns.values().cloned().fold(f32::MAX, f32::min);
        let limit = scale * first + offset - 0.1;
        // Team labels ("THE MIGHTY") and cash ("$10,000") are centred in the
        // team block.
        let mut centres: Vec<f32> = lines
            .iter()
            .filter(|l| l.cy() > header_y)
            .filter(|l| {
                let t = l.text.trim().to_uppercase();
                t.starts_with("THE ") || (t.len() >= 2 && t.starts_with('$') && t[1..].trim().chars().all(|c| c.is_ascii_digit() || c == ',' || c == '.'))
            })
            .map(|l| {
                let (x, _, w, _) = l.bbox();
                x + w / 2.0
            })
            .filter(|cx| *cx < limit)
            .collect();
        centres.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let shift = match centres.get(centres.len() / 2) {
            Some(c) => c - REF_TEAM_CX,
            None => (scale - 1.0) * SHIFT_PER_SQUEEZE,
        };
        Some(Self { scale, offset, shift, post: header_y > POST_HEADER_Y })
    }
}

pub fn parse_roster(prof: &HudProfile, player: &str, lines: &[OcrLine]) -> Option<(Vec<crate::lobby::RosterRow>, Vec<crate::lobby::RosterTeam>)> {
    use crate::lobby::{RosterRow, RosterTeam};
    let rules = &prof.def.rules;
    let words: Vec<&OcrWord> = lines.iter().flat_map(|l| l.words.iter()).collect();
    let anchors: Vec<&&OcrWord> = words.iter().filter(|w| rules.scoreboard_anchors.iter().any(|a| a.eq_ignore_ascii_case(&norm_alnum(&w.text)))).collect();
    if anchors.len() < 2 {
        return None;
    }
    let layout = BoardLayout::measure(rules, lines).unwrap_or(BoardLayout::REFERENCE);
    let header_y = anchors.iter().map(|w| w.cy()).sum::<f32>() / anchors.len() as f32;
    let cols: Vec<(String, f32)> = rules.scoreboard_columns.iter().map(|(k, x)| (k.clone(), layout.stat(*x))).collect();
    let first_col = cols.iter().map(|c| c.1).fold(f32::MAX, f32::min);
    // The team block ends and the player rows begin here.
    let rows_x = layout.left(0.17);
    // Name words: left of the stat columns, below the headers, with letters.
    let mut names: Vec<&OcrWord> = words
        .iter()
        .copied()
        .filter(|w| w.cy() > header_y + 0.015 && w.x > rows_x && w.x < first_col - 0.05)
        .filter(|w| w.text.chars().filter(|c| c.is_alphabetic()).count() >= 3)
        .collect();
    // The end-of-match banner ("THE JET SETTERS" over the fading board) is
    // several times a name's height; a row's name is not.
    if names.len() >= 3 {
        let mut hs: Vec<f32> = names.iter().map(|w| w.h).collect();
        hs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let tall = hs[hs.len() / 2] * 2.5;
        names.retain(|w| w.h <= tall);
    }
    names.sort_by(|a, b| a.cy().partial_cmp(&b.cy()).unwrap());
    let mut rows = Vec::new();
    let mut last_y = -1.0f32;
    for w in names.iter().copied() {
        if (w.cy() - last_y).abs() < 0.012 {
            continue; // one name per row
        }
        last_y = w.cy();
        // Names with spaces/underscores can come back as several words.
        let mut parts: Vec<&OcrWord> = words
            .iter()
            .copied()
            .filter(|n| (n.cy() - w.cy()).abs() < 0.012 && n.x > rows_x && n.x < first_col - 0.05)
            .filter(|n| n.text.chars().filter(|c| c.is_alphanumeric()).count() >= 2)
            .collect();
        parts.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap());
        // The platform icon after the name reads as a short number ("60").
        while parts.len() >= 2 && parts.last().is_some_and(|p| p.text.chars().count() <= 3 && p.text.chars().all(|c| c.is_ascii_digit())) {
            parts.pop();
        }
        // A club tag box in front of the name (short, all caps): keep it apart.
        let mut tag = None;
        if parts.len() >= 2 && parts[0].text.chars().count() <= 6 && parts[0].text.chars().all(|c| !c.is_lowercase()) && parts[1].text.chars().count() > parts[0].text.chars().count() {
            let t = norm_alnum(&parts[0].text).to_uppercase();
            // A run of digits is the RS in front of a ranked name, not a tag.
            if (3..=5).contains(&t.len()) && t.chars().any(|c| c.is_alphabetic()) {
                tag = Some(t);
            }
            parts.remove(0);
        }
        let joined = parts.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join(" ");
        // "#2196" is often misread ("t*21", "TT5084", "Ä3733").
        let name: String = crate::text::strip_tag_fuzzy(&cut_misread_tag(&joined));
        if name.chars().filter(|c| c.is_alphanumeric()).count() < 3 {
            continue;
        }
        let own = !player.is_empty() && name_similarity(player, &name) >= prof.def.name_similarity;
        let band = (w.h * 0.8).max(0.008);
        let mut stats = ScoreRow::default();
        // The post-match tab's columns sit elsewhere: names only.
        for (stat, x) in cols.iter().filter(|_| !layout.post) {
            let cand = words
                .iter()
                .filter(|n| (n.cy() - w.cy()).abs() < band && (n.cx() - x).abs() < 0.02 * layout.scale)
                .filter_map(|n| parse_cell(&n.text).map(|v| ((n.cx() - x).abs(), v)))
                .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            if let Some((_, v)) = cand {
                stats.set(stat, v);
            }
        }
        // Build letter: a lone L/M/H just left of the name, on the same row.
        let build = words
            .iter()
            .filter(|n| (n.cy() - w.cy()).abs() < 0.012 && n.x > rows_x && n.x < w.x)
            .find_map(|n| match n.text.trim() {
                "L" => Some('L'),
                "M" => Some('M'),
                "H" => Some('H'),
                _ => None,
            });
        // A team's name is no player: without any stat, one that reads as an
        // official team name is the team's label.
        if stats == ScoreRow::default() && !own && snap_team(&rules.team_names, &joined).is_some() {
            continue;
        }
        rows.push(RosterRow { name, rgb: if own { None } else { w.rgb }, own, stats, build, tag, rs: None, cells: false });
    }
    if rows.len() < 3 {
        return None;
    }
    // Post-match summary screens list stat names where names would be.
    const STAT_WORDS: [&str; 9] = ["ELIMINATIONS", "DEATHS", "REVIVES", "OBJECTIVES", "SCOREBOARD", "ASSISTS", "DAMAGE", "SUPPORT", "OVERVIEW"];
    if rows.iter().any(|r| STAT_WORDS.iter().any(|w| norm_alnum(&r.name).to_uppercase().starts_with(w))) {
        return None;
    }
    // Team labels and cash, left of the rows.
    let mut teams: Vec<RosterTeam> = Vec::new();
    let mut labels: Vec<&OcrWord> = words.iter().copied().filter(|w| w.x < rows_x && w.cy() > header_y && w.text.chars().filter(|c| c.is_alphabetic()).count() >= 3).collect();
    labels.sort_by(|a, b| a.cy().partial_cmp(&b.cy()).unwrap());
    for l in lines.iter().filter(|l| l.words.first().map(|w| w.x < rows_x && w.cy() > header_y).unwrap_or(false)) {
        if l.text.chars().filter(|c| c.is_alphabetic()).count() >= 4 && !l.text.contains('$') {
            let rgb = l.words.iter().find_map(|w| w.rgb);
            let cash = lines
                .iter()
                .filter(|c| c.text.contains('$') && c.words.first().map(|w| w.x < rows_x).unwrap_or(false))
                .filter(|c| c.cy() > l.cy() && c.cy() - l.cy() < 0.05)
                .find_map(|c| prof.cash.captures(&c.text).and_then(|m| m.get(1)).and_then(|m| parse_int(m.as_str())));
            // Every team is "The ...": an official name, or one not listed yet.
            // A player's name or button text beside the board isn't a team.
            let name = snap_team(&rules.team_names, &l.text).or_else(|| {
                let u = l.text.trim().to_uppercase();
                (u.starts_with("THE ") || u.starts_with("TE ")).then(|| title_case(&l.text))
            });
            if name.is_some() || cash.is_some() {
                teams.push(RosterTeam { name, rgb, cash });
            }
        }
    }
    let _ = labels;
    Some((rows, teams))
}

fn cut_misread_tag(s: &str) -> String {
    // Keep the leading name part; stop where a lowercase/punctuation glitch is
    // followed by digits (e.g. "EL-CASCADEROt*21" -> "EL-CASCADERO").
    let chars: Vec<char> = s.chars().collect();
    let upper_name = chars.iter().filter(|c| c.is_alphabetic()).all(|c| c.is_uppercase() || !c.is_alphabetic());
    if upper_name {
        return s.trim().to_string();
    }
    let mut end = chars.len();
    for i in 1..chars.len() {
        if chars[i].is_lowercase() && chars[..i].iter().filter(|c| c.is_alphabetic()).all(|c| c.is_uppercase()) && chars[i..].iter().any(|c| c.is_ascii_digit()) {
            end = i;
            break;
        }
    }
    chars[..end].iter().collect::<String>().trim_end_matches(|c: char| !c.is_alphanumeric() && c != '_').to_string()
}

/// OCR fragments of the weapon/revive icon, e.g. "X", "+", "*".
fn is_icon_noise(s: &str) -> bool {
    let a = s.chars().filter(|c| c.is_alphanumeric()).count();
    a <= 1
}

/// A plausible player name: at least 3 letters/digits with 2+ letters, and not
/// HUD words like a score line.
/// Text of the bracket / loading screens that can read as a killfeed name:
/// the rewards table's headers ("PLACE", "RS REWARDS") and the clock time
/// of the map ("2:00 PM", read "2.00 PM").
fn hud_table_text(s: &str) -> bool {
    let u = s.trim().to_uppercase();
    if matches!(u.as_str(), "PLACE" | "REWARDS" | "RS REWARDS") {
        return true;
    }
    u.strip_suffix("AM").or_else(|| u.strip_suffix("PM")).is_some_and(|t| {
        let t = t.trim();
        t.chars().any(|c| c.is_ascii_digit()) && t.chars().all(|c| c.is_ascii_digit() || matches!(c, ':' | '.'))
    })
}

fn plausible_name(s: &str) -> bool {
    let alnum = s.chars().filter(|c| c.is_alphanumeric()).count();
    let letters = s.chars().filter(|c| c.is_alphabetic()).count();
    let u = s.to_uppercase();
    const HUD: [&str; 9] = ["ELIMINAT", "FANS", "ASSIST", "COMBAT", "SUPPORT", "OBJECTIVE", "STANDARD", "SCOREBOARD", "CASHOUT"];
    alnum >= 3 && letters >= 2 && !s.contains(':') && !HUD.iter().any(|h| u.contains(h))
}

fn strip_keywords(text: &str, kws: &[&str]) -> String {
    let mut s = text.to_string();
    for k in kws {
        if let Some(i) = s.find(k) {
            s = format!("{}{}", &s[..i], &s[i + k.len()..]);
            break;
        }
    }
    s.trim_matches(|c: char| !c.is_alphanumeric()).trim().to_string()
}

/// The killer's name from the death screen's "ELIMINATED BY" card: text inside
/// the card area, minus the heading, the "284 by" damage line prefix and
/// numbers. Picks the name seen most often (it appears twice on the card).
/// Names on the death card, best first: ones matching a name seen in the
/// killfeed, then the most repeated, then the longest. A club-tag box in
/// front of the name ("[EASTC] LiLEsKo") is dropped.
fn card_candidates(lines: &[OcrLine], rect: [f32; 4], feed_names: &[String]) -> Vec<String> {
    if lines.iter().any(|l| l.text.to_uppercase().contains("HAZARD")) {
        return vec!["Hazard".to_string()];
    }
    let mut c = card_raw(lines, rect);
    for (n, _) in c.iter_mut() {
        if let Some(i) = n.rfind(']') {
            *n = n[i + 1..].trim().to_string();
        }
    }
    c.retain(|(n, _)| n.chars().filter(|ch| ch.is_alphanumeric()).count() >= 2);
    let known = |n: &str| feed_names.iter().any(|f| name_similarity(f, &norm_alnum(n)) >= 0.7);
    c.sort_by(|a, b| known(&b.0).cmp(&known(&a.0)).then(b.1.cmp(&a.1)).then(b.0.len().cmp(&a.0.len())));
    c.into_iter().map(|(n, _)| n).collect()
}

fn card_raw(lines: &[OcrLine], rect: [f32; 4]) -> Vec<(String, usize)> {
    let [x, y, w, h] = rect;
    let mut seen: Vec<(String, usize)> = Vec::new();
    for l in lines {
        let words: Vec<&OcrWord> = l
            .words
            .iter()
            .filter(|wd| {
                let (cx, cy) = (wd.x + wd.w / 2.0, wd.y + wd.h / 2.0);
                cx >= x && cx <= x + w && cy >= y && cy <= y + h
            })
            .filter(|wd| {
                // The heading is often misread ("fliMINATfDBV"), so match it loosely.
                let u = wd.text.to_uppercase();
                let heading = ["LIMIN", "MINAT", "INATED", "TEDBY", "ATEDB"].iter().any(|k| u.contains(k));
                !(u == "BY" || heading || u.chars().all(|c| c.is_ascii_digit() || !c.is_alphanumeric()))
            })
            .collect();
        let text = words.iter().map(|wd| wd.text.as_str()).collect::<Vec<_>>().join(" ");
        if let Some(n) = clean_name(&text) {
            match seen.iter_mut().find(|(s, _)| s.eq_ignore_ascii_case(&n)) {
                Some(e) => e.1 += 1,
                None => seen.push((n, 1)),
            }
        }
    }
    seen
}

/// Rows of the E/A/D/R strip crop ("2 2 6 1") turned into digit words at the
/// real column positions, so the scoreboard parser reads them like any cell.
fn core_words(cols: &std::collections::BTreeMap<String, f32>, lines: &[OcrLine]) -> Vec<OcrLine> {
    let xs: Vec<f32> = ["elims", "assists", "deaths", "revives"].iter().filter_map(|k| cols.get(*k).copied()).collect();
    if xs.len() != 4 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for l in lines {
        // Already placed at the real columns by the OCR step.
        let words: Vec<OcrWord> = l
            .words
            .iter()
            .filter(|w| {
                let build = w.x < 0.3 && matches!(w.text.trim(), "L" | "M" | "H");
                build || (w.x > 0.3 && crate::text::parse_cell(&w.text).is_some())
            })
            .cloned()
            .collect();
        if !words.is_empty() {
            out.push(OcrLine::from_words(words));
        }
    }
    out
}

/// A signed RS value like "+1,326 RS", "+996B" (RS misread) or "-241 RS".
/// Where the RS update's heading sits from its FINISHING POSITION label
/// (1080p frame fractions), and its width.
/// Longer than this between RANK SCORE UPDATE reads: a different panel (the
/// next game's), read from scratch.
const RS_PANEL_GAP_MS: i64 = 30_000;
const PANEL_HEADING_DX: f32 = 0.236;
const PANEL_HEADING_DY: f32 = 0.073;
const PANEL_HEADING_W: f32 = 0.135;

/// The "RS REWARDS" header over the pre-game table's figures, on the right of
/// the screen: its left edge and centre height.
pub fn rewards_header(lines: &[OcrLine]) -> Option<(f32, f32)> {
    lines.iter().find(|l| l.text.to_uppercase().contains("REWARDS") && l.words.first().is_some_and(|w| w.x > 0.6)).map(|l| (l.words[0].x, l.cy()))
}

/// The ranked table's six rows (1st, 2nd, 3rd, 4th, 5th-6th, 7th-8th) from
/// the values read, top to bottom. With one missing, the spacing says where:
/// neighbouring rows are 300-470 apart, so a gap about twice that is the
/// missing row (often 4th, a short number near zero); otherwise it's the
/// bottom row.
pub fn table_rows(v: &[i32]) -> [Option<i32>; 6] {
    let mut rows = [None; 6];
    if v.len() == 6 {
        for (r, x) in rows.iter_mut().zip(v) {
            *r = Some(*x);
        }
        return rows;
    }
    let gaps: Vec<i32> = v.windows(2).map(|w| w[0] - w[1]).collect();
    let (wide, &g) = gaps.iter().enumerate().max_by_key(|(_, g)| **g).unwrap();
    let next = gaps.iter().enumerate().filter(|(i, _)| *i != wide).map(|(_, g)| *g).max().unwrap_or(0);
    let missing = if g * 10 > next * 13 { wide + 1 } else { 5 };
    let mut k = 0;
    for (i, r) in rows.iter_mut().enumerate() {
        if i != missing {
            *r = v.get(k).copied();
            k += 1;
        }
    }
    rows
}

/// "TOURNAMENT WINNERS" as OCR reads it ("TOURNAMfNTWWNfRS").
fn tournament_winners(s: &str) -> bool {
    let n: String = s.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_ascii_uppercase();
    let Some(i) = n.find("TOURNAM") else { return false };
    let rest = &n[i + 7..];
    let Some(j) = rest.find("NT").filter(|j| *j <= 2) else { return false };
    let tail = &rest[j + 2..];
    tail.starts_with('W') && (tail.ends_with("RS") || tail.ends_with("R5")) && (5..=8).contains(&tail.len())
}

/// An RS figure on the RS update ("1,194 RS", "32 RS", "-368 RS", "0 RS"
/// read as "ORS"): an optional sign, then the number.
/// Whether the RS update's figure is drawn as a loss: pink-red (blue well
/// above zero) against a gain's yellow or orange (almost no blue, some green).
/// None for anything else: the grey of a 0, or the saturated red of the
/// results screen's wash, which the sample can land on instead of the figure.
fn loss_colour([r, g, b]: [u8; 3]) -> Option<bool> {
    if r >= 140 && b >= 55 && g <= 110 && r - g >= 80 && b > g / 2 {
        Some(true)
    } else if r >= 180 && b <= 40 && g >= 90 {
        Some(false)
    } else {
        None
    }
}

fn rs_amount(s: &str) -> Option<i32> {
    let t: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let mut cs = t.chars().peekable();
    let neg = matches!(cs.peek(), Some('-' | '—' | '–' | '.' | '·' | '•' | '_' | '~'));
    if neg || cs.peek() == Some(&'+') {
        cs.next();
    }
    let mut d = String::new();
    let mut rest = String::new();
    for c in cs.by_ref() {
        if c.is_ascii_digit() {
            d.push(c);
        } else if c == ',' && !d.is_empty() {
            continue;
        } else if d.is_empty() && let Some(x) = crate::text::digit_like(c) {
            d.push(x);
        } else {
            rest.push(c);
            break;
        }
    }
    rest.extend(cs);
    // The figure is followed by its "RS" (or nothing).
    if !(rest.is_empty() || rest.starts_with('R') || rest.starts_with('B') || rest.starts_with('8')) {
        return None;
    }
    let v: i32 = d.parse().ok()?;
    (v < 10_000).then_some(if neg { -v } else { v })
}

/// A signed RS change as the ranked table prints it ("+1,002 RS", "-8 RS").
/// OCR reads the minus as "." and glues the "RS" on as "B" ("+1,002B",
/// ".547RS"); a letter before any digit is a digit read as a letter
/// ("-BRS" for "-8 RS").
fn signed_rs(s: &str) -> Option<i32> {
    let t = s.trim();
    let mut cs = t.chars();
    let neg = match cs.next()? {
        '+' => false,
        '-' | '—' | '–' | '.' | '·' | '•' | '_' | '~' => true,
        _ => return None,
    };
    let mut d = String::new();
    for c in cs {
        if c.is_ascii_digit() {
            d.push(c);
        } else if c == ',' && !d.is_empty() {
            continue;
        } else if d.is_empty() && let Some(x) = crate::text::digit_like(c) {
            d.push(x);
        } else {
            break;
        }
    }
    let v: i32 = d.parse().ok()?;
    (v > 0 && v < 10_000).then_some(if neg { -v } else { v })
}

/// Digits ending a line ("RESPAWNAVAIUBLfW20" -> 20, "...W18 @ 00" -> 18).
/// A line ending in a letter ("...W2F") is a misread and gives nothing.
fn trailing_number(s: &str) -> Option<i32> {
    let s = s.split(" @").next().unwrap_or(s).trim_end();
    let d: String = s.chars().rev().take_while(|c| c.is_ascii_digit()).collect();
    let n: i32 = d.chars().rev().collect::<String>().parse().ok()?;
    (1..=60).contains(&n).then_some(n)
}

fn clean_name(s: &str) -> Option<String> {
    let s = s.trim_matches(|c: char| !c.is_alphanumeric() && c != '#').trim();
    // Distance markers ("23m") from the world HUD are never names.
    let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if crate::text::is_distance(&compact) {
        return None;
    }
    // Drop trailing cash / score fragments like "+$500"
    let s = s.split(['+', '$']).next().unwrap_or("").trim();
    if s.chars().filter(|c| c.is_alphanumeric()).count() < 2 || s.len() > 40 {
        None
    } else {
        Some(s.to_string())
    }
}

/// The map name from a frame: the post-match header "WINNERS QUICKCASH /
/// GALAXYESTATES" (any map, prettified against the known list), or the intro
/// card in the top-right corner ("KYOTO 1568"), which must match a known map.
/// "10:48" -> 648 seconds.
fn parse_clock(s: &str) -> Option<u32> {
    let s = s.trim().replace('.', ":");
    let (m, sec) = s.split_once(':')?;
    let (m, sec): (u32, u32) = (m.trim().parse().ok()?, sec.trim().parse().ok()?);
    (sec < 60 && m < 60).then_some(m * 60 + sec)
}

/// Kinds of screen text that turn into claims about the game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Claim {
    /// WINNERS / DEFEATED / QUALIFIED / VICTORY.
    Result,
    /// MATCH SUMMARY.
    Summary,
    /// TEAM RESPAWNING IN (your whole team is down).
    TeamWipe,
    /// ELIMINATED BY card, GETTING REVIVED, RESPAWN AVAILABLE IN.
    DeathScreen,
    /// ELIMINATED <victim> / ELIMINATION +250.
    ElimPopup,
    /// The match clock at the top centre.
    MatchClock,
}

/// Where each kind of claim really shows on screen (1080p, as fractions of
/// the frame), measured from every line matching its words in every capture
/// so far. OCR finds the same words in places that mean nothing: a wall
/// poster ("VICTORY PROTOCOL" in Fangwai), tips ("AFK AFTER EVERY RESPAWN
/// IN"), rules text on loading screens. A claim only counts from its place.
fn in_zone(claim: Claim, l: &OcrLine) -> bool {
    let Some(w) = l.words.first() else { return false };
    let (x, y) = (w.x, w.y);
    let h = l.words.iter().map(|w| w.h).fold(0.0f32, f32::max);
    match claim {
        // Headers along the top edge (2.8%+ high) or the big centre banner
        // (10%+). Posters and signs are small.
        Claim::Result => h >= 0.022,
        // Top left, small.
        Claim::Summary => y <= 0.16 && x <= 0.45,
        // The bottom bar.
        Claim::TeamWipe => y >= 0.88 && h >= 0.022,
        // The card on the right, GETTING REVIVED mid-screen, the bottom bar.
        Claim::DeathScreen => {
            (x >= 0.6 && (0.1..=0.32).contains(&y)) || ((0.3..=0.6).contains(&x) && (0.44..=0.56).contains(&y)) || (y >= 0.88 && h >= 0.022)
        }
        // Centre, just below the crosshair.
        Claim::ElimPopup => (0.28..=0.62).contains(&x) && (0.55..=0.85).contains(&y),
        // Top centre (another timer sits lower, around 0.087).
        Claim::MatchClock => (0.43..=0.55).contains(&x) && (0.01..=0.07).contains(&y),
    }
}

/// How many identical copies of one killfeed entry have been on screen at
/// once. Two at once are two kills: an instantly revived player eliminated
/// again by the same person (enemy revives never show in your killfeed).
#[derive(Debug, Clone, Copy)]
struct Copies {
    n: usize,
    /// Last read where all `n` copies showed.
    all_at: i64,
    /// Reads in a row showing more than `n`.
    over: u8,
}

impl Copies {
    fn new(t: i64) -> Self {
        Self { n: 1, all_at: t, over: 0 }
    }

    /// End of a killfeed read with `now` copies showing. True when an extra
    /// copy has held for two reads in a row (a real second row, not one
    /// frame of a neighbouring row misread). Copies that stop showing for a
    /// while are dropped, never below one, so a row flickering out of the
    /// OCR and back isn't a new kill.
    fn settle(&mut self, now: usize, t: i64) -> bool {
        if now > self.n {
            self.over += 1;
            if self.over >= 2 {
                *self = Self { n: now, all_at: t, over: 0 };
                return true;
            }
            return false;
        }
        self.over = 0;
        if now == self.n {
            self.all_at = t;
        } else if t - self.all_at > 4_000 {
            self.n = now.max(1);
        }
        false
    }
}

/// The text after a results-header word ("WINNERS QUICKCASH / MAP"), as
/// opposed to a bare line with a "/" in it.
fn rest_is_header(rest: &str, line: &str) -> bool {
    rest.len() < line.len()
}

fn detect_map(maps: &[String], lines: &[OcrLine]) -> Option<String> {
    let known = |s: &str, min: f32| -> Option<String> {
        maps.iter()
            .map(|m| (m, name_similarity(&fold_map(s), &fold_map(m))))
            .filter(|(_, sim)| *sim >= min)
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
            .map(|(m, _)| m.clone())
    };
    for l in lines {
        let u = l.text.trim();
        // "WINNERS QUICKCASH / MAP", "DEFEATED QUICKCA5H / FAN6WAICITY": the
        // post-match header, top left.
        let header = l.words.first().is_some_and(|w| w.x < 0.15 && w.y < 0.12);
        let rest = ["WINNERS ", "WINNER ", "DEFEATED ", "DEFEAT ", "VICTORY ", "ELIMINATED "].iter().find_map(|p| u.strip_prefix(p));
        if let Some(rest) = rest.or(if header && u.contains('/') { Some(u) } else { None }) {
            if let Some((_, map)) = rest.split_once('/') {
                let map = map.trim();
                if norm_alnum(map).chars().count() >= 4 && !map.contains(':') {
                    if let Some(m) = known(map, 0.72) {
                        return Some(m);
                    }
                    // A map we don't know yet only from the results header
                    // itself (WINNERS / DEFEATED ...), never from any "/" in
                    // that corner (ranked's KNOCKOUT ZONE label read as
                    // "...„/OtK01J7ZONQ"), and only when it reads as words:
                    // letters, digits only as a word of their own ("1568"),
                    // not "11 $101 00" off a cash or timer readout.
                    let fixed = map.replace('5', "S");
                    let words_ok = fixed.split_whitespace().all(|w| w.chars().all(|c| c.is_alphabetic() || matches!(c, '\'' | '-')) || w.chars().all(|c| c.is_ascii_digit()));
                    let letters = fixed.chars().filter(|c| c.is_alphabetic()).count();
                    if rest_is_header(rest, u) && words_ok && letters >= 5 {
                        return Some(title_case(&fixed));
                    }
                }
            }
        }
    }
    for l in lines {
        let Some(w) = l.words.first() else { continue };
        if w.x < 0.6 || w.y > 0.12 || l.text.contains('>') || l.words.len() > 3 {
            continue;
        }
        let n = norm_alnum(&l.text).chars().count();
        if let Some(m) = known(&l.text, 0.84) {
            if n <= norm_alnum(&m).chars().count() + 5 {
                return Some(m);
            }
        }
    }
    None
}

/// Snap a team label read off the scoreboard ("The Setters", "TE JET SETTERS")
/// to the official name. None when nothing is close enough.
pub fn snap_team(names: &[String], raw: &str) -> Option<String> {
    // "&" and "and" are one ("The Shock & Awe" on screen); the full-screen
    // read glues words together, "THE" included ("THESHOCK&AWE").
    let core = |s: &str| -> String {
        let u = s.trim().to_uppercase().replace('&', " AND ");
        let u = ["THE ", "THE'", "TE ", "HE ", "THF "].iter().find_map(|p| u.strip_prefix(p)).unwrap_or(&u).to_string();
        norm_alnum(&u).to_uppercase()
    };
    let glued = |c: String| match c.strip_prefix("THE") {
        Some(rest) if rest.chars().count() >= 4 => rest.to_string(),
        _ => c,
    };
    let c = glued(core(raw));
    if c.chars().count() < 4 {
        return None;
    }
    let mut scored: Vec<(f32, &String)> = names
        .iter()
        .map(|n| {
            let k = glued(core(n));
            let mut sim = name_similarity(&c, &k);
            // A dropped word ("The Setters"): the read is a clean part of the name.
            if c.chars().count() >= 5 && (k.ends_with(&c) || k.starts_with(&c)) {
                sim = sim.max(0.9);
            }
            (sim, n)
        })
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    let (best, name) = *scored.first()?;
    let runner = scored.get(1).map(|s| s.0).unwrap_or(0.0);
    (best >= 0.6 && best - runner >= 0.1).then(|| name.clone())
}

/// Stylised headings read E as F: undo it for matching against known words.
/// Map names compared with OCR's letter/digit swaps folded ("FAN6WAI" ->
/// "FANGWAI"); applied to both sides, so "Kyoto 1568" still matches itself.
fn fold_map(s: &str) -> String {
    fold_ef(&s.to_uppercase()).chars().map(|c| match c { '6' => 'G', '5' => 'S', '0' => 'O', '1' => 'I', c => c }).collect()
}

fn fold_ef(s: &str) -> String {
    s.chars().map(|c| if c == 'F' { 'E' } else { c }).collect()
}

/// Modes as the game names them, as stored: (read, stored name, tournament).
/// Ranked is stored as "Ranked" (reports and the RS logic key on it), and
/// World Tour is the old name of Cashout.
const MODES: [(&str, &str, bool); 17] = [
    ("Ranked Cashout", "Ranked", true),
    ("Ranked", "Ranked", true),
    ("Cashout (Bots)", "Cashout (Bots)", true),
    ("Cashout", "Cashout", true),
    ("World Tour", "Cashout", true),
    ("Tournament", "Tournament", true),
    ("Quick Cash (Bots)", "Quick Cash (Bots)", false),
    ("Quick Cash", "Quick Cash", false),
    ("Solo Showdown", "Solo Showdown", false),
    ("Point Break", "Point Break", false),
    ("Power Shift", "Power Shift", false),
    ("Team Deathmatch", "Team Deathmatch", false),
    ("Practice Range", "Practice Range", false),
    ("Bank It", "Bank It", false),
    ("Terminal Attack", "Terminal Attack", false),
    ("Head 2 Head", "Head 2 Head", false),
    ("Private Match", crate::session::PRIVATE_MATCH, false),
];

/// A mode name for matching OCR: letters and digits only, the stylised
/// heading font's 5-for-S folded ("QUICKCA5H(BOT5)" -> "QUICKCASHBOTS").
fn mode_key(s: &str) -> String {
    norm_alnum(s).replace('5', "S")
}

/// A known mode read exactly (spacing and 5/S aside).
fn known_mode(s: &str) -> Option<(&'static str, bool)> {
    let k = mode_key(s);
    MODES.iter().find(|m| mode_key(m.0) == k).map(|m| (m.1, m.2))
}

/// Mode names with OCR spacing normalised ("QUICKCASH" -> "Quick Cash").
fn canonical_mode(s: &str) -> String {
    known_mode(s).map(|m| m.0.to_string()).unwrap_or_else(|| title_case(s))
}

/// The mode in a results header, "<RESULT> <MODE> / <MAP>": the words
/// between the result and the slash, if they're a known mode.
fn header_mode(text: &str) -> Option<(String, bool)> {
    let before = text.split('/').next()?;
    let words: Vec<&str> = before.split_whitespace().collect();
    // The result is one word (WINNERS, DEFEATED, VICTORY, ...); try the
    // rest, and the whole line in case the result wasn't read.
    [words.get(1..), Some(&words[..])].into_iter().flatten().find_map(|w| known_mode(&w.join(" ")).map(|(n, t)| (n.to_string(), t)))
}

fn title_case(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

struct HeaderHit {
    stat: String,
    cx: f32,
    cy: f32,
    single_letter: bool,
}

fn header_hits(prof: &HudProfile, lines: &[OcrLine]) -> Vec<HeaderHit> {
    let mut hits = Vec::new();
    for l in lines {
        for w in &l.words {
            let n = norm_alnum(&w.text);
            for h in &prof.def.rules.scoreboard_headers {
                if h.aliases.iter().any(|a| *a == n) {
                    hits.push(HeaderHit { stat: h.stat.clone(), cx: w.cx(), cy: w.cy(), single_letter: n.len() == 1 });
                }
            }
        }
    }
    // Headings sit on one row. With the wide ones read, a heading word off
    // that row is other text ("Score 20 Eliminations..." in a pinned contract
    // level with your own row).
    let anchors = &prof.def.rules.scoreboard_anchors;
    let mut row_ys: Vec<f32> = hits.iter().filter(|h| anchors.iter().any(|a| a.eq_ignore_ascii_case(&h.stat))).map(|h| h.cy).collect();
    if row_ys.len() >= 2 {
        row_ys.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let row_y = row_ys[row_ys.len() / 2];
        hits.retain(|h| (h.cy - row_y).abs() < 0.015);
    }
    // Single-letter headers (E/A/D/R) only count when several sit on one row,
    // otherwise any stray "A" in the HUD would look like a header.
    let need = prof.def.rules.single_letter_headers_need_full_words.max(1);
    let singles: Vec<(f32, f32)> = hits.iter().filter(|h| h.single_letter).map(|h| (h.cx, h.cy)).collect();
    hits.retain(|h| {
        if !h.single_letter {
            return true;
        }
        let same_row = singles.iter().filter(|(_, y)| (y - h.cy).abs() < 0.012).count();
        same_row >= need + 1
    });
    hits
}

fn count_headers(prof: &HudProfile, lines: &[OcrLine]) -> usize {
    let hits = header_hits(prof, lines);
    let mut stats: Vec<&str> = hits.iter().map(|h| h.stat.as_str()).collect();
    stats.sort();
    stats.dedup();
    stats.len()
}

/// Find the player's row on a scoreboard and read its numbers.
pub fn parse_scoreboard(prof: &HudProfile, player: &str, lines: &[OcrLine]) -> Option<ScoreRow> {
    if player.is_empty() {
        return None;
    }
    let hits = header_hits(prof, lines);
    {
        let mut stats: Vec<&str> = hits.iter().map(|h| h.stat.as_str()).collect();
        stats.sort();
        stats.dedup();
        if stats.len() < prof.def.rules.scoreboard_min_headers {
            return None;
        }
    }
    let all_words: Vec<&OcrWord> = lines.iter().flat_map(|l| l.words.iter()).collect();
    // The post-match tab's columns sit elsewhere: the row-by-row read has it.
    if BoardLayout::measure(&prof.def.rules, lines).is_some_and(|l| l.post) {
        return None;
    }

    // Candidate rows: lines containing the player's name.
    let mut best: Option<(ScoreRow, usize)> = None;
    for l in lines {
        let ws: Vec<&str> = l.words.iter().map(|w| w.text.as_str()).collect();
        let (sim, _i, j) = best_name_match(player, &ws);
        if sim < prof.def.name_similarity || j == 0 {
            continue;
        }
        let name_end_x = l.words[j - 1].x + l.words[j - 1].w;
        let (_, ly, _, lh) = l.bbox();
        let row_cy = ly + lh / 2.0;
        let band = (lh * 0.8).max(0.008);

        // Nearest header occurrence above this row, per stat.
        let mut cols: HashMap<String, (f32, f32)> = HashMap::new();
        for h in &hits {
            let dy = row_cy - h.cy;
            if dy <= 0.0 {
                continue;
            }
            let e = cols.entry(h.stat.clone()).or_insert((h.cx, dy));
            if dy < e.1 {
                *e = (h.cx, dy);
            }
        }
        // OCR rarely reads the single-letter E/A/D/R headers. When the wide
        // anchor headers (COMBAT/SUPPORT/OBJECTIVE) are present, fill missing
        // columns from the profile's known layout.
        let anchors_seen = hits.iter().filter(|h| prof.def.rules.scoreboard_anchors.iter().any(|a| a.eq_ignore_ascii_case(&h.stat))).count();
        if anchors_seen >= 2 {
            let layout = BoardLayout::measure(&prof.def.rules, lines).unwrap_or(BoardLayout::REFERENCE);
            for (stat, x) in &prof.def.rules.scoreboard_columns {
                cols.entry(stat.clone()).or_insert((layout.stat(*x), 0.0));
            }
        }
        if cols.len() < prof.def.rules.scoreboard_min_headers {
            continue;
        }
        let mut col_xs: Vec<f32> = cols.values().map(|v| v.0).collect();
        col_xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let min_spacing = col_xs.windows(2).map(|w| w[1] - w[0]).fold(f32::MAX, f32::min);
        let tol = if min_spacing.is_finite() && min_spacing < 1.0 { (min_spacing * 0.6).min(0.05) } else { 0.04 };

        let nums: Vec<&&OcrWord> = all_words
            .iter()
            .filter(|w| (w.cy() - row_cy).abs() < band && w.x >= name_end_x - 0.002 && parse_cell(&w.text).is_some())
            .collect();

        let mut row = ScoreRow::default();
        let mut used = 0;
        for (stat, (hx, _)) in &cols {
            let cand = nums
                .iter()
                .map(|w| ((w.cx() - hx).abs(), w))
                .filter(|(d, _)| *d < tol)
                .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            if let Some((_, w)) = cand {
                if let Some(v) = parse_cell(&w.text) {
                    let plausible = match stat.as_str() {
                        "elims" | "assists" | "deaths" | "revives" => v <= 99,
                        _ => v <= 999_999,
                    };
                    if plausible {
                        row.set(stat, v);
                        used += 1;
                    }
                }
            }
        }
        // Team cash: nearest $ amount above (within the team block) or on the row.
        let mut cash: Option<(i64, f32)> = None;
        for cl in lines {
            let dy = row_cy - cl.cy();
            if !(-band..=0.30).contains(&dy) {
                continue;
            }
            if let Some(c) = prof.cash.captures(&cl.text) {
                if let Some(v) = c.get(1).and_then(|m| parse_int(m.as_str())) {
                    if cash.map(|(_, d)| dy.abs() < d).unwrap_or(true) {
                        cash = Some((v, dy.abs()));
                    }
                }
            }
        }
        row.team_cash = cash.map(|c| c.0);
        if best.as_ref().map(|b| used > b.1).unwrap_or(used > 0) {
            best = Some((row, used));
        }
    }
    best.map(|b| b.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str, x: f32, y: f32, wd: f32) -> OcrWord {
        OcrWord { text: text.into(), x, y, w: wd, h: 0.02, rgb: None }
    }
    /// A result header word at its real size (2.9% of the frame height).
    fn hw(text: &str, x: f32, y: f32, wd: f32) -> OcrWord {
        OcrWord { h: 0.029, ..w(text, x, y, wd) }
    }
    fn line(words: Vec<OcrWord>) -> OcrLine {
        OcrLine::from_words(words)
    }
    fn obs(t: i64, region: &str, lines: Vec<OcrLine>) -> Observation {
        Observation { t_ms: t, region: region.into(), lines }
    }
    fn det() -> Detector {
        Detector::new(HudProfile::default_profile(), "Ranger#1234")
    }
    fn drain(d: &mut Detector) -> Vec<Signal> {
        d.flush(i64::MAX)
    }

    #[test]
    fn timer_gives_in_match() {
        let mut d = det();
        let s = d.feed(&obs(1000, "top", vec![line(vec![w("07:42", 0.48, 0.02, 0.04)])]));
        assert!(matches!(s.as_slice(), [Signal::InMatch { t: 1000, .. }]), "{s:?}");
        // rate limited
        assert!(d.feed(&obs(1500, "top", vec![line(vec![w("07:41", 0.48, 0.02, 0.04)])])).is_empty());
    }

    #[test]
    fn killfeed_elim_and_dedupe() {
        let mut d = det();
        let kf = |t| {
            obs(t, "killfeed", vec![line(vec![w("Ranger", 0.75, 0.05, 0.05), w(">", 0.83, 0.05, 0.01), w("Victim99", 0.86, 0.05, 0.07)])])
        };
        d.feed(&kf(1000));
        d.feed(&kf(1400));
        d.feed(&kf(4000));
        let s = drain(&mut d);
        assert_eq!(s.len(), 1);
        match &s[0] {
            Signal::Elim { victim, source, .. } => {
                assert_eq!(victim.as_deref(), Some("VICTIM99"));
                assert_eq!(*source, Source::Killfeed);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn popup_and_killfeed_merge() {
        let mut d = det();
        d.feed(&obs(1000, "center", vec![line(vec![w("ELIMINATED", 0.45, 0.6, 0.08), w("VICTIM99", 0.54, 0.6, 0.06)])]));
        d.feed(&obs(1300, "killfeed", vec![line(vec![w("Ranger", 0.75, 0.05, 0.05), w(">", 0.83, 0.05, 0.01), w("Victim99", 0.86, 0.05, 0.07)])]));
        let s = drain(&mut d);
        assert_eq!(s.len(), 1, "{s:?}");
        match &s[0] {
            Signal::Elim { source, confidence, t, .. } => {
                assert_eq!(*source, Source::Merged);
                assert!(*confidence > 0.8);
                assert_eq!(*t, 1000);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn killfeed_split_into_separate_ocr_lines() {
        // Real Windows OCR output: each name is its own line.
        let mut d = det();
        d.feed(&obs(1000, "killfeed", vec![
            line(vec![w("Ranger", 0.742, 0.072, 0.028)]),
            line(vec![w(">", 0.84, 0.072, 0.008), w("Victim99", 0.861, 0.072, 0.044)]),
        ]));
        let s = drain(&mut d);
        assert!(matches!(&s[..], [Signal::Elim { victim: Some(v), .. }] if v == "VICTIM99"), "{s:?}");
    }

    fn wc(text: &str, x: f32, y: f32, wd: f32, rgb: [u8; 3]) -> OcrWord {
        OcrWord { rgb: Some(rgb), ..w(text, x, y, wd) }
    }

    #[test]
    fn real_killfeed_revive_is_not_a_death() {
        // "SkilledAtlas [+] > [FFOLK] El-Cascadero": a teammate (same blue)
        // revived the player.
        let mut d = Detector::new(HudProfile::default_profile(), "El-Cascadero");
        let blue = [40, 150, 220];
        d.feed(&obs(1000, "killfeed", vec![line(vec![
            wc("SkilledAtlas", 0.814, 0.025, 0.06, blue),
            w(">", 0.875, 0.026, 0.006),
            wc("El-Cascadero", 0.918, 0.025, 0.06, blue),
        ])]));
        assert!(drain(&mut d).is_empty());
        // An enemy (pink) killing the player is a death.
        let mut d = Detector::new(HudProfile::default_profile(), "El-Cascadero");
        d.feed(&obs(1000, "killfeed", vec![line(vec![
            wc("Greatjoudini", 0.813, 0.025, 0.06, [230, 60, 170]),
            w("> El-Cascadero", 0.882, 0.026, 0.07),
        ])]));
        let s = drain(&mut d);
        assert!(matches!(&s[..], [Signal::Death { killer: Some(k), .. }] if k == "GREATJOUDINI"), "{s:?}");
    }

    #[test]
    fn real_killfeed_ocr_variants_dedupe() {
        // The same entry read differently across frames.
        let mut d = Detector::new(HudProfile::default_profile(), "El-Cascadero");
        for (t, me, sep, victim) in [(1000, "El-Cascadero", ">", "Lucky_7"), (1340, "El-Cascadero", "X >", "LUcky_7"),
            (1700, "EVCascadero", ">", "LKky_7"), (2400, "El-Cascaderp", "> Luck", "")] {
            let mut ws = vec![w(me, 0.836, 0.025, 0.06), w(sep, 0.9, 0.025, 0.01)];
            if !victim.is_empty() { ws.push(w(victim, 0.937, 0.025, 0.04)); }
            d.feed(&obs(t, "killfeed", vec![line(ws)]));
        }
        let s = drain(&mut d);
        assert_eq!(s.iter().filter(|x| matches!(x, Signal::Elim { .. })).count(), 1, "{s:?}");
    }

    #[test]
    fn real_popup_burst_is_one_elim_and_one_assist() {
        let mut d = Detector::new(HudProfile::default_profile(), "El-Cascadero");
        let mut s = Vec::new();
        let frames: [(i64, &[&str]); 6] = [
            (1000, &["ELIMINATION", "250"]),
            (1340, &["SPECIALATTACK", "ELIMINATED", "250"]),
            (1700, &["fliMINATfD", "ELIMINATION"]),
            (2000, &["ELIMINATION ,ZSO., *"]),
            (2400, &["ELIMINATION +250"]),
            (20000, &["ASSIST +100"]),
        ];
        for (t, ls) in frames {
            let lines = ls.iter().enumerate().map(|(i, x)| line(vec![w(x, 0.44, 0.67 + i as f32 * 0.03, 0.1)])).collect();
            s.extend(d.feed(&obs(t, "center", lines)));
        }
        for t in [20340, 20700, 21500, 23000] {
            s.extend(d.feed(&obs(t, "center", vec![line(vec![w("ASSIST +100", 0.46, 0.71, 0.08)])])));
        }
        s.extend(drain(&mut d));
        assert_eq!(s.iter().filter(|x| matches!(x, Signal::Elim { .. })).count(), 1, "{s:?}");
        assert_eq!(s.iter().filter(|x| matches!(x, Signal::Assist { .. })).count(), 1, "{s:?}");
    }

    #[test]
    fn real_scoreboard_single_letter_headers_missing() {
        // OCR of the real Quick Cash scoreboard after inverting the white row:
        // E/A headers missing, R zero missing.
        let l = vec![
            line(vec![w("SCOREBOARD", 0.067, 0.140, 0.065)]),
            line(vec![w("D", 0.536, 0.146, 0.005)]),
            line(vec![w("R", 0.574, 0.146, 0.005)]),
            line(vec![w("COMBAT", 0.668, 0.146, 0.030)]),
            line(vec![w("SUPPORT", 0.767, 0.146, 0.033)]),
            line(vec![w("OBJECTIVE", 0.86, 0.146, 0.045)]),
            line(vec![w("$0", 0.130, 0.254, 0.011)]),
            line(vec![w("K", 0.222, 0.187, 0.004), w("EL-CASCADEROt*21", 0.232, 0.187, 0.078)]),
            line(vec![w("5", 0.461, 0.187, 0.005)]),
            line(vec![w("4", 0.498, 0.187, 0.005)]),
            line(vec![w("5", 0.536, 0.187, 0.005)]),
            line(vec![w("3,065", 0.671, 0.187, 0.022)]),
            line(vec![w("791", 0.775, 0.187, 0.015)]),
            line(vec![w("500", 0.875, 0.187, 0.015)]),
            line(vec![w("BIGHOLEtt5084", 0.208, 0.228, 0.082)]),
            line(vec![w("7", 0.461, 0.228, 0.005)]),
        ];
        let row = parse_scoreboard(&HudProfile::default_profile(), "El-Cascadero", &l).expect("row");
        assert_eq!((row.elims, row.assists, row.deaths, row.revives), (Some(5), Some(4), Some(5), None));
        assert_eq!((row.combat, row.support, row.objective), (Some(3065), Some(791), Some(500)));
    }

    #[test]
    fn partial_scoreboard_reads_merge() {
        // Real OCR: zeros read as "o", a lone "1" dropped in one read.
        let mk = |deaths: Option<&str>| {
            let mut l = vec![
                line(vec![w("ELIMS", 0.471, 0.24, 0.03)]),
                line(vec![w("ASSISTS", 0.543, 0.24, 0.045)]),
                line(vec![w("DEATHS", 0.627, 0.24, 0.04)]),
                line(vec![w("REVIVES", 0.705, 0.24, 0.045)]),
                line(vec![w("Ranger", 0.158, 0.331, 0.03)]),
                line(vec![w("2", 0.481, 0.332, 0.006)]),
                line(vec![w("o", 0.559, 0.332, 0.006)]),
            ];
            if let Some(dv) = deaths {
                l.push(line(vec![w(dv, 0.641, 0.332, 0.004)]));
            }
            l
        };
        let mut d = det();
        d.feed(&obs(1000, "full", mk(None)));
        let s = d.feed(&obs(1340, "full", mk(Some("1"))));
        let row = s.iter().find_map(|s| if let Signal::Scoreboard { row, .. } = s { Some(row.clone()) } else { None }).expect("scoreboard");
        assert_eq!((row.elims, row.assists, row.deaths), (Some(2), Some(0), Some(1)));
    }

    #[test]
    fn two_different_victims_are_two_elims() {
        let mut d = det();
        d.feed(&obs(1000, "killfeed", vec![
            line(vec![w("Ranger", 0.75, 0.05, 0.05), w(">", 0.83, 0.05, 0.01), w("Alpha", 0.86, 0.05, 0.07)]),
            line(vec![w("Ranger", 0.75, 0.08, 0.05), w("> Bravo", 0.83, 0.08, 0.07)]),
        ]));
        assert_eq!(drain(&mut d).len(), 2);
    }

    #[test]
    fn garbled_victim_name_is_not_a_second_elim() {
        let mut d = Detector::new(HudProfile::default_profile(), "PlayerOne");
        let row = |y: f32, victim: &str| line(vec![w("PlayerOne", 0.75, y, 0.08), w(">", 0.84, y, 0.01), w(victim, 0.86, y, 0.07)]);
        d.feed(&obs(1000, "center", vec![line(vec![w("ELIMINATED", 0.45, 0.6, 0.08), w("Mockingbird384", 0.54, 0.6, 0.06)])]));
        d.feed(&obs(1300, "killfeed", vec![row(0.05, "Mockingbird384")]));
        // Compression garbles the row on later reads, and the same row shows
        // twice in a frame (once clean, once garbled).
        d.feed(&obs(3000, "killfeed", vec![row(0.05, "Mockingbird384"), row(0.08, "Mxckxngbxrd384")]));
        d.feed(&obs(3400, "killfeed", vec![row(0.05, "Mockingbird384"), row(0.08, "Mxckxngbxrd384")]));
        let s = drain(&mut d);
        assert_eq!(s.iter().filter(|x| matches!(x, Signal::Elim { .. })).count(), 1, "{s:?}");
    }

    #[test]
    fn garbled_second_copy_folds_into_a_killfeed_only_elim() {
        let mut d = Detector::new(HudProfile::default_profile(), "PlayerOne");
        let row = |y: f32, victim: &str| line(vec![w("PlayerOne", 0.75, y, 0.08), w(">", 0.84, y, 0.01), w(victim, 0.86, y, 0.07)]);
        d.feed(&obs(1000, "killfeed", vec![row(0.05, "Mockingbird384")]));
        for t in [2000, 2400] {
            d.feed(&obs(t, "killfeed", vec![row(0.05, "Mockingbird384"), row(0.08, "Mxckxngbxrd384")]));
        }
        let s = drain(&mut d);
        assert_eq!(s.iter().filter(|x| matches!(x, Signal::Elim { .. })).count(), 1, "{s:?}");
    }

    #[test]
    fn identical_second_row_is_still_a_second_elim() {
        let mut d = Detector::new(HudProfile::default_profile(), "PlayerOne");
        let row = |y: f32, victim: &str| line(vec![w("PlayerOne", 0.75, y, 0.08), w(">", 0.84, y, 0.01), w(victim, 0.86, y, 0.07)]);
        d.feed(&obs(1000, "killfeed", vec![row(0.05, "Mockingbird384")]));
        for t in [2000, 2400] {
            d.feed(&obs(t, "killfeed", vec![row(0.05, "Mockingbird384"), row(0.08, "Mockingbird384")]));
        }
        let s = drain(&mut d);
        assert_eq!(s.iter().filter(|x| matches!(x, Signal::Elim { .. })).count(), 2, "{s:?}");
    }

    #[test]
    fn two_similar_names_a_second_apart_are_two_elims() {
        let mut d = Detector::new(HudProfile::default_profile(), "PlayerOne");
        let row = |t, victim: &str| {
            obs(t, "killfeed", vec![line(vec![w("PlayerOne", 0.75, 0.05, 0.08), w(">", 0.84, 0.05, 0.01), w(victim, 0.86, 0.05, 0.07)])])
        };
        d.feed(&row(1000, "Mockingbird384"));
        d.feed(&row(2000, "Zebra_Nine"));
        let s = drain(&mut d);
        assert_eq!(s.iter().filter(|x| matches!(x, Signal::Elim { .. })).count(), 2, "{s:?}");
    }

    #[test]
    fn death_screen_persists_as_one_death() {
        let mut d = det();
        for i in 0..10 {
            d.feed(&obs(1000 + i * 340, "center", vec![line(vec![
                w("ELIMINATED", 0.4, 0.5, 0.08),
                w("BY", 0.49, 0.5, 0.02),
                w("BADGUY", 0.52, 0.5, 0.06),
            ])]));
        }
        d.feed(&obs(2000, "killfeed", vec![line(vec![w("BadGuy", 0.75, 0.05, 0.05), w(">", 0.83, 0.05, 0.01), w("Ranger", 0.86, 0.05, 0.05)])]));
        let s = drain(&mut d);
        assert_eq!(s.len(), 1, "{s:?}");
        match &s[0] {
            Signal::Death { killer, source, .. } => {
                assert_eq!(killer.as_deref(), Some("BADGUY"));
                assert_eq!(*source, Source::Merged);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Real case (2026-12-10, "Respawn available in 13" with no "Eliminated by"
    /// card): the player's own label on the respawn screen, read from the
    /// card's corner, was taken as the killer.
    #[test]
    fn own_label_on_the_respawn_screen_is_not_the_killer() {
        let mut d = Detector::new(HudProfile::default_profile(), "PlayerOne");
        let tall = |t: &str, x: f32, wd: f32| OcrWord { h: 0.026, ..w(t, x, 0.95, wd) };
        let full = |t: i64, n: &str, own: bool| {
            let mut lines = vec![line(vec![tall("RESPAWN", 0.38, 0.07), tall("AVAILABLE", 0.45, 0.08), tall("IN", 0.54, 0.02), tall(n, 0.56, 0.02)])];
            if own {
                lines.push(line(vec![OcrWord { h: 0.022, ..w("PlayerOne", 0.92, 0.3, 0.076) }]));
            }
            obs(t, "full", lines)
        };
        let mut all = d.feed(&full(1_796_960_575_543, "13", false));
        all.extend(d.feed(&full(1_796_960_578_757, "10", true)));
        all.extend(d.feed(&full(1_796_960_579_926, "9", true)));
        all.extend(drain(&mut d));
        let deaths: Vec<_> = all.iter().filter(|s| matches!(s, Signal::Death { .. })).collect();
        assert_eq!(deaths.len(), 1, "{all:?}");
        assert!(matches!(deaths[0], Signal::Death { killer: None, .. }), "{deaths:?}");
    }

    #[test]
    fn second_death_after_respawn() {
        let mut d = det();
        let ds = |t| obs(t, "center", vec![line(vec![w("RESPAWNING", 0.4, 0.5, 0.08), w("IN", 0.49, 0.5, 0.02), w("12", 0.52, 0.5, 0.02)])]);
        let mut all = Vec::new();
        all.extend(d.feed(&ds(1000)));
        all.extend(d.feed(&ds(5000)));
        all.extend(d.feed(&obs(25_000, "top", vec![])));
        all.extend(d.feed(&ds(60_000)));
        all.extend(drain(&mut d));
        let deaths = all.into_iter().filter(|s| matches!(s, Signal::Death { .. })).count();
        assert_eq!(deaths, 2);
    }

    /// Real case (ranked, 2026-12-10): the popup's first frames read only
    /// "ELIMINATION +250" and the name ("PLAYER_HOTEL") came a few frames later;
    /// the elim was kept without it.
    #[test]
    fn popup_name_read_later_names_the_elim() {
        let mut d = det();
        d.feed(&obs(1000, "center", vec![line(vec![w("ELIMINATION", 0.43, 0.7, 0.07), w("+250", 0.52, 0.7, 0.03)])]));
        d.feed(&obs(1400, "center", vec![line(vec![w("ELIMINATED", 0.43, 0.65, 0.06), w("PLAYER_HOTEL", 0.5, 0.65, 0.07)])]));
        let s = drain(&mut d);
        let elims: Vec<_> = s.iter().filter_map(|s| if let Signal::Elim { victim, .. } = s { Some(victim.clone()) } else { None }).collect();
        assert_eq!(elims, vec![Some("PLAYER_HOTEL".to_string())], "{s:?}");
    }

    #[test]
    fn elim_popup_excludes_own_death() {
        let mut d = det();
        d.feed(&obs(1000, "center", vec![line(vec![w("YOU", 0.4, 0.5, 0.03), w("WERE", 0.44, 0.5, 0.04), w("ELIMINATED", 0.49, 0.5, 0.08)])]));
        let s = drain(&mut d);
        assert!(s.iter().all(|s| !matches!(s, Signal::Elim { .. })), "{s:?}");
        assert!(s.iter().any(|s| matches!(s, Signal::Death { .. })));
    }

    /// Real case (Skyway, 2026-12-01): dead, respawn counting down, watching
    /// a teammate whose kill popped "ELIMINATED PLAYER_FOXTROT". Not your elim;
    /// once the countdown has run out a popup is yours again.
    #[test]
    fn spectated_teammates_popup_is_not_your_elim() {
        let mut d = det();
        let popup = |t: i64, name: &str| obs(t, "center", vec![line(vec![w("ELIMINATED", 0.43, 0.649, 0.06), w(name, 0.5, 0.649, 0.05)])]);
        let tall = |s: &str, x: f32, wd: f32| OcrWord { h: 0.029, ..w(s, x, 0.949, wd) };
        let timer = |t: i64, n: u32| obs(t, "full", vec![line(vec![tall(&format!("RESPAWNAVAIUBLfW{n}"), 0.378, 0.2)])]);
        d.feed(&obs(1_000, "full", vec![line(vec![tall("ELIMINATED", 0.424, 0.1), tall("BY", 0.53, 0.02)])]));
        for (k, n) in (0..28).zip((2..=29).rev()) {
            d.feed(&timer(2_000 + k * 1_000, n));
        }
        let mut all = d.feed(&popup(29_300, "PLAYER_FOXTROT"));
        // Respawned: the countdown ran out a few seconds ago.
        all.extend(d.feed(&popup(45_000, "BEN.YEDDER")));
        all.extend(drain(&mut d));
        let elims: Vec<Option<String>> = all.into_iter().filter_map(|s| match s { Signal::Elim { victim, .. } => Some(victim), _ => None }).collect();
        assert_eq!(elims, vec![Some("BEN.YEDDER".to_string())]);
    }

    /// Real 21:9 footage (2026-12-10, killed by PlayerThree): the game pins the
    /// killer card to the right screen edge, so the full read (menu box) only
    /// gets a sliver of it ("NP"), while the card's own read, cut from that
    /// edge, has the whole card. Its killer wins; the respawn bar read in the
    /// full frame makes the teammate's popup 9 s on (a kill by whoever the
    /// player is spectating, "ELIMINATED VO1D PLAYERTHREE") not the player's.
    #[test]
    fn killer_card_read_from_the_screen_edge_names_the_killer() {
        let mut d = det();
        let tall = |s: &str, x: f32, wd: f32| OcrWord { h: 0.026, ..w(s, x, 0.952, wd) };
        let hd = |s: &str, x: f32, y: f32, wd: f32| OcrWord { h: 0.0147, ..w(s, x, y, wd) };
        // The card region's read of the card, as measured (x, y in the
        // reference layout).
        let card = |t: i64| {
            obs(t, "card", vec![
                line(vec![hd("ELIMINATED", 0.8496, 0.2649, 0.0518), hd("BY", 0.9014, 0.2649, 0.0113)]),
                line(vec![hd("30", 0.9475, 0.3119, 0.0219)]),
                line(vec![hd("VO1ID", 0.7997, 0.3289, 0.0216)]),
                line(vec![hd("PLAYERTHREE", 0.8220, 0.3291, 0.0510)]),
            ])
        };
        // First, the sliver in the full read, with the respawn bar.
        d.feed(&obs(1_000, "full", vec![line(vec![hd("ELIMINATED", 0.96, 0.2649, 0.04)]), line(vec![hd("NP", 0.965, 0.3289, 0.02)])]));
        d.feed(&obs(2_000, "full", vec![line(vec![tall("RESPAWN", 0.382, 0.072), tall("AVAILABLE", 0.453, 0.072), tall("IN", 0.525, 0.016), tall("28", 0.541, 0.02)])]));
        for t in (3_000..9_000).step_by(1_000) {
            d.feed(&card(t));
        }
        let popup = obs(9_500, "center", vec![line(vec![w("ELIMINATED", 0.426, 0.65, 0.061), w("VO1D", 0.49, 0.65, 0.03), w("PLAYER", 0.52, 0.65, 0.04), w("THREE", 0.57, 0.65, 0.02)])]);
        let mut all = d.feed(&popup);
        all.extend(drain(&mut d));
        let deaths: Vec<Option<String>> = all.iter().filter_map(|s| match s { Signal::Death { killer, .. } => Some(killer.clone()), _ => None }).collect();
        assert_eq!(deaths, vec![Some("PLAYERTHREE".to_string())], "{all:?}");
        assert!(!all.iter().any(|s| matches!(s, Signal::Elim { .. })), "{all:?}");
    }

    /// A taller-than-16:9 frame puts the respawn bar at the screen bottom: its
    /// own read counts as the death screen (and the team wipe banner).
    #[test]
    fn the_bottom_bar_read_on_its_own_is_the_death_screen() {
        let mut d = det();
        let tall = |s: &str, x: f32, wd: f32| OcrWord { h: 0.026, ..w(s, x, 0.952, wd) };
        let bar = |t: i64, n: &str| obs(t, "bar", vec![line(vec![tall("RESPAWN", 0.382, 0.072), tall("AVAILABLE", 0.453, 0.072), tall("IN", 0.525, 0.016), tall(n, 0.541, 0.02)])]);
        let mut all = d.feed(&bar(1_000, "28"));
        all.extend(d.feed(&bar(2_000, "27")));
        all.extend(d.feed(&obs(6_000, "center", vec![line(vec![w("ELIMINATED", 0.426, 0.65, 0.061), w("PLAYER_FOXTROT", 0.5, 0.65, 0.05)])])));
        all.extend(d.feed(&obs(7_000, "bar", vec![line(vec![tall("TEAM", 0.40, 0.04), tall("RESPAWNING", 0.45, 0.09), tall("IN", 0.55, 0.02)])])));
        all.extend(drain(&mut d));
        assert_eq!(all.iter().filter(|s| matches!(s, Signal::Death { .. })).count(), 1, "{all:?}");
        assert!(!all.iter().any(|s| matches!(s, Signal::Elim { .. })), "{all:?}");
        assert!(all.iter().any(|s| matches!(s, Signal::OwnTeamWiped { .. })), "{all:?}");
    }

    /// A row of yours read once is less sure than one read again: two rows
    /// caught mid-animation can run together into a kill that never was.
    #[test]
    fn killfeed_row_read_again_is_surer() {
        let row = |t: i64, v: &str| obs(t, "killfeed", vec![line(vec![w("Ranger", 0.75, 0.05, 0.05), w(">", 0.83, 0.05, 0.01), w(v, 0.86, 0.05, 0.07)])]);
        let mut d = det();
        let mut all = d.feed(&row(1_000, "Victim99"));
        all.extend(d.feed(&row(1_400, "Victim99")));
        all.extend(d.feed(&row(30_000, "Bravo99")));
        all.extend(drain(&mut d));
        let conf: Vec<f32> = all.iter().filter_map(|s| match s { Signal::Elim { confidence, .. } => Some(*confidence), _ => None }).collect();
        assert_eq!(conf.len(), 2, "{all:?}");
        assert!(conf[0] > conf[1], "{conf:?}");
    }

    /// One row of the row-by-row read, as `ocr::recognize_rows` returns it.
    fn sb_row(i: usize, rgb: [u8; 3], build: &str, ident: &[&str], stats: &[&str]) -> OcrLine {
        let y = crate::ocr::SB_ROW_YS[i] - 0.007;
        let mut ws = Vec::new();
        if !build.is_empty() {
            ws.push(OcrWord { text: build.into(), x: crate::ocr::SB_BUILD_X - 0.004, y, w: 0.008, h: 0.014, rgb: Some(rgb) });
        }
        for (k, t) in ident.iter().enumerate() {
            ws.push(OcrWord { text: (*t).into(), x: 0.21 + 0.03 * k as f32, y, w: 0.025, h: 0.014, rgb: Some(rgb) });
        }
        let cols = [0.4635, 0.501, 0.538, 0.576, 0.683, 0.782, 0.882];
        for (t, x) in stats.iter().zip(cols) {
            ws.push(OcrWord { text: (*t).into(), x: x - 0.004, y, w: 0.008, h: 0.014, rgb: Some(rgb) });
        }
        OcrLine::from_words(ws)
    }

    #[test]
    fn rows_read_build_rs_tag_name_and_stats() {
        let p = det().profile().clone();
        let white = [255, 255, 255];
        let blue = [5, 127, 174];
        let pink = [208, 47, 153];
        let lines = vec![
            sb_row(0, white, "L", &["28,039", "|", "EL-CASCADERO"], &["2", "1", "2", "o", "1,446", "180", "500"]),
            sb_row(1, blue, "M", &["a", "28,495", "NYPLS", "DEE"], &["4", "1", "o", "1", "2,473", "640", "1,000"]),
            sb_row(2, blue, "", &["2821", "LORDNUISANCE", "60"], &["1", "2", "1"]),
            sb_row(3, pink, "M", &["-", "NIBBI", "BIGERN69"], &["1", "0", "2", "1", "-", "-", "-"]),
        ];
        let rows = parse_rows(&p, "El-Cascadero", &lines).unwrap();
        assert_eq!(rows.len(), 4);
        let me = &rows[0];
        assert!(me.own && me.rgb.is_none());
        assert_eq!((me.build, me.rs, me.stats.elims, me.stats.revives, me.stats.combat), (Some('L'), Some(28_039), Some(2), Some(0), Some(1_446)));
        assert_eq!((rows[1].name.as_str(), rows[1].tag.as_deref(), rows[1].rs, rows[1].build), ("DEE", Some("NYPLS"), Some(28_495), Some('M')));
        // RS without its comma lost a digit: not taken; the platform icon goes.
        assert_eq!((rows[2].name.as_str(), rows[2].rs, rows[2].build), ("LORDNUISANCE", None, None));
        assert_eq!((rows[3].name.as_str(), rows[3].tag.as_deref(), rows[3].stats.revives, rows[3].stats.combat), ("BIGERN69", Some("NIBBI"), Some(1), None));
        // The row's stats reach your scoreboard reading and your RS.
        let mut d = det();
        d.set_player_name("El-Cascadero");
        let mut sigs = d.feed(&obs(1_000, "sb_rows", lines.clone()));
        sigs.extend(d.feed(&obs(1_500, "sb_rows", lines)));
        assert!(sigs.iter().any(|s| matches!(s, Signal::Scoreboard { row, .. } if row.elims == Some(2) && row.combat == Some(1_446))));
        assert!(sigs.iter().any(|s| matches!(s, Signal::PlayerRs { rs: 28_039, .. })));
        assert!(sigs.iter().any(|s| matches!(s, Signal::Roster { rows, .. } if rows.len() == 4)));
    }

    #[test]
    fn overview_gives_the_final_numbers() {
        // Real OCR of the Fortune Stadium overview: ELIMINATIONS garbled.
        let lines = vec![
            line(vec![w("PERSONAL", 0.067, 0.104, 0.05), w("PERFORMANCE", 0.12, 0.104, 0.06)]),
            line(vec![w("OVERVIEW", 0.060, 0.186, 0.071)]),
            line(vec![w("fliMWATIONS", 0.137, 0.305, 0.096)]),
            line(vec![w("7", 0.331, 0.305, 0.010)]),
            line(vec![w("AVERAGE", 0.137, 0.355, 0.033)]),
            line(vec![w("9", 0.335, 0.355, 0.005)]),
            line(vec![w("DAMAGE", 0.137, 0.479, 0.059)]),
            line(vec![w("2948", 0.300, 0.479, 0.040)]),
            line(vec![w("SUPPORT", 0.137, 0.653, 0.062)]),
            line(vec![w("1,790", 0.304, 0.653, 0.036)]),
            line(vec![w("K/D", 0.422, 0.305, 0.03)]),
            line(vec![w("0.7", 0.605, 0.305, 0.02)]),
            line(vec![w("REVIVES", 0.422, 0.479, 0.056)]),
            line(vec![w("5", 0.616, 0.479, 0.010)]),
            line(vec![w("3", 0.620, 0.529, 0.005)]),
            line(vec![w("OBJECTIVE", 0.423, 0.653, 0.067)]),
            line(vec![w("1,450", 0.589, 0.653, 0.036)]),
        ];
        let r = parse_overview(&lines).unwrap();
        assert_eq!((r.elims, r.deaths, r.revives, r.support, r.objective), (Some(7), Some(10), Some(5), Some(1_790), Some(1_450)));
        assert_eq!((deaths_from_kd(7, 0.7), deaths_from_kd(0, 0.0), deaths_from_kd(1, 0.1)), (Some(10), None, None));
        // Two agreeing reads make one signal.
        let mut d = det();
        let mut s = d.feed(&obs(1_000, "full", lines.clone()));
        s.extend(d.feed(&obs(1_400, "full", lines.clone())));
        s.extend(d.feed(&obs(1_800, "full", lines)));
        assert_eq!(s.iter().filter(|x| matches!(x, Signal::FinalStats { .. })).count(), 1);
    }

    #[test]
    fn ranked_table_values_as_ocr_reads_them() {
        let v: Vec<Option<i32>> = ["+1,002B", "+672 RS", "-112B", ".547RS", "-BRS", "+316 RS", "RS"].iter().map(|s| signed_rs(s)).collect();
        assert_eq!(v, vec![Some(1_002), Some(672), Some(-112), Some(-547), Some(-8), Some(316), None]);
    }

    /// Real case (ranked, 2026-12-27, 3440x1440), read from the table's own crop.
    #[test]
    fn the_rewards_crop_gives_the_table_once_two_reads_agree() {
        let frame = |t: i64, vals: &[&str]| {
            let mut l = vec![line(vec![w("PLACE", 0.784, 0.151, 0.03)]), line(vec![w("RS", 0.891, 0.153, 0.01), w("REWARDS", 0.905, 0.153, 0.04)])];
            for (i, v) in vals.iter().enumerate() {
                l.push(line(vec![w(v, 0.9, 0.189 + 0.039 * i as f32, 0.03), w("RS", 0.935, 0.189 + 0.039 * i as f32, 0.01)]));
            }
            obs(t, "rewards", l)
        };
        let good = ["+1,353", "+1,045", "+613", "+305", "-136", "-468"];
        let tables = |s: Vec<Signal>| s.into_iter().filter_map(|x| if let Signal::RankedTable { table, .. } = x { Some(table) } else { None }).collect::<Vec<_>>();
        let mut d = det();
        assert!(tables(d.feed(&frame(1_000, &good))).is_empty());
        // A misread in between doesn't count, or start the count again.
        assert!(tables(d.feed(&frame(1_700, &["+1,353", "+1,045", "+613", "+30", "-136", "-468"]))).is_empty());
        assert_eq!(tables(d.feed(&frame(2_400, &good))), vec![[1_353, 1_045, 613, 305, -136, -136, -468, -468].map(Some).to_vec()]);
        // Once per showing.
        assert!(tables(d.feed(&frame(3_100, &good))).is_empty());
        // A row short takes four reads.
        let mut d = det();
        let short = ["+985", "+677", "+246", "-532", "-864"];
        for i in 0..3 {
            assert!(tables(d.feed(&frame(1_000 + i * 700, &short))).is_empty());
        }
        assert_eq!(tables(d.feed(&frame(3_100, &short))).len(), 1);
    }

    #[test]
    fn table_rows_find_the_missing_one() {
        // The 4th row (+70ish) missed: the gap from 400 to -368 is two rows wide.
        assert_eq!(table_rows(&[1_194, 863, 400, -368, -677]), [Some(1_194), Some(863), Some(400), None, Some(-368), Some(-677)]);
        // Evenly spaced: the bottom row is the one missing.
        assert_eq!(table_rows(&[1_191, 862, 402, 73, -367]), [Some(1_191), Some(862), Some(402), Some(73), Some(-367), None]);
        assert_eq!(table_rows(&[1_087, 758, 299, -28, -464, -776]).map(|x| x.unwrap()), [1_087, 758, 299, -28, -464, -776]);
    }

    #[test]
    fn rs_update_and_winners_as_ocr_reads_them() {
        assert!(tournament_winners("TOURNAMfNTWWNfRS") && tournament_winners("TOURNAMENT WINNERS") && !tournament_winners("WINNERS QUICKCASH / MONACO"));
        assert_eq!(["1,194 RS", "32 RS", "ORS", "-368 RS", ".368B", "PHENOMENAL"].map(rs_amount), [Some(1_194), Some(32), Some(0), Some(-368), Some(-368), None]);
        // The summary after winning (1080p frame): RS counting up, then settled.
        let frame = |rs: &str| {
            vec![
                line(vec![w("TOURNAMfNTWWNfRS", 0.400, 0.015, 0.156)]),
                line(vec![w("RANKSCOREUPDATE", 0.433, 0.714, 0.135)]),
                line(vec![w("FINISHING", 0.197, 0.794, 0.04), w("POSITION", 0.24, 0.794, 0.036)]),
                line(vec![w("1,194", 0.485, 0.794, 0.02), w("RS", 0.508, 0.794, 0.012)]),
                line(vec![w("TEAMMATE", 0.197, 0.828, 0.04), w("ABANDONS", 0.24, 0.828, 0.045)]),
                line(vec![w("ORS", 0.502, 0.828, 0.018)]),
                line(vec![w("BONUS,", 0.257, 0.861, 0.031)]),
                line(vec![w("PHENOMENAL", 0.397, 0.860, 0.057)]),
                line(vec![w("32", 0.497, 0.861, 0.01), w("RS", 0.509, 0.861, 0.01)]),
                line(vec![w("80", 0.617, 0.814, 0.02), w("S", 0.64, 0.814, 0.01), w(rs, 0.70, 0.814, 0.08)]),
            ]
        };
        let mut d = det();
        let mut sigs = Vec::new();
        for (t, rs) in [(1_000, "28,219B"), (2_000, "28,499RS"), (3_000, "28,499RS"), (4_000, "28,499RS")] {
            sigs.extend(d.feed(&obs(t, "full", frame(rs))));
        }
        let ups: Vec<_> = sigs.iter().filter_map(|s| match s { Signal::RsUpdate { base, perf, rs, .. } => Some((*base, *perf, *rs)), _ => None }).collect();
        // The breakdown at once, the RS once it stops counting.
        assert_eq!(ups, vec![(Some(1_194), Some(32), None), (Some(1_194), Some(32), Some(28_499))]);
        assert_eq!(sigs.iter().filter(|s| matches!(s, Signal::Placement { place: 1, .. })).count(), 1);
        // Without the stylised heading, the FINISHING POSITION label places it.
        let mut d = det();
        let bare: Vec<OcrLine> = frame("28,499RS").into_iter().filter(|l| !l.text.contains("UPDATE")).collect();
        let sigs = d.feed(&obs(1_000, "full", bare));
        assert!(sigs.iter().any(|s| matches!(s, Signal::RsUpdate { base: Some(1_194), perf: Some(32), rs: None, .. })));
    }

    /// Real case (Fangwai, then Kyoto, 2026-12-01): the next game's panel
    /// started from the last game's figures (its new RS, its bonus) when its
    /// own hadn't been read yet. Nothing carries over between panels.
    #[test]
    fn the_rs_figure_colour_tells_a_loss_from_a_gain() {
        // Real samples, 2026-12-11: -995, a counting gain, a settled gain, a grey 0.
        assert_eq!(loss_colour([206, 89, 113]), Some(true));
        assert_eq!(loss_colour([192, 70, 96]), Some(true));
        assert_eq!(loss_colour([250, 165, 24]), Some(false));
        assert_eq!(loss_colour([244, 103, 13]), Some(false));
        assert_eq!(loss_colour([150, 150, 150]), None);
        // The red wash behind a 5th-place loss (2026-12-11), not a gain.
        assert_eq!(loss_colour([185, 1, 6]), None);
        assert_eq!(loss_colour([205, 20, 28]), None);
        assert_eq!(loss_colour([193, 33, 44]), None);
        // 5th, 2026-12-11 22:04: the -541 figure is faint over the same wash.
        for c in [[140, 5, 26], [149, 2, 14], [167, 0, 2], [175, 0, 0], [144, 2, 8]] {
            assert_eq!(loss_colour(c), None);
        }
        // A pale, desaturated pink is no gain either.
        assert_eq!(loss_colour([200, 150, 160]), None);
    }

    #[test]
    fn rs_update_starts_fresh_each_game() {
        let frame = |base: &str, perf: &str, rs: &str| {
            let mut v = vec![line(vec![w("FINISHING", 0.197, 0.794, 0.04), w("POSITION", 0.24, 0.794, 0.036)]), line(vec![w("BONUS,", 0.257, 0.861, 0.031)])];
            if !base.is_empty() {
                v.push(line(vec![w(base, 0.485, 0.794, 0.02), w("RS", 0.508, 0.794, 0.012)]));
            }
            if !perf.is_empty() {
                v.push(line(vec![w(perf, 0.497, 0.861, 0.01), w("RS", 0.509, 0.861, 0.01)]));
            }
            if !rs.is_empty() {
                v.push(line(vec![w(rs, 0.70, 0.814, 0.08)]));
            }
            v
        };
        let mut d = det();
        for t in [1_000, 2_000] {
            d.feed(&obs(t, "full", frame("-906", "0", "27,997RS")));
        }
        // Ten minutes later, the next game's panel: only its breakdown reads.
        let mut sigs = Vec::new();
        for (t, b, p) in [(600_000, "-209", ""), (601_000, "-258", "48")] {
            sigs.extend(d.feed(&obs(t, "full", frame(b, p, ""))));
        }
        let ups: Vec<_> = sigs.iter().filter_map(|s| match s { Signal::RsUpdate { base, perf, rs, .. } => Some((*base, *perf, *rs)), _ => None }).collect();
        assert_eq!(ups, vec![(Some(-209), None, None), (Some(-258), Some(48), None)]);
    }

    fn full_lines_at(y: f32) -> Vec<OcrLine> {
        vec![line(vec![w("COMBAT", 0.666, y - 0.007, 0.034)]), line(vec![w("SUPPORT", 0.765, y - 0.007, 0.034)]), line(vec![w("OBJECTIVE", 0.862, y - 0.007, 0.04)])]
    }

    #[test]
    fn rs_needs_its_comma() {
        assert_eq!((rs_value("28,221"), rs_value("2821"), rs_value("8,221"), rs_value("128,221")), (Some(28_221), None, Some(8_221), None));
    }

    fn scoreboard_lines(elims: &str, deaths: &str) -> Vec<OcrLine> {
        vec![
            line(vec![w("$24,500", 0.12, 0.18, 0.06)]),
            line(vec![
                w("ELIMS", 0.50, 0.20, 0.04),
                w("ASSISTS", 0.56, 0.20, 0.05),
                w("DEATHS", 0.63, 0.20, 0.05),
                w("REVIVES", 0.70, 0.20, 0.05),
                w("COMBAT", 0.77, 0.20, 0.05),
            ]),
            line(vec![w("Teammate", 0.20, 0.25, 0.07), w("3", 0.515, 0.25, 0.01), w("1", 0.58, 0.25, 0.01)]),
            line(vec![
                w("Ranger", 0.20, 0.29, 0.05),
                w(elims, 0.515, 0.29, 0.01),
                w("2", 0.58, 0.29, 0.01),
                w(deaths, 0.65, 0.29, 0.01),
                w("1", 0.72, 0.29, 0.01),
                w("4,210", 0.785, 0.29, 0.035),
            ]),
        ]
    }

    #[test]
    fn scoreboard_parses_player_row() {
        let p = HudProfile::default_profile();
        let row = parse_scoreboard(&p, "Ranger", &scoreboard_lines("7", "4")).unwrap();
        assert_eq!(row.elims, Some(7));
        assert_eq!(row.assists, Some(2));
        assert_eq!(row.deaths, Some(4));
        assert_eq!(row.revives, Some(1));
        assert_eq!(row.combat, Some(4210));
        assert_eq!(row.team_cash, Some(24500));
    }

    #[test]
    fn scoreboard_needs_two_agreeing_reads() {
        let mut d = det();
        assert!(d.feed(&obs(1000, "full", scoreboard_lines("7", "4"))).iter().all(|s| !matches!(s, Signal::Scoreboard { .. })));
        let s = d.feed(&obs(1340, "full", scoreboard_lines("7", "4")));
        assert!(s.iter().any(|s| matches!(s, Signal::Scoreboard { .. })));
        // identical again: not re-emitted
        let s = d.feed(&obs(1680, "full", scoreboard_lines("7", "4")));
        assert!(s.iter().all(|s| !matches!(s, Signal::Scoreboard { .. })));
        assert!(d.scoreboard_active(1700));
    }

    #[test]
    fn menu_detection() {
        let mut d = det();
        let l = vec![line(vec![w("HOME", 0.1, 0.05, 0.03), w("MODES", 0.2, 0.05, 0.05), w("STORE", 0.3, 0.05, 0.04), w("ACADEMY", 0.4, 0.05, 0.05)])];
        assert!(d.feed(&obs(1000, "full", l)).contains(&Signal::Menu { t: 1000 }));
    }

    #[test]
    fn real_main_menu_is_menu_and_suppresses_mode() {
        // OCR of a real THE FINALS main menu (1080p), including the misreads.
        let words = [("HOME", 0.067, 0.020), ("MODES", 0.118, 0.020), ("CONTESTANTS", 0.175, 0.020), ("EQUIPMENT", 0.261, 0.011),
            ("SPONSOR", 0.33, 0.011), ("BATTLEPA55'", 0.40, 0.011), ("STORE", 0.47, 0.011), ("ACADEMY", 0.539, 0.020)];
        let mut l = vec![line(words.iter().map(|(t, x, y)| w(t, *x, *y, 0.04)).collect())];
        l.push(line(vec![w("PUV", 0.737, 0.728, 0.07)]));
        l.push(line(vec![w("RANKED", 0.738, 0.803, 0.03), w("CASHOUT", 0.77, 0.803, 0.04)]));
        l.push(line(vec![w("DAILY", 0.063, 0.585, 0.03), w("CONTRACTS", 0.095, 0.585, 0.04)]));
        let mut d = det();
        let s = d.feed(&obs(1000, "full", l));
        assert!(s.contains(&Signal::Menu { t: 1000 }), "{s:?}");
        assert!(!s.iter().any(|s| matches!(s, Signal::Mode { .. })), "{s:?}");
    }

    #[test]
    fn real_summary_screen_mode_and_win() {
        let mut d = det();
        let s = d.feed(&obs(1000, "full", vec![
            line(vec![hw("WINNERS", 0.054, 0.016, 0.05), hw("QUICKCA5H", 0.11, 0.016, 0.06), hw("/", 0.18, 0.016, 0.01), hw("GALAXYESTATES", 0.2, 0.016, 0.08)]),
            line(vec![w("WORLD", 0.6, 0.5, 0.04), w("TOUR", 0.65, 0.5, 0.03), w("BADGE:", 0.69, 0.5, 0.04), w("14/24", 0.74, 0.5, 0.03)]),
            line(vec![w("PLAY", 0.6, 0.9, 0.03), w("AGAIN", 0.64, 0.9, 0.04), w("-", 0.69, 0.9, 0.01), w("QUICK", 0.7, 0.9, 0.03), w("CASH", 0.74, 0.9, 0.03)]),
        ]));
        assert!(s.iter().any(|x| matches!(x, Signal::MatchEnd { kind: EndKind::Victory, .. })), "{s:?}");
        assert!(!s.iter().any(|x| matches!(x, Signal::Mode { tournament: true, .. })), "{s:?}");
        assert!(s.iter().any(|x| matches!(x, Signal::Mode { name, .. } if name == "Quick Cash")), "{s:?}");
        assert!(s.iter().any(|x| matches!(x, Signal::Map { name, .. } if name == "Galaxy Estates")), "{s:?}");
    }

    fn modes_in(s: &[Signal]) -> Vec<(String, bool)> {
        s.iter().filter_map(|x| match x { Signal::Mode { name, tournament, .. } => Some((name.clone(), *tournament)), _ => None }).collect()
    }

    /// Results headers name every mode, Cashout included (a bare CASHOUT is
    /// everywhere in play, so only the header counts), and private matches.
    #[test]
    fn header_names_the_mode() {
        for (mode, want, tour) in [
            ("CA5HOUT", "Cashout", true),
            ("RANKED CA5HOUT", "Ranked", true),
            ("CASHOUT (BOT5)", "Cashout (Bots)", true),
            ("QUICKCA5H(BOT5)", "Quick Cash (Bots)", false),
            ("SOLOSHOWDOWN", "Solo Showdown", false),
            ("TEAMDEATHMATCH", "Team Deathmatch", false),
            ("PRIVATEMATCH", PRIVATE_MATCH_NAME, false),
        ] {
            let mut d = det();
            let mut words = vec![hw("WINNERS", 0.054, 0.016, 0.05)];
            words.extend(mode.split(' ').map(|m| hw(m, 0.11, 0.016, 0.06)));
            words.extend([hw("/", 0.18, 0.016, 0.01), hw("MONACO", 0.2, 0.016, 0.08)]);
            let s = d.feed(&obs(1000, "full", vec![line(words)]));
            assert!(modes_in(&s).contains(&(want.to_string(), tour)), "{mode}: {s:?}");
        }
        assert_eq!(header_mode("DEFEATED SOMETHING NEW / MONACO"), None);
        assert_eq!(header_mode("QUICKCASH / KYOTO"), Some(("Quick Cash".into(), false)), "result word missed");
    }

    const PRIVATE_MATCH_NAME: &str = crate::session::PRIVATE_MATCH;

    #[test]
    fn plain_cashout_in_play_is_no_mode() {
        let mut d = det();
        let s = d.feed(&obs(1000, "center", vec![line(vec![w("CASHOUT", 0.5, 0.45, 0.06)])]));
        assert!(modes_in(&s).is_empty(), "{s:?}");
    }

    /// The private lobby is a menu but still marks the game; the playlist
    /// menu's own Private Match entry (down the left edge) doesn't.
    #[test]
    fn private_match_screens() {
        let mut d = det();
        // The playlist menu, real read (2026-12-06).
        let s = d.feed(&obs(1000, "full", vec![
            line(vec![w("O", 0.06, 0.14, 0.01), w("RANKED", 0.07, 0.14, 0.04), w("CA5HOUT", 0.12, 0.14, 0.05)]),
            line(vec![w("O", 0.06, 0.85, 0.01), w("PRIVATEMATCH", 0.07, 0.85, 0.08)]),
        ]));
        assert!(modes_in(&s).is_empty(), "{s:?}");
        // A lobby title, with the menu up.
        d.last_menu = 2000;
        let s = d.feed(&obs(2000, "full", vec![line(vec![w("PRIVATE", 0.42, 0.06, 0.05), w("MATCH", 0.48, 0.06, 0.05)])]));
        assert_eq!(modes_in(&s), vec![(PRIVATE_MATCH_NAME.to_string(), false)]);
        // Once a minute is enough.
        let s = d.feed(&obs(3000, "full", vec![line(vec![w("PRIVATE", 0.42, 0.06, 0.05), w("MATCH", 0.48, 0.06, 0.05)])]));
        assert!(modes_in(&s).is_empty(), "{s:?}");
    }

    #[test]
    fn real_defeated_header_quick_cash_fangwai() {
        let mut d = det();
        let s = d.feed(&obs(1000, "full", vec![line(vec![
            w("DEFEATED", 0.054, 0.016, 0.05),
            w("QUICKCA5H", 0.11, 0.016, 0.06),
            w("/", 0.18, 0.016, 0.01),
            w("FAN6WAICITY", 0.2, 0.016, 0.08),
        ])]));
        assert!(s.iter().any(|x| matches!(x, Signal::Mode { name, tournament: false, .. } if name == "Quick Cash")), "{s:?}");
        assert!(s.iter().any(|x| matches!(x, Signal::Map { name, .. } if name == "Fangwai City")), "{s:?}");
    }

    /// Galaxy ranked, 2026-12-02: the KNOCKOUT ZONE label in the corner
    /// read as "...„/OtK01J7ZONQ" renamed the map.
    #[test]
    fn a_slash_in_the_corner_is_no_map() {
        let mut d = det();
        let s = d.feed(&obs(1000, "full", vec![line(vec![w("...„/OtK01J7ZONQ", 0.024, 0.076, 0.09)])]));
        assert!(!s.iter().any(|x| matches!(x, Signal::Map { .. })), "{s:?}");
        // From a real header, a map we don't know yet still comes through.
        let mut d = det();
        let s = d.feed(&obs(1000, "full", vec![line(vec![w("WINNERS", 0.054, 0.016, 0.05), w("QUICKCASH", 0.11, 0.016, 0.06), w("/", 0.18, 0.016, 0.01), w("NEWTOWN", 0.2, 0.016, 0.06), w("HEIGHTS", 0.27, 0.016, 0.06)])]));
        assert!(s.iter().any(|x| matches!(x, Signal::Map { name, .. } if name == "Newtown Heights")), "{s:?}");
        // Letters and digits mixed in one word is a misread.
        let mut d = det();
        let s = d.feed(&obs(1000, "full", vec![line(vec![w("WINNERS", 0.054, 0.016, 0.05), w("QUICKCASH", 0.11, 0.016, 0.06), w("/", 0.18, 0.016, 0.01), w("OTK01J7ZONQ", 0.2, 0.016, 0.06)])]));
        assert!(!s.iter().any(|x| matches!(x, Signal::Map { .. })), "{s:?}");
    }

    #[test]
    fn defeated_header_is_a_loss() {
        let mut d = det();
        let s = d.feed(&obs(1000, "full", vec![line(vec![hw("DEFEATED", 0.054, 0.016, 0.05), hw("QUICKCASH", 0.11, 0.016, 0.06), hw("/", 0.18, 0.016, 0.01)])]));
        assert!(s.iter().any(|x| matches!(x, Signal::MatchEnd { kind: EndKind::Out, .. })), "{s:?}");
    }

    #[test]
    fn home_playlist_box_is_not_the_mode() {
        let mut d = det();
        let s = d.feed(&obs(1000, "center", vec![line(vec![w("RANKED", 0.738, 0.803, 0.03), w("cg", 0.77, 0.803, 0.01)])]));
        assert!(!s.iter().any(|x| matches!(x, Signal::Mode { .. })), "{s:?}");
    }

    #[test]
    fn team_names_snap_ampersand_and_glued_the() {
        // Galaxy ranked, 2026-12-02: purple's label on the board.
        let names: Vec<String> = ["The Shock & Awe", "The Big Splash", "The Steamrollers", "The Overdogs", "The Retros"].iter().map(|s| s.to_string()).collect();
        assert_eq!(snap_team(&names, "THESHOCK&AWE").as_deref(), Some("The Shock & Awe"));
        assert_eq!(snap_team(&names, "THE SHOCK & AWE").as_deref(), Some("The Shock & Awe"));
        assert_eq!(snap_team(&names, "The Shock Awe").as_deref(), Some("The Shock & Awe"));
        let old: Vec<String> = vec!["The Shock and Awe".into(), "The Retros".into()];
        assert_eq!(snap_team(&old, "THESHOCK&AWE").as_deref(), Some("The Shock and Awe"));
        assert_eq!(snap_team(&names, "THERETROS").as_deref(), Some("The Retros"));
        assert_eq!(snap_team(&names, "THEO").as_deref(), None);
    }

    #[test]
    fn team_names_snap() {
        let names: Vec<String> = ["The Jet Setters", "The Overdogs", "The Kingfish", "The Retros", "The Live Wires", "The Steamrollers"].iter().map(|s| s.to_string()).collect();
        assert_eq!(snap_team(&names, "The Setters").as_deref(), Some("The Jet Setters"));
        assert_eq!(snap_team(&names, "TE JET SETTERS").as_deref(), Some("The Jet Setters"));
        assert_eq!(snap_team(&names, "The'Jet Seger").as_deref(), Some("The Jet Setters"));
        assert_eq!(snap_team(&names, "THE OVERDOCS").as_deref(), Some("The Overdogs"));
        assert_eq!(snap_team(&names, "The Kingfish").as_deref(), Some("The Kingfish"));
        assert_eq!(snap_team(&names, "The Brand New Team"), None);
    }

    #[test]
    fn map_intro_card() {
        let mut d = det();
        let s = d.feed(&obs(1000, "killfeed", vec![
            line(vec![w("KYOTO", 0.882, 0.024, 0.03), w("1568", 0.915, 0.024, 0.02)]),
            line(vec![w("1", 0.9, 0.05, 0.01), w("6:OOPM", 0.91, 0.05, 0.03)]),
        ]));
        assert!(s.iter().any(|x| matches!(x, Signal::Map { name, .. } if name == "Kyoto 1568")), "{s:?}");
        // A killfeed name elsewhere on screen is not a map.
        let s = d.feed(&obs(2000, "full", vec![line(vec![w("Monaco", 0.3, 0.5, 0.05)])]));
        assert!(!s.iter().any(|x| matches!(x, Signal::Map { .. })), "{s:?}");
        let mut d = det();
        let s = d.feed(&obs(1000, "full", vec![line(vec![w("WINNER'S", 0.1, 0.1, 0.05), w("COMPLEX", 0.16, 0.1, 0.06)])]));
        assert!(!s.iter().any(|x| matches!(x, Signal::MatchEnd { .. })), "{s:?}");
    }

    #[test]
    fn poster_in_the_map_is_not_a_result() {
        // Fangwai: "VICTORY PROTOCOL" on a wall, small, mid-game.
        let small = |t: &str, x: f32| OcrWord { text: t.into(), x, y: 0.414, w: 0.03, h: 0.011, rgb: Some([116, 65, 80]) };
        let mut d = det();
        let s = d.feed(&obs(1000, "full", vec![line(vec![small("VICTORY", 0.569), small("PROTOCOL", 0.6)])]));
        assert!(!s.iter().any(|x| matches!(x, Signal::MatchEnd { .. })), "{s:?}");
    }

    #[test]
    fn loading_screen_rules_are_not_a_match_end() {
        let mut d = det();
        let s = d.feed(&obs(1000, "full", vec![line(vec![w("VICTORY:", 0.3, 0.8, 0.05), w("FIRST", 0.36, 0.8, 0.03), w("TO", 0.4, 0.8, 0.01), w("REACH", 0.42, 0.8, 0.03), w("CASH", 0.46, 0.8, 0.03), w("GOAL", 0.5, 0.8, 0.03), w("WINS", 0.54, 0.8, 0.03)])]));
        assert!(!s.iter().any(|x| matches!(x, Signal::MatchEnd { .. })), "{s:?}");
    }

    #[test]
    fn round_banner_and_end() {
        let mut d = det();
        let s = d.feed(&obs(1000, "full", vec![line(vec![w("ROUND", 0.45, 0.3, 0.05), w("2", 0.51, 0.3, 0.01)])]));
        assert!(s.iter().any(|s| matches!(s, Signal::RoundBanner { number: Some(2), .. })));
        let s = d.feed(&obs(2000, "full", vec![line(vec![hw("QUALIFIED", 0.49, 0.02, 0.08)])]));
        assert!(s.iter().any(|s| matches!(s, Signal::MatchEnd { kind: EndKind::Advance, .. })));
    }
    #[test]
    fn bracket_screen_lists_rounds_without_flipping_banners() {
        // Tournament bracket (real frame, 22:31:13): "KNOCKOUT ROUND 2" and
        // "KNOCKOUT ROUND 1" both in the centre, the current round only in the
        // top-left header.
        let mut d = det();
        let rows = || vec![
            line(vec![w("KNOCKOUT", 0.416, 0.314, 0.09), w("ROUND", 0.512, 0.314, 0.058), w("2", 0.576, 0.314, 0.01)]),
            line(vec![w("KNOCKOUT", 0.415, 0.542, 0.09), w("ROUND", 0.512, 0.542, 0.058), w("1", 0.571, 0.542, 0.01)]),
        ];
        let banners = |s: &[Signal]| s.iter().filter(|x| matches!(x, Signal::RoundBanner { .. })).count();
        for i in 0..5 {
            assert_eq!(banners(&d.feed(&obs(1000 + i * 300, "center", rows()))), 0);
        }
        let mut full = rows();
        full.push(line(vec![w("KNOCKOUT", 0.04, 0.03, 0.09), w("ROUND", 0.14, 0.03, 0.06), w("1", 0.2, 0.03, 0.01)]));
        let s = d.feed(&obs(3000, "full", full));
        assert!(matches!(s.as_slice(), [Signal::RoundBanner { number: Some(1), .. }]), "{s:?}");
    }

    #[test]
    fn bracket_title_misread_is_not_a_round_banner() {
        // Real frame (2026-12-10 22:20:26, the bracket before the game): the
        // glowing title "KNOCKOUT ROUND 1" read as "DUT ROUND 7" in the
        // top-left header, with the list below it correct.
        let mut d = det();
        let full = |title: &str, n: &str| {
            obs(1_796_959_226_855, "full", vec![
                line(vec![w(title, 0.0016, 0.030, 0.033), w("ROUND", 0.039, 0.030, 0.07), w(n, 0.11, 0.030, 0.014)]),
                line(vec![w("FINAL", 0.443, 0.077, 0.05), w("ROUND", 0.495, 0.077, 0.06)]),
                line(vec![w("KNOCKOUT", 0.414, 0.306, 0.094), w("ROUND", 0.513, 0.306, 0.059), w("2", 0.575, 0.306, 0.012)]),
                line(vec![w("KNOCKOUT", 0.417, 0.538, 0.093), w("ROUND1", 0.514, 0.538, 0.071)]),
            ])
        };
        let s = d.feed(&full("DUT", "7"));
        assert!(!s.iter().any(|x| matches!(x, Signal::RoundBanner { .. })), "{s:?}");
        // The same frame with the title read right is the round.
        let s = d.feed(&full("KNOCKOUT", "1"));
        assert!(matches!(s.as_slice(), [Signal::RoundBanner { number: Some(1), .. }]), "{s:?}");
    }

    #[test]
    fn bracket_screen_table_and_clock_are_not_kills() {
        // Real killfeed reads on the bracket and loading screens (2026-12-10):
        // the rewards table's header row, and the map's clock time.
        let w = |t: &str, x: f32, y: f32, ww: f32, rgb: [u8; 3]| OcrWord { text: t.into(), x, y, w: ww, h: 0.014, rgb: Some(rgb) };
        let red = [185, 25, 3];
        let rows = vec![
            line(vec![w("PLACE", 0.783, 0.151, 0.024, red), w("RS", 0.890, 0.153, 0.010, red), w("REWARDS", 0.902, 0.153, 0.042, red)]),
            line(vec![w("STANDARD", 0.780, 0.058, 0.038, red), w("ISSUE", 0.817, 0.058, 0.023, red), w("2.00", 0.915, 0.057, 0.017, red), w("PM", 0.934, 0.057, 0.010, red)]),
        ];
        let mut d = det();
        let mut all = Vec::new();
        for i in 0..3 {
            all.extend(d.feed(&obs(1_000 + i * 700, "killfeed", rows.clone())));
        }
        all.extend(drain(&mut d));
        assert!(!all.iter().any(|x| matches!(x, Signal::Kill { .. })), "{all:?}");
    }

    #[test]
    fn same_kill_twice_on_screen_is_two_kills() {
        // An instant revive and the same elim again: two identical rows at
        // once. One row read over and over (and flickering) stays one kill.
        let w = |t: &str, x: f32, y: f32, ww: f32, rgb: Option<[u8; 3]>| OcrWord { text: t.into(), x, y, w: ww, h: 0.014, rgb };
        let (blue, orange) = (Some([0, 133, 191]), Some([240, 110, 0]));
        let row = |y: f32| OcrLine::from_words(vec![w("El-Cascadero", 0.80, y, 0.05, blue), w(">", 0.86, y, 0.004, Some([200, 200, 200])), w("FrenchMandarin", 0.88, y, 0.06, orange)]);
        let frame = |t: i64, rows: Vec<OcrLine>| Observation { t_ms: t, region: "killfeed".into(), lines: rows };
        let mut d = Detector::new(HudProfile::default_profile(), "El-Cascadero");
        let mut sigs = Vec::new();
        sigs.extend(d.feed(&frame(1_000, vec![row(0.03)])));
        sigs.extend(d.feed(&frame(1_700, vec![row(0.03)])));
        sigs.extend(d.feed(&frame(2_400, vec![])));
        sigs.extend(d.feed(&frame(3_100, vec![row(0.03)])));
        let kills = |s: &[Signal]| s.iter().filter(|x| matches!(x, Signal::Kill { .. })).count();
        assert_eq!(kills(&sigs), 1, "{sigs:?}");
        // One frame with a neighbouring row misread as a copy: nothing.
        sigs.extend(d.feed(&frame(3_800, vec![row(0.03), row(0.05)])));
        sigs.extend(d.feed(&frame(4_500, vec![row(0.03)])));
        assert_eq!(kills(&sigs), 1, "{sigs:?}");
        // A second row that holds: a second kill.
        sigs.extend(d.feed(&frame(5_200, vec![row(0.03), row(0.05)])));
        sigs.extend(d.feed(&frame(5_900, vec![row(0.03), row(0.05)])));
        assert_eq!(kills(&sigs), 2, "{sigs:?}");
        assert!(sigs.iter().any(|x| matches!(x, Signal::Kill { second: true, .. })));
        // Both stay on screen: still two.
        sigs.extend(d.feed(&frame(6_600, vec![row(0.03), row(0.05)])));
        assert_eq!(kills(&sigs), 2, "{sigs:?}");
    }

    /// "ELIMINATED BY" followed by your own name is a self-elimination.
    #[test]
    fn eliminated_by_your_own_name_is_a_self_kill() {
        let mut d = Detector::new(HudProfile::default_profile(), "PlayerOne");
        d.feed(&obs(1_000, "full", vec![line(vec![w("ELIMINATED", 0.4, 0.5, 0.08), w("BY", 0.49, 0.5, 0.02), w("PLAYERONE", 0.52, 0.5, 0.1)])]));
        let s = drain(&mut d);
        let deaths: Vec<_> = s.iter().filter(|x| matches!(x, Signal::Death { .. })).collect();
        assert_eq!(deaths.len(), 1, "{s:?}");
        assert!(matches!(deaths[0], Signal::Death { killer: Some(k), .. } if k.eq_ignore_ascii_case("PlayerOne")), "{deaths:?}");
    }

    /// A real killer's card the OCR couldn't read, with your own label in the
    /// corner: not a self-elimination.
    #[test]
    fn unreadable_killer_card_with_own_label_is_not_a_self_kill() {
        let mut d = Detector::new(HudProfile::default_profile(), "PlayerOne");
        let tall = |t: &str, x: f32, wd: f32| OcrWord { h: 0.026, ..w(t, x, 0.95, wd) };
        let lines = vec![
            line(vec![tall("ELIMINATED", 0.4, 0.08), tall("BY", 0.49, 0.02)]),
            line(vec![OcrWord { h: 0.022, ..w("PlayerOne", 0.92, 0.3, 0.076) }]),
        ];
        d.feed(&obs(1_000, "full", lines));
        let s = drain(&mut d);
        let deaths: Vec<_> = s.iter().filter(|x| matches!(x, Signal::Death { .. })).collect();
        assert_eq!(deaths.len(), 1, "{s:?}");
        assert!(matches!(deaths[0], Signal::Death { killer: None, .. }), "{deaths:?}");
    }

    /// A killer-less "> You" row plus a death screen with no readable killer.
    #[test]
    fn killerless_row_naming_you_makes_the_death_a_self_kill() {
        let rw = |t: &str, x: f32, wd: f32| OcrWord { text: t.into(), x, y: 0.026, w: wd, h: 0.014, rgb: Some([0, 133, 191]) };
        let row = |t: i64| obs(t, "killfeed", vec![OcrLine::from_words(vec![rw(">", 0.882, 0.004), rw("PlayerOne", 0.918, 0.07)])]);
        let tall = |t: &str, x: f32, wd: f32| OcrWord { h: 0.026, ..w(t, x, 0.95, wd) };
        let mut d = Detector::new(HudProfile::default_profile(), "PlayerOne");
        let mut sigs = Vec::new();
        for k in 0..4 {
            sigs.extend(d.feed(&row(1_000 + k * 700)));
        }
        sigs.extend(d.feed(&obs(3_000, "full", vec![line(vec![tall("RESPAWN", 0.38, 0.07), tall("AVAILABLE", 0.45, 0.08), tall("IN", 0.54, 0.02), tall("13", 0.56, 0.02)])])));
        sigs.extend(drain(&mut d));
        let deaths: Vec<_> = sigs.iter().filter(|x| matches!(x, Signal::Death { .. })).collect();
        assert_eq!(deaths.len(), 1, "{sigs:?}");
        assert!(matches!(deaths[0], Signal::Death { killer: Some(k), .. } if k == "PlayerOne"), "{deaths:?}");
        assert!(!sigs.iter().any(|x| matches!(x, Signal::Elim { .. })), "{sigs:?}");
    }

    #[test]
    fn killfeed_row_without_killer_is_a_self_kill() {
        // Ziplining into the void: "> El-Cascadero" (and a "52m" marker nearby).
        let w = |t: &str, x: f32, y: f32, ww: f32, rgb: Option<[u8; 3]>| OcrWord { text: t.into(), x, y, w: ww, h: 0.014, rgb };
        let obs = Observation {
            t_ms: 1_000,
            region: "killfeed".into(),
            lines: vec![
                OcrLine::from_words(vec![w(">", 0.882, 0.026, 0.004, Some([62, 82, 128])), w("El-Cascadero", 0.918, 0.024, 0.046, Some([0, 133, 191]))]),
                OcrLine::from_words(vec![w("52m", 0.948, 0.039, 0.016, Some([241, 229, 0]))]),
            ],
        };
        let mut d = Detector::new(HudProfile::default_profile(), "El-Cascadero");
        let mut sigs = Vec::new();
        for k in 0..4 {
            let mut o = obs.clone();
            o.t_ms += k * 700;
            sigs.extend(d.feed(&o));
        }
        assert!(sigs.iter().any(|s| matches!(s, Signal::Kill { killer, victim, .. } if killer.is_empty() && victim == "El-Cascadero")), "{sigs:?}");
        // A killer name read a moment later cancels it.
        let mut d = Detector::new(HudProfile::default_profile(), "El-Cascadero");
        let mut sigs = d.feed(&obs);
        let mut named = obs.clone();
        named.t_ms += 700;
        named.lines[0].words.insert(0, w("Mauwe", 0.831, 0.025, 0.03, Some([128, 73, 209])));
        named.lines[0] = OcrLine::from_words(named.lines[0].words.clone());
        sigs.extend(d.feed(&named));
        for k in 2..5 {
            let mut o = obs.clone();
            o.t_ms += k * 700;
            sigs.extend(d.feed(&o));
        }
        assert!(!sigs.iter().any(|s| matches!(s, Signal::Kill { killer, .. } if killer.is_empty())), "{sigs:?}");
    }

    /// The scoreboard squeezed left by pinned contracts (measured from the
    /// Nozomi game, 2026-11-30): headings, team labels and your own row, with
    /// a contract line level with that row.
    fn squeezed_board(contract: bool) -> Vec<OcrLine> {
        // Stat column centres on this board.
        let c = |x: f32, wd: f32| x - wd / 2.0;
        let mut v = vec![
            line(vec![w("COMBAT", c(0.5352, 0.03), 0.158, 0.03)]),
            line(vec![w("SUPPORT", c(0.5945, 0.033), 0.158, 0.033)]),
            line(vec![w("OBJECTIVE", c(0.6531, 0.035), 0.158, 0.035)]),
            line(vec![w("THE", 0.0656, 0.247, 0.012), w("HIGH", 0.0797, 0.247, 0.015), w("NOTES", 0.0974, 0.247, 0.02)]),
            line(vec![w("$0", 0.087, 0.265, 0.01)]),
            line(vec![w("THE", 0.0724, 0.577, 0.012), w("MIGHTY", 0.0865, 0.577, 0.025)]),
            line(vec![w("FFOLK", 0.158, 0.192, 0.02), w("EL-CASCADEROt*2196", 0.185, 0.192, 0.09), w("60", 0.269, 0.192, 0.008)]),
            line(vec![w("5", c(0.402, 0.005), 0.194, 0.005)]),
            line(vec![w("6", c(0.425, 0.005), 0.194, 0.005)]),
            line(vec![w("4", c(0.448, 0.005), 0.194, 0.005)]),
            line(vec![w("4", c(0.471, 0.005), 0.194, 0.005)]),
            line(vec![w("6,028", c(0.535, 0.022), 0.194, 0.022)]),
            line(vec![w("1,243", c(0.593, 0.022), 0.194, 0.022)]),
            line(vec![w("1,000", c(0.652, 0.022), 0.194, 0.022)]),
            line(vec![w("M", 0.145, 0.528, 0.006), w("MAJ-HAWKINSt*8376", 0.161, 0.524, 0.09), w("0", 0.255, 0.524, 0.005)]),
            line(vec![w("9", c(0.402, 0.005), 0.526, 0.005), w("4", c(0.425, 0.005), 0.526, 0.005), w("4", c(0.448, 0.005), 0.526, 0.005), w("5", c(0.471, 0.005), 0.526, 0.005)]),
            line(vec![w("H", 0.145, 0.391, 0.006), w("EPICPOINT", 0.161, 0.391, 0.06)]),
            // A club tag box sits a few pixels higher than its name.
            line(vec![w("H", 0.145, 0.232, 0.006), w("LRG", 0.158, 0.226, 0.016)]),
            line(vec![w("AGENT_BLACK00t*2558", 0.177, 0.235, 0.09)]),
            line(vec![w("5", c(0.402, 0.005), 0.391, 0.005), w("1", c(0.425, 0.005), 0.391, 0.005)]),
        ];
        if contract {
            v.push(line(vec![w("Score", 0.745, 0.1935, 0.024), w("20", 0.769, 0.1935, 0.01), w("ELIMINATIONS", 0.781, 0.1935, 0.048)]));
        }
        v
    }

    #[test]
    fn board_layout_is_measured_from_the_headings() {
        let p = HudProfile::default_profile();
        let l = BoardLayout::measure(&p.def.rules, &squeezed_board(false)).unwrap();
        assert!((l.scale - 0.59).abs() < 0.02, "{l:?}");
        assert!((l.stat(0.4635) - 0.4045).abs() < 0.005, "{l:?}");
        assert!((l.shift + 0.0426).abs() < 0.004, "{l:?}");
        // The full-width board is the profile's own layout.
        let full = vec![
            line(vec![w("COMBAT", 0.6682, 0.15, 0.03)]),
            line(vec![w("SUPPORT", 0.7667, 0.15, 0.033)]),
            line(vec![w("OBJECTIVE", 0.8651, 0.15, 0.035)]),
            line(vec![w("$0", 0.1297, 0.30, 0.01)]),
        ];
        let l = BoardLayout::measure(&p.def.rules, &full).unwrap();
        assert!((l.scale - 1.0).abs() < 0.02 && l.stat(0.4635).abs() > 0.0 && (l.stat(0.4635) - 0.4635).abs() < 0.004 && l.shift.abs() < 0.003, "{l:?}");
        // Headings out of line are not a scoreboard.
        let odd = vec![line(vec![w("COMBAT", 0.30, 0.15, 0.03)]), line(vec![w("SUPPORT", 0.80, 0.15, 0.03)]), line(vec![w("OBJECTIVE", 0.40, 0.15, 0.03)])];
        assert!(BoardLayout::measure(&p.def.rules, &odd).is_none());
        // The post-match tab: headings lower down.
        let post: Vec<OcrLine> = full_lines_at(0.193);
        assert!(BoardLayout::measure(&p.def.rules, &post).is_some_and(|l| l.post));
        assert!(BoardLayout::measure(&p.def.rules, &full_lines_at(0.165)).is_some_and(|l| !l.post));
    }

    #[test]
    fn squeezed_scoreboard_reads_your_row() {
        let p = HudProfile::default_profile();
        // A pinned contract saying "Eliminations" level with your row is not
        // the Elims heading.
        let row = parse_scoreboard(&p, "El-Cascadero", &squeezed_board(true)).unwrap();
        assert_eq!((row.elims, row.assists, row.deaths, row.revives), (Some(5), Some(6), Some(4), Some(4)), "{row:?}");
        assert_eq!((row.combat, row.support, row.objective), (Some(6028), Some(1243), Some(1000)));
    }

    #[test]
    fn squeezed_scoreboard_lists_every_player() {
        let p = HudProfile::default_profile();
        let (rows, teams) = parse_roster(&p, "El-Cascadero", &squeezed_board(true)).unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        // Names start left of where the full-width board's would; the
        // platform icon after a name ("60") isn't part of it.
        assert_eq!(names, ["EL-CASCADERO", "AGENT_BLACK00", "EPICPOINT", "MAJ-HAWKINS"], "{rows:?}");
        assert_eq!(rows[1].tag.as_deref(), Some("LRG"));
        assert_eq!(rows[0].tag.as_deref(), Some("FFOLK"));
        assert_eq!((rows[3].stats.elims, rows[3].stats.revives, rows[3].build), (Some(9), Some(5), Some('M')));
        assert!(teams.iter().any(|t| t.name.as_deref() == Some("The High Notes")), "{teams:?}");
    }
}

/// An RS value as the scoreboard prints it: thousands always grouped
/// ("28,221"). A run of digits without the comma ("2821") lost a digit next to
/// it, so it isn't trusted.
pub fn rs_value(s: &str) -> Option<i32> {
    let t = s.trim_matches(|c: char| !c.is_ascii_digit());
    let (hi, lo) = t.split_once([',', '.'])?;
    if !(1..=2).contains(&hi.len()) || lo.len() != 3 || !hi.chars().chain(lo.chars()).all(|c| c.is_ascii_digit()) {
        return None;
    }
    let v: i32 = format!("{hi}{lo}").parse().ok()?;
    (1_000..=99_999).contains(&v).then_some(v)
}

/// An RS at the start of a token, and what follows it.
fn rs_prefix(s: &str) -> Option<(i32, String)> {
    let t = s.trim_start_matches(|c: char| !c.is_ascii_digit());
    let digits_hi: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    let after = &t[digits_hi.len()..];
    let mut it = after.chars();
    let sep = it.next()?;
    if !matches!(sep, ',' | '.') {
        return None;
    }
    let lo: String = it.clone().take(3).collect();
    if lo.len() != 3 || !lo.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let v = rs_value(&format!("{digits_hi},{lo}"))?;
    let rest: String = it.skip(3).collect();
    // A fourth digit means it wasn't an RS ("28,0391").
    if rest.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    Some((v, rest.trim_start_matches(|c: char| !c.is_alphanumeric()).to_string()))
}

/// Which scoreboard row a y belongs to.
fn row_index(y: f32) -> Option<usize> {
    crate::ocr::SB_ROW_YS.iter().position(|ry| (ry - y).abs() < 0.008)
}

/// Read the row-by-row scoreboard crop (`ocr::recognize_rows`): words sit on
/// the reference board at their row's centre. Row 0 is always yours (your team
/// is listed first, you first in it), drawn white.
pub fn parse_rows(prof: &HudProfile, player: &str, lines: &[OcrLine]) -> Option<Vec<crate::lobby::RosterRow>> {
    use crate::lobby::RosterRow;
    let cols = &prof.def.rules.scoreboard_columns;
    let build_x = crate::ocr::SB_BUILD_X;
    let mut rows: Vec<(usize, RosterRow)> = Vec::new();
    for l in lines {
        let Some(w0) = l.words.first() else { continue };
        let Some(ri) = row_index(w0.cy()) else { continue };
        let at = |x: f32| l.words.iter().filter(move |w| (w.cx() - x).abs() < 0.003);
        let build = at(build_x).find_map(|w| match w.text.trim() {
            "L" => Some('L'),
            "M" => Some('M'),
            "H" => Some('H'),
            _ => None,
        });
        let mut stats = ScoreRow::default();
        for k in crate::ocr::SB_STATS {
            let Some(&x) = cols.get(k) else { continue };
            if let Some(v) = at(x).find_map(|w| parse_cell(&w.text)) {
                let ok = match k {
                    "elims" | "assists" | "deaths" | "revives" => v <= 99,
                    _ => v <= 999_999,
                };
                if ok {
                    stats.set(k, v);
                }
            }
        }
        // Identity: [RS] [club tag] name#1234.
        let mut toks: Vec<String> = l
            .words
            .iter()
            .filter(|w| w.x >= crate::ocr::SB_IDENT.0 - 0.003 && w.x < crate::ocr::SB_IDENT.1)
            .map(|w| w.text.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        // The rank emblem in front of the RS can read as a stray letter, and
        // the RS can run into what follows it ("28,039.1_EL-CASCADE-RO").
        let mut rs = None;
        if let Some((i, v, rest)) = toks.iter().take(2).enumerate().find_map(|(i, t)| rs_prefix(t).map(|(v, rest)| (i, v, rest))) {
            rs = Some(v);
            toks.drain(..=i);
            if rest.chars().filter(|c| c.is_alphanumeric()).count() >= 3 {
                toks.insert(0, rest);
            }
        }
        // The empty RS of an unranked player.
        toks.retain(|t| !t.chars().all(|c| !c.is_alphanumeric()));
        // The platform icon after the name reads as a stray short token.
        let icon = |t: &str| {
            let n = t.chars().filter(|c| c.is_alphanumeric()).count();
            n <= 2 || (n <= 3 && t.chars().all(|c| c.is_ascii_digit()))
        };
        while toks.len() >= 2 && toks.last().is_some_and(|t| icon(t)) {
            toks.pop();
        }
        // The club tag: marked from its box by the OCR step ("[TGG9]"), else a
        // short first word with a letter in it (a run of digits is a lost RS).
        let mut tag = None;
        if let Some(i) = toks.iter().position(|t| t.starts_with('[') && t.ends_with(']') && t.len() > 2) {
            let n = norm_alnum(&toks[i]).to_uppercase();
            if n.chars().any(|c| c.is_alphabetic()) {
                tag = Some(n);
            }
            toks.remove(i);
        } else if toks.len() >= 2 {
            let t = toks[0].trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | '|'));
            let n = norm_alnum(t).to_uppercase();
            if (2..=5).contains(&n.len()) && !t.chars().any(|c| c.is_lowercase()) {
                if n.chars().any(|c| c.is_alphabetic()) {
                    tag = Some(n);
                }
                toks.remove(0);
            }
        }
        // A name split where its underscore was ("TTVSILVER SURFER") is joined
        // back with one; one broken into scraps ("S T AL WART") has none.
        let scraps = toks.iter().any(|t| t.chars().filter(|c| c.is_alphanumeric()).count() <= 2);
        let joined = toks.join(if scraps { "" } else { "_" });
        let name = crate::text::strip_tag_fuzzy(&cut_misread_tag(&joined));
        let name = name.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
        let bright = w0.rgb == Some([255, 255, 255]);
        let own = ri == 0 && (bright || (!player.is_empty() && name_similarity(player, &name) >= 0.6));
        let has_name = name.chars().filter(|c| c.is_alphanumeric()).count() >= 2;
        if !has_name && !own {
            continue;
        }
        rows.push((ri, RosterRow { name: if has_name { name } else { player.to_string() }, rgb: if bright { None } else { w0.rgb }, own, stats, build, tag, rs, cells: true }));
    }
    // A scoreboard has your row and a few more.
    if rows.len() < 3 || !rows.iter().any(|(_, r)| r.own) {
        return None;
    }
    Some(rows.into_iter().map(|(_, r)| r).collect())
}

/// The post-match "PERSONAL PERFORMANCE" overview: each stat's name with its
/// value on the same line to the right (the AVERAGE and SEASON BEST lines
/// under it are separate lines). Deaths come from the K/D when only one
/// count gives it.
pub fn parse_overview(lines: &[OcrLine]) -> Option<ScoreRow> {
    let words: Vec<&OcrWord> = lines.iter().flat_map(|l| l.words.iter()).collect();
    let has = |s: &str| words.iter().any(|w| w.text.to_uppercase().contains(s));
    if !(has("PERSONAL") && has("OVERVIEW")) {
        return None;
    }
    // The stats sit in a grid, two columns of three: ELIMINATIONS, DAMAGE,
    // SUPPORT on the left; K/D, REVIVES, OBJECTIVE on the right. A label the
    // OCR garbled ("fliMWATIONS") is found from its neighbours.
    let label = |name: &str| words.iter().find(|w| { let n = norm_alnum(&w.text).to_uppercase(); n == name || (n.len() >= 5 && name_similarity(&n, name) >= 0.8) }).map(|w| (w.x, w.cy()));
    let (dmg, sup, rev, obj) = (label("DAMAGE"), label("SUPPORT"), label("REVIVES"), label("OBJECTIVE"));
    let pitch = dmg.zip(sup).map(|(a, b)| b.1 - a.1).or(rev.zip(obj).map(|(a, b)| b.1 - a.1)).filter(|p| *p > 0.1);
    let above = |l: Option<(f32, f32)>| l.zip(pitch).map(|(l, p)| (l.0, l.1 - p));
    let elim_at = label("ELIMINATIONS").or(above(dmg)).or(above(sup).and_then(|s| pitch.map(|p| (s.0, s.1 - p))));
    // "K/D" reads as "KD" or "KID".
    let kd_at = label("KD").or(label("KID")).or(above(rev));
    // The value: the rightmost number on the label's line, within its cell.
    let value = |at: Option<(f32, f32)>| -> Option<&OcrWord> {
        let (x, y) = at?;
        words
            .iter()
            .filter(|w| (w.cy() - y).abs() < 0.015 && w.x > x + 0.03 && w.x < x + 0.24)
            .filter(|w| w.text.chars().any(|c| c.is_ascii_digit()))
            .max_by(|a, b| a.x.partial_cmp(&b.x).unwrap())
            .copied()
    };
    let int = |at: Option<(f32, f32)>| value(at).and_then(|w| parse_int(&w.text));
    let mut row = ScoreRow { elims: int(elim_at), revives: int(rev), support: int(sup), objective: int(obj), ..Default::default() };
    let kd = value(kd_at).and_then(|w| w.text.trim().replace(',', ".").parse::<f32>().ok());
    if let (Some(e), Some(kd)) = (row.elims, kd) {
        row.deaths = deaths_from_kd(e, kd);
    }
    let found = [row.elims, row.revives, row.support, row.objective].iter().filter(|v| v.is_some()).count();
    (found >= 2 && row.elims.is_some()).then_some(row)
}

/// Deaths for `elims` eliminations at a K/D shown to one decimal, if only one
/// count fits.
pub fn deaths_from_kd(elims: i64, kd: f32) -> Option<i64> {
    if elims <= 0 {
        return None;
    }
    let shown = |d: i64| ((elims as f32 / d.max(1) as f32) * 10.0).round() / 10.0;
    let fits: Vec<i64> = (0..=99).filter(|&d| (shown(d) - kd).abs() < 0.01).collect();
    (fits.len() == 1).then(|| fits[0])
}

/// Your team's cash: the "$" amount in the first (your) team block, left of
/// the rows.
fn own_team_cash(prof: &HudProfile, lines: &[OcrLine]) -> Option<i64> {
    let layout = BoardLayout::measure(&prof.def.rules, lines)?;
    let ys = if layout.post { crate::ocr::SB_POST_ROW_YS } else { crate::ocr::SB_ROW_YS };
    let (top, bottom) = (ys[0] - 0.03, ys[2] + 0.03);
    lines
        .iter()
        .filter(|l| l.cy() > top && l.cy() < bottom && l.words.first().is_some_and(|w| w.x < layout.left(0.17)))
        .find_map(|l| prof.cash.captures(&l.text).and_then(|m| m.get(1)).and_then(|m| parse_int(m.as_str())))
}

/// The killfeed rows a read parses into: (killer, victim) names. For
/// measuring readers against each other.
pub fn killfeed_rows(lines: &[OcrLine]) -> Vec<(String, String)> {
    regroup_rows(lines)
        .iter()
        .filter_map(|row| {
            let (l, r) = split_at_arrow(&row.words).or_else(|| split_at_icon_gap(&row.words))?;
            let ((k, kc), (v, vc)) = (side_name(&l)?, side_name(&r)?);
            (kc.is_some() || vc.is_some()).then_some((k, v))
        })
        .collect()
}

#[cfg(test)]
mod board_row_tests {
    use super::*;

    type Row = &'static [(&'static str, f32, f32, f32, f32)];

    fn lines(rows: &[Row]) -> Vec<OcrLine> {
        rows.iter().map(|r| OcrLine::from_words(r.iter().map(|&(t, x, y, w, h)| OcrWord { text: t.into(), x, y, w, h, rgb: None }).collect())).collect()
    }

    /// The tournament results board of a real 32:9 YouTube video (shown as
    /// 3840x1080), one full-screen read as it fades to the "WINNERS" banner:
    /// the banner's "THE JET SETTERS" is read as one word of a name's width.
    /// Luckyholster (club tag box "330H") has no E and A in this read.
    const TOURNAMENT_FULL: &[Row] = &[
    &[("CASHOUT", 0.071, 0.041, 0.085, 0.031)],
    &[("0", 0.446, 0.161, 0.003, 0.010)],
    &[("R", 0.469, 0.161, 0.003, 0.011)],
    &[("SCOREBOARD", 0.024, 0.157, 0.074, 0.021)],
    &[("COMBAT", 0.519, 0.159, 0.031, 0.015)],
    &[("SUPPORT", 0.577, 0.159, 0.034, 0.015)],
    &[("OBJECTIVE", 0.635, 0.159, 0.035, 0.015)],
    &[("11", 0.397, 0.207, 0.010, 0.014), ("5", 0.421, 0.207, 0.006, 0.014)],
    &[("3", 0.444, 0.207, 0.005, 0.014)],
    &[("4", 0.492, 0.207, 0.004, 0.014)],
    &[("M", 0.145, 0.208, 0.006, 0.013), ("PLAYER_ALPHA#0001", 0.161, 0.208, 0.104, 0.013)],
    &[("1", 0.468, 0.208, 0.005, 0.013)],
    &[("499", 0.585, 0.205, 0.018, 0.018)],
    &[("8,389", 0.520, 0.206, 0.031, 0.017)],
    &[("3,650", 0.639, 0.205, 0.027, 0.019)],
    &[("PLAYER_BRAVO#0002", 0.160, 0.249, 0.092, 0.013)],
    &[("13", 0.397, 0.247, 0.010, 0.015), ("5", 0.421, 0.247, 0.005, 0.015)],
    &[("2", 0.446, 0.247, 0.005, 0.015)],
    &[("2", 0.468, 0.247, 0.005, 0.015), ("3", 0.488, 0.247, 0.005, 0.015)],
    &[("450", 0.583, 0.246, 0.018, 0.018)],
    &[("10,510", 0.518, 0.247, 0.030, 0.017)],
    &[("4,650", 0.640, 0.247, 0.026, 0.017)],
    &[("THE", 0.066, 0.263, 0.015, 0.014), ("JET", 0.078, 0.263, 0.013, 0.014), ("SETTERS", 0.091, 0.263, 0.027, 0.014)],
    &[("$50,000", 0.070, 0.289, 0.039, 0.017)],
    &[("VS", 0.347, 0.343, 0.012, 0.024)],
    &[("5", 0.400, 0.411, 0.003, 0.013)],
    &[("O", 0.423, 0.410, 0.004, 0.015)],
    &[("9", 0.445, 0.410, 0.004, 0.015)],
    &[("4", 0.491, 0.410, 0.004, 0.015)],
    &[("H", 0.144, 0.412, 0.006, 0.014), ("PLAYER_CHARLIE#0003", 0.162, 0.412, 0.084, 0.014)],
    &[("3", 0.468, 0.410, 0.005, 0.017)],
    &[("2,998", 0.519, 0.410, 0.028, 0.017)],
    &[("453", 0.583, 0.409, 0.019, 0.019)],
    &[("1,450", 0.638, 0.410, 0.028, 0.018)],
    &[("II", 0.092, 0.414, 0.013, 0.022)],
    &[("0", 0.400, 0.453, 0.003, 0.011)],
    &[("8", 0.445, 0.450, 0.005, 0.017)],
    &[("M", 0.145, 0.453, 0.004, 0.013)],
    &[("PLAYER_DELTA#0004", 0.160, 0.453, 0.101, 0.013)],
    &[("4", 0.468, 0.451, 0.004, 0.015)],
    &[("3", 0.491, 0.450, 0.004, 0.018)],
    &[("1,583", 0.520, 0.450, 0.030, 0.018)],
    &[("2,200", 0.638, 0.450, 0.030, 0.018)],
    &[("5", 0.423, 0.451, 0.005, 0.017)],
    &[("4,212", 0.582, 0.451, 0.026, 0.017)],
    &[("C", 0.034, 0.453, 0.003, 0.015)],
    &[("THE", 0.066, 0.466, 0.015, 0.014), ("LIVE", 0.079, 0.466, 0.017, 0.014), ("WIRES", 0.095, 0.466, 0.023, 0.014)],
    &[("330H", 0.161, 0.492, 0.020, 0.014), ("PLAYER_ECHO", 0.185, 0.492, 0.067, 0.014), ("#0005", 0.253, 0.492, 0.030, 0.014)],
    &[("11", 0.444, 0.492, 0.010, 0.015)],
    &[("0", 0.468, 0.492, 0.004, 0.015)],
    &[("1,009", 0.521, 0.492, 0.028, 0.017)],
    &[("151", 0.585, 0.490, 0.017, 0.019)],
    &[("1,950", 0.638, 0.490, 0.028, 0.019)],
    &[("2", 0.492, 0.491, 0.004, 0.018)],
    &[("$25,000", 0.070, 0.492, 0.039, 0.018)],
    &[("WINNERS", 0.448, 0.747, 0.112, 0.043)],
    &[("TEJETSETTERS", 0.333, 0.817, 0.371, 0.107)],
    &[("us", 0.425, 0.885, 0.008, 0.013), ("here", 0.433, 0.885, 0.018, 0.013), ("at", 0.451, 0.885, 0.010, 0.013), ("THE", 0.461, 0.885, 0.014, 0.013), ("FINALS,", 0.475, 0.885, 0.030, 0.013), ("thanks", 0.502, 0.885, 0.026, 0.013), ("for", 0.528, 0.885, 0.012, 0.013), ("watching!", 0.540, 0.885, 0.035, 0.013)]
    ];

    #[test]
    fn end_banner_is_not_a_player() {
        let (rows, teams) = parse_roster(&HudProfile::default_profile(), "Player_Bravo", &lines(TOURNAMENT_FULL)).unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["PLAYER_ALPHA", "PLAYER_BRAVO", "PLAYER_CHARLIE", "PLAYER_DELTA", "PLAYER_ECHO"]);
        assert_eq!(teams.len(), 2, "{teams:?}");
    }

    #[test]
    fn team_name_without_stats_is_not_a_player() {
        // The banner at a size that looks like a row (or a team label the
        // board's left part let through): no stat, an official team name.
        let mut rows = TOURNAMENT_FULL.to_vec();
        rows.pop();
        rows.push(&[("THE", 0.20, 0.80, 0.02, 0.014), ("JET", 0.23, 0.80, 0.02, 0.014), ("SETTERS", 0.26, 0.80, 0.04, 0.014)]);
        let (rows, _) = parse_roster(&HudProfile::default_profile(), "Player_Bravo", &lines(&rows)).unwrap();
        assert_eq!(rows.len(), 5, "{:?}", rows.iter().map(|r| &r.name).collect::<Vec<_>>());
        // A real player whose name starts with THE is kept, with or without a stat.
        let mut rows = TOURNAMENT_FULL.to_vec();
        rows.push(&[("PlayerOne", 0.20, 0.80, 0.05, 0.014), ("4", 0.396, 0.80, 0.005, 0.014)]);
        let (rows, _) = parse_roster(&HudProfile::default_profile(), "Player_Bravo", &lines(&rows)).unwrap();
        assert!(rows.iter().any(|r| r.name == "PlayerOne"));
    }

    /// The row-by-row read of the same board, after the second team's crops
    /// were put on its rows: the row with the tag box has E0 A1 D11.
    const TOURNAMENT_ROWS: &[&[(&str, f32, f32, f32)]] = &[
    &[("M", 0.190, 0.196, 0.008), ("PLAYER_ALPHA", 0.204, 0.196, 0.071), ("11", 0.459, 0.196, 0.008), ("5", 0.497, 0.196, 0.008), ("3", 0.534, 0.196, 0.008), ("1", 0.572, 0.196, 0.008), ("8389", 0.679, 0.196, 0.008), ("499", 0.778, 0.196, 0.008), ("3650", 0.878, 0.196, 0.008)],
    &[("I", 0.190, 0.237, 0.008), ("PLAYER_BRAVO", 0.202, 0.237, 0.062), ("|", 0.218, 0.237, 0.004), ("0", 0.284, 0.237, 0.007), ("9", 0.301, 0.237, 0.007), ("13", 0.459, 0.237, 0.008), ("5", 0.497, 0.237, 0.008), ("7", 0.534, 0.237, 0.008), ("7", 0.572, 0.237, 0.008), ("10", 0.679, 0.237, 0.008), ("510", 0.679, 0.237, 0.008), ("450", 0.778, 0.237, 0.008), ("4", 0.878, 0.237, 0.008), ("650", 0.878, 0.237, 0.008)],
    &[("W", 0.190, 0.391, 0.008), ("OMOTaK456:311.", 0.204, 0.391, 0.082), ("5", 0.459, 0.391, 0.008), ("n", 0.497, 0.391, 0.008), ("q", 0.534, 0.391, 0.008), ("3", 0.572, 0.391, 0.008), ("7998", 0.679, 0.391, 0.008), ("453", 0.778, 0.391, 0.008), ("1", 0.878, 0.391, 0.008), ("450", 0.878, 0.391, 0.008)],
    &[("M", 0.190, 0.432, 0.008), ("Pickolasm", 0.204, 0.432, 0.048), ("age", 0.256, 0.432, 0.016), ("0", 0.312, 0.432, 0.005), ("n", 0.459, 0.432, 0.008), ("5", 0.497, 0.432, 0.008), ("8", 0.534, 0.432, 0.008), ("4", 0.572, 0.432, 0.008), ("1", 0.679, 0.432, 0.008), ("583", 0.679, 0.432, 0.008), ("4", 0.778, 0.432, 0.008), ("212", 0.778, 0.432, 0.008), ("2", 0.878, 0.432, 0.008), ("200", 0.878, 0.432, 0.008)],
    &[("[330H]", 0.203, 0.473, 0.019), ("L", 0.227, 0.473, 0.007), ("PLAYER_ECHO", 0.239, 0.473, 0.057), ("11", 0.316, 0.473, 0.014), ("0", 0.459, 0.473, 0.008), ("1", 0.497, 0.473, 0.008), ("11", 0.534, 0.473, 0.008), ("n", 0.572, 0.473, 0.008), ("1,009", 0.679, 0.473, 0.008), ("151", 0.778, 0.473, 0.008), ("1", 0.878, 0.473, 0.008), ("950", 0.878, 0.473, 0.008)]
    ];

    #[test]
    fn tag_box_row_keeps_its_stats() {
        let ls: Vec<OcrLine> = TOURNAMENT_ROWS
            .iter()
            .map(|r| OcrLine::from_words(r.iter().map(|&(t, x, y, w)| OcrWord { text: t.into(), x, y, w, h: 0.014, rgb: None }).collect()))
            .collect();
        let rows = parse_rows(&HudProfile::default_profile(), "Player_Alpha", &ls).unwrap();
        let lucky = rows.last().unwrap();
        assert_eq!(lucky.tag.as_deref(), Some("330H"));
        assert_eq!((lucky.stats.elims, lucky.stats.assists, lucky.stats.deaths), (Some(0), Some(1), Some(11)));
        let pick = &rows[3];
        assert_eq!((pick.stats.assists, pick.stats.deaths, pick.stats.revives), (Some(5), Some(8), Some(4)));
    }
}
