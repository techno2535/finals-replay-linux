//! Team scorecard: the post-tournament TEAM PERFORMANCE tab (one card per
//! teammate), and a fallback built from the in-match scoreboards.
//!
//! Each card shows the player's club tag, name and level, three career totals
//! (wins, eliminations, revives) and then the tournament's eight stats; the
//! team's best value in each stat is drawn in yellow. The tab is read from
//! words with their positions: the cards stand side by side, so every number
//! goes to a card by its x and to a stat by its y, never by reading order.
//! Positions are in the reference layout (`layout.rs` maps any frame onto it
//! before the detector sees it), and are measured from the stat labels on the
//! screen, so a small offset doesn't matter.
//!
//! Readings come every second while the tab is open and animate in, so
//! `Reader` keeps the last few and reports their per-field majority.

use serde::{Deserialize, Serialize};

use crate::session::Session;
use crate::text::{name_similarity, title_case_name};
use crate::types::{OcrLine, OcrWord};

/// The tournament stats, in the order the cards list them.
pub const STATS: [&str; 8] = ["combat", "objective", "support", "elims", "assists", "deaths", "revives", "objectives"];

/// The stat whose lowest value is the best.
const LOWEST_BEST: &str = "deaths";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamSource {
    /// Read off the TEAM PERFORMANCE tab.
    #[default]
    Summary,
    /// Summed from the last scoreboard read of each round (the tab was never
    /// opened).
    Scoreboard,
}

/// The eight tournament stats of one player. `objective` is the objective
/// score, `objectives` the number of objectives.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TeamStats {
    #[serde(default)]
    pub combat: Option<i64>,
    #[serde(default)]
    pub objective: Option<i64>,
    #[serde(default)]
    pub support: Option<i64>,
    #[serde(default)]
    pub elims: Option<i64>,
    #[serde(default)]
    pub assists: Option<i64>,
    #[serde(default)]
    pub deaths: Option<i64>,
    #[serde(default)]
    pub revives: Option<i64>,
    #[serde(default)]
    pub objectives: Option<i64>,
}

impl TeamStats {
    pub fn get(&self, key: &str) -> Option<i64> {
        match key {
            "combat" => self.combat,
            "objective" => self.objective,
            "support" => self.support,
            "elims" => self.elims,
            "assists" => self.assists,
            "deaths" => self.deaths,
            "revives" => self.revives,
            "objectives" => self.objectives,
            _ => None,
        }
    }
    pub fn set(&mut self, key: &str, v: Option<i64>) {
        match key {
            "combat" => self.combat = v,
            "objective" => self.objective = v,
            "support" => self.support = v,
            "elims" => self.elims = v,
            "assists" => self.assists = v,
            "deaths" => self.deaths = v,
            "revives" => self.revives = v,
            "objectives" => self.objectives = v,
            _ => {}
        }
    }
    pub fn filled(&self) -> usize {
        STATS.iter().filter(|k| self.get(k).is_some()).count()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TeamCard {
    pub name: String,
    /// Club tag in front of the name.
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub level: Option<u32>,
    /// This is your own card (matches the configured player name).
    #[serde(default)]
    pub own: bool,
    /// Career totals shown on the card.
    #[serde(default)]
    pub wins: Option<i64>,
    #[serde(default)]
    pub career_elims: Option<i64>,
    #[serde(default)]
    pub career_revives: Option<i64>,
    pub stats: TeamStats,
    /// Stat keys in which this player has the team's best value (shown in
    /// yellow by the game).
    #[serde(default)]
    pub best: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TeamScore {
    #[serde(default)]
    pub source: TeamSource,
    pub cards: Vec<TeamCard>,
}

// ------------------------------------------------------------------ parsing

/// Where the screen's rows sit in the reference layout: the first stat row
/// (Combat Score), the distance between rows, and the name line. The career
/// rows are above the first stat row.
const ROW0: f32 = 0.637;
const PITCH: f32 = 0.0273;
const CAREER: [f32; 3] = [-0.131, -0.105, -0.079];
const NAME_Y: f32 = 0.211;
/// Stat labels as the cards print them, one per stat in `STATS` order.
const LABELS: [&str; 8] = ["COMBAT", "OBJECTIVE", "SUPPORT", "ELIMINATIONS", "ASSISTS", "DEATHS", "REVIVES", "OBJECTIVES"];

fn letters(s: &str) -> String {
    s.chars().filter(|c| c.is_alphabetic()).flat_map(|c| c.to_uppercase()).collect()
}

fn label_index(text: &str) -> Option<usize> {
    let n = letters(text);
    if n.len() < 5 {
        return None;
    }
    if let Some(i) = LABELS.iter().position(|l| *l == n) {
        return Some(i);
    }
    LABELS.iter().enumerate().map(|(i, l)| (i, name_similarity(l, &n))).filter(|(_, s)| *s >= 0.85).max_by(|a, b| a.1.total_cmp(&b.1)).map(|(i, _)| i)
}

/// A count as the cards print it ("1,764"); OCR's O and I/L for 0 and 1 are
/// forgiven, any other letter isn't a number.
fn number(text: &str) -> Option<i64> {
    let mut s = String::new();
    let mut digit = false;
    for c in text.chars() {
        match c {
            '0'..='9' => {
                s.push(c);
                digit = true;
            }
            'O' | 'o' => s.push('0'),
            'I' | 'L' | 'l' => s.push('1'),
            ',' | '.' => {}
            _ => return None,
        }
    }
    if s.is_empty() || s.len() > 9 || !(digit || text == "O") {
        return None;
    }
    s.parse().ok()
}

/// The game's yellow (best in the team): bright, green about half of red.
/// Faded cards and the red background never pass.
fn yellow(rgb: Option<[u8; 3]>) -> bool {
    rgb.is_some_and(|[r, g, b]| r >= 190 && (125..=205).contains(&g) && b <= 80 && g >= b.saturating_add(70) && r >= g.saturating_add(25))
}

fn median(v: &mut [f32]) -> f32 {
    v.sort_by(f32::total_cmp);
    v[v.len() / 2]
}

/// The tab strip is showing (it is on all three summary tabs).
pub fn tab_shown(lines: &[OcrLine]) -> bool {
    lines.iter().any(|l| l.cy() < 0.15 && letters(&l.text).contains("TEAMPERFORMANCE"))
}

/// Where the cards' tournament stat rows are, for reading them again
/// enlarged: the full-screen read drops lone digits ("5", "1").
pub const STATS_RECT: [f32; 4] = [0.26, 0.625, 0.48, 0.225];

/// Words of `extra` (a second read of part of the screen) that the first read
/// has nothing at the place of are added to it, each on a line of its own.
/// The first read stands wherever it read something.
pub fn add_missing(lines: &mut Vec<OcrLine>, extra: Vec<OcrLine>) {
    let near = |a: &OcrWord, b: &OcrWord| (a.cx() - b.cx()).abs() < 0.012 && (a.cy() - b.cy()).abs() < 0.012;
    let fresh: Vec<OcrWord> = extra.into_iter().flat_map(|l| l.words).filter(|w| !lines.iter().flat_map(|l| l.words.iter()).any(|o| near(o, w))).collect();
    lines.extend(fresh.into_iter().map(|w| OcrLine::from_words(vec![w])));
}

/// The TEAM PERFORMANCE tab's cards, left to right, or None if this isn't
/// that tab or a card couldn't be read well enough (a frame mid-animation).
pub fn parse_team_performance(lines: &[OcrLine]) -> Option<Vec<TeamCard>> {
    // The tab strip is on all three summary tabs; the stat labels in columns
    // tell this one apart from the others.
    if !tab_shown(lines) {
        return None;
    }
    let words: Vec<&OcrWord> = lines.iter().flat_map(|l| l.words.iter()).collect();
    let mut labels: Vec<(usize, &OcrWord)> = words
        .iter()
        .filter_map(|w| label_index(&w.text).map(|k| (k, *w)))
        .filter(|(k, w)| (w.y - (ROW0 + *k as f32 * PITCH)).abs() < 0.02)
        .collect();
    labels.sort_by(|a, b| a.1.x.total_cmp(&b.1.x));
    // One column of labels per card.
    let mut groups: Vec<Vec<(usize, &OcrWord)>> = Vec::new();
    for l in labels {
        match groups.last_mut() {
            Some(g) if l.1.x - g[g.len() - 1].1.x < 0.05 => g.push(l),
            _ => groups.push(vec![l]),
        }
    }
    groups.retain(|g| g.len() >= 3);
    if groups.len() < 2 {
        return None;
    }
    let mut offsets: Vec<f32> = groups.iter().flatten().map(|(k, w)| w.y - (ROW0 + *k as f32 * PITCH)).collect();
    let dy = median(&mut offsets);
    if dy.abs() > 0.02 {
        return None;
    }
    let anchors: Vec<f32> = groups.iter().map(|g| g.iter().map(|(_, w)| w.x).sum::<f32>() / g.len() as f32).collect();
    let in_col = |w: &OcrWord, a: f32| w.x >= a - 0.02 && w.x < a + 0.145;
    let near = |w: &OcrWord, y: f32| (w.y - y).abs() < 0.012;
    let row_y = |k: usize| ROW0 + dy + k as f32 * PITCH;

    let mut cards = Vec::new();
    for (gi, &a) in anchors.iter().enumerate() {
        let mut card = TeamCard::default();
        for (k, key) in STATS.iter().enumerate() {
            let value = words.iter().filter(|w| in_col(w, a) && w.x >= a + 0.05 && near(w, row_y(k))).filter_map(|w| number(&w.text).map(|n| (n, *w))).max_by(|x, y| x.1.x.total_cmp(&y.1.x));
            card.stats.set(key, value.map(|v| v.0));
            let label = groups[gi].iter().find(|(lk, _)| *lk == k).map(|(_, w)| *w);
            if yellow(value.and_then(|v| v.1.rgb)) || yellow(label.and_then(|w| w.rgb)) {
                card.best.push((*key).to_string());
            }
        }
        let career = |i: usize| {
            let y = ROW0 + dy + CAREER[i];
            words.iter().filter(|w| in_col(w, a) && w.x >= a + 0.06 && near(w, y)).filter_map(|w| number(&w.text).map(|n| (n, *w))).max_by(|x, y| x.1.x.total_cmp(&y.1.x)).map(|v| v.0)
        };
        card.wins = career(0);
        card.career_elims = career(1);
        card.career_revives = career(2);

        let ny = NAME_Y + dy;
        card.level = words
            .iter()
            .find(|w| in_col(w, a) && w.x >= a + 0.09 && w.y >= ny - 0.026 && w.y < ny - 0.004 && w.text.len() <= 3)
            .and_then(|w| number(&w.text))
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (1..=999).contains(n));
        let mut name: Vec<&&OcrWord> = words.iter().filter(|w| in_col(w, a) && w.x < a + 0.108 && w.y >= ny - 0.009 && w.y <= ny + 0.012 && letters(&w.text) != "LVL").collect();
        name.sort_by(|x, y| x.x.total_cmp(&y.x));
        // The club tag is a box before the name: it starts left of where
        // names do.
        if name.len() >= 2 && name[0].x < a + 0.006 {
            let tag: String = name.remove(0).text.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_uppercase();
            card.tag = (tag.len() >= 2).then_some(tag);
        }
        let n: String = name.iter().flat_map(|w| w.text.chars()).filter(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '#')).collect();
        if n.chars().count() < 3 || card.stats.filled() < 6 {
            return None;
        }
        card.name = n;
        cards.push(card);
    }
    // No yellow read anywhere (the cards are still fading in): the best are
    // worked out from the numbers, which is how the game picks them.
    if cards.iter().all(|c| c.best.is_empty()) {
        mark_best(&mut cards);
    }
    Some(cards)
}

/// Mark each stat's best value by the numbers: the highest, or for deaths
/// the lowest; ties all count. A stat nobody scored in has no best.
pub fn mark_best(cards: &mut [TeamCard]) {
    for c in cards.iter_mut() {
        c.best.clear();
    }
    for key in STATS {
        let vals: Vec<Option<i64>> = cards.iter().map(|c| c.stats.get(key)).collect();
        let present: Vec<i64> = vals.iter().flatten().copied().collect();
        if present.len() < 2 {
            continue;
        }
        let best = if key == LOWEST_BEST { present.iter().min() } else { present.iter().max() };
        let Some(&best) = best else { continue };
        if best == 0 && key != LOWEST_BEST {
            continue;
        }
        for (c, v) in cards.iter_mut().zip(vals) {
            if v == Some(best) {
                c.best.push(key.to_string());
            }
        }
    }
    clear_empty(cards);
}

/// A card with nothing but zeros and gaps is never highlighted.
fn clear_empty(cards: &mut [TeamCard]) {
    for c in cards.iter_mut().filter(|c| STATS.iter().all(|k| c.stats.get(k).unwrap_or(0) == 0)) {
        c.best.clear();
    }
}

// ------------------------------------------------------------------ settling

/// The most common value, the latest on a tie.
fn mode<T: Clone + PartialEq>(vals: &[T]) -> Option<T> {
    let mut pick: Option<(usize, &T)> = None;
    for v in vals {
        let n = vals.iter().filter(|x| *x == v).count();
        if pick.is_none_or(|(c, _)| n >= c) {
            pick = Some((n, v));
        }
    }
    pick.map(|(_, v)| v.clone())
}

fn same_people(a: &[TeamCard], b: &[TeamCard]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| name_similarity(&x.name, &y.name) >= 0.8)
}

/// Stat cells that were read in both and differ. A misread is a cell or two;
/// the next tournament's tab (same team, other numbers) is most of them.
fn differing_cells(a: &[TeamCard], b: &[TeamCard]) -> usize {
    a.iter().zip(b).flat_map(|(x, y)| STATS.iter().filter(move |k| matches!((x.stats.get(k), y.stats.get(k)), (Some(p), Some(q)) if p != q))).count()
}

/// More differing cells than this is another screen, not a misread.
const NEW_SCREEN_CELLS: usize = 4;

/// Collects the readings of the tab while it's open and reports their
/// per-field majority whenever it changes. Highlights count when half the
/// readings have them (the first frames are still fading in).
#[derive(Debug, Default)]
pub struct Reader {
    reads: Vec<(i64, Vec<TeamCard>)>,
    sent: Option<Vec<TeamCard>>,
}

const READS_KEPT: usize = 16;
const READ_GAP_MS: i64 = 30_000;

impl Reader {
    pub fn feed(&mut self, t: i64, lines: &[OcrLine]) -> Option<Vec<TeamCard>> {
        let cards = parse_team_performance(lines)?;
        if self.reads.last().is_some_and(|(pt, prev)| t - pt > READ_GAP_MS || !same_people(prev, &cards) || differing_cells(prev, &cards) > NEW_SCREEN_CELLS) {
            self.reads.clear();
            self.sent = None;
        }
        self.reads.push((t, cards));
        if self.reads.len() > READS_KEPT {
            self.reads.remove(0);
        }
        if self.reads.len() < 2 {
            return None;
        }
        let merged = self.consensus();
        if self.sent.as_ref() == Some(&merged) {
            return None;
        }
        self.sent = Some(merged.clone());
        Some(merged)
    }

    /// The readings' majority as last reported, if any was.
    pub fn settled(&self) -> Option<&[TeamCard]> {
        self.sent.as_deref()
    }

    /// When the tab was last seen.
    pub fn last_read_ms(&self) -> Option<i64> {
        self.reads.last().map(|(t, _)| *t)
    }

    fn consensus(&self) -> Vec<TeamCard> {
        let n = self.reads.len();
        let latest = &self.reads[n - 1].1;
        let mut cards: Vec<TeamCard> = (0..latest.len())
            .map(|i| {
                let of: Vec<&TeamCard> = self.reads.iter().map(|(_, r)| &r[i]).collect();
                let opt = |f: &dyn Fn(&TeamCard) -> Option<i64>| mode(&of.iter().filter_map(|c| f(c)).collect::<Vec<_>>());
                let mut c = TeamCard { name: mode(&of.iter().map(|c| c.name.clone()).collect::<Vec<_>>()).unwrap_or_default(), ..Default::default() };
                c.tag = mode(&of.iter().filter_map(|c| c.tag.clone()).collect::<Vec<_>>());
                c.level = mode(&of.iter().filter_map(|c| c.level).collect::<Vec<_>>());
                c.wins = opt(&|c| c.wins);
                c.career_elims = opt(&|c| c.career_elims);
                c.career_revives = opt(&|c| c.career_revives);
                for key in STATS {
                    c.stats.set(key, opt(&|c| c.stats.get(key)));
                    if of.iter().filter(|c| c.best.iter().any(|b| b == key)).count() * 2 >= n {
                        c.best.push(key.to_string());
                    }
                }
                c
            })
            .collect();
        settle_best(&mut cards);
        same_club(&mut cards);
        cards
    }
}

/// A club tag misread on one card (ABCDE, ABCDI) takes the spelling most
/// cards read, when it is close to it.
fn same_club(cards: &mut [TeamCard]) {
    let tags: Vec<String> = cards.iter().filter_map(|c| c.tag.clone()).collect();
    if let Some(top) = mode(&tags).filter(|t| tags.iter().filter(|x| *x == t).count() >= 2) {
        for c in cards.iter_mut() {
            if c.tag.as_deref().is_some_and(|t| t != top && name_similarity(t, &top) >= 0.6) {
                c.tag = Some(top.clone());
            }
        }
    }
}

/// Where every card has a stat, the best is picked by the numbers (the
/// highlight follows them, and a faded yellow can be missed); where a value
/// wasn't read, the colours stand.
fn settle_best(cards: &mut [TeamCard]) {
    for key in STATS {
        if cards.iter().any(|c| c.stats.get(key).is_none()) {
            // A value wasn't read: the colours can only speak for the cards
            // the numbers can't rule out.
            let present: Vec<i64> = cards.iter().filter_map(|c| c.stats.get(key)).collect();
            let top = if key == LOWEST_BEST { present.iter().min() } else { present.iter().max() }.copied();
            for c in cards.iter_mut() {
                let ruled_out = c.stats.get(key).is_some_and(|v| Some(v) != top);
                if ruled_out {
                    c.best.retain(|b| b != key);
                }
            }
            continue;
        }
        let mut by_numbers = cards.to_vec();
        mark_best(&mut by_numbers);
        for (c, n) in cards.iter_mut().zip(&by_numbers) {
            c.best.retain(|b| b != key);
            if n.best.iter().any(|b| b == key) {
                c.best.push(key.to_string());
            }
        }
    }
    clear_empty(cards);
    // Keep the stats' order.
    for c in cards.iter_mut() {
        c.best.sort_by_key(|b| STATS.iter().position(|k| k == b));
    }
}


// ------------------------------------------------------------------ session

/// Names this game's own team is known by: the lobby's players on your team
/// (their settled spelling and every alias) and the configured player name.
fn known_names(s: &Session) -> Vec<(String, Vec<String>, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
    for m in &s.matches {
        for p in m.lobby.players.iter().filter(|p| p.team.as_deref() == Some(crate::lobby::OWN_SLOT)) {
            if !out.iter().any(|(n, ..)| n == &p.name) {
                out.push((p.name.clone(), p.aliases.clone(), p.tags.clone()));
            }
        }
    }
    out
}

/// Put the read names on the names the game already knows (scoreboard,
/// killfeed: casing and spelling settled over many reads), find your own card
/// by the configured player name, and fall back to title case for a name
/// nothing else has seen.
pub fn snap_names(s: &Session, cards: &mut [TeamCard]) {
    let known = known_names(s);
    let sim = |a: &str, b: &str| name_similarity(a, b);
    for c in cards.iter_mut() {
        // A tag read as part of the name ("ABCDEPLAYER_TWO").
        if let Some(t) = c.tag.as_deref().filter(|t| c.name.chars().count() >= t.chars().count() + 3) {
            let head: String = c.name.chars().take(t.chars().count()).collect();
            if name_similarity(&head, t) >= 0.8 {
                c.name = c.name.chars().skip(t.chars().count()).collect();
            }
        }
        let best = known.iter().map(|(n, al, tags)| (n, tags, std::iter::once(n).chain(al.iter()).map(|a| sim(a, &c.name)).fold(0.0f32, f32::max))).filter(|(.., v)| *v >= 0.75).max_by(|a, b| a.2.total_cmp(&b.2));
        c.name = match best {
            Some((n, tags, _)) => {
                // The tag read on the scoreboards, settled over many reads.
                if let Some(t) = c.tag.as_deref().and_then(|t| tags.iter().find(|k| name_similarity(k, t) >= 0.6)) {
                    c.tag = Some(t.clone());
                }
                n.clone()
            }
            None => title_case_name(&c.name.to_uppercase()),
        };
        c.own = false;
    }
    let me = cards.iter().enumerate().map(|(i, c)| (i, sim(&c.name, &s.player_name))).filter(|(_, v)| *v >= 0.78 && !s.player_name.is_empty()).max_by(|a, b| a.1.total_cmp(&b.1));
    if let Some((i, _)) = me {
        cards[i].own = true;
        cards[i].name = s.player_name.clone();
    }
}

/// A reading of the tab, onto a game. Replaces an earlier one.
pub fn apply(s: &mut Session, read: &[TeamCard]) -> bool {
    if read.is_empty() || s.matches.is_empty() {
        return false;
    }
    let mut cards = read.to_vec();
    snap_names(s, &mut cards);
    s.team = Some(TeamScore { source: TeamSource::Summary, cards });
    true
}

/// Your team from the in-match scoreboards: each round's last read of every
/// teammate's row, summed over the rounds. Has no objectives count (the
/// scoreboard doesn't show it) and no levels. None with fewer than two
/// players read.
pub fn from_scoreboards(s: &Session) -> Option<TeamScore> {
    // Per card: rounds the player was read in, and per stat the rounds it was
    // read in (a stat missing from a round would make the sum too low).
    let mut cards: Vec<(TeamCard, usize, [usize; 7])> = Vec::new();
    for m in &s.matches {
        for p in m.lobby.players.iter().filter(|p| p.team.as_deref() == Some(crate::lobby::OWN_SLOT)) {
            let Some(st) = p.stats.as_ref().filter(|st| st.core_count() > 0) else { continue };
            let i = match cards.iter().position(|(c, ..)| std::iter::once(&p.name).chain(p.aliases.iter()).any(|a| name_similarity(a, &c.name) >= 0.8)) {
                Some(i) => i,
                None => {
                    cards.push((TeamCard { name: p.name.clone(), tag: p.tags.first().cloned(), ..Default::default() }, 0, [0; 7]));
                    cards.len() - 1
                }
            };
            let (c, rounds, seen) = &mut cards[i];
            c.own |= p.is_player;
            *rounds += 1;
            for (j, (key, v)) in [("combat", st.combat), ("objective", st.objective), ("support", st.support), ("elims", st.elims), ("assists", st.assists), ("deaths", st.deaths), ("revives", st.revives)].into_iter().enumerate() {
                if let Some(v) = v {
                    c.stats.set(key, Some(c.stats.get(key).unwrap_or(0) + v));
                    seen[j] += 1;
                }
            }
        }
    }
    let mut cards: Vec<TeamCard> = cards
        .into_iter()
        .map(|(mut c, rounds, seen)| {
            for (j, key) in STATS.iter().take(7).enumerate() {
                if seen[j] < rounds {
                    c.stats.set(key, None);
                }
            }
            c
        })
        .collect();
    if cards.len() < 2 {
        return None;
    }
    cards.sort_by_key(|c| !c.own);
    mark_best(&mut cards);
    Some(TeamScore { source: TeamSource::Scoreboard, cards })
}

/// A saved report's JSON with the team block added and nothing else touched
/// (the file keeps its layout and every field, including ones this build
/// doesn't know). Errors if the text isn't a JSON object or has a team
/// field already.
pub fn patch_json(raw: &str, team: &TeamScore) -> anyhow::Result<String> {
    let v: serde_json::Value = serde_json::from_str(raw)?;
    let obj = v.as_object().ok_or_else(|| anyhow::anyhow!("not a JSON object"))?;
    anyhow::ensure!(!obj.contains_key("team"), "the report already has a team field");
    let end = raw.rfind('}').ok_or_else(|| anyhow::anyhow!("not a JSON object"))?;
    let nl = if raw[..end].ends_with('\n') { "\n" } else { "" };
    Ok(format!("{},\"team\":{}{nl}{}", raw[..end].trim_end(), serde_json::to_string(team)?, &raw[end..]))
}

/// Called after a report is worked out: names are put on the settled
/// spellings again, and a game whose tab was never read gets the scoreboard
/// version.
pub fn refresh(s: &mut Session) {
    match s.team.take() {
        Some(mut t) if t.source == TeamSource::Summary => {
            snap_names(s, &mut t.cards);
            s.team = Some(t);
        }
        _ => s.team = from_scoreboards(s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lobby::{LobbyPlayer, OWN_SLOT};
    use crate::types::ScoreRow;

    /// Lines of two real TEAM PERFORMANCE frames of the same tournament
    /// (diagnostics 2026-12-11_22-04-27: t=1797045341157 and t=1797046139020),
    /// player names replaced.
    fn frames() -> Vec<Vec<OcrLine>> {
        serde_json::from_str(include_str!("team_fixtures.json")).expect("fixture")
    }

    fn stats(c: &TeamCard) -> [Option<i64>; 8] {
        STATS.map(|k| c.stats.get(k))
    }

    #[test]
    fn reads_every_card_of_the_tab() {
        let cards = parse_team_performance(&frames()[0]).expect("tab");
        assert_eq!(cards.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["PLAYERTWO", "PLAYER_ONE1", "PLAYERTHREE"]);
        assert_eq!(stats(&cards[0]), [1764, 1700, 1559, 1, 1, 6, 0, 5].map(Some));
        // The frame's OCR dropped three lone digits (the user's revives 1, the
        // right card's revives 2 and objectives 5); a missing one stays None.
        assert_eq!(stats(&cards[1]), [Some(4018), Some(3200), Some(1140), Some(6), Some(2), Some(6), None, Some(5)]);
        assert_eq!(stats(&cards[2]), [Some(3035), Some(1700), Some(571), Some(5), Some(3), Some(7), None, None]);
        assert_eq!(cards.iter().map(|c| c.level).collect::<Vec<_>>(), [Some(115), Some(125), Some(105)]);
        assert_eq!(cards.iter().map(|c| c.tag.as_deref()).collect::<Vec<_>>(), [Some("ABCDE"), Some("ABCDE"), Some("ABCDE")]);
        assert_eq!((cards[0].wins, cards[0].career_elims, cards[0].career_revives), (Some(852), Some(7463), Some(3011)));
        assert_eq!((cards[1].wins, cards[1].career_elims, cards[1].career_revives), (Some(1063), Some(13344), Some(3199)));
        assert_eq!((cards[2].wins, cards[2].career_elims, cards[2].career_revives), (Some(1019), Some(10792), Some(3485)));
    }

    #[test]
    fn best_values_are_the_yellow_ones() {
        let cards = parse_team_performance(&frames()[0]).expect("tab");
        assert_eq!(cards[0].best, ["support", "deaths", "objectives"]);
        assert_eq!(cards[1].best, ["combat", "objective", "elims", "deaths", "objectives"]);
        assert_eq!(cards[2].best, ["assists", "revives", "objectives"]);
    }

    /// The game's own picks on that screen, from the numbers alone: highest
    /// of each stat, lowest deaths, ties all.
    #[test]
    fn best_by_the_numbers_is_what_the_game_highlights() {
        let mk = |v: [i64; 8]| {
            let mut c = TeamCard::default();
            for (k, n) in STATS.iter().zip(v) {
                c.stats.set(k, Some(n));
            }
            c
        };
        let mut cards = vec![mk([1764, 1700, 1559, 1, 1, 6, 0, 5]), mk([4018, 3200, 1140, 6, 2, 6, 1, 5]), mk([3035, 1700, 571, 5, 3, 7, 2, 5])];
        mark_best(&mut cards);
        assert_eq!(cards[0].best, ["support", "deaths", "objectives"]);
        assert_eq!(cards[1].best, ["combat", "objective", "elims", "deaths", "objectives"]);
        assert_eq!(cards[2].best, ["assists", "revives", "objectives"]);
    }

    #[test]
    fn a_second_game_reads_too() {
        let cards = parse_team_performance(&frames()[1]).expect("tab");
        assert_eq!(stats(&cards[0]), [3576, 1250, 1483, 5, 1, 7, 0, 3].map(Some));
        assert_eq!(stats(&cards[1]), [6722, 1500, 1331, 10, 2, 4, 2, 3].map(Some));
        // This frame lost two of the right card's values; their yellow labels
        // still say it has the best of them.
        assert_eq!(stats(&cards[2]), [Some(3415), Some(2250), Some(2533), Some(3), Some(5), Some(5), None, None]);
        assert_eq!(cards[0].best, ["objectives"]);
        assert_eq!(cards[1].best, ["combat", "elims", "deaths", "revives", "objectives"]);
        assert_eq!(cards[2].best, ["objective", "support", "assists", "revives", "objectives"]);
    }

    #[test]
    fn other_screens_are_not_the_tab() {
        let mut f = frames()[0].clone();
        // Another summary tab: the tab strip but no stat labels.
        f.retain(|l| l.cy() < 0.15 || l.cy() > 0.9);
        assert!(parse_team_performance(&f).is_none());
        // Labels without the tab strip (a scoreboard, the overview).
        let mut g = frames()[0].clone();
        g.retain(|l| !l.text.contains("PERFORMANCE"));
        assert!(parse_team_performance(&g).is_none());
        assert!(parse_team_performance(&[]).is_none());
    }

    #[test]
    fn a_card_with_numbers_dropped_waits_for_a_better_frame() {
        let mut f = frames()[0].clone();
        // The middle column's values lost to the fade.
        f.retain(|l| !(l.words.len() == 1 && l.words[0].x > 0.52 && l.words[0].x < 0.57 && l.cy() > 0.62 && l.cy() < 0.85));
        assert!(parse_team_performance(&f).is_none());
    }

    #[test]
    fn numbers_do_not_cross_between_cards() {
        // Every value comes from its own column even when the lines are
        // regrouped across the cards (one line per row, as some reads do).
        let f = frames()[0].clone();
        let mut rows: Vec<OcrLine> = Vec::new();
        for l in f {
            match rows.iter_mut().find(|r| (r.cy() - l.cy()).abs() < 0.004) {
                Some(r) => {
                    r.words.extend(l.words);
                    r.words.sort_by(|a, b| a.x.total_cmp(&b.x));
                    *r = OcrLine::from_words(std::mem::take(&mut r.words));
                }
                None => rows.push(l),
            }
        }
        let cards = parse_team_performance(&rows).expect("tab");
        assert_eq!(stats(&cards[1]), [Some(4018), Some(3200), Some(1140), Some(6), Some(2), Some(6), None, Some(5)]);
        assert_eq!(stats(&cards[2]), [Some(3035), Some(1700), Some(571), Some(5), Some(3), Some(7), None, None]);
    }

    #[test]
    fn the_reader_settles_on_the_majority() {
        let f = frames();
        let mut r = Reader::default();
        assert!(r.feed(1_000, &f[0]).is_none(), "one read isn't settled");
        // A frame with one value misread: the other reads win.
        let mut bad = f[0].clone();
        for l in &mut bad {
            for w in &mut l.words {
                if w.text == "4,018" {
                    w.text = "4,016".into();
                }
            }
        }
        let first = r.feed(2_000, &f[0]).expect("two reads");
        assert_eq!(first[1].stats.combat, Some(4018));
        assert!(r.feed(3_000, &bad).is_none(), "the majority didn't change");
        assert!(r.feed(4_000, &f[0]).is_none());
        // Another game's tab starts over.
        assert!(r.feed(5_000, &f[1]).is_none());
        let second = r.feed(6_000, &f[1]).expect("settled");
        assert_eq!(second[0].stats.combat, Some(3576));
    }

    fn blank_match() -> crate::session::Match {
        crate::session::Match {
            index: 1,
            label: "Match 1".into(),
            started_ms: 0,
            ended_ms: Some(600_000),
            end_kind: None,
            end_text: None,
            events: vec![],
            scoreboards: vec![],
            stats: Default::default(),
            kills: vec![],
            roster_reads: vec![],
            chat: vec![],
            own_wipes: vec![],
            lobby: Default::default(),
            map: None,
        }
    }

    fn player(name: &str, team: &str, is_player: bool, st: Option<ScoreRow>) -> LobbyPlayer {
        LobbyPlayer { name: name.into(), team: Some(team.into()), stats: st, is_player, confirmed: true, ..Default::default() }
    }
    fn row(e: i64, a: i64, d: i64, r: i64, c: i64, s: i64, o: i64) -> ScoreRow {
        ScoreRow { elims: Some(e), assists: Some(a), deaths: Some(d), revives: Some(r), combat: Some(c), support: Some(s), objective: Some(o), team_cash: None }
    }

    #[test]
    fn names_snap_to_the_ones_the_game_knows() {
        let mut s = Session::new(0, "Player_One1");
        let mut m = blank_match();
        m.lobby.players = vec![player("Player_One1", OWN_SLOT, true, None), player("PlayerTwo", OWN_SLOT, false, None), player("Stranger", "red", false, None)];
        m.lobby.players[0].tags = vec!["ABCDE".into()];
        s.matches.push(m);
        let mut cards = parse_team_performance(&frames()[0]).expect("tab");
        // OCR read the digit as a letter.
        cards[1].name = "PLAYER_ONEI".into();
        cards[1].tag = Some("ABCDI".into());
        cards[2].name = "ABCDEPLAYERTHREE".into();
        cards[2].tag = Some("ABCDE".into());
        assert!(apply(&mut s, &cards));
        let t = s.team.as_ref().expect("team");
        assert_eq!(t.source, TeamSource::Summary);
        assert_eq!(t.cards.iter().map(|c| (c.name.as_str(), c.own)).collect::<Vec<_>>(), [("PlayerTwo", false), ("Player_One1", true), ("Playerthree", false)]);
        assert_eq!(t.cards[1].tag.as_deref(), Some("ABCDE"));
    }

    #[test]
    fn best_follows_the_numbers_and_colours_only_fill_gaps() {
        let mk = |v: [Option<i64>; 8], best: &[&str]| TeamCard { stats: { let mut s = TeamStats::default(); for (k, n) in STATS.iter().zip(v) { s.set(k, n); } s }, best: best.iter().map(|b| b.to_string()).collect(), ..Default::default() };
        let z = [Some(0); 8];
        // The reported case: a zero card and a 12,345 card beside yours.
        let mut cards = vec![mk(z, &["deaths"]), mk([Some(4018), Some(3200), Some(1140), Some(6), Some(2), Some(6), Some(1), None], &["combat", "objective", "elims"]), mk([Some(12345), Some(10200), Some(9800), Some(0), Some(0), Some(0), Some(0), None], &["combat"])];
        mark_best(&mut cards);
        assert!(cards[0].best.is_empty(), "an all-zero card is never highlighted");
        assert_eq!(cards[1].best, ["elims", "assists", "revives"]);
        assert_eq!(cards[2].best, ["combat", "objective", "support", "deaths"]);
    }

    #[test]
    fn a_missing_value_leaves_the_decision_to_the_colours() {
        let mk = |combat: Option<i64>, best: &[&str]| TeamCard { stats: TeamStats { combat, elims: Some(1), ..Default::default() }, best: best.iter().map(|b| b.to_string()).collect(), ..Default::default() };
        // One value unread: yellow on the unread card stands; yellow on a card
        // whose number is below another's is dropped.
        let mut cards = vec![mk(Some(500), &["combat"]), mk(Some(900), &["combat"]), mk(None, &["combat"])];
        settle_best(&mut cards);
        assert_eq!(cards.iter().map(|c| c.best.iter().any(|b| b == "combat")).collect::<Vec<_>>(), [false, true, true]);
    }

    #[test]
    fn a_saved_report_gets_only_the_team_block() {
        let team = TeamScore { source: TeamSource::Summary, cards: parse_team_performance(&frames()[0]).expect("tab") };
        let raw = "{\n  \"id\": \"x\",\n  \"rs_manual\": 12,\n  \"extra\": {\"k\": [1, 2]}\n}\n";
        let out = patch_json(raw, &team).expect("patched");
        let (a, b): (serde_json::Value, serde_json::Value) = (serde_json::from_str(raw).expect("old"), serde_json::from_str(&out).expect("new"));
        let mut b2 = b.clone();
        assert_eq!(b2.as_object_mut().and_then(|o| o.remove("team")).expect("team"), serde_json::to_value(&team).expect("value"));
        assert_eq!(a, b2);
        assert!(out.starts_with("{\n  \"id\": \"x\""), "{out}");
        assert!(patch_json(&out, &team).is_err(), "never twice");
        assert!(patch_json("[]", &team).is_err());
    }

    #[test]
    fn scoreboards_make_the_team_when_the_tab_was_never_opened() {
        let mut s = Session::new(0, "Me");
        for k in 0..2 {
            let mut m = blank_match();
            m.lobby.players = vec![
                player("Me", OWN_SLOT, true, Some(row(3, 1, 2, 0, 1000, 200, 400))),
                player("Mate", OWN_SLOT, false, Some(row(1 + k, 2, 4, 1, 800, 600, 100))),
                player("Other", "red", false, Some(row(9, 9, 9, 9, 9, 9, 9))),
                player("Gone", OWN_SLOT, false, None),
            ];
            s.matches.push(m);
        }
        refresh(&mut s);
        let t = s.team.clone().expect("team");
        assert_eq!(t.source, TeamSource::Scoreboard);
        assert_eq!(t.cards.len(), 2);
        assert!(t.cards[0].own);
        assert_eq!(stats(&t.cards[0]), [Some(2000), Some(800), Some(400), Some(6), Some(2), Some(4), Some(0), None]);
        assert_eq!(t.cards[1].stats.elims, Some(3));
        assert_eq!(t.cards[0].best, ["combat", "objective", "elims", "deaths"]);
        // A read tab beats it and survives a rebuild.
        let cards = parse_team_performance(&frames()[0]).expect("tab");
        assert!(apply(&mut s, &cards));
        refresh(&mut s);
        assert_eq!(s.team.as_ref().expect("team").source, TeamSource::Summary);
        // An old report without the field still loads.
        let j = serde_json::to_string(&s).expect("json").replace("\"team\"", "\"team_x\"");
        let old: Session = serde_json::from_str(&j).expect("old report");
        assert!(old.team.is_none());
    }
}
