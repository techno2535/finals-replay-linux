//! Ranked: Ranked Score (RS) for a game, and reconciling it across games.
//!
//! Readings, most to least trusted:
//! - The player's RS while it's standing still outside a match: going in (the
//!   pre-game screen) and coming out (the settled post-match total, or the
//!   next ranked game's starting RS when nothing could have happened between).
//!   When both ends are known, `after - before` is the true change.
//! - The pre-game table: RS change per placement. Static, so reliable for the
//!   base change.
//! - The post-match breakdown. It ticks towards its final value and is often
//!   skipped, so it's only used when nothing better exists.
//!
//! `Ranked::reconcile` checks the readings against each other. When they agree
//! the performance bonus is `after - before - base`. When they don't, it works
//! out what was most likely misread (the placement, or one of the RS ends) and
//! records what it decided in `check` / `note`. The UI stays quiet about it.

use serde::{Deserialize, Serialize};

use crate::session::Session;

/// Largest believable performance bonus (to tune against real games). Anything
/// outside 0..=this means a misread somewhere (or a season reset).
pub const PERF_MAX: i32 = 500;
/// Gaps in the app's watch coverage shorter than this still count as watched.
pub const COVERAGE_SLACK_MS: i64 = 90_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerfSource {
    /// Read off the post-match breakdown (nothing better available).
    Summary,
    /// Settled post-match total minus starting RS minus base.
    Total,
    /// The next ranked game's starting RS minus this game's start and base.
    NextGame,
    /// Entered by hand.
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RsCheck {
    /// Before/after RS, table and placement all agree.
    Agree,
    /// The placement read didn't fit; another placement explained the RS.
    PlacementCorrected,
    /// The two "after" readings differed; the one that fits the table was kept.
    EndCorrected,
    /// Readings disagree and nothing explains it.
    Conflict,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Ranked {
    // ---- readings
    #[serde(default)]
    pub seed: Option<u32>,
    #[serde(default)]
    pub teams: Option<u32>,
    #[serde(default)]
    pub skill_spread: Option<String>,
    /// RS change by final placement from the pre-game table (index 0 = 1st).
    #[serde(default)]
    pub table: Vec<Option<i32>>,
    /// RS going in, read on screen.
    #[serde(default)]
    pub rs_before: Option<i32>,
    /// Every reading of the RS going in (the scoreboard shows it all game).
    #[serde(default)]
    pub rs_before_reads: Vec<i32>,
    /// RS going in, carried over from the previous ranked game.
    #[serde(default)]
    pub rs_before_chained: Option<i32>,
    /// RS the previous ranked game ended on, however long ago (checks the
    /// reading going in).
    #[serde(default)]
    pub rs_prior: Option<i32>,
    /// RS going in and after, entered by hand: they beat every reading.
    #[serde(default)]
    pub rs_before_manual: Option<i32>,
    #[serde(default)]
    pub rs_after_manual: Option<i32>,
    /// Settled total RS read after the match.
    #[serde(default)]
    pub rs_after_read: Option<i32>,
    /// RS going in, worked out when it was never read: the results panel
    /// showed it before counting, and the next game started on it plus this
    /// game's change.
    #[serde(default)]
    pub rs_before_inferred: Option<i32>,
    /// The next ranked game's starting RS (set only when back to back).
    #[serde(default)]
    pub rs_after_next: Option<i32>,
    /// Placement as read on screen.
    #[serde(default)]
    pub placement_read: Option<u32>,
    /// Placement from where your team finished the round it went out in
    /// (cash order: 3rd/4th of a knockout round is 5th-6th/7th-8th). The
    /// KNOCKED OUT screen's own "6TH PLACE" line isn't reliable for this.
    #[serde(default)]
    pub placement_standing: Option<u32>,
    /// Base change read off the post-match screen.
    #[serde(default)]
    pub base_read: Option<i32>,
    /// Whether the base change was drawn as a loss (pink-red) rather than a
    /// gain (yellow), when its colour was read.
    #[serde(default)]
    pub base_loss: Option<bool>,
    /// Performance bonus read off the post-match breakdown.
    #[serde(default)]
    pub perf_read: Option<i32>,
    /// Screenshot of the pre-game table (kept instead of footage of it).
    #[serde(default)]
    pub table_shot: Option<String>,
    /// Team labels read with their seed and RS, counted (see `seeds`).
    #[serde(default)]
    pub seed_reads: Vec<crate::seeds::SeedTally>,
    /// Every team's seed and RS, as the reads add up (`seed` is your own).
    #[serde(default)]
    pub team_seeds: Vec<crate::seeds::TeamSeed>,

    // ---- reconciled (written by `reconcile`)
    #[serde(default)]
    pub placement: Option<u32>,
    #[serde(default)]
    pub base: Option<i32>,
    #[serde(default)]
    pub perf_bonus: Option<i32>,
    #[serde(default)]
    pub perf_source: Option<PerfSource>,
    /// Total change shown in the app.
    #[serde(default)]
    pub total: Option<i32>,
    #[serde(default)]
    pub rs_after: Option<i32>,
    /// RS going in, as worked out (`start`).
    #[serde(default)]
    pub rs_start: Option<i32>,
    #[serde(default)]
    pub check: Option<RsCheck>,
    #[serde(default)]
    pub note: Option<String>,
}

/// RS is kept with decimals and shown rounded: the shown before, after,
/// base and bonus can each be half a point out, so whole-number sums of them
/// may miss by one (a loss of 257 taking 27,531 to 27,274, not 27,273).
pub const RS_ROUNDING: i32 = 1;

fn plausible(perf: i32) -> bool {
    (-RS_ROUNDING..=PERF_MAX + RS_ROUNDING).contains(&perf)
}

/// The bonus the RS change leaves (`shown`) is the one read, give or take
/// the rounding.
fn same_bonus(shown: i32, read: i32) -> bool {
    (shown - read).abs() <= RS_ROUNDING
}

/// More RS than one game can move (best table base plus the largest bonus,
/// with room to spare).
pub const MAX_JUMP: i32 = 2_500;

/// True if `read` is `known` with one digit dropped, added or changed, and too
/// far from it to be a real change ("2821" for 28,221: OCR loses a digit by
/// the comma).
pub fn misread_of(read: i32, known: i32) -> bool {
    if (read - known).abs() <= MAX_JUMP {
        return false;
    }
    let (a, b): (Vec<char>, Vec<char>) = (read.to_string().chars().collect(), known.to_string().chars().collect());
    let (short, long) = if a.len() <= b.len() { (&a, &b) } else { (&b, &a) };
    match long.len() - short.len() {
        0 => a.iter().zip(&b).filter(|(x, y)| x != y).count() == 1,
        1 => (0..long.len()).any(|i| long[..i] == short[..i] && long[i + 1..] == short[i..]),
        _ => false,
    }
}

/// The same table read again (it shows before every round): entry by
/// entry, a value whose digits are the other's with one dropped ("-11" for
/// "-112") gives way to the longer; otherwise the earlier read stands. A row
/// one read missed is taken from the other.
pub fn merge_tables(old: &[Option<i32>], new: &[Option<i32>]) -> Vec<Option<i32>> {
    if old.is_empty() {
        return new.to_vec();
    }
    let longer = |a: i32, b: i32| {
        let (sa, sb) = (a.unsigned_abs().to_string(), b.unsigned_abs().to_string());
        a.signum() == b.signum() && sb.len() == sa.len() + 1 && (0..sb.len()).any(|i| format!("{}{}", &sb[..i], &sb[i + 1..]) == sa)
    };
    let mut out: Vec<Option<i32>> = old.to_vec();
    for (i, &n) in new.iter().enumerate() {
        match (out.get(i).copied(), n) {
            (None, _) => out.push(n),
            (Some(None), _) => out[i] = n,
            (Some(Some(o)), Some(n)) if longer(o, n) => out[i] = Some(n),
            _ => {}
        }
    }
    out
}

impl Ranked {
    /// One more reading of the RS going in. The value most readings agree on
    /// stands (the earliest on a tie): one misread (a digit, a teammate's RS
    /// on the row above) doesn't decide it.
    pub fn add_rs_before_read(&mut self, rs: i32) {
        if self.rs_before_reads.len() < 200 {
            self.rs_before_reads.push(rs);
        }
        let reads = &self.rs_before_reads;
        let count = |v: i32| reads.iter().filter(|&&x| x == v).count();
        // Max by count; on a tie, the first read (max_by keeps the last max).
        self.rs_before = reads.iter().rev().copied().max_by_key(|&v| count(v)).or(self.rs_before);
    }

    pub fn start(&self) -> Option<i32> {
        if self.rs_before_manual.is_some() {
            return self.rs_before_manual;
        }
        // Where the last game ended, when some reading going in says so too,
        // beats the reading most agree on: the scoreboard's RS column can be
        // misread the same way several times (Galaxy ranked, 2026-12-02: five
        // reads of 27,043, four of 26,966, the last game ended on 26,966).
        if let Some(p) = self.rs_prior.filter(|p| self.rs_before_reads.iter().any(|r| (r - p).abs() <= RS_ROUNDING)) {
            return Some(p);
        }
        match (self.rs_before, self.rs_prior) {
            (Some(b), Some(p)) if misread_of(b, p) => Some(p),
            // Screens round the decimal RS differently (the scoreboard showed
            // 27,273 where the results had 27,274): the chain carries on.
            (Some(b), Some(p)) if (b - p).abs() <= RS_ROUNDING => Some(p),
            (Some(b), _) => Some(b),
            (None, _) => self.rs_before_chained.or(self.rs_before_inferred),
        }
    }
    fn table_base(&self, p: u32) -> Option<i32> {
        self.table.get((p as usize).checked_sub(1)?).copied().flatten()
    }

    /// Cross-check every reading and fill in the reconciled fields.
    pub fn reconcile(&mut self) {
        // The RS update's finishing-position figure names the placement when
        // only one row of the table has it (5th-6th and 7th-8th share one).
        let from_base = self.base_read.and_then(|b| (1..=self.table.len() as u32).find(|&p| self.table_base(p) == Some(b)));
        // PORT: a results screen that reads 7th or 8th is right (the misread
        // goes the other way, "7TH" as "6TH"), so it beats a standing worked
        // out from the last board, which can be a cash-out behind (2026-12-15).
        let read_place = self.placement_read.filter(|&p| p >= 7).or(self.placement_standing).or(self.placement_read).or(from_base);
        let start = self.start();
        // PORT: the results' own figure and the table are two readings of the
        // same number, and the placement is the weakest read (7th often reads
        // as "6TH"): the row that carries the figure names the placement.
        let row = read_place.and_then(|p| self.table_base(p));
        let differs = |t: i32| self.base_read.is_some_and(|b| (t.abs() - b.abs()).abs() > RS_ROUNDING);
        let (mut read_place, mut trust_table) = (read_place, true);
        if let Some((t, b)) = row.filter(|&t| differs(t)).zip(self.base_read) {
            let find = |v: i32| (1..=self.table.len() as u32).find(|&p| self.table_base(p) == Some(v));
            if let Some(p) = find(b).or_else(|| find(-b).filter(|_| b > 0)) {
                read_place = Some(p);
            } else {
                // No row has it, so one of the two was misread: the results
                // stand, as without a table, unless only the table's row fits
                // the RS after.
                let after = [self.rs_after_manual, self.rs_after_next, self.rs_after_read];
                let fits = |v: i32| start.is_some_and(|s| after.iter().flatten().any(|e| plausible(e - s - v)));
                trust_table = fits(t) && !fits(b) && !fits(-b);
            }
        }
        let mut place = read_place;
        let base_of = |r: &Self, p: Option<u32>| p.and_then(|p| r.table_base(p)).filter(|_| trust_table).or(r.base_read);
        let mut base = base_of(self, place);
        let mut sign_note = None;
        // "After" readings, most trusted first; the next game's pre-game RS is
        // static, the post-match total may have been caught mid-tick.
        let mut ends: Vec<(i32, PerfSource)> = Vec::new();
        if let Some(e) = self.rs_after_manual {
            ends.push((e, PerfSource::Manual));
        } else if let Some(e) = self.rs_after_next {
            ends.push((e, PerfSource::NextGame));
        }
        // The new RS on the results panel counts from the old one: a reading
        // of the RS going in, while the breakdown says it moved, is the count
        // caught before it started.
        let moved = self.base_read.or(base).unwrap_or(0) + self.perf_read.unwrap_or(0) != 0;
        let counting = |e: i32| moved && Some(e) == start;
        if let Some(e) = self.rs_after_read.filter(|e| Some(*e) != self.rs_after_next && self.rs_after_manual.is_none() && !counting(*e)) {
            ends.push((e, PerfSource::Total));
        }
        let ends_agree = self.rs_after_next.is_some() && self.rs_after_next == self.rs_after_read;
        // The minus sign is sometimes lost in the finishing-position figure
        // (7th place read as +995, 2026-12-11). Weighed by evidence, most
        // trusted first: the table's row for the placement, a static end that
        // fits one sign and not the other (the next lobby's RS, or one typed in), the figure's colour on the panel (losses are drawn
        // pink-red, gains yellow), any other end that fits one sign, then
        // 7th-8th, which loses RS in every table seen. 5th-6th can gain, so
        // they are only noted. Colour comes after the static end: on a
        // red-washed results screen the sample can land on the background
        // (5th, 2026-12-11: -435 read as a gain from the red wash).
        if let Some(b) = self.base_read.filter(|&b| b > 0) {
            let row = read_place.and_then(|p| self.table_base(p)).filter(|_| trust_table);
            let perf = self.perf_read.unwrap_or(0);
            let chain_of = |static_only: bool| {
                start.and_then(|s0| {
                    let fits = |t: i32| ends.iter().any(|(e, src)| (!static_only || *src != PerfSource::Total) && plausible(e - s0 - t));
                    match (fits(b + perf), fits(-b + perf)) {
                        (false, true) => Some(true),
                        (true, false) => Some(false),
                        _ => None,
                    }
                })
            };
            let (settled, chain) = (chain_of(true), chain_of(false));
            let (flip, why) = match (row, settled, self.base_loss, chain, read_place) {
                (Some(t), ..) => (t < 0, "the table has it a loss"),
                (None, Some(loss), ..) => (loss, "the RS after the match fits a loss"),
                (None, None, Some(loss), ..) => (loss, "it is drawn as a loss"),
                (None, None, None, Some(loss), _) => (loss, "the RS after fits a loss"),
                (None, None, None, None, Some(p)) if p >= 7 => (true, "7th-8th place loses RS"),
                _ => (false, ""),
            };
            if flip {
                self.base_read = Some(-b);
                sign_note = Some(format!("Base change read as +{b}; {why}, so it was -{b}"));
            } else if read_place.is_some_and(|p| p >= 5) && row.is_none() && self.base_loss != Some(false) && chain != Some(false) && settled != Some(false) {
                sign_note = Some(format!("Base change read as +{b}; the sign is unconfirmed (5th-6th can gain or lose RS)"));
            }
            if flip {
                base = base_of(self, place);
            }
        }
        // The RS going in, read on screen, that fits no end with the table's
        // base, while where the last ranked game ended does: the reading is
        // what was misread (Fortune's scoreboard once read 23,440 for 27,273).
        let start = match (start, base) {
            (Some(s0), Some(b)) if self.rs_before_manual.is_none() && !ends.iter().any(|(e, _)| plausible(e - s0 - b)) => {
                [self.rs_prior, self.rs_before_chained].into_iter().flatten().find(|&s1| s1 != s0 && ends.iter().any(|(e, _)| plausible(e - s1 - b))).or(start)
            }
            _ => start,
        };

        let mut check = None;
        let mut note = self
            .rs_before
            .filter(|&b| !start.is_some_and(|s| (b - s).abs() <= RS_ROUNDING))
            .zip(start)
            .map(|(b, s)| format!("RS going in read as {b}; the last ranked game ended on {s}"));
        let mut chosen: Option<(i32, PerfSource)> = None;
        if note.is_none() {
            note = sign_note;
        }

        if let Some(s) = start.filter(|_| !ends.is_empty()) {
            // 1. An end that fits the table base for the placement read.
            if let Some(b) = base {
                chosen = ends.iter().copied().find(|(e, _)| plausible(e - s - b));
                if let Some((e, _)) = chosen {
                    check = Some(if ends.len() > 1 && ends[0].0 != e { RsCheck::EndCorrected } else { RsCheck::Agree });
                    if check == Some(RsCheck::EndCorrected) {
                        note = Some(format!("After-match RS read as {} and {}; {} fits the table", ends[0].0, ends[1].0, e));
                    }
                }
            }
            // 2. Otherwise, a different placement that explains the RS. With a
            //    breakdown read, it must match exactly; without, it must be the
            //    only placement that fits.
            if chosen.is_none() && !self.table.is_empty() {
                'ends: for &(e, src) in &ends {
                    let fits: Vec<u32> = (1..=self.table.len() as u32).filter(|&p| self.table_base(p).is_some_and(|b| plausible(e - s - b))).collect();
                    let pick = match self.perf_read {
                        Some(pr) => fits.iter().copied().find(|&p| self.table_base(p).is_some_and(|b| same_bonus(e - s - b, pr))),
                        // Shared places (7th-8th) have one base: still one answer.
                        None if !fits.is_empty() && fits.iter().all(|&p| self.table_base(p) == self.table_base(fits[0])) => Some(fits[0]),
                        None => None,
                    };
                    if let Some(p) = pick {
                        note = Some(format!("Placement read as {}, but RS {s} → {e} fits {p}", read_place.map(|x| x.to_string()).unwrap_or("?".into())));
                        place = Some(p);
                        base = self.table_base(p);
                        chosen = Some((e, src));
                        check = Some(RsCheck::PlacementCorrected);
                        break 'ends;
                    }
                }
            }
            // No table read and no base: the two RS readings are the change.
            if chosen.is_none() && base.is_none() && self.table.is_empty() {
                let (e, _) = ends[0];
                self.rs_start = Some(s);
                self.placement = place;
                self.base = None;
                self.perf_bonus = None;
                self.perf_source = None;
                self.total = Some(e - s);
                self.rs_after = Some(e);
                self.check = None;
                self.note = note;
                return;
            }
            if chosen.is_none() {
                check = Some(RsCheck::Conflict);
                note = Some(format!(
                    "RS {s} → {} doesn't fit a base of {} for placement {}",
                    ends[0].0,
                    base.map(|b| b.to_string()).unwrap_or("?".into()),
                    place.map(|p| p.to_string()).unwrap_or("?".into())
                ));
            }
        }

        let (mut perf, mut source, mut after) = (None, None, None);
        let mut exact_total = None;
        if let (Some((mut e, src)), Some(s), Some(b)) = (chosen, start, base) {
            // PORT: the panel's count-up overshoots by 1 in observed games
            // (2026-12-11 22-05-16, 22-18-36: panel +1, the sum right, confirmed
            // by the next lobby). With start, base and bonus all known, a panel
            // read within 1 of their sum yields to the sum. A static end
            // (next lobby, manual) is never touched.
            if let Some(sum) = self.perf_read.filter(|_| src == PerfSource::Total).map(|pr| s + b + pr).filter(|sum| (e - sum).abs() <= 1) {
                e = sum;
            }
            // Within the rounding, the bonus the game showed stands; the total
            // is still the shown RS change.
            perf = Some(match self.perf_read {
                Some(pr) if same_bonus(e - s - b, pr) => pr,
                _ => (e - s - b).max(0),
            });
            source = Some(src);
            after = Some(e);
            exact_total = Some(e - s);
            if let Some(pr) = self.perf_read.filter(|&pr| !same_bonus(e - s - b, pr)) {
                note.get_or_insert_with(|| format!("Breakdown showed a bonus of {pr}; RS shows {}", e - s - b));
            }
        } else if check != Some(RsCheck::Conflict) {
            perf = self.perf_read;
            source = perf.map(|_| PerfSource::Summary);
        }

        let mut total = exact_total.or(base.map(|b| b + perf.unwrap_or(0)));
        // Your own numbers stand whatever the table says.
        if let (Some(e), Some(s)) = (self.rs_after_manual, start) {
            if check == Some(RsCheck::Conflict) {
                total = Some(e - s);
                after = Some(e);
                check = None;
            }
        }
        if check == Some(RsCheck::Conflict) && ends_agree {
            // Two independent "after" readings agree with the "before": the RS
            // moved by that much whatever the table says.
            if let Some(s) = start {
                total = Some(ends[0].0 - s);
                after = Some(ends[0].0);
            }
        }
        if after.is_none() {
            after = start.zip(total).map(|(s, t)| s + t).filter(|_| perf.is_some());
        }
        if check.is_none() && base.is_some() && perf.is_some() {
            check = Some(RsCheck::Agree);
        }

        self.placement = place;
        self.base = base;
        self.perf_bonus = perf;
        self.perf_source = source;
        self.total = total;
        self.rs_after = after;
        self.rs_start = start;
        self.check = check;
        self.note = note;
    }
}

/// One ranked game in the long-term history. Kept in `ranked_history.json`
/// next to the recordings, so it outlives footage and deleted reports.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    pub id: String,
    pub started_ms: i64,
    #[serde(default)]
    pub ended_ms: Option<i64>,
    #[serde(default)]
    pub map: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub placement: Option<u32>,
    #[serde(default)]
    pub rs_before: Option<i32>,
    #[serde(default)]
    pub rs_after: Option<i32>,
    #[serde(default)]
    pub base: Option<i32>,
    #[serde(default)]
    pub perf_bonus: Option<i32>,
    #[serde(default)]
    pub total: Option<i32>,
    /// The report still exists (false once it's been deleted).
    #[serde(default)]
    pub has_report: bool,
}

impl HistoryEntry {
    pub fn from_session(s: &Session) -> Option<Self> {
        let r = s.ranked.as_ref()?;
        Some(Self {
            id: s.id.clone(),
            started_ms: s.started_ms,
            ended_ms: s.ended_ms,
            map: s.map.clone(),
            mode: s.mode.clone(),
            placement: r.placement.or(r.placement_read),
            rs_before: r.start(),
            rs_after: r.rs_after,
            base: r.base,
            perf_bonus: r.perf_bonus,
            total: r.total,
            has_report: true,
        })
    }
}

/// Merge the saved history with the current reports: reports win, entries for
/// deleted reports are kept. Sorted oldest first.
pub fn merge_history(saved: Vec<HistoryEntry>, sessions: &[Session]) -> Vec<HistoryEntry> {
    // A report that still exists but isn't ranked any more (a menu reading
    // mistook it for ranked) leaves the history; deleted reports stay.
    let not_ranked: std::collections::HashSet<&str> = sessions.iter().filter(|s| !is_ranked(s)).map(|s| s.id.as_str()).collect();
    let mut out: Vec<HistoryEntry> = saved.into_iter().filter(|e| !not_ranked.contains(e.id.as_str())).map(|mut e| { e.has_report = false; e }).collect();
    for s in sessions {
        if let Some(e) = HistoryEntry::from_session(s) {
            match out.iter_mut().find(|x| x.id == e.id) {
                Some(x) => *x = e,
                None => out.push(e),
            }
        }
    }
    out.sort_by_key(|e| e.started_ms);
    out
}

/// The menu's "RANK SCORE n / 2,499" (RS within a division) read after a
/// ranked game and before the next game: that game's RS afterwards, picking
/// the division that fits the RS going in plus the table's base change.
pub fn apply_menu_readings(sessions: &mut [Session], menu: &[(i64, i32)]) {
    let mut order: Vec<usize> = (0..sessions.len()).collect();
    order.sort_by_key(|&i| sessions[i].started_ms);
    for (k, &i) in order.iter().enumerate() {
        let end = sessions[i].ended_ms.unwrap_or(sessions[i].started_ms);
        let next_start = order.get(k + 1).map(|&j| sessions[j].started_ms).unwrap_or(i64::MAX);
        let Some(r) = sessions[i].ranked.as_mut() else { continue };
        if r.rs_after_read.is_some() {
            continue;
        }
        let (Some(start), Some(base)) = (r.start(), r.placement_read.and_then(|p| r.table_base(p)).or(r.base)) else { continue };
        let Some(&(_, within)) = menu.iter().filter(|(t, _)| *t > end && *t < next_start).min_by_key(|(t, _)| *t) else { continue };
        let expected = start + base + PERF_MAX / 2;
        let k0 = (expected - within) as f64 / 2500.0;
        let best = [k0.floor() as i32, k0.ceil() as i32].into_iter().map(|k| k * 2500 + within).min_by_key(|v| (v - expected).abs()).unwrap();
        if (best - expected).abs() <= 1250 {
            r.rs_after_read = Some(best);
            r.reconcile();
        }
    }
}

pub fn is_ranked(s: &Session) -> bool {
    !s.private && (s.ranked.is_some() || s.mode.as_deref().map(|m| m.to_ascii_lowercase().contains("ranked")).unwrap_or(false))
}

/// True if `spans` cover [from, to] with no gap over the slack.
pub fn covered(spans: &[(i64, i64)], from: i64, to: i64) -> bool {
    let mut v: Vec<(i64, i64)> = spans.iter().copied().filter(|&(a, b)| b >= from - COVERAGE_SLACK_MS && a <= to + COVERAGE_SLACK_MS).collect();
    v.sort();
    let mut reach = from;
    for (a, b) in v {
        if a > reach + COVERAGE_SLACK_MS {
            return false;
        }
        reach = reach.max(b);
        if reach >= to {
            return true;
        }
    }
    reach + COVERAGE_SLACK_MS >= to
}

/// Reconcile every ranked game, linking back-to-back ones: the next game's
/// starting RS is this game's ending RS, and this game's ending RS is the next
/// game's start if that wasn't read. Two games are back to back when no other
/// game of any kind was recorded between them (an unrecognised one might have
/// been ranked) and the app was running the whole gap. Returns the ids changed.
pub fn heal(sessions: &mut [Session], coverage: &[(i64, i64)]) -> Vec<String> {
    let mut order: Vec<usize> = (0..sessions.len()).collect();
    order.sort_by_key(|&i| sessions[i].started_ms);
    let before: Vec<Option<Ranked>> = sessions.iter().map(|s| s.ranked.clone()).collect();
    // The next game's readings of its RS going in (every one, and the vote).
    let reads_of = |s: &Session| -> Vec<i32> {
        s.ranked.as_ref().map(|n| n.rs_before_manual.into_iter().chain(n.rs_before_reads.iter().copied()).chain(n.rs_before).collect()).unwrap_or_default()
    };
    // RS going in never read (Las Vegas ranked, 2026-12-02): the results
    // panel's figure is it, caught before counting, when the next game
    // started on it plus this game's base and bonus.
    for k in 0..order.len() {
        let i = order[k];
        let Some(j) = order.get(k + 1).copied().filter(|&j| is_ranked(&sessions[j])) else { continue };
        let next_reads = reads_of(&sessions[j]);
        let Some(r) = sessions[i].ranked.as_mut() else { continue };
        r.rs_before_inferred = None;
        if r.rs_before.is_some() || r.rs_before_manual.is_some() || !r.rs_before_reads.is_empty() {
            continue;
        }
        let base = r.placement_standing.or(r.placement_read).and_then(|p| r.table_base(p)).or(r.base_read);
        if let (Some(a), Some(b)) = (r.rs_after_read, base) {
            let end = a + b + r.perf_read.unwrap_or(0);
            if next_reads.iter().any(|x| (x - end).abs() <= RS_ROUNDING) {
                r.rs_before_inferred = Some(a);
            }
        }
    }

    let mut prior: Option<i32> = None;
    for (k, &i) in order.iter().enumerate() {
        if !is_ranked(&sessions[i]) {
            continue;
        }
        if let Some(r) = sessions[i].ranked.as_mut() {
            r.rs_prior = prior;
        }
        let mut r = sessions[i].ranked.clone().unwrap_or_default();
        let next = order.get(k + 1).copied().filter(|&j| {
            if !is_ranked(&sessions[j]) {
                return false;
            }
            if covered(coverage, sessions[i].ended_ms.unwrap_or(sessions[i].started_ms), sessions[j].started_ms) {
                return true;
            }
            // Not watched the whole gap, but the next game starts on exactly
            // this game's start plus its base (and any bonus read): a game
            // played unseen would have had to net exactly nothing.
            let n = sessions[j].ranked.as_ref().and_then(|n| n.rs_before_manual.or(n.rs_before).or(n.rs_before_inferred));
            let base = r.placement_standing.or(r.placement_read).and_then(|p| r.table_base(p));
            matches!((n, r.start(), base), (Some(n), Some(s), Some(b)) if n == s + b + r.perf_read.unwrap_or(0))
        });
        // The next game's RS going in: where its readings disagree, the one
        // this game's result predicts (start, base and the bonus read).
        r.rs_after_next = next.and_then(|j| {
            let n = sessions[j].ranked.as_ref()?;
            if let Some(m) = n.rs_before_manual {
                return Some(m);
            }
            let base = r.placement_standing.or(r.placement_read).and_then(|p| r.table_base(p));
            let predicted = r.start().zip(base).map(|(s, b)| s + b + r.perf_read.unwrap_or(0));
            predicted
                .and_then(|p| n.rs_before_reads.iter().copied().find(|x| (x - p).abs() <= RS_ROUNDING))
                .or(n.rs_before)
                .or(n.rs_before_inferred)
        });
        r.reconcile();
        // The next game's reading is checked against this end; a misread one
        // mustn't feed back in as this game's end.
        if let (Some(n), Some(e)) = (r.rs_after_next, r.rs_after) {
            if misread_of(n, e) {
                r.rs_after_next = None;
                r.reconcile();
            }
        }
        prior = r.rs_after;
        if let Some(j) = next {
            let mut n = sessions[j].ranked.clone().unwrap_or_default();
            n.rs_before_chained = if n.rs_before.is_none() && n.rs_before_manual.is_none() { r.rs_after } else { None };
            sessions[j].ranked = Some(n);
        }
        sessions[i].ranked = Some(r);
    }

    let mut changed: Vec<String> = sessions.iter().zip(before).filter(|(s, b)| s.ranked != *b && b.is_some()).map(|(s, _)| s.id.clone()).collect();
    changed.sort();
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(id: &str, start_min: i64, len_min: i64, r: Ranked) -> Session {
        let mut s = Session::new(start_min * 60_000, "ranger");
        s.id = id.into();
        s.ended_ms = Some((start_min + len_min) * 60_000);
        s.mode = Some("Ranked Tournament".into());
        s.ranked = Some(r);
        s
    }
    fn tb(v: &[i32]) -> Vec<Option<i32>> {
        v.iter().map(|&x| Some(x)).collect()
    }
    fn table() -> Vec<Option<i32>> {
        tb(&[1200, 800, -100, -400])
    }
    fn rk(place: u32, before: Option<i32>) -> Ranked {
        Ranked { table: table(), placement_read: Some(place), rs_before: before, ..Default::default() }
    }
    const ALL: &[(i64, i64)] = &[(0, 1_000 * 60_000)];

    #[test]
    fn dropped_digit_going_in_is_caught_by_the_last_game() {
        assert!(misread_of(2_821, 28_221) && misread_of(28_221, 2_821) && misread_of(23_221, 28_221));
        assert!(!misread_of(28_021, 28_221) && !misread_of(2_821, 27_000) && !misread_of(9_950, 10_450));
        // Last game ended on 28,221; this one's scoreboard read 2821 (a week
        // later, so not back to back).
        let mut a = rk(3, Some(28_810));
        a.table = tb(&[1_087, 758, 299, -589]);
        a.rs_after_read = Some(28_221);
        let b = Ranked { table: tb(&[1_087, 758, 299, -28, -464, -464, -776, -776]), placement_read: Some(5), rs_before: Some(2_821), ..Default::default() };
        let mut v = vec![game("a", 0, 25, a), game("b", 10_000, 25, b)];
        heal(&mut v, ALL);
        let r = v[1].ranked.as_ref().unwrap();
        assert_eq!((r.start(), r.total), (Some(28_221), Some(-464)));
        assert!(r.note.as_deref().unwrap().contains("2821"));
        assert_eq!(HistoryEntry::from_session(&v[1]).unwrap().rs_before, Some(28_221));
        // A real change after unrecorded games is left alone.
        v[1].ranked.as_mut().unwrap().rs_before = Some(27_100);
        heal(&mut v, ALL);
        assert_eq!(v[1].ranked.as_ref().unwrap().start(), Some(27_100));
    }

    #[test]
    fn without_a_table_the_readings_give_the_change() {
        let a = Ranked { placement_read: Some(3), rs_before: Some(27_757), ..Default::default() };
        let b = Ranked { placement_read: Some(5), rs_before: Some(28_039), ..Default::default() };
        let mut v = vec![game("a", 0, 25, a), game("b", 30, 25, b)];
        heal(&mut v, ALL);
        let r = v[0].ranked.as_ref().unwrap();
        assert_eq!((r.total, r.rs_after, r.base), (Some(282), Some(28_039), None));
    }

    #[test]
    fn table_read_again_keeps_the_digits() {
        let a = tb(&[1_002, 672, 211, -112, -547, -547, -857, -857]);
        let b = tb(&[1_002, 672, 211, -11, -547, -547, -857, -857]);
        assert_eq!(merge_tables(&b, &a), a);
        assert_eq!(merge_tables(&a, &b), a);
        assert_eq!(merge_tables(&a[..6], &a), a);
        assert_eq!(merge_tables(&[], &b), b);
        // A row one read missed comes from the other.
        let gap = vec![Some(1_002), Some(672), Some(211), None, Some(-547), Some(-547), Some(-857), Some(-857)];
        assert_eq!(merge_tables(&gap, &a), a);
        assert_eq!(merge_tables(&a, &gap), a);
    }

    #[test]
    fn rs_entered_by_hand_beats_the_readings() {
        let mut a = rk(2, Some(10_000));
        a.rs_after_read = Some(9_000);
        a.rs_after_manual = Some(10_845);
        let mut b = Ranked { rs_before: Some(1_845), rs_before_manual: Some(10_845), ..Default::default() };
        b.table = table();
        b.placement_read = Some(4);
        let mut v = vec![game("a", 0, 25, a), game("b", 30, 25, b)];
        heal(&mut v, ALL);
        let r = v[0].ranked.as_ref().unwrap();
        assert_eq!((r.rs_after, r.perf_bonus, r.perf_source, r.total), (Some(10_845), Some(45), Some(PerfSource::Manual), Some(845)));
        let n = v[1].ranked.as_ref().unwrap();
        assert_eq!((n.start(), n.rs_start), (Some(10_845), Some(10_845)));
        // An end that fits no placement still stands when it's yours.
        let mut c = rk(2, Some(10_000));
        c.rs_after_manual = Some(20_000);
        c.reconcile();
        assert_eq!((c.total, c.rs_after), (Some(10_000), Some(20_000)));
    }

    #[test]
    fn rs_update_panel_names_the_placement() {
        // Won the tournament: finishing position 1,194, bonus 32; the table's
        // 4th row was never read.
        let mut r = Ranked { table: vec![Some(1_194), Some(863), Some(400), None, Some(-368), Some(-368), Some(-677), Some(-677)], rs_before: Some(27_273), ..Default::default() };
        r.base_read = Some(1_194);
        r.perf_read = Some(32);
        r.rs_after_read = Some(28_499);
        r.reconcile();
        assert_eq!((r.placement, r.base, r.perf_bonus, r.total, r.rs_after, r.check), (Some(1), Some(1_194), Some(32), Some(1_226), Some(28_499), Some(RsCheck::Agree)));
        // A placement that falls on the missing row has no base.
        let mut q = Ranked { table: r.table.clone(), placement_read: Some(4), rs_before: Some(27_273), ..Default::default() };
        q.reconcile();
        assert_eq!((q.base, q.total), (None, None));
    }

    /// Real case (Fortune replay, 2026-12-01): the scoreboard's RS read as
    /// 23,440 going in. The last ranked game ended on 27,273, and 27,273 plus
    /// the 1st-place base fits the 28,499 after; 23,440 fits nothing.
    #[test]
    fn misread_rs_going_in_gives_way_to_the_last_game() {
        let mut r = Ranked { table: vec![Some(1_194), Some(863), Some(400), None, Some(-368), Some(-368), Some(-677), Some(-677)], rs_before: Some(23_440), rs_prior: Some(27_273), placement_read: Some(1), rs_after_read: Some(28_499), ..Default::default() };
        r.reconcile();
        assert_eq!((r.rs_start, r.perf_bonus, r.total, r.check), (Some(27_273), Some(32), Some(1_226), Some(RsCheck::Agree)));
        assert!(r.note.as_deref().is_some_and(|n| n.contains("23440")), "{:?}", r.note);
        // A reading that fits stands, whatever the last game said.
        let mut q = Ranked { table: r.table.clone(), rs_before: Some(27_500), rs_prior: Some(27_273), placement_read: Some(1), rs_after_read: Some(28_726), ..Default::default() };
        q.reconcile();
        assert_eq!(q.rs_start, Some(27_500));
    }

    /// Real case (Galaxy, 2026-11-30): 27,720 going in, 5th place (-447),
    /// no bonus, and 27,274 after, not 27,273. RS has decimals the screens
    /// round away; the next game's scoreboard then showed 27,273.
    #[test]
    fn rs_rounding_is_not_a_conflict() {
        let t = vec![Some(1_100), Some(700), Some(200), Some(-100), Some(-447), Some(-447), Some(-800), Some(-800)];
        let mut r = Ranked { table: t.clone(), placement_read: Some(5), rs_before: Some(27_720), perf_read: Some(0), rs_after_manual: Some(27_274), ..Default::default() };
        r.reconcile();
        assert_eq!((r.perf_bonus, r.total, r.rs_after, r.check, r.note.as_deref()), (Some(0), Some(-446), Some(27_274), Some(RsCheck::Agree), None));
        // A loss with no bonus a point under the table still fits.
        let mut q = Ranked { table: t.clone(), placement_read: Some(5), rs_before: Some(27_720), rs_after_read: Some(27_272), ..Default::default() };
        q.reconcile();
        assert_eq!((q.perf_bonus, q.total, q.check), (Some(0), Some(-448), Some(RsCheck::Agree)));
        // The next game's scoreboard showing a point less carries the chain on.
        let n = Ranked { table: t, rs_before: Some(27_273), rs_prior: Some(27_274), ..Default::default() };
        assert_eq!(n.start(), Some(27_274));
        let mut n2 = n.clone();
        n2.placement_read = Some(1);
        n2.rs_after_read = Some(28_400);
        n2.reconcile();
        assert_eq!(n2.note, None);
    }

    /// The RS going in is what most scoreboard reads say, not the first.
    #[test]
    fn rs_going_in_is_the_most_read() {
        let mut r = Ranked::default();
        for v in [23_440, 27_273, 27_273, 28_273, 27_273] {
            r.add_rs_before_read(v);
        }
        assert_eq!(r.rs_before, Some(27_273));
        let mut q = Ranked::default();
        q.add_rs_before_read(27_000);
        q.add_rs_before_read(27_100);
        assert_eq!(q.rs_before, Some(27_000));
    }

    /// Real case (Kyoto, 2026-12-01): the panel's new RS was caught on the
    /// RS going in (27,997) while the breakdown read -258 and +48. That's
    /// the count before it started, not the result.
    #[test]
    fn new_rs_caught_before_it_counts_is_not_the_result() {
        let mut r = Ranked { table: vec![Some(1_306), Some(977), Some(517), None, Some(-258), Some(-258), Some(-569), Some(-569)], rs_before: Some(27_997), placement_read: Some(5), base_read: Some(-258), perf_read: Some(48), rs_after_read: Some(27_997), ..Default::default() };
        r.reconcile();
        assert_eq!((r.base, r.perf_bonus, r.total, r.rs_after), (Some(-258), Some(48), Some(-210), Some(27_787)));
        assert_eq!(r.perf_source, Some(PerfSource::Summary));
    }

    #[test]
    fn missed_bonus_comes_from_next_game() {
        // 2nd place (+800 base), bonus skipped, next game 20 min later starts on 10_845.
        let mut v = vec![game("a", 0, 25, rk(2, Some(10_000))), game("b", 45, 25, Ranked { rs_before: Some(10_845), ..Default::default() })];
        let changed = heal(&mut v, ALL);
        assert!(changed.contains(&"a".to_string()));
        let r = v[0].ranked.as_ref().unwrap();
        assert_eq!((r.base, r.perf_bonus, r.total, r.check), (Some(800), Some(45), Some(845), Some(RsCheck::Agree)));
        assert_eq!(r.perf_source, Some(PerfSource::NextGame));
    }

    #[test]
    fn shared_places_still_resolve() {
        // Las Vegas: read "6TH PLACE", but 28,810 -> 28,221 is the -589 that
        // 7th and 8th share.
        let mut r = Ranked {
            table: tb(&[1281, 954, 497, 170, -276, -276, -589, -589]),
            rs_before: Some(28_810),
            rs_after_read: Some(28_221),
            placement_read: Some(6),
            ..Default::default()
        };
        r.reconcile();
        assert_eq!((r.placement, r.base, r.total, r.rs_after), (Some(7), Some(-589), Some(-589), Some(28_221)));
        assert_eq!(r.check, Some(RsCheck::PlacementCorrected));
    }

    #[test]
    fn base_only_without_an_after_reading() {
        let mut r = rk(2, Some(10_000));
        r.reconcile();
        assert_eq!((r.total, r.perf_bonus, r.check), (Some(800), None, None));
    }

    #[test]
    fn no_link_across_an_unwatched_gap_or_another_game() {
        let b = Ranked { rs_before: Some(10_845), ..Default::default() };
        let mut v = vec![game("a", 0, 25, rk(2, Some(10_000))), game("b", 45, 25, b.clone())];
        heal(&mut v, &[(0, 30 * 60_000), (40 * 60_000, 80 * 60_000)]);
        assert_eq!(v[0].ranked.as_ref().unwrap().perf_bonus, None);
        let mut other = Session::new(30 * 60_000, "ranger");
        other.id = "x".into();
        let mut v = vec![game("a", 0, 25, rk(2, Some(10_000))), other, game("b", 45, 25, b)];
        heal(&mut v, ALL);
        assert_eq!(v[0].ranked.as_ref().unwrap().perf_bonus, None);
    }

    #[test]
    fn exact_next_start_links_across_an_unwatched_gap() {
        // Skyway: 28,221 in, 5th (-464), app closed for two hours, the next
        // game starts on 27,757 exactly: nothing was played in between.
        let a = Ranked { table: tb(&[1_087, 758, 299, -28, -464, -464, -776, -776]), placement_read: Some(5), rs_before: Some(28_221), ..Default::default() };
        let b = Ranked { rs_before: Some(27_757), ..Default::default() };
        let mut v = vec![game("a", 0, 25, a), game("b", 140, 25, b)];
        heal(&mut v, &[(0, 30 * 60_000), (130 * 60_000, 200 * 60_000)]);
        let r = v[0].ranked.as_ref().unwrap();
        assert_eq!((r.rs_after, r.total, r.perf_bonus, r.check), (Some(27_757), Some(-464), Some(0), Some(RsCheck::Agree)));
    }

    #[test]
    fn settled_total_gives_bonus_and_chains_forward() {
        let mut a = rk(1, Some(10_000));
        a.rs_after_read = Some(11_310);
        let mut v = vec![game("a", 0, 25, a), game("b", 30, 25, rk(3, None))];
        heal(&mut v, ALL);
        let ra = v[0].ranked.as_ref().unwrap();
        assert_eq!((ra.perf_bonus, ra.perf_source), (Some(110), Some(PerfSource::Total)));
        let rb = v[1].ranked.as_ref().unwrap();
        assert_eq!((rb.start(), rb.total), (Some(11_310), Some(-100)));
    }

    #[test]
    fn misread_placement_is_corrected_by_rs() {
        // Read as 3rd, but RS went up 860: only 2nd (+800, bonus 60) fits.
        let mut r = rk(3, Some(10_000));
        r.rs_after_read = Some(10_860);
        r.reconcile();
        assert_eq!((r.placement, r.base, r.perf_bonus, r.check), (Some(2), Some(800), Some(60), Some(RsCheck::PlacementCorrected)));
        // With a breakdown read (+60), an exact match decides between 1st and 2nd.
        let mut r = rk(4, Some(10_000));
        r.rs_after_read = Some(11_260);
        r.perf_read = Some(60);
        r.reconcile();
        assert_eq!((r.placement, r.perf_bonus), (Some(1), Some(60)));
    }

    #[test]
    fn ticking_breakdown_is_overruled_by_rs() {
        let mut r = rk(2, Some(10_000));
        r.perf_read = Some(12); // caught mid-tick
        r.rs_after_read = Some(10_845);
        r.reconcile();
        assert_eq!((r.perf_bonus, r.check), (Some(45), Some(RsCheck::Agree)));
        assert!(r.note.as_deref().unwrap().contains("12"));
    }

    #[test]
    fn misread_end_is_dropped_for_the_one_that_fits() {
        // Next game says 10_845; the post-match total was misread as 18_845.
        let mut r = rk(2, Some(10_000));
        r.rs_after_next = Some(18_845);
        r.rs_after_read = Some(10_845);
        r.reconcile();
        assert_eq!((r.total, r.check), (Some(845), Some(RsCheck::EndCorrected)));
    }

    #[test]
    fn unexplained_conflict_falls_back_to_base_unless_ends_agree() {
        // Season reset or bad read: one end only, so the table wins quietly.
        let mut r = rk(2, Some(30_000));
        r.rs_after_read = Some(10_000);
        r.reconcile();
        assert_eq!((r.total, r.perf_bonus, r.check), (Some(800), None, Some(RsCheck::Conflict)));
        // Both ends agree: the RS really moved by that much.
        let mut r = rk(2, Some(10_000));
        r.rs_after_read = Some(8_000);
        r.rs_after_next = Some(8_000);
        r.reconcile();
        assert_eq!((r.total, r.check), (Some(-2_000), Some(RsCheck::Conflict)));
    }

    #[test]
    fn history_keeps_deleted_reports() {
        let mut a = rk(2, Some(10_000));
        a.rs_after_read = Some(10_845);
        a.reconcile();
        let ga = game("a", 0, 25, a);
        let first = merge_history(Vec::new(), std::slice::from_ref(&ga));
        assert_eq!((first[0].total, first[0].has_report), (Some(845), true));
        // Report deleted: the entry stays, flagged.
        let later = merge_history(first, &[]);
        assert_eq!((later.len(), later[0].has_report, later[0].rs_after), (1, false, Some(10_845)));
    }

    #[test]
    fn menu_reading_after_game_gives_rs_after() {
        // 27,814 going in, 2nd (+996). Menu later shows 845 / 2,499 -> 28,845 (bonus 35).
        let mut r = rk(2, Some(27_814));
        r.table = tb(&[1326, 996, 535, 206, -241, -241, -552, -552]);
        let mut v = vec![game("a", 0, 50, r)];
        apply_menu_readings(&mut v, &[(-5 * 60_000, 314), (55 * 60_000, 1_345)]);
        let r = v[0].ranked.as_ref().unwrap();
        assert_eq!((r.rs_after_read, r.perf_bonus, r.total), (Some(28_845), Some(35), Some(1_031)));
    }

    /// Ranked, 2026-12-02: Fangwai read as 6th from 27,647 (no end read);
    /// Las Vegas 4th (+25 +71) with no RS going in, its results panel caught
    /// at 26,870 before counting; Galaxy read going in as 27,043 five times
    /// and 26,966 four times. The chain: Fangwai 7th (-825 +48) to 26,870,
    /// Las Vegas to 26,966, Galaxy from 26,966.
    #[test]
    fn a_chain_with_an_unread_start_heals_both_ways() {
        let t1 = tb(&[1035, 706, 244, -81, -515, -515, -825, -825]);
        let t2 = tb(&[1153, 821, 357, 25, -409, -409, -717, -717]);
        let t3 = tb(&[1051, 719, 255, -71, -503, -503, -811, -811]);
        let mut a = Ranked { table: t1, placement_read: Some(6), ..Default::default() };
        a.add_rs_before_read(27_647);
        let b = Ranked { table: t2, placement_read: Some(4), rs_after_read: Some(26_870), perf_read: Some(71), ..Default::default() };
        let mut c = Ranked { table: t3, placement_read: Some(1), perf_read: Some(32), ..Default::default() };
        for v in [27_043, 26_966, 27_043, 27_043, 27_043, 26_494, 26_966, 26_966, 26_966] {
            c.add_rs_before_read(v);
        }
        let mut s = vec![game("a", 0, 15, a), game("b", 16, 15, b), game("c", 32, 15, c)];
        heal(&mut s, &[(0, 60 * 60_000)]);
        let r = |i: usize| s[i].ranked.clone().unwrap();
        assert_eq!((r(0).placement, r(0).rs_after, r(0).perf_bonus), (Some(7), Some(26_870), Some(48)));
        assert_eq!((r(1).start(), r(1).rs_after, r(1).total), (Some(26_870), Some(26_966), Some(96)));
        assert_eq!((r(2).start(), r(2).rs_after), (Some(26_966), Some(26_966 + 1051 + 32)));
    }

    #[test]
    fn results_panel_echo_of_the_start_is_not_the_end() {
        // Real case (2026-12-11): start 34,397 read before the session opened,
        // the results panel's pre-count figure also 34,397, previous game
        // ended on 34,145. The end is start + 178 + 31, not the echo.
        let mut r = Ranked { placement_read: Some(3), base_read: Some(178), perf_read: Some(31), rs_after_read: Some(34_397), rs_prior: Some(34_145), ..Default::default() };
        r.add_rs_before_read(34_397);
        r.reconcile();
        assert_eq!((r.rs_start, r.total, r.rs_after, r.check), (Some(34_397), Some(209), Some(34_606), Some(RsCheck::Agree)));
    }

    #[test]
    fn lost_minus_on_a_losing_placement_is_restored() {
        // Real case (2026-12-11 19:01): knocked out 7th, the panel's -995
        // was read as 995, start 34,909 read before the session opened.
        let mut r = Ranked { placement_read: Some(6), placement_standing: Some(7), base_read: Some(995), perf_read: Some(0), ..Default::default() };
        r.add_rs_before_read(34_909);
        r.reconcile();
        assert_eq!((r.rs_start, r.base, r.total, r.rs_after), (Some(34_909), Some(-995), Some(-995), Some(33_914)));
        assert!(r.note.is_some());
        // A real positive base on a table that says so is left alone.
        let mut w = Ranked { table: tb(&[1000, 700, 200, -100, -500, -500, -800, -800]), placement_read: Some(1), base_read: Some(1000), perf_read: Some(30), ..Default::default() };
        w.add_rs_before_read(20_000);
        w.reconcile();
        assert_eq!((w.base_read, w.rs_after), (Some(1000), Some(21_030)));
        // The table's row for the placement is the first word.
        let mut t = Ranked { table: tb(&[1000, 700, 200, -100, -500, -500, -800, -800]), placement_read: Some(6), base_read: Some(500), perf_read: Some(0), base_loss: Some(false), ..Default::default() };
        t.add_rs_before_read(20_000);
        t.reconcile();
        assert_eq!(t.base_read, Some(-500));
    }

    /// 7th reads as "6TH PLACE" on the results (five games, 2026-12): the
    /// table must not swap the figure read there for 6th's.
    #[test]
    fn a_seventh_on_the_results_beats_a_stale_standing() {
        let place = |read, standing| {
            let mut r = Ranked { placement_read: read, placement_standing: standing, base_read: Some(-722), perf_read: Some(0), rs_before: Some(38_070), ..Default::default() };
            r.reconcile();
            (r.placement, r.total)
        };
        assert_eq!(place(Some(7), Some(5)), (Some(7), Some(-722)));
        assert_eq!(place(Some(6), Some(7)), (Some(7), Some(-722)));
        assert_eq!(place(Some(6), Some(5)), (Some(5), Some(-722)));
    }

    #[test]
    fn the_results_figure_picks_the_row_over_a_misread_placement() {
        let t = tb(&[985, 677, 246, -68, -532, -532, -864, -864]);
        for (read, loss) in [(-864, None), (864, None), (864, Some(false))] {
            let mut r = Ranked { table: t.clone(), placement_read: Some(6), base_read: Some(read), base_loss: loss, perf_read: Some(20), ..Default::default() };
            r.add_rs_before_read(30_000);
            r.reconcile();
            assert_eq!((r.placement, r.base, r.total, r.rs_after), (Some(7), Some(-864), Some(-844), Some(29_156)), "{read} {loss:?}");
        }
    }

    /// A figure no row has: the results stand, unless the RS after says the
    /// table's row.
    #[test]
    fn a_misread_table_row_does_not_replace_the_results() {
        let t = tb(&[985, 677, 216, -68, -532, -532, -864, -864]);
        let mut r = Ranked { table: t.clone(), placement_read: Some(3), base_read: Some(246), perf_read: Some(30), ..Default::default() };
        r.add_rs_before_read(30_000);
        r.reconcile();
        assert_eq!((r.placement, r.base, r.total), (Some(3), Some(246), Some(276)));
        let mut q = Ranked { table: t, placement_read: Some(2), base_read: Some(6_770), rs_after_next: Some(30_700), ..Default::default() };
        q.add_rs_before_read(30_000);
        q.reconcile();
        assert_eq!((q.base, q.total, q.perf_bonus), (Some(677), Some(700), Some(23)));
    }

    #[test]
    fn a_positive_fifth_or_sixth_with_no_other_evidence_stays_positive() {
        for p in [5, 6] {
            let mut r = Ranked { placement_read: Some(p), base_read: Some(300), perf_read: Some(0), ..Default::default() };
            r.add_rs_before_read(20_000);
            r.reconcile();
            assert_eq!((r.base, r.rs_after), (Some(300), Some(20_300)));
            assert!(r.note.as_deref().is_some_and(|n| n.contains("unconfirmed")));
        }
    }

    #[test]
    fn a_loss_coloured_figure_is_restored_and_a_gain_coloured_one_is_kept() {
        let mk = |loss| {
            let mut r = Ranked { placement_read: Some(6), base_read: Some(995), perf_read: Some(0), base_loss: Some(loss), ..Default::default() };
            r.add_rs_before_read(34_909);
            r.reconcile();
            r
        };
        let r = mk(true);
        assert_eq!((r.base, r.rs_after), (Some(-995), Some(33_914)));
        let g = mk(false);
        assert_eq!((g.base, g.rs_after), (Some(995), Some(35_904)));
        assert!(g.note.is_none());
    }

    #[test]
    fn a_panel_read_one_off_the_sum_yields_to_the_sum() {
        // The count-up overshoots by 1 (2026-12-11 footage audit).
        let run = |start: i32, base: i32, perf: i32, panel: i32| {
            let mut r = Ranked { placement_read: Some(5), base_read: Some(base), base_loss: Some(base < 0), perf_read: Some(perf), rs_after_read: Some(panel), table: vec![Some(base); 8], ..Default::default() };
            r.add_rs_before_read(start);
            r.reconcile();
            (r.total, r.rs_after)
        };
        assert_eq!(run(34_894, -541, 19, 34_373), (Some(-522), Some(34_372)));
        assert_eq!(run(34_372, -435, 19, 33_957), (Some(-416), Some(33_956)));
        assert_eq!(run(34_257, -738, 44, 33_564), (Some(-694), Some(33_563)));
    }

    #[test]
    fn a_static_end_outranks_a_misleading_colour() {
        // 5th, 2026-12-11: -435 read as +435 and drawn "gain" (the red wash
        // behind it was sampled); 34,372 -> 33,957 (results) and 33,956 (next
        // lobby) only fit a loss.
        let mut r = Ranked { placement_read: Some(5), base_read: Some(435), base_loss: Some(false), perf_read: Some(19), rs_after_read: Some(33_957), rs_after_next: Some(33_956), ..Default::default() };
        r.add_rs_before_read(34_372);
        r.reconcile();
        assert_eq!((r.base, r.perf_bonus, r.total, r.rs_after), (Some(-435), Some(19), Some(-416), Some(33_956)));
        assert_eq!(r.base_read, Some(-435));
        assert!(r.check != Some(RsCheck::Conflict));
        assert!(r.note.as_deref().is_some_and(|n| n.contains("it was -435")), "{:?}", r.note);
        // The game before (22:04, also 5th): -541, same wash sampled as a gain.
        let mut p = Ranked { placement_read: Some(5), base_read: Some(541), base_loss: Some(false), perf_read: Some(19), rs_after_next: Some(34_372), ..Default::default() };
        p.add_rs_before_read(34_894);
        p.reconcile();
        assert_eq!((p.base, p.total, p.rs_after), (Some(-541), Some(-522), Some(34_372)));
        // With no static end, the colour still decides.
        let mut c = Ranked { placement_read: Some(5), base_read: Some(435), base_loss: Some(true), perf_read: Some(19), ..Default::default() };
        c.add_rs_before_read(34_372);
        c.reconcile();
        assert_eq!(c.base, Some(-435));
    }

    #[test]
    fn the_next_games_start_settles_a_lost_minus() {
        // 6th, read +995; the next game began on 33,914 = 34,909 - 995.
        let mut r = Ranked { placement_read: Some(6), base_read: Some(995), perf_read: Some(0), rs_after_next: Some(33_914), ..Default::default() };
        r.add_rs_before_read(34_909);
        r.reconcile();
        assert_eq!((r.base, r.rs_after), (Some(-995), Some(33_914)));
        // A genuine +300 at 5th: the next start is 20,300, so the sign stays.
        let mut g = Ranked { placement_read: Some(5), base_read: Some(300), perf_read: Some(0), rs_after_next: Some(20_300), ..Default::default() };
        g.add_rs_before_read(20_000);
        g.reconcile();
        assert_eq!((g.base, g.rs_after), (Some(300), Some(20_300)));
        assert!(g.note.is_none());
    }

    #[test]
    fn coverage_tolerates_small_gaps() {
        assert!(covered(&[(0, 100_000), (150_000, 400_000)], 10_000, 390_000));
        assert!(!covered(&[(0, 100_000), (300_000, 400_000)], 10_000, 390_000));
        assert!(!covered(&[], 0, 1_000_000));
    }
}
