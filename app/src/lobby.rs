//! The lobby model: who is in the match, on which team, and what happened
//! between teams (kills, revives, wipes, leavers, joiners).
//!
//! Everything here is *derived* from raw reads stored on the match (killfeed
//! entries, scoreboard rosters, chat lines, own-team wipe banners) and rebuilt
//! from scratch on every update. So a name misread in a messy killfeed early
//! on is corrected as soon as a clean scoreboard read arrives, and the final
//! rebuild at the end of the match uses everything that was seen.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::session::{EventKind, Match};
use crate::text::{fold_confusables, hsv, name_similarity, norm_alnum, strip_tag_fuzzy};
use crate::types::ScoreRow;

/// A killfeed entry as read, plus fields resolved against the lobby.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct KillRec {
    pub t_ms: i64,
    pub killer_raw: String,
    pub victim_raw: String,
    #[serde(default)]
    pub killer_rgb: Option<[u8; 3]>,
    #[serde(default)]
    pub victim_rgb: Option<[u8; 3]>,
    /// Same team colour on both sides: a revive, not a kill.
    #[serde(default)]
    pub revive: bool,
    /// Read as a second identical row while the first was still on screen:
    /// a real repeat (an instant revive and the same kill again), never a re-read.
    #[serde(default)]
    pub second: bool,
    // ---- derived
    #[serde(default)]
    pub killer: Option<String>,
    #[serde(default)]
    pub victim: Option<String>,
    #[serde(default)]
    pub killer_team: Option<String>,
    #[serde(default)]
    pub victim_team: Option<String>,
    /// Your team was the killer or the victim.
    #[serde(default)]
    pub team_involved: bool,
    /// You were the killer or the victim.
    #[serde(default)]
    pub player_involved: bool,
    /// A "TEAM > TEAM" wipe announcement rather than a player kill.
    #[serde(default)]
    pub team_wipe: bool,
    /// The victim eliminated themselves (killfeed row with no killer).
    #[serde(default)]
    pub self_kill: bool,
    /// A revive of someone who eliminated themselves: shown, but the game
    /// doesn't credit the reviver.
    #[serde(default)]
    pub no_credit: bool,
    /// Duplicate read of another entry (e.g. a club tag read as the name).
    #[serde(default)]
    pub duplicate: bool,
}

/// One player row from a scoreboard read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RosterRow {
    pub name: String,
    /// Row background colour (team colour); None for your own white row.
    pub rgb: Option<[u8; 3]>,
    /// This is your highlighted row.
    pub own: bool,
    pub stats: ScoreRow,
    /// Build letter shown in front of the name: 'L', 'M' or 'H' (a skull
    /// replaces it while the player is dead).
    #[serde(default)]
    pub build: Option<char>,
    /// Club tag in the box before the name ("FFOLK"), if read.
    #[serde(default)]
    pub tag: Option<String>,
    /// Ranked score shown in front of the name (ranked only).
    #[serde(default)]
    pub rs: Option<i32>,
    /// Read cell by cell (`detector::parse_rows`): every number is in its own
    /// column, whatever the board.
    #[serde(default)]
    pub cells: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RosterTeam {
    pub name: Option<String>,
    pub rgb: Option<[u8; 3]>,
    pub cash: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RosterRead {
    pub t_ms: i64,
    pub rows: Vec<RosterRow>,
    #[serde(default)]
    pub teams: Vec<RosterTeam>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    Left,
    Joined,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRec {
    pub t_ms: i64,
    pub kind: ChatKind,
    pub name_raw: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LobbyPlayer {
    pub name: String,
    pub team: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    #[serde(default)]
    pub joined_ms: Option<i64>,
    #[serde(default)]
    pub left_ms: Option<i64>,
    /// Latest scoreboard stats for this player.
    #[serde(default)]
    pub stats: Option<ScoreRow>,
    /// Seen on at least one scoreboard (high-confidence name).
    pub confirmed: bool,
    pub is_player: bool,
    /// Build (L/M/H), the letter read most often on the scoreboard.
    #[serde(default)]
    pub build: Option<char>,
    /// Club tag(s) read in front of the name. A killfeed side read as just
    /// the tag ("FFOLK") still identifies the player.
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LobbyTeam {
    pub slot: String,
    pub rgb: [u8; 3],
    pub own: bool,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cash: Option<i64>,
    pub players: Vec<String>,
    pub wipes: u32,
    pub kills: u32,
    pub deaths: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LobbyEventKind {
    Wipe,
    Left,
    Joined,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LobbyEvent {
    pub t_ms: i64,
    pub kind: LobbyEventKind,
    pub team: Option<String>,
    #[serde(default)]
    pub player: Option<String>,
    /// For wipes: the team that finished it.
    #[serde(default)]
    pub by_team: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Lobby {
    pub players: Vec<LobbyPlayer>,
    pub teams: Vec<LobbyTeam>,
    pub events: Vec<LobbyEvent>,
    /// Number of teams in the match (3 for Quick Cash, 4 for Cashout/Ranked).
    pub team_count: usize,
}

/// Team slots as the game colours them. Your team is always blue.
pub const OWN_SLOT: &str = "blue";

/// Fallback colours measured from 1080p captures (used until the screen gives
/// better ones). Purple only appears in 4-team modes.
pub fn default_colour(slot: &str) -> [u8; 3] {
    match slot {
        "blue" => [26, 140, 185],
        "orange" => [211, 116, 28],
        "pink" => [208, 58, 150],
        "purple" => [140, 82, 214],
        _ => [150, 150, 150],
    }
}

/// Classify a team colour by hue.
pub fn slot_for(rgb: [u8; 3]) -> Option<&'static str> {
    let (h, s, v) = hsv(rgb);
    if s < 0.3 || v < 0.3 {
        return None;
    }
    Some(match h {
        h if (170.0..=245.0).contains(&h) => "blue",
        h if (10.0..=55.0).contains(&h) => "orange",
        h if (245.0..=290.0).contains(&h) => "purple",
        h if h >= 290.0 || h < 10.0 => "pink",
        _ => return None,
    })
}

const DEAD_MS: i64 = 25_000;

struct Builder {
    players: Vec<LobbyPlayer>,
    votes: Vec<BTreeMap<String, f32>>,
    variants: Vec<BTreeMap<String, (f32, bool)>>, // name -> (weight, from scoreboard)
}

impl Builder {
    fn find(&self, name: &str, min: f32, exclude: &[usize]) -> Option<usize> {
        self.find_sim(name, min, exclude).map(|b| b.0)
    }

    fn find_sim(&self, name: &str, min: f32, exclude: &[usize]) -> Option<(usize, f32)> {
        let mut best: Option<(usize, f32)> = None;
        for (i, p) in self.players.iter().enumerate().filter(|(i, _)| !exclude.contains(i)) {
            for a in std::iter::once(&p.name).chain(p.aliases.iter()) {
                let s = name_similarity(a, name);
                if s >= min && best.map(|b| s > b.1).unwrap_or(true) {
                    best = Some((i, s));
                }
            }
        }
        best
    }

    fn add(&mut self, name: &str, slot: Option<&str>, weight: f32, scoreboard: bool, t: i64, create: bool) -> Option<usize> {
        self.add_except(name, slot, weight, scoreboard, t, create, &[])
    }

    /// `exclude`: players this name can't be (others on the same scoreboard).
    #[allow(clippy::too_many_arguments)]
    fn add_except(&mut self, name: &str, slot: Option<&str>, weight: f32, scoreboard: bool, t: i64, create: bool, exclude: &[usize]) -> Option<usize> {
        let name = clean_min(name, if scoreboard { 2 } else { 3 })?;
        let min = if scoreboard { 0.72 } else { 0.6 };
        // A killfeed name in a team's colour is someone on that team: never
        // an alias of a player the board puts on another ("StepBr0_im_stuck"
        // in purple isn't blue Roxas, however a junk alias of his reads).
        let other_team: Vec<usize> = match slot.filter(|_| !scoreboard) {
            Some(s) => (0..self.players.len())
                .filter(|&i| self.votes[i].iter().max_by(|a, b| a.1.partial_cmp(b.1).unwrap()).is_some_and(|(k, _)| k != s))
                .collect(),
            None => Vec::new(),
        };
        let exclude: Vec<usize> = exclude.iter().copied().chain(other_team).collect();
        let exclude = exclude.as_slice();
        // Ranked summary rows lead with RS and a club tag ("29204 510P
        // FISHCAKES"): failing the whole read, try it without leading words.
        let words: Vec<&str> = name.split_whitespace().collect();
        let mut name = name.clone();
        let found = self.find(&name, min, exclude).or_else(|| {
            // The best fit of the shorter readings, not the first: "30,5N
            // BREEV SQUIRTNEY_SPEARS" is Squirtney, not a "BREEN" read once.
            let (s, i, _) = (1..words.len())
                .map(|k| words[k..].join(" "))
                .filter(|s| s.chars().filter(|c| c.is_alphanumeric()).count() >= 5)
                .filter_map(|s| self.find_sim(&s, min, exclude).map(|(i, sim)| (s, i, sim)))
                .max_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))?;
            // Keep the name as the part that matched, not the RS and tag.
            name = s;
            Some(i)
        });
        let idx = match found {
            Some(i) => i,
            None if create => {
                self.players.push(LobbyPlayer { name: name.clone(), first_seen_ms: t, last_seen_ms: t, ..Default::default() });
                self.votes.push(BTreeMap::new());
                self.variants.push(BTreeMap::new());
                self.players.len() - 1
            }
            None => return None,
        };
        let p = &mut self.players[idx];
        p.first_seen_ms = p.first_seen_ms.min(t);
        p.last_seen_ms = p.last_seen_ms.max(t);
        p.confirmed |= scoreboard;
        if !p.aliases.contains(&name) {
            p.aliases.push(name.clone());
        }
        let v = self.variants[idx].entry(name).or_insert((0.0, false));
        v.0 += weight;
        v.1 |= scoreboard;
        if let Some(s) = slot {
            *self.votes[idx].entry(s.to_string()).or_insert(0.0) += weight;
        }
        Some(idx)
    }
}

/// A name cell holding only a player's "#1234" discriminator, misread
/// ("OT*2128", "T2982"): digits, at most two letters.
fn discriminator_only(name: &str) -> bool {
    let digits = name.chars().filter(|c| c.is_ascii_digit()).count();
    let letters = name.chars().filter(|c| c.is_alphabetic()).count();
    (3..=5).contains(&digits) && letters <= 2
}

/// The board cuts a name short where its tag starts ("FRODO" and
/// "OT*2128" for FRODO_O#2128): a killfeed spelling that is the chosen one
/// plus up to three more characters, read at least twice and at least as
/// often, is the whole name.
fn longer_ending<'a>(name: &str, reads: impl Iterator<Item = (&'a str, f32)>) -> String {
    let reads: Vec<(&str, f32)> = reads.collect();
    let w = |n: &str| reads.iter().filter(|(k, _)| *k == n).map(|(_, w)| *w).sum::<f32>();
    let up = name.to_uppercase();
    reads
        .iter()
        .filter(|(k, wk)| {
            let extra = k.chars().count().saturating_sub(name.chars().count());
            (1..=3).contains(&extra) && k.to_uppercase().starts_with(&up) && *wk >= 2.0 && *wk >= w(name) && k.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
        })
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
        .map(|(k, _)| k.to_string())
        .unwrap_or_else(|| name.to_string())
}

/// Capital I and lowercase l are one glyph in the killfeed; the board's
/// capitals can tell them apart, though it misreads both ways. Board reads of
/// the same spelling vote at each such letter: "Humbug_DinkIage" against
/// HUMBUG_DINKLAGE is Humbug_Dinklage.
/// The game's team names, from the built-in HUD profile.
fn official_team_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| crate::hud::HudProfile::default_profile().def.rules.team_names)
}

/// A board name that is just a club tag in its box: opening and closing
/// brackets (OCR swaps the kinds and adds a stray mark: "(CFIJ$]", "[LRG]")
/// around 2-6 letters or digits, nothing else. Gives the tag.
pub(crate) fn tag_box_only(name: &str) -> Option<String> {
    let t = name.trim();
    let open = t.chars().next().is_some_and(|c| matches!(c, '[' | '(' | '{'));
    let close = t.chars().last().is_some_and(|c| matches!(c, ']' | ')' | '}'));
    if !open || !close || t.contains(' ') {
        return None;
    }
    let inner = norm_alnum(t);
    (2..=6).contains(&inner.chars().count()).then_some(inner)
}

fn settle_i_l<'a>(kf: &str, boards: impl Iterator<Item = (&'a str, f32)>) -> String {
    let k: Vec<char> = kf.chars().collect();
    let ambiguous = |c: char| matches!(c, 'I' | 'l' | '|');
    let mut votes = vec![(0.0f32, 0.0f32); k.len()];
    for (sb, w) in boards {
        let b: Vec<char> = sb.chars().collect();
        if b.len() != k.len() {
            continue;
        }
        let aligned = k.iter().zip(&b).all(|(&x, &y)| x.to_uppercase().eq(std::iter::once(y)) || (ambiguous(x) && matches!(y, 'I' | 'L')));
        if !aligned {
            continue;
        }
        for (i, &y) in b.iter().enumerate() {
            if ambiguous(k[i]) {
                match y {
                    'I' => votes[i].0 += w,
                    'L' => votes[i].1 += w,
                    _ => {}
                }
            }
        }
    }
    // The board misreads both ways ("GREATJOUDLNL" for Greatjoudini,
    // "PIAYEDBY.NICK" for playedby.nick), so it only decides where the name
    // makes one likelier: a capital I inside a word the board shows as L
    // ("DinkIage"), and a lowercase l starting a word the board shows as I
    // ("lmBatmann" for ImBatmann).
    let starts_word = |p: usize| p == 0 || !k[p - 1].is_alphanumeric();
    k.iter()
        .enumerate()
        .zip(&votes)
        .map(|((p, &c), &(i, l))| match c {
            'I' if !starts_word(p) && l > i => 'l',
            'l' | '|' if starts_word(p) && i > l => 'I',
            _ => c,
        })
        .collect()
}

/// How alike a killfeed name must be to a player of the row's colour when
/// it read closer to someone on another team.
const TEAM_FALLBACK_SIM: f32 = 0.6;

/// How long after your nameless elim popup a row with no killer read can
/// still be that elim (frames are read about every two seconds).
const KILLERLESS_ROW_MS: i64 = 4_000;

/// `frag` is what's left of `name` with its start or end cut off: a piece of
/// it (3+ letters), or 5+ of its letters in order.
fn cut_off_of(frag: &str, name: &str) -> bool {
    let f = norm_alnum(frag).to_lowercase();
    let n = norm_alnum(name).to_lowercase();
    if f.len() < 3 || f.len() >= n.len() {
        return false;
    }
    if n.contains(&f) {
        return true;
    }
    let mut it = n.chars();
    f.len() >= 5 && f.chars().all(|c| it.any(|h| h == c))
}

fn clean(name: &str) -> Option<String> {
    clean_min(name, 3)
}

/// The RS a ranked board row leads with ("25469", "*25469", "28,908"): a
/// word of digits (four or more) and punctuation, with no letters.
fn rs_word(w: &str) -> bool {
    w.chars().filter(|c| c.is_ascii_digit()).count() >= 4 && !w.chars().any(|c| c.is_alphabetic())
}

/// `clean`, keeping names down to `min` letters and digits (the board shows
/// two-letter names like "OH" whole; the killfeed's are mostly scraps).
fn clean_min(name: &str, min: usize) -> Option<String> {
    // A ranked row's RS in front of the club tag: "25469 EEP ZEAL" is
    // [JEEP] Zeal, not a player called "EEP ZEAL".
    let toks0: Vec<&str> = name.split_whitespace().collect();
    let name = if toks0.len() >= 2 && rs_word(toks0[0]) { &name[name.find(toks0[1]).unwrap_or(0)..] } else { name };
    let tagless = strip_tag_fuzzy(name);
    let s = tagless.trim().trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-').trim();
    // Drop a leading club tag glued on by OCR, e.g. "[FFOLK] El-Cascadero".
    let s = match s.rfind(']') {
        Some(i) => s[i + 1..].trim(),
        None => s,
    };
    // A leading club tag read as a word ("SÉÄÄI ICEBEAR", "FFOLK El-Cascadero").
    let toks: Vec<&str> = s.split_whitespace().collect();
    let s = if toks.len() >= 2 && toks[0].chars().count() <= 6 && toks[0].chars().all(|c| !c.is_lowercase()) && toks[1].chars().filter(|c| c.is_alphanumeric()).count() >= 3 {
        &s[s.find(toks[1]).unwrap_or(0)..]
    } else {
        s
    };
    let alnum = s.chars().filter(|c| c.is_alphanumeric()).count();
    // "CONTESTANT" fills an empty slot while a backfiller joins: not a player.
    if alnum < min || s.len() > 32 || s.eq_ignore_ascii_case("contestant") {
        return None;
    }
    Some(s.to_string())
}

/// Clean a killfeed side before resolving it: drop distance markers ("29m")
/// and your own name glued onto another player's by a neighbouring row
/// ("DedoNuKU El-Cascadero").
fn unspill(raw: &str, player: &str) -> String {
    let toks: Vec<&str> = raw
        .split_whitespace()
        .filter(|t| !crate::text::is_distance(t))
        .collect();
    if toks.len() >= 2 && !player.trim().is_empty() {
        let mine = |t: &&str| name_similarity(t, player) >= 0.8;
        let others = toks.iter().filter(|t| !mine(t) && t.chars().filter(|c| c.is_alphanumeric()).count() >= 3).count();
        if others >= 1 && toks.iter().any(mine) {
            return toks.into_iter().filter(|t| !mine(t)).collect::<Vec<_>>().join(" ");
        }
    }
    toks.join(" ")
}

/// Rebuild `m.lobby` and the resolved fields of kills/events from raw reads.
pub fn rebuild(m: &mut Match, player_name: &str) {
    for k in m.kills.iter_mut() {
        k.killer_raw = unspill(&k.killer_raw, player_name);
        k.victim_raw = unspill(&k.victim_raw, player_name);
    }
    let mut b = Builder { players: Vec::new(), votes: Vec::new(), variants: Vec::new() };

    // 1. Scoreboard rows define the roster (clean, full names).
    let mut reads = m.roster_reads.clone();
    reads.sort_by_key(|r| r.t_ms);
    let mut build_votes: Vec<(usize, char)> = Vec::new();
    // The row reader can take part of a name for a club tag: the first part
    // of "ERIC_THE" (the underscore read as a gap), or a short name that it
    // left with only its "#2128" ("OT*2128" behind "FRODO"). Other reads of
    // the same player (the full-screen read, the killfeed) settle it.
    let whole_names: Vec<String> = reads
        .iter()
        .flat_map(|r| r.rows.iter())
        .filter(|row| row.tag.is_none())
        .map(|row| row.name.clone())
        .chain(m.kills.iter().flat_map(|k| [k.killer_raw.clone(), k.victim_raw.clone()]))
        .collect();
    for r in &mut reads {
        for row in &mut r.rows {
            let Some(tg) = row.tag.clone() else { continue };
            // Only a name with a separator where the reader cut it ("ERIC_THE"):
            // "NYPLS DEE" is a real tag read glued on.
            let joined = fold_confusables(&format!("{}{}", norm_alnum(&tg), norm_alnum(&row.name)));
            let cut_at_separator = |w: &str| {
                let n = norm_alnum(&tg).chars().count();
                let mut seen = 0;
                let mut it = w.chars().peekable();
                while let Some(c) = it.next() {
                    if c.is_alphanumeric() {
                        seen += 1;
                        if seen == n {
                            return it.peek().is_some_and(|c| matches!(c, '_' | '-' | '.'));
                        }
                    }
                }
                false
            };
            if let Some(w) = whole_names.iter().filter(|w| !w.trim().contains(' ')).filter_map(|w| clean(w)).find(|w| fold_confusables(&norm_alnum(w)) == joined && cut_at_separator(w)) {
                // In the board's own spelling, with the name's separator.
                let sep = w.chars().filter(|c| !c.is_alphanumeric()).next().unwrap_or('_');
                row.name = format!("{tg}{sep}{}", row.name);
                row.tag = None;
            } else if discriminator_only(&row.name) && tg.chars().filter(|c| c.is_alphabetic()).count() >= 3 {
                row.name = tg;
                row.tag = None;
            }
        }
    }
    // A row read as only its club tag box ("LRG", the name missed) is the
    // player another read showed behind that tag.
    let mut tag_names: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in reads.iter().flat_map(|r| r.rows.iter()) {
        if let (Some(tg), Some(n)) = (&row.tag, clean(&row.name)) {
            let v = tag_names.entry(tg.clone()).or_default();
            // "BLACKOO" (a name read in parts) and "AGENT_BLACKOO" are one
            // name: keep the longer.
            let (a, bn) = (norm_alnum(&n), n.clone());
            let same = |x: &String| {
                let nx = norm_alnum(x);
                nx == a || (a.len().min(nx.len()) >= 4 && (nx.contains(&a) || a.contains(&nx))) || name_similarity(x, &bn) >= 0.72
            };
            match v.iter().position(same) {
                Some(i) if norm_alnum(&v[i]).len() < a.len() => v[i] = n,
                Some(_) => {}
                None => v.push(n),
            }
        }
    }
    // OCR also clips the box's ends ("KIN" for "4K1NZ"): a short name that is
    // the middle of exactly one tag (1/I and 0/O alike).
    let fold = |s: &str| norm_alnum(s).to_uppercase().replace('1', "I").replace('0', "O");
    let behind_tag = |name: &str| -> Option<String> {
        if let Some(v) = tag_names.get(&norm_alnum(name).to_uppercase()) {
            return (v.len() == 1).then(|| v[0].clone());
        }
        let n = fold(name);
        if !(3..=5).contains(&n.len()) {
            return None;
        }
        let hits: Vec<&Vec<String>> = tag_names.iter().filter(|(t, _)| t.len() > n.len() && t.len() - n.len() <= 2 && fold(t).contains(&n)).map(|(_, v)| v).collect();
        (hits.len() == 1 && hits[0].len() == 1).then(|| hits[0][0].clone())
    };
    for r in &mut reads {
        for row in &mut r.rows {
            // A row read as only its club tag box, brackets and all ("(CFIJ$]"
            // for [CFIJ] Xxxdemon170xxX, Galaxy ranked 2026-12-02): the name
            // wasn't read. It's the player behind that tag if another read
            // shows one, else nobody (never a player called CFIJ).
            if row.tag.is_none() {
                if let Some(tg) = tag_box_only(&row.name) {
                    row.name = behind_tag(&tg).unwrap_or_default();
                    row.tag = Some(tg);
                    continue;
                }
            }
            if row.tag.is_none() {
                if let Some(n) = behind_tag(&row.name) {
                    row.tag = Some(norm_alnum(&row.name).to_uppercase());
                    row.name = n;
                }
            }
        }
    }
    // Your own row is always you, however its name reads ("28,039.1_EL-CASCADE-RO").
    let me_idx = if player_name.trim().is_empty() { None } else { b.add(player_name, Some(OWN_SLOT), 5.0, true, m.started_ms, true) };
    for r in &reads {
        // The post-match summary (the board greyed out) has no revives
        // column, so its deaths are read as revives. It's the final word on
        // the rest, except objective, which it counts differently.
        let greyed = r.rows.iter().filter(|x| !x.own && x.rgb.is_some()).fold((0, 0), |(d, n), x| {
            (d + x.rgb.is_some_and(|c| c.iter().copied().max().unwrap_or(0) < 125) as usize, n + 1)
        });
        let summary = m.ended_ms.is_some_and(|e| r.t_ms > e) && greyed.1 > 0 && greyed.0 * 2 > greyed.1;
        // Two rows on one scoreboard are two people (SkilledLuck and Skilley).
        // (A read can hold the same row twice, from the full-screen read and
        // the row-by-row read: only rows of one reader are different people.)
        let mut on_board: Vec<(usize, bool)> = Vec::new();
        for row in &r.rows {
            // A dim row (the post-match summary greys the board; buttons and
            // banners can read as rows) still updates stats, but doesn't add
            // anyone or vote for a team.
            let dim = !row.own && row.rgb.is_some_and(|c| c.iter().copied().max().unwrap_or(0) < 125);
            let slot = if row.own { Some(OWN_SLOT) } else if dim { None } else { row.rgb.and_then(slot_for) };
            let found = match me_idx.filter(|_| row.own) {
                Some(i) => {
                    let p = &mut b.players[i];
                    p.first_seen_ms = p.first_seen_ms.min(r.t_ms);
                    p.last_seen_ms = p.last_seen_ms.max(r.t_ms);
                    Some(i)
                }
                // Every board row has its team's colour (yours is white): text
                // off another screen ("YIKES", "SPACE NEXT SCOREBOARD") has none
                // and adds nobody.
                None => {
                    let others: Vec<usize> = on_board.iter().filter(|(_, c)| *c == row.cells).map(|(i, _)| *i).collect();
                    b.add_except(&row.name, slot, 3.0, true, r.t_ms, !dim && (row.own || row.rgb.is_some()), &others)
                }
            };
            if let Some(i) = found {
                on_board.push((i, row.cells));
                // Latest value of each field across reads (single reads are often partial).
                let mut st = b.players[i].stats.clone().unwrap_or_default();
                // Read cell by cell, the numbers are already in their columns.
                let summary = summary && !row.cells;
                for f in ["elims", "assists", "deaths", "revives", "combat", "support", "objective"] {
                    let read = match (summary, f) {
                        (true, "deaths") => row.stats.get("revives"),
                        (true, "revives") => None,
                        _ => row.stats.get(f),
                    };
                    if let Some(v) = read {
                        // Two numbers read as one ("11 10" as 1110).
                        let counting = matches!(f, "elims" | "assists" | "deaths" | "revives");
                        // Points only go up; a lower read lost a digit (C856 for C3856).
                        let lower = !counting && st.get(f).is_some_and(|cur| v < cur);
                        if (counting && v > 99) || lower || (summary && f == "objective" && st.get(f).is_some()) {
                            continue;
                        }
                        st.set(f, v);
                    }
                }
                b.players[i].stats = Some(st);
                if let Some(c) = row.build {
                    build_votes.push((i, c));
                }
                if let Some(tg) = &row.tag {
                    if !b.players[i].tags.contains(tg) {
                        b.players[i].tags.push(tg.clone());
                    }
                }
                if row.own {
                    b.players[i].is_player = true;
                }
            }
        }
    }
    for i in 0..b.players.len() {
        let best = ['L', 'M', 'H'].into_iter().map(|c| (build_votes.iter().filter(|v| v.0 == i && v.1 == c).count(), c)).max();
        b.players[i].build = best.filter(|(n, _)| *n > 0).map(|(_, c)| c);
    }
    // 2. The player always exists, on the own team.
    if !player_name.trim().is_empty() {
        if let Some(i) = b.add(player_name, Some(OWN_SLOT), 5.0, true, m.started_ms, true) {
            b.players[i].is_player = true;
        }
    }
    // Team labels from the scoreboard: killfeed rows naming two teams are
    // team-wipe announcements, not kills.
    let team_labels: Vec<(String, Option<&'static str>)> = reads
        .iter()
        .flat_map(|r| r.teams.iter())
        .filter_map(|t| t.name.clone().map(|n| (n, t.rgb.and_then(slot_for))))
        // Every team is "The ...": a label that isn't (a player's name read
        // beside the board, "Sahsol") would turn their rows into wipes.
        .filter(|(n, _)| {
            let u = n.trim().to_uppercase();
            u.starts_with("THE ") || u.starts_with("TE ")
        })
        .collect();
    let is_team_name = |s: &str| -> Option<Option<&'static str>> {
        let u = s.to_uppercase();
        // The killfeed's team rows drop "The" and clip words ("Hi Notes").
        let bare = |n: &str| {
            let t = n.trim();
            t.get(..4).filter(|p| p.eq_ignore_ascii_case("THE ")).map(|_| t[4..].to_string()).unwrap_or_else(|| t.to_string())
        };
        if let Some((_, slot)) = team_labels.iter().find(|(n, _)| name_similarity(n, s) >= 0.6 || (s.chars().filter(|c| c.is_alphabetic()).count() >= 5 && name_similarity(&bare(n), s) >= 0.75)) {
            return Some(*slot);
        }
        if u.starts_with("THE ") || u.starts_with("TE ") || u.starts_with("HE ") {
            return Some(None);
        }
        None
    };
    // Raw reads are never modified or removed here: only derived flags, so
    // every rebuild sees the same evidence.
    let mut team_wipes: Vec<(i64, Option<String>, Option<String>)> = Vec::new();
    for k in &mut m.kills {
        k.team_wipe = false;
        k.duplicate = false;
        if let (Some(ks), Some(vs)) = (is_team_name(&k.killer_raw), is_team_name(&k.victim_raw)) {
            let by = ks.map(String::from).or_else(|| k.killer_rgb.and_then(slot_for).map(String::from));
            let team = vs.map(String::from).or_else(|| k.victim_rgb.and_then(slot_for).map(String::from));
            team_wipes.push((k.t_ms, team, by));
            k.team_wipe = true;
        }
    }

    // 3. Killfeed names (lower confidence): attach to known players or add.
    let mut kills: Vec<KillRec> = m.kills.iter().filter(|k| !k.team_wipe).cloned().collect();
    kills.sort_by_key(|k| k.t_ms);
    // A killfeed name that is only a club tag ("LRG" for "[LRG] Agent_Black00")
    // is the one player the scoreboard showed with that tag.
    let tag_owner = |b: &Builder, raw: &str| -> Option<usize> {
        let n = norm_alnum(raw).to_uppercase();
        if n.len() < 3 {
            return None;
        }
        // The brackets read as I or L ("IFFOLKI").
        let inner = n.strip_prefix(['I', 'L']).and_then(|s| s.strip_suffix(['I', 'L'])).filter(|s| s.len() >= 3);
        let owners: Vec<usize> = (0..b.players.len()).filter(|&i| b.players[i].tags.iter().any(|t| *t == n || Some(t.as_str()) == inner)).collect();
        (owners.len() == 1).then(|| owners[0])
    };
    for k in &kills {
        let ks = k.killer_rgb.and_then(slot_for);
        let vs = k.victim_rgb.and_then(slot_for);
        for (raw, slot) in [(&k.killer_raw, ks), (&k.victim_raw, vs)] {
            if let Some(i) = tag_owner(&b, raw) {
                if !b.players[i].aliases.contains(raw) {
                    b.players[i].aliases.push(raw.clone());
                }
                continue;
            }
            b.add(raw, slot, 1.0, false, k.t_ms, true);
        }
    }
    // 4. Chat names only attach to people we know.
    for c in &m.chat {
        b.add(&c.name_raw, None, 0.5, false, c.t_ms, true);
    }

    // Display names and teams.
    for i in 0..b.players.len() {
        let vars = &b.variants[i];
        // A board spelling the killfeed agrees with beats one with a club
        // tag glued on ("LAKIIFIERCEHAT" read as "ÜOFLERCEHAT").
        // Its end alone may be the name, after a tag the board glued on.
        let tail = |k: &str, sb: &str| {
            let n = k.chars().count();
            let c = sb.chars().count();
            n >= 5 && c > n && name_similarity(k, &sb.chars().skip(c - n).collect::<String>()) >= 0.85
        };
        let backed = |sb: &str| vars.iter().any(|(k, v)| !v.1 && k.chars().count() >= 4 && (name_similarity(k, sb) >= 0.85 || tail(k, sb)));
        let best_sb = vars
            .iter()
            .filter(|(_, v)| v.1)
            // Names have no spaces: one with a space ran into something
            // ("SWEATYUNDIES El-C").
            // Then fewer scraps ("S_T_AL_WART" against "STALWARTFASHION").
            .max_by(|a, b| {
                let scraps = |k: &str| k.split(|c: char| c == '_' || c == ' ').filter(|p| p.chars().count() <= 2).count();
                (!a.0.trim().contains(' '), backed(a.0), a.1.0, std::cmp::Reverse(scraps(a.0))).partial_cmp(&(!b.0.trim().contains(' '), backed(b.0), b.1.0, std::cmp::Reverse(scraps(b.0)))).unwrap()
            })
            .map(|(k, _)| k.clone());
        let best_any = vars.iter().max_by(|a, b| a.1.0.partial_cmp(&b.1.0).unwrap()).map(|(k, _)| k.clone());
        let mut display = best_sb.clone().or(best_any).unwrap_or_else(|| b.players[i].name.clone());
        // Prefer the killfeed's mixed-case spelling when it matches exactly.
        if let Some(sb) = &best_sb {
            if let Some((k, _)) = vars
                .iter()
                // Names have no spaces: a killfeed read with one is two names
                // run together ("EATFRONT FizzySta").
                .filter(|(k, _)| !k.trim().contains(' ') || sb.contains(' '))
                // Only characters a name can have ("PostEgoDeath•e" is a
                // misread), and a plain spelling beats one with an accent
                // OCR put in ("UnscentédCandle" against "UnscentedCandle").
                .filter(|(k, _)| k.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ' ')))
                // The end of the name alone only from a spelling read twice
                // or a long one: one read of "anine" doesn't rename LIL_KANINE.
                .filter(|(k, v)| !v.1 && k.chars().any(|c| c.is_lowercase()) && ((k.chars().count() + 1 >= sb.chars().count() && name_similarity(k, sb) >= 0.85) || ((v.0 >= 2.0 || norm_alnum(k).len() >= 6) && tail(k, sb))))
                // A spelling of the whole name beats one of its end
                // ("anine" for LIL_KANINE).
                // Then the spelling closest to the board's (the killfeed is
                // read two ways and misspells more than the board does), then
                // the most read.
                .max_by(|a, b| {
                    let whole = |k: &str| k.chars().count() + 1 >= sb.chars().count() && name_similarity(k, sb) >= 0.85;
                    // In tiers: a misspelling ("Charlie_Squrt") against the
                    // board's own spelling, not a hair's difference.
                    let close = |k: &str| match name_similarity(k, sb) {
                        x if x >= 0.965 => 2,
                        x if x >= 0.9 => 1,
                        _ => 0,
                    };
                    (a.0.is_ascii(), whole(a.0), close(a.0)).cmp(&(b.0.is_ascii(), whole(b.0), close(b.0))).then(a.1.0.partial_cmp(&b.1.0).unwrap())
                })
            {
                display = settle_i_l(k, vars.iter().filter(|(_, v)| v.1).map(|(sb, v)| (sb.as_str(), v.0)));
                display = longer_ending(&display, vars.iter().filter(|(_, v)| !v.1).map(|(k, v)| (k.as_str(), v.0)));
            }
        }
        // Also when the board's spelling stands alone ("COL" from older reads
        // that cut COLT45's "T45" off as a tag; the killfeed has Colt45).
        if display.chars().all(|c| !c.is_lowercase()) {
            display = longer_ending(&display, vars.iter().filter(|(_, v)| !v.1).map(|(k, v)| (k.as_str(), v.0)));
        }
        if b.players[i].is_player && !player_name.trim().is_empty() {
            display = clean(player_name).unwrap_or(display);
        }
        b.players[i].name = display;
        let team = b.votes[i].iter().max_by(|a, b| a.1.partial_cmp(b.1).unwrap()).map(|(k, _)| k.clone());
        b.players[i].team = if b.players[i].is_player { Some(OWN_SLOT.into()) } else { team };
    }
    // Merge killfeed-only ghosts into confirmed players when they're close
    // (e.g. a truncated "Luck" next to "Lucky_7").
    let confirmed_any = b.players.iter().any(|p| p.confirmed && !p.is_player);
    if confirmed_any {
        let mut keep = vec![true; b.players.len()];
        for i in 0..b.players.len() {
            if b.players[i].confirmed {
                continue;
            }
            let ki = norm_alnum(&b.players[i].name);
            let target = (0..b.players.len()).filter(|&j| j != i && b.players[j].confirmed).find(|&j| {
                let kj = norm_alnum(&b.players[j].name);
                (ki.len() >= 4 && (kj.starts_with(&ki) || kj.ends_with(&ki))) || name_similarity(&b.players[i].name, &b.players[j].name) >= 0.5
            });
            if let Some(j) = target {
                let aliases = b.players[i].aliases.clone();
                let (fs, ls) = (b.players[i].first_seen_ms, b.players[i].last_seen_ms);
                let pj = &mut b.players[j];
                pj.aliases.extend(aliases);
                pj.first_seen_ms = pj.first_seen_ms.min(fs);
                pj.last_seen_ms = pj.last_seen_ms.max(ls);
                keep[i] = false;
            }
        }
        let mut it = keep.iter();
        b.players.retain(|_| *it.next().unwrap());
    }
    let mut players = b.players;

    // Every team has the same size. When OCR splits one player into several
    // names, a team shows too many: keep the names seen in the most scoreboard
    // reads and fold the rest into their closest match. More reads -> more
    // reliable roster.
    let present_in = |p: &LobbyPlayer| reads.iter().filter(|r| r.rows.iter().any(|row| p.aliases.iter().any(|a| name_similarity(a, &row.name) >= 0.72))).count();
    let expected_size = {
        let mut per_slot: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for r in &reads {
            let mut c: BTreeMap<String, usize> = BTreeMap::new();
            for row in &r.rows {
                let s = if row.own { Some(OWN_SLOT) } else { row.rgb.and_then(slot_for) };
                if let Some(s) = s {
                    *c.entry(s.to_string()).or_default() += 1;
                }
            }
            for (k, v) in c {
                per_slot.entry(k).or_default().push(v);
            }
        }
        per_slot
            .values_mut()
            .map(|v| {
                v.sort();
                v[v.len() / 2]
            })
            .max()
            .unwrap_or(0)
    };
    if expected_size >= 2 {
        let slots: Vec<String> = players.iter().filter_map(|p| p.team.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        for slot in slots {
            let mut members: Vec<(usize, usize)> = players
                .iter()
                .enumerate()
                .filter(|(_, p)| p.team.as_deref() == Some(slot.as_str()) && (p.confirmed || p.is_player))
                .map(|(i, p)| (i, if p.is_player { usize::MAX } else { present_in(p) }))
                .collect();
            if members.len() <= expected_size {
                continue;
            }
            members.sort_by(|a, b| b.1.cmp(&a.1));
            // Quick Cash has leavers and backfillers, so a team can really
            // have had more players than fit at once. An OCR split of one
            // player never shows on the same scoreboard as that player, and
            // looks like their name; a substitute fails one or the other.
            let in_read = |p: &LobbyPlayer, r: &RosterRead, cells: bool| r.rows.iter().filter(|row| row.cells == cells).any(|row| p.aliases.iter().any(|a| name_similarity(a, &row.name) >= 0.72));
            let together = |a: &LobbyPlayer, b: &LobbyPlayer| reads.iter().any(|r| [false, true].into_iter().any(|c| in_read(a, r, c) && in_read(b, r, c)));
            let feed_rows = |p: &LobbyPlayer| {
                m.kills
                    .iter()
                    .filter(|k| [&k.killer_raw, &k.victim_raw].iter().any(|s| p.aliases.iter().any(|a| name_similarity(a, s) >= 0.85)))
                    .count()
            };
            // One player's row read under two names a few seconds apart shows
            // the same E/A/D/R ("BREEN", a club tag read as the name, and
            // SQUIRTNEY_SPEARS): the same person, however unlike the names.
            let rows_of = |p: &LobbyPlayer| -> Vec<(i64, [i64; 4])> {
                reads
                    .iter()
                    .flat_map(|r| r.rows.iter().map(move |row| (r.t_ms, row)))
                    .filter(|(_, row)| p.aliases.iter().any(|a| name_similarity(a, &row.name) >= 0.72))
                    .filter_map(|(t, row)| Some((t, [row.stats.get("elims")?, row.stats.get("assists")?, row.stats.get("deaths")?, row.stats.get("revives")?])))
                    .filter(|(_, v)| v.iter().sum::<i64>() >= 3)
                    .collect()
            };
            let same_stats = |a: &LobbyPlayer, b: &LobbyPlayer| {
                let rb = rows_of(b);
                rows_of(a).iter().any(|(ta, va)| rb.iter().any(|(tb, vb)| (ta - tb).abs() <= 10_000 && va == vb))
            };
            let mut kept: Vec<usize> = members[..expected_size].iter().map(|m| m.0).collect();
            let extra: Vec<(usize, usize)> = members[expected_size..].to_vec();
            for &(x, seen) in &extra {
                let target = kept
                    .iter()
                    .copied()
                    .filter(|&k| !players[k].is_player)
                    .filter(|&k| !together(&players[x], &players[k]))
                    // A club tag read glued on in front, with a space ("NYPLS
                    // DEE" for DEE): its last word is the name.
                    .map(|k| {
                        let last_word = players[x].aliases.iter().any(|al| al.split_whitespace().count() >= 2 && al.split_whitespace().last().is_some_and(|w| norm_alnum(w) == norm_alnum(&players[k].name)));
                        (k, if last_word || same_stats(&players[x], &players[k]) { 1.0 } else { players[x].aliases.iter().map(|al| name_similarity(al, &players[k].name)).fold(0.0f32, f32::max) })
                    })
                    .filter(|(_, sim)| *sim >= 0.45)
                    .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
                    .map(|(k, _)| k);
                match target {
                    Some(t) => {
                        let aliases = players[x].aliases.clone();
                        players[t].aliases.extend(aliases);
                    }
                    // A teammate's club tag read as a name ("BREEN"): the
                    // same word sits in front of another of the team's names
                    // ("30,5N BREEV SQUIRTNEY_SPEARS"). Nobody.
                    None if reads.iter().flat_map(|r| r.rows.iter()).any(|row| {
                        let ws: Vec<&str> = row.name.split_whitespace().collect();
                        ws.len() >= 2
                            && ws[..ws.len() - 1].iter().any(|w| norm_alnum(w).len() >= 3 && name_similarity(w, &players[x].name) >= 0.8)
                            && kept.iter().any(|&k| std::iter::once(&players[k].name).chain(players[k].aliases.iter()).any(|a| name_similarity(a, ws[ws.len() - 1]) >= 0.85))
                    }) => {}
                    // A different person: a leaver or backfiller (seen on 2+
                    // scoreboards, or on one and in killfeed rows: a late
                    // backfiller may only make one board read).
                    None if seen >= 2 || (seen >= 1 && feed_rows(&players[x]) >= 2) => {
                        kept.push(x);
                        continue;
                    }
                    None => {}
                }
                players[x].team = None;
                players[x].confirmed = false;
                players[x].name.clear();
            }
        }
        players.retain(|p| !p.name.is_empty());
    }
    // Team labels ("The Jet Setters") leaking in from killfeed wipe rows.
    players.retain(|p| p.confirmed || p.is_player || is_team_name(&p.name).is_none());

    // Once the scoreboard shows full teams, killfeed-only names on those teams
    // are misreads (club tags, fragments): drop them from the roster.
    // (The usual team size, not the largest: leavers and backfillers can
    // push one team past it.)
    let team_size = expected_size;
    if team_size >= 2 {
        let full: Vec<String> = {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for p in players.iter().filter(|p| p.confirmed) {
                if let Some(t) = &p.team {
                    *counts.entry(t.clone()).or_default() += 1;
                }
            }
            counts.into_iter().filter(|(_, n)| *n >= team_size).map(|(t, _)| t).collect()
        };
        players.retain(|p| p.confirmed || p.is_player || p.team.as_ref().map(|t| !full.contains(t)).unwrap_or(false));
        // A team the board never showed in full (OCR keeps missing one row):
        // its open places go to killfeed names, but a team has `team_size`
        // players. Fragments of one name are that name ("my_mar" in
        // "Thats_my_man"), and a name read only once is a misread, not a
        // player; its rows are left for the scoreboard to sort out.
        let sightings = |p: &LobbyPlayer| {
            m.kills.iter().filter(|k| [&k.killer_raw, &k.victim_raw].iter().any(|s| p.aliases.iter().any(|a| name_similarity(a, s) >= 0.85))).count()
        };
        let slots: Vec<String> = players.iter().filter_map(|p| p.team.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        let mut drop = vec![false; players.len()];
        for slot in slots {
            let confirmed = players.iter().filter(|p| p.team.as_deref() == Some(slot.as_str()) && (p.confirmed || p.is_player)).count();
            let mut ghosts: Vec<(usize, usize)> = players
                .iter()
                .enumerate()
                .filter(|(_, p)| p.team.as_deref() == Some(slot.as_str()) && !p.confirmed && !p.is_player)
                .map(|(i, p)| (i, sightings(p)))
                .collect();
            if ghosts.is_empty() {
                continue;
            }
            ghosts.sort_by(|a, b| b.1.cmp(&a.1));
            let mut kept: Vec<usize> = Vec::new();
            for &(i, seen) in &ghosts {
                let low = |s: &str| norm_alnum(s).to_lowercase();
                let gi = low(&players[i].name);
                let part_of = kept.iter().copied().find(|&k| {
                    let gk = low(&players[k].name);
                    gi.chars().count() >= 4 && (gk.contains(&gi) || name_similarity(&players[i].name, &players[k].name) >= 0.6 || {
                        // A fragment with one letter misread: most of it
                        // inside the longer name, in order.
                        let mut it = gk.chars();
                        gi.chars().filter(|c| it.any(|h| h == *c)).count() + 1 >= gi.chars().count()
                    })
                });
                if let Some(k) = part_of {
                    let al = players[i].aliases.clone();
                    players[k].aliases.extend(al);
                    drop[i] = true;
                } else if seen >= 2 && confirmed + kept.len() < team_size {
                    kept.push(i);
                } else {
                    drop[i] = true;
                }
            }
        }
        let mut it = drop.iter();
        players.retain(|_| !*it.next().unwrap());
    }

    // A name cut short ("COL", from reads that took COLT45's "T45" for a
    // tag) whose whole spelling both the killfeed and the board read
    // ("Colt45", "COLT45"), once players were folded together.
    for p in players.iter_mut().filter(|p| !p.is_player) {
        let up = p.name.to_uppercase();
        let whole = p
            .aliases
            .iter()
            .filter(|a| {
                let extra = a.chars().count().saturating_sub(p.name.chars().count());
                (1..=3).contains(&extra) && a.chars().any(|c| c.is_lowercase()) && a.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')) && a.to_uppercase().starts_with(&up) && p.aliases.iter().any(|b| *b == a.to_uppercase())
            })
            .max_by_key(|a| a.chars().count())
            .cloned();
        if let Some(w) = whole {
            p.name = w;
        }
    }

    let resolve = |raw: &str, players: &[LobbyPlayer]| -> Option<usize> {
        // Just a club tag: the one player wearing it.
        let as_tag = norm_alnum(raw).to_uppercase();
        if (3..=5).contains(&as_tag.len()) {
            let owners: Vec<usize> = players.iter().enumerate().filter(|(_, p)| p.tags.iter().any(|t| *t == as_tag)).map(|(i, _)| i).collect();
            if owners.len() == 1 {
                return Some(owners[0]);
            }
        }
        let best_for = |c: &str| {
            let mut best: Option<(usize, f32)> = None;
            for (i, p) in players.iter().enumerate() {
                for a in std::iter::once(&p.name).chain(p.aliases.iter()) {
                    let s = name_similarity(a, c);
                    if s >= 0.55 && best.map(|b| s > b.1).unwrap_or(true) {
                        best = Some((i, s));
                    }
                }
            }
            best.map(|b| b.0)
        };
        if let Some(i) = best_for(&clean(raw)?) {
            return Some(i);
        }
        // Junk in front of the name (a club tag or icon misread: "FFOLK
        // El- asca ero"): try it without the leading words.
        let words: Vec<&str> = raw.split_whitespace().collect();
        (1..words.len()).find_map(|k| clean(&words[k..].join(" ")).filter(|c| c.chars().filter(|ch| ch.is_alphanumeric()).count() >= 5).and_then(|c| best_for(&c)))
    };

    // A killfeed name is drawn in its team's colour: only a player on that
    // team can be it ("Stut*y" in pink is Shanky, never orange starkiller).
    // Last resorts, within the team the colour says: a club tag whose
    // brackets read as letters ("IFFOLKI" for [FFOLK]), then a name cut off
    // or half read ("ero", "scader", "caaero" for El-Cascadero) that fits
    // exactly one player.
    let partial = |raw: &str, slot: Option<&str>, players: &[LobbyPlayer]| -> Option<usize> {
        let low = |s: &str| norm_alnum(s).to_lowercase();
        let pool: Vec<usize> = players
            .iter()
            .enumerate()
            .filter(|(_, p)| (p.confirmed || p.is_player) && slot.map_or(true, |s| p.team.as_deref() == Some(s)))
            .map(|(i, _)| i)
            .collect();
        let words: Vec<&str> = raw.split_whitespace().filter(|w| !crate::text::is_distance(w)).collect();
        if let Some(first) = words.first() {
            let u = norm_alnum(first).to_uppercase();
            let inner = u.strip_prefix(['I', 'L', '1']).and_then(|x| x.strip_suffix(['I', 'L', '1'])).unwrap_or(&u).to_string();
            if (3..=5).contains(&inner.len()) {
                let rest = low(&words[1..].join(""));
                let owners: Vec<usize> = pool
                    .iter()
                    .copied()
                    .filter(|&i| players[i].tags.iter().any(|t| *t == inner))
                    .filter(|&i| rest.chars().count() < 3 || low(&players[i].name).contains(&rest))
                    .collect();
                if owners.len() == 1 {
                    return Some(owners[0]);
                }
            }
        }
        let frag = low(&words.join(""));
        let n = frag.chars().count();
        if n < if slot.is_some() { 3 } else { 5 } {
            return None;
        }
        let in_order = |hay: &str| {
            let mut it = hay.chars();
            frag.chars().all(|c| it.any(|h| h == c))
        };
        let hits: Vec<usize> = pool
            .iter()
            .copied()
            .filter(|&i| std::iter::once(&players[i].name).chain(players[i].aliases.iter()).any(|a| {
                let a = low(a);
                a.contains(&frag) || (n >= 5 && in_order(&a))
            }))
            .collect();
        (hits.len() == 1).then(|| hits[0])
    };

    let resolve_coloured = |raw: &str, rgb: Option<[u8; 3]>, players: &[LobbyPlayer], guess: bool| -> Option<usize> {
        let slot = rgb.and_then(slot_for);
        let Some(i) = resolve(raw, players) else { return if guess { partial(raw, slot, players) } else { None } };
        match slot {
            Some(s) if players[i].team.as_deref().is_some_and(|t| t != s) => {
                // Best match within the right team instead, if any is close.
                // A loose likeness ("HILL" for FlightlessNerd, 0.47) names
                // nobody: the scoreboard pass sorts unreadable rows out.
                let c = clean(raw)?;
                players
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| p.team.as_deref() == Some(s))
                    .map(|(j, p)| {
                        // A cut-off read ("ero", "caaero") is a piece of the
                        // name, or its letters in the name's order.
                        let piece = std::iter::once(&p.name).chain(p.aliases.iter()).any(|a| cut_off_of(&c, a));
                        let sim = std::iter::once(&p.name).chain(p.aliases.iter()).map(|a| name_similarity(a, &c)).fold(0.0f32, f32::max);
                        (j, if piece { sim.max(TEAM_FALLBACK_SIM) } else { sim })
                    })
                    .filter(|(_, sim)| *sim >= TEAM_FALLBACK_SIM)
                    .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
                    .map(|(j, _)| j)
            }
            _ => Some(i),
        }
    };

    let my_deaths: Vec<i64> = m.events.iter().filter(|e| e.kind == EventKind::Death && !matches!(e.status, crate::session::EventStatus::Removed | crate::session::EventStatus::Duplicate | crate::session::EventStatus::Misread)).map(|e| e.t_ms).collect();
    // Resolve kills.
    for k in m.kills.iter_mut().filter(|k| !k.team_wipe) {
        let selfish = k.killer_raw.trim().is_empty();
        let mut ki = if selfish { None } else { resolve_coloured(&k.killer_raw, k.killer_rgb, &players, true) };
        let mut vi = resolve_coloured(&k.victim_raw, k.victim_rgb, &players, true);
        // A fragment guess may fill in one side, never make both sides the
        // same person ("sca + scader": someone unread picked you up).
        if ki.is_some() && ki == vi {
            let strict_k = if selfish { None } else { resolve_coloured(&k.killer_raw, k.killer_rgb, &players, false) };
            let strict_v = resolve_coloured(&k.victim_raw, k.victim_rgb, &players, false);
            if strict_k != strict_v || strict_k.is_none() {
                (ki, vi) = (strict_k, strict_v.or(vi));
                if ki == vi {
                    ki = None;
                }
            }
        }
        // A name no player has stays raw; one with characters no name can
        // have ("t�-fEtt") names nobody.
        let spelt = |raw: &str| clean(raw).filter(|n| n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
        k.killer = ki.map(|i| players[i].name.clone()).or_else(|| spelt(&k.killer_raw));
        k.victim = vi.map(|i| players[i].name.clone()).or_else(|| spelt(&k.victim_raw));
        k.killer_team = ki.and_then(|i| players[i].team.clone()).or_else(|| k.killer_rgb.and_then(slot_for).map(String::from));
        k.victim_team = vi.and_then(|i| players[i].team.clone()).or_else(|| k.victim_rgb.and_then(slot_for).map(String::from));
        if let (Some(a), Some(b2)) = (&k.killer_team, &k.victim_team) {
            k.revive = a == b2;
        }
        k.player_involved = ki.map(|i| players[i].is_player).unwrap_or(false) || vi.map(|i| players[i].is_player).unwrap_or(false);
        k.team_involved = k.killer_team.as_deref() == Some(OWN_SLOT) || k.victim_team.as_deref() == Some(OWN_SLOT);
        // Junk: HUD text read as a killfeed row ("STANDARD ISSUE > SUNNY" on a
        // round intro) names nobody in a known lobby; nobody kills or revives
        // themselves either.
        let lobby_known = players.iter().filter(|p| p.confirmed).count() >= 6;
        if (lobby_known && ki.is_none() && vi.is_none() && !k.team_wipe) || (ki.is_some() && ki == vi) {
            k.duplicate = true;
        }
        // Revives stay within a team. Once its full roster is known, a revive
        // naming someone outside it is a misread (a row half faded in, an
        // icon read as letters) — unless it's you being picked up shortly
        // after a death, where only the reviver's name is unreadable.
        if k.revive && !selfish && (ki.is_none() || vi.is_none()) {
            let roster = players.iter().filter(|p| p.confirmed && p.team.is_some() && p.team == k.killer_team).count();
            let you_down = vi.is_some_and(|i| players[i].is_player) && my_deaths.iter().any(|d| k.t_ms > *d && k.t_ms - d <= 60_000);
            if roster >= 3 && !you_down {
                k.duplicate = true;
            }
        }
        k.self_kill = false;
        k.no_credit = false;
        if selfish {
            // Victim only: a self-elimination, coloured as the victim's team.
            k.self_kill = vi.is_some();
            k.duplicate |= vi.is_none();
            k.killer = k.victim.clone();
            k.killer_team = k.victim_team.clone();
            k.revive = false;
            k.team_involved = k.victim_team.as_deref() == Some(OWN_SLOT);
        }
    }
    m.kills.sort_by_key(|k| k.t_ms);
    // One revive row read again with the revived player spelt differently
    // ("like-turtle-por", "e-turtle- or", "like-nude-por"): the same reviver
    // can't pick the same person up twice in a few seconds.
    for i in 0..m.kills.len() {
        let k = &m.kills[i];
        if !k.revive || k.duplicate || k.team_wipe || k.killer.is_none() {
            continue;
        }
        let again = (0..i).any(|j| {
            let o = &m.kills[j];
            o.revive && !o.duplicate && !o.team_wipe && (o.killer == k.killer || loosely_same(o.killer.as_deref().unwrap_or(""), k.killer.as_deref().unwrap_or(""))) && k.t_ms - o.t_ms <= REVIVE_ROW_MS && loosely_same(o.victim.as_deref().unwrap_or(""), k.victim.as_deref().unwrap_or(""))
        });
        if again {
            m.kills[i].duplicate = true;
        }
    }
    // A "self-elimination" another read shows with a killer was just a missed
    // name. Then: revives of someone who eliminated themselves earn no credit.
    for i in 0..m.kills.len() {
        if !m.kills[i].self_kill {
            continue;
        }
        let (t, v) = (m.kills[i].t_ms, m.kills[i].victim.clone());
        let named = m.kills.iter().any(|o| !o.self_kill && !o.revive && !o.duplicate && o.victim == v && (o.t_ms - t).abs() <= 20_000);
        if named {
            m.kills[i].self_kill = false;
            m.kills[i].duplicate = true;
        }
    }
    let mut self_kills: Vec<(i64, Option<String>)> = m.kills.iter().filter(|k| k.self_kill && !k.duplicate).map(|k| (k.t_ms, k.victim.clone())).collect();
    // Your own self-eliminations (death screen names you or a hazard).
    let me = players.iter().find(|p| p.is_player).map(|p| p.name.clone());
    for e in m.events.iter().filter(|e| e.kind == EventKind::Death && !matches!(e.status, crate::session::EventStatus::Removed | crate::session::EventStatus::Duplicate | crate::session::EventStatus::Misread)) {
        let r = e.raw_detail.as_deref().or(e.detail.as_deref()).unwrap_or("");
        let selfish = r.eq_ignore_ascii_case("hazard") || (!player_name.is_empty() && name_similarity(&norm_alnum(r), &norm_alnum(player_name)) >= 0.78);
        if selfish {
            self_kills.push((e.t_ms, me.clone()));
        }
    }
    for k in m.kills.iter_mut().filter(|k| k.revive) {
        k.no_credit = self_kills.iter().any(|(t, v)| *v == k.victim && k.t_ms > *t && k.t_ms - t < 60_000);
    }
    // The same kill read twice with one side unresolvable (a club tag read as
    // the name) a few seconds apart: keep the resolved one.
    let known = |n: &Option<String>| n.as_ref().map(|n| players.iter().any(|p| &p.name == n)).unwrap_or(false);
    for i in 0..m.kills.len() {
        // One side readable: the board pass below decides (it checks the
        // scoreboard before calling a row a re-read).
        if m.kills[i].team_wipe || known(&m.kills[i].killer) || known(&m.kills[i].victim) {
            continue;
        }
        let dup = (0..m.kills.len()).any(|j| {
            j != i
                && !m.kills[j].team_wipe
                && (m.kills[j].t_ms - m.kills[i].t_ms).abs() <= 6_000
                && known(&m.kills[j].killer)
                && known(&m.kills[j].victim)
                && m.kills[j].killer_team == m.kills[i].killer_team
                && m.kills[j].victim_team == m.kills[i].victim_team
                && (m.kills[j].killer == m.kills[i].killer || m.kills[j].victim == m.kills[i].victim)
        });
        m.kills[i].duplicate |= dup;
    }
    // The same entry re-read after it scrolled or the feed redrew: identical
    // killer and victim within a few seconds. Nobody is eliminated (or
    // revived) twice by the same player that fast, so keep the first.
    for i in 0..m.kills.len() {
        if m.kills[i].second || m.kills[i].duplicate || m.kills[i].team_wipe || m.kills[i].killer.is_none() || m.kills[i].victim.is_none() {
            continue;
        }
        let again = (0..i).any(|j| {
            !m.kills[j].duplicate
                && !m.kills[j].team_wipe
                && m.kills[i].t_ms - m.kills[j].t_ms <= 10_000
                && m.kills[j].killer == m.kills[i].killer
                && m.kills[j].victim == m.kills[i].victim
                && m.kills[j].revive == m.kills[i].revive
        });
        m.kills[i].duplicate |= again;
    }

    // Rows with a side no name fits ("Gcadet.or", "����"), the way a person
    // would sort them out: look at the scoreboard. Between two board reads
    // (the match start counts as all zeros, the summary board as the final
    // read) each player's count shows how many kills, deaths or revives they
    // really had; the readable rows explain some of them.
    //  * A readable row a few seconds away with the same other side is the
    //    same event read again, unless the board shows enough for both (an
    //    instant revive and the same kill again).
    //  * Otherwise, if exactly one player on the colour's team has a count the
    //    readable rows don't explain, the unreadable name was theirs.
    attribute_from_board(m, &players, &reads);

    // Your "revived" popup for a revive the game doesn't credit (the teammate
    // had eliminated themselves) doesn't count towards your revives.
    for e in m.events.iter_mut().filter(|e| e.kind == EventKind::Revive && !e.user_locked) {
        let uncredited = m.kills.iter().any(|k| {
            k.revive && k.no_credit && !k.duplicate && (k.t_ms - e.t_ms).abs() <= 6_000 && k.killer.as_deref().map(|n| name_similarity(n, player_name) >= 0.78).unwrap_or(false)
        });
        if uncredited {
            e.status = crate::session::EventStatus::Removed;
            e.detail = Some("No credit: they eliminated themselves".into());
        }
    }

    // Resolve the player's own events (victim/killer names) and fill in
    // victims for popup-only elims from the killfeed.
    for e in &mut m.events {
        if !matches!(e.kind, EventKind::Elim | EventKind::Death) {
            continue;
        }
        if e.raw_detail.is_none() {
            e.raw_detail = e.detail.clone().filter(|d| !d.starts_with("Missed") && !d.starts_with("Added"));
        }
        // Named by the user: theirs stands, whatever the reads say.
        if let Some(n) = e.user_who.clone() {
            let p = players.iter().find(|p| p.name.eq_ignore_ascii_case(&n));
            e.team = p.and_then(|p| p.team.clone());
            e.detail = Some(p.map(|p| p.name.clone()).unwrap_or(n));
            continue;
        }
        // No friendly fire: a teammate is never your victim or your killer, so
        // a name resolving to your own team is a misread.
        let enemy = |i: &usize| players[*i].team.as_deref() != Some(OWN_SLOT) && !players[*i].is_player;
        // You as your own killer (zipline into the void, own explosives): a
        // self-elimination, shown in your team's colour.
        if e.kind == EventKind::Death {
            if let Some(r) = e.raw_detail.as_deref() {
                // "Eliminated by a hazard" (walking off the map, the void) is
                // a self-elimination too.
                let hazard = r.eq_ignore_ascii_case("hazard");
                if hazard || (!player_name.is_empty() && name_similarity(&norm_alnum(r), &norm_alnum(player_name)) >= 0.78) {
                    e.detail = players.iter().find(|p| p.is_player).map(|p| p.name.clone()).or_else(|| Some(player_name.to_string()));
                    e.team = Some(OWN_SLOT.to_string());
                    continue;
                }
            }
        }
        // The colour of your row of it says the other side's team: a name
        // read on the death screen that resolves to another team is a
        // misread ("JOLIN" for Goblin is not John).
        let row_team = m
            .kills
            .iter()
            .filter(|k| !k.revive && !k.team_wipe && !k.duplicate && (k.t_ms - e.t_ms).abs() <= 7_000)
            .filter(|k| {
                let mine = |n: &Option<String>| n.as_deref().is_some_and(|n| name_similarity(n, player_name) >= 0.78);
                if e.kind == EventKind::Elim { mine(&k.killer) } else { mine(&k.victim) }
            })
            .min_by_key(|k| (k.t_ms - e.t_ms).abs())
            .and_then(|k| if e.kind == EventKind::Elim { k.victim_team.clone() } else { k.killer_team.clone() });
        let fits_row = |i: &usize| row_team.is_none() || players[*i].team == row_team;
        // Whole read first, then each word (a club tag or stray text can ride along).
        let mut name = e
            .raw_detail
            .as_deref()
            .and_then(|r| resolve(r, &players).filter(enemy).filter(fits_row).or_else(|| r.split_whitespace().filter_map(|w| resolve(w, &players)).filter(fits_row).find(enemy)))
            .map(|i| players[i].name.clone());
        if name.is_none() {
            let want_killer_is_player = e.kind == EventKind::Elim;
            name = m
                .kills
                .iter()
                .filter(|k| !k.revive && !k.team_wipe && !k.duplicate && !k.self_kill && (k.t_ms - e.t_ms).abs() <= 7_000) // port: a self-kill row is never your elim
                .filter(|k| {
                    let me_killer = k.killer.as_deref().map(|n| name_similarity(n, player_name) >= 0.78).unwrap_or(false);
                    let me_victim = k.victim.as_deref().map(|n| name_similarity(n, player_name) >= 0.78).unwrap_or(false);
                    if want_killer_is_player { me_killer } else { me_victim }
                })
                .min_by_key(|k| (k.t_ms - e.t_ms).abs())
                .and_then(|k| if want_killer_is_player { k.victim.clone() } else { k.killer.clone() })
                .filter(|n| players.iter().find(|p| &p.name == n).map(|p| p.team.as_deref() != Some(OWN_SLOT)).unwrap_or(true));
        }
        if name.is_none() && e.kind == EventKind::Elim && e.raw_detail.is_none() {
            // An "ELIMINATION" popup with no name and no row of yours (OCR
            // missed it): the one enemy who went down at that moment. A row
            // with no killer read (it looks like a self-elimination) can be
            // read a frame later: Skyway, 2026-12-01, your popup at 1:08 and
            // "-> Ghost.boy.ripz" at 1:10.
            let enemy_down: Vec<&KillRec> = m
                .kills
                .iter()
                .filter(|k| !k.revive && !k.team_wipe && !k.duplicate && ((k.t_ms - e.t_ms).abs() <= 1_500 || (k.self_kill && (0..=KILLERLESS_ROW_MS).contains(&(k.t_ms - e.t_ms)))))
                .filter(|k| k.victim.as_deref().and_then(|v| players.iter().find(|p| p.name == v)).is_some_and(|p| p.team.is_some() && p.team.as_deref() != Some(OWN_SLOT)))
                .collect();
            if enemy_down.len() == 1 {
                name = enemy_down[0].victim.clone();
            }
        }
        if let Some(n) = name {
            e.team = players.iter().find(|p| p.name == n).and_then(|p| p.team.clone());
            e.detail = Some(n);
        } else if e.kind == EventKind::Elim
            && e.source == crate::types::Source::Killfeed
            && !e.user_locked
            && e.raw_detail.as_deref().and_then(|r| resolve(r, &players)).is_some_and(|i| players[i].team.as_deref() == Some(OWN_SLOT) && !players[i].is_player)
        {
            // "You > teammate" in the killfeed is a revive, not an elim.
            e.status = crate::session::EventStatus::Removed;
            e.detail = None;
        } else if e.status != crate::session::EventStatus::Inferred {
            let teammate = e.raw_detail.as_deref().and_then(|r| resolve(r, &players)).is_some_and(|i| !enemy(&i));
            // A name no player has shows as read, unless it has characters
            // no name can have ("T�-FETT"): then it names nobody.
            let junk = e.raw_detail.as_deref().is_some_and(|r| !r.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ' ')));
            e.detail = if teammate || junk { None } else { e.raw_detail.clone() };
            e.team = None;
        }
    }

    // Leavers / joiners from scoreboard presence.
    let mut events: Vec<LobbyEvent> = Vec::new();
    // Join candidates: (player index, first read they're in). Decided after
    // every leaver is known, since a missed OCR row looks just like a joiner.
    let mut join_candidates: Vec<(usize, i64)> = Vec::new();
    // Only boards read during play: the post-match summary shows a partial,
    // greyed-out list, so someone missing from it hasn't left.
    let live_reads: Vec<&RosterRead> = reads.iter().filter(|r| m.ended_ms.is_none_or(|e| r.t_ms <= e)).collect();
    if live_reads.len() >= 3 {
        // Each row belongs to the one player it matches best ("SKILLEY" is
        // Skilley, not SkilledLuck, though the names are close).
        let owner = |row: &RosterRow, players: &[LobbyPlayer]| -> Option<usize> {
            players
                .iter()
                .enumerate()
                .map(|(i, p)| (i, p.aliases.iter().chain(std::iter::once(&p.name)).map(|a| name_similarity(a, &row.name)).fold(0.0f32, f32::max)))
                .filter(|(_, s)| *s >= 0.72)
                .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
                .map(|(i, _)| i)
        };
        let owners: Vec<Vec<Option<usize>>> = live_reads.iter().map(|r| r.rows.iter().map(|row| owner(row, &players)).collect()).collect();
        for (pi, p) in players.iter_mut().enumerate().filter(|(_, p)| p.confirmed && !p.is_player) {
            let present: Vec<(i64, bool, usize)> = live_reads
                .iter()
                .zip(&owners)
                .map(|(r, own)| {
                    let here = own.contains(&Some(pi));
                    let mates = r.rows.iter().zip(own).filter(|(row, o)| {
                        let s = if row.own { Some(OWN_SLOT) } else { row.rgb.and_then(slot_for) };
                        s.map(String::from) == p.team && **o != Some(pi)
                    }).count();
                    (r.t_ms, here, mates)
                })
                .collect();
            let first_here = present.iter().position(|x| x.1);
            let last_here = present.iter().rposition(|x| x.1);
            if let (Some(f), Some(l)) = (first_here, last_here) {
                // Absent from the last 2+ reads in which teammates were read.
                let tail: Vec<&(i64, bool, usize)> = present[l + 1..].iter().filter(|x| x.2 >= 1).collect();
                if tail.len() >= 3 {
                    p.left_ms = Some(tail[0].0);
                    events.push(LobbyEvent { t_ms: tail[0].0, kind: LobbyEventKind::Left, team: p.team.clone(), player: Some(p.name.clone()), by_team: None, source: "scoreboard".into() });
                }
                // Missing from 2+ earlier reads in which the team was listed.
                let before: Vec<&(i64, bool, usize)> = present[..f].iter().filter(|x| x.2 >= 2).collect();
                if before.len() >= 3 {
                    join_candidates.push((pi, present[f].0));
                }
            }
        }
    }
    // A joiner fills a slot someone on that team left (a missed OCR row has
    // no leaver to replace). They arrived after the leaver went, and by the
    // time they first showed up anywhere (killfeed or scoreboard).
    let chat_left: Vec<(i64, String)> = m.chat.iter().filter(|c| c.kind == ChatKind::Left).filter_map(|c| clean(&c.name_raw).map(|n| (c.t_ms, n))).collect();
    let left_at = |q: &LobbyPlayer| {
        let chat = chat_left.iter().filter(|(_, n)| q.aliases.iter().any(|a| name_similarity(a, n) >= 0.6) || name_similarity(&q.name, n) >= 0.6).map(|(t, _)| *t).min();
        chat.or(q.left_ms)
    };
    for (pi, t) in join_candidates {
        let team = players[pi].team.clone();
        let freed = players.iter().enumerate().filter(|(j, q)| *j != pi && q.team == team).filter_map(|(_, q)| left_at(q)).filter(|l| *l <= t).min();
        if let Some(lt) = freed {
            let p = &mut players[pi];
            let at = p.first_seen_ms.max(lt).min(t);
            p.joined_ms = Some(at);
            events.push(LobbyEvent { t_ms: at, kind: LobbyEventKind::Joined, team: p.team.clone(), player: Some(p.name.clone()), by_team: None, source: "scoreboard".into() });
        }
    }
    // Chat is authoritative and precise in time.
    for c in &m.chat {
        let who = resolve(&c.name_raw, &players);
        let name = who.map(|i| players[i].name.clone()).or_else(|| clean(&c.name_raw));
        let team = who.and_then(|i| players[i].team.clone());
        let kind = match c.kind {
            ChatKind::Left => LobbyEventKind::Left,
            ChatKind::Joined => LobbyEventKind::Joined,
        };
        events.retain(|e| !(e.kind == kind && e.player == name && e.source == "scoreboard"));
        // The same chat line read again while it's still on screen.
        if events.iter().any(|e| e.kind == kind && e.player == name && e.source == "chat" && (c.t_ms - e.t_ms).abs() <= 30_000) {
            continue;
        }
        if let Some(i) = who {
            match c.kind {
                ChatKind::Left => players[i].left_ms = Some(c.t_ms),
                ChatKind::Joined => players[i].joined_ms = Some(c.t_ms),
            }
        }
        events.push(LobbyEvent { t_ms: c.t_ms, kind, team, player: name, by_team: None, source: "chat".into() });
    }

    // Teams.
    let mut slots: Vec<String> = players.iter().filter_map(|p| p.team.clone()).collect();
    slots.sort();
    slots.dedup();
    let latest_teams: Vec<RosterTeam> = reads.last().map(|r| r.teams.clone()).unwrap_or_default();
    let mut teams: Vec<LobbyTeam> = slots
        .iter()
        .map(|s| {
            // Team colours are fixed in the game; a measured average can be
            // thrown off by a misread banner (yellow "EXTRACTED" as orange).
            let rgb = default_colour(s);
            let label = latest_teams.iter().find(|t| t.rgb.and_then(slot_for) == Some(s.as_str()));
            LobbyTeam {
                slot: s.clone(),
                rgb,
                own: s == OWN_SLOT,
                // The name read most often for this colour (one bad read can't win).
                name: {
                    let mut votes: BTreeMap<String, usize> = BTreeMap::new();
                    for t in reads.iter().flat_map(|r| r.teams.iter()).filter(|t| t.rgb.and_then(slot_for) == Some(s.as_str())) {
                        if let Some(n) = &t.name {
                            *votes.entry(n.clone()).or_default() += 1;
                        }
                    }
                    votes.into_iter().max_by_key(|(_, c)| *c).map(|(n, _)| n).or_else(|| label.and_then(|t| t.name.clone()))
                        // No board read named it ("THESHOCK&AWE" glued past
                        // reading, Galaxy ranked 2026-12-02): the killfeed's
                        // team-wipe rows in its colour, as an official name.
                        .or_else(|| {
                            m.kills
                                .iter()
                                .filter(|k| k.team_wipe)
                                .flat_map(|k| [(&k.killer_raw, k.killer_rgb), (&k.victim_raw, k.victim_rgb)])
                                .filter(|(_, rgb)| rgb.and_then(slot_for) == Some(s.as_str()))
                                .find_map(|(raw, _)| crate::detector::snap_team(official_team_names(), raw))
                        })
                },
                cash: label.and_then(|t| t.cash),
                // Whoever finished the match first, then anyone who left.
                players: {
                    let mut ps: Vec<&LobbyPlayer> = players.iter().filter(|p| p.team.as_deref() == Some(s)).collect();
                    ps.sort_by_key(|p| (p.left_ms.is_some(), p.left_ms.unwrap_or(0)));
                    ps.into_iter().map(|p| p.name.clone()).collect()
                },
                ..Default::default()
            }
        })
        .collect();
    for k in m.kills.iter().filter(|k| !k.revive && !k.team_wipe && !k.duplicate) {
        if let Some(t) = teams.iter_mut().find(|t| Some(&t.slot) == k.killer_team.as_ref()) {
            t.kills += 1;
        }
        if let Some(t) = teams.iter_mut().find(|t| Some(&t.slot) == k.victim_team.as_ref()) {
            t.deaths += 1;
        }
    }

    // Wipes: every current member of a team dead at once.
    for t in &mut teams {
        let members: Vec<String> = t.players.clone();
        if members.len() < 2 {
            continue;
        }
        let mut dead: BTreeMap<String, i64> = BTreeMap::new();
        let mut last_wipe = i64::MIN / 2;
        for k in m.kills.iter().filter(|k| !k.team_wipe && !k.duplicate) {
            let now = k.t_ms;
            dead.retain(|_, since| now - *since <= DEAD_MS);
            let Some(v) = &k.victim else { continue };
            if k.victim_team.as_ref() != Some(&t.slot) {
                continue;
            }
            if k.revive {
                dead.remove(v);
                continue;
            }
            dead.insert(v.clone(), now);
            let alive: Vec<&String> = members
                .iter()
                .filter(|p| {
                    let pl = players.iter().find(|x| &x.name == *p);
                    let gone = pl.map(|x| x.left_ms.map(|l| l <= now).unwrap_or(false) || x.joined_ms.map(|j| j > now).unwrap_or(false)).unwrap_or(false);
                    !gone && !dead.contains_key(*p)
                })
                .collect();
            if alive.is_empty() && now - last_wipe > DEAD_MS {
                last_wipe = now;
                t.wipes += 1;
                events.push(LobbyEvent { t_ms: now, kind: LobbyEventKind::Wipe, team: Some(t.slot.clone()), player: None, by_team: k.killer_team.clone(), source: "killfeed".into() });
            }
        }
    }
    // Killfeed team-wipe announcements.
    for (t_ms, team, by) in &team_wipes {
        let dup = events.iter().any(|e| e.kind == LobbyEventKind::Wipe && e.team == *team && (e.t_ms - t_ms).abs() <= 20_000);
        if dup {
            if let Some(e) = events.iter_mut().find(|e| e.kind == LobbyEventKind::Wipe && e.team == *team && (e.t_ms - t_ms).abs() <= 20_000) {
                e.source = "killfeed".into();
                if e.by_team.is_none() {
                    e.by_team = by.clone();
                }
            }
            continue;
        }
        if let Some(t) = teams.iter_mut().find(|t| Some(&t.slot) == team.as_ref()) {
            t.wipes += 1;
        }
        events.push(LobbyEvent { t_ms: *t_ms, kind: LobbyEventKind::Wipe, team: team.clone(), player: None, by_team: by.clone(), source: "killfeed".into() });
    }
    // Own-team wipe banners ("TEAM RESPAWN IN") confirm or add own wipes.
    for &w in &m.own_wipes {
        let known = events.iter().any(|e| e.kind == LobbyEventKind::Wipe && e.team.as_deref() == Some(OWN_SLOT) && (e.t_ms - w).abs() <= 20_000);
        if !known {
            let by = m.kills.iter().filter(|k| !k.revive && k.victim_team.as_deref() == Some(OWN_SLOT) && k.t_ms <= w && w - k.t_ms <= 20_000).last().and_then(|k| k.killer_team.clone());
            events.push(LobbyEvent { t_ms: w - 3_000, kind: LobbyEventKind::Wipe, team: Some(OWN_SLOT.into()), player: None, by_team: by, source: "screen".into() });
            if let Some(t) = teams.iter_mut().find(|t| t.own) {
                t.wipes += 1;
            }
        }
    }
    events.sort_by_key(|e| e.t_ms);
    teams.sort_by_key(|t| (!t.own, t.slot.clone()));
    let team_count = teams.len().max(if teams.iter().any(|t| t.slot == "purple") { 4 } else { 0 });
    m.lobby = Lobby { players, teams, events, team_count };
}

/// One player's counts on one board read: (time, elims, deaths, revives).
type BoardCounts = (i64, Option<i64>, Option<i64>, Option<i64>);

/// Each player's counts across the round's board reads, in time order: the
/// match start (all zeros, first round only), every live read, and the
/// summary board (whose deaths sit in the revives column).
fn board_timeline(m: &Match, players: &[LobbyPlayer], reads: &[RosterRead]) -> Vec<Vec<BoardCounts>> {
    let end = m.ended_ms.unwrap_or(i64::MAX);
    let summary = reads.iter().filter(|r| r.t_ms >= end).last();
    players
        .iter()
        .map(|p| {
            let mut v: Vec<BoardCounts> = Vec::new();
            if m.index <= 1 {
                v.push((m.started_ms, Some(0), Some(0), Some(0)));
            }
            let row_of = |r: &RosterRead| r.rows.iter().find(|row| std::iter::once(&p.name).chain(p.aliases.iter()).any(|a| name_similarity(a, &row.name) >= 0.72)).cloned();
            for r in reads.iter().filter(|r| r.t_ms < end) {
                if let Some(row) = row_of(r) {
                    v.push((r.t_ms, row.stats.elims, row.stats.deaths, row.stats.revives));
                }
            }
            if let Some(r) = summary {
                if let Some(row) = row_of(r) {
                    v.push((r.t_ms, row.stats.elims, row.stats.revives, None));
                }
            }
            v
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Killer,
    Victim,
    Reviver,
}

fn attribute_from_board(m: &mut Match, players: &[LobbyPlayer], reads: &[RosterRead]) {
    let timeline = board_timeline(m, players, reads);
    let idx_of = |n: &Option<String>| n.as_ref().and_then(|n| players.iter().position(|p| &p.name == n));
    // How much a player's count rose across the reads around `t`, and the
    // window: None when there's no read on one side or a value is missing.
    let rise = |pi: usize, role: Role, t: i64| -> Option<(i64, i64, i64)> {
        let tl = &timeline[pi];
        let a = tl.iter().filter(|c| c.0 <= t).last()?;
        let b = tl.iter().find(|c| c.0 >= t)?;
        let pick = |c: &BoardCounts| match role {
            Role::Killer => c.1,
            Role::Victim => c.2,
            Role::Reviver => c.3,
        };
        Some((pick(b)? - pick(a)?, a.0, b.0))
    };
    let usable = |k: &KillRec| !k.duplicate && !k.team_wipe;
    let n = m.kills.len();
    for i in 0..n {
        let k = m.kills[i].clone();
        if !usable(&k) {
            continue;
        }
        let (ki, vi) = (idx_of(&k.killer), idx_of(&k.victim));
        // Exactly one side unreadable, and not your own self-elimination.
        let (role, known, slot) = match (ki, vi) {
            (None, Some(v)) if !k.self_kill => (if k.revive { Role::Reviver } else { Role::Killer }, v, k.killer_team.clone()),
            (Some(kk), None) if !k.revive => (Role::Victim, kk, k.victim_team.clone()),
            _ => continue,
        };
        let known_role = if role == Role::Victim { Role::Killer } else { Role::Victim };
        let same_known = |j: &KillRec| j.revive == k.revive && idx_of(if known_role == Role::Victim { &j.victim } else { &j.killer }) == Some(known);
        // Readable rows with this side named, for the same known player.
        let twin = (0..n).find(|&j| {
            let r = &m.kills[j];
            let side = idx_of(if role == Role::Victim { &r.victim } else { &r.killer });
            // A readable row with this side named, or an earlier unreadable
            // one ("oss" then "oss LVI"): the same event read again.
            j != i && usable(r) && (r.t_ms - k.t_ms).abs() <= 10_000 && same_known(r) && (side.is_some_and(|x| slot.is_none() || players[x].team == slot) || (side.is_none() && r.t_ms < k.t_ms))
        });
        if twin.is_some() {
            // Same event read again, unless the known player's count over the
            // whole board window covers every row of them in it, this one too.
            let check = match known_role {
                Role::Victim if !k.revive => Some(Role::Victim),
                Role::Killer => Some(Role::Killer),
                _ => None,
            };
            let enough = check.and_then(|r| rise(known, r, k.t_ms)).is_some_and(|(r, a, b)| {
                let rows = (0..n).filter(|&j| usable(&m.kills[j]) && m.kills[j].t_ms > a && m.kills[j].t_ms <= b && same_known(&m.kills[j])).count() as i64;
                r >= rows
            });
            if !enough {
                m.kills[i].duplicate = true;
                continue;
            }
        }
        // A real event: whoever the board says it was, if only one fits.
        let pool: Vec<usize> = (0..players.len())
            .filter(|&p| players[p].confirmed || players[p].is_player)
            .filter(|&p| match &slot {
                Some(s) => players[p].team.as_deref() == Some(s.as_str()),
                // No colour: a kill is by someone on another team, a revive by a teammate.
                None => players[p].team.is_some() && (players[p].team == players[known].team) == k.revive,
            })
            .filter(|&p| p != known)
            .collect();
        let explained = |p: usize, a: i64, b: i64| {
            (0..n)
                .filter(|&j| j != i && usable(&m.kills[j]) && m.kills[j].t_ms > a && m.kills[j].t_ms <= b && m.kills[j].revive == k.revive)
                .filter(|&j| idx_of(if role == Role::Victim { &m.kills[j].victim } else { &m.kills[j].killer }) == Some(p))
                .count() as i64
        };
        let fits: Vec<usize> = pool.into_iter().filter(|&p| rise(p, role, k.t_ms).is_some_and(|(r, a, b)| r - explained(p, a, b) >= 1)).collect();
        if fits.len() == 1 {
            let p = &players[fits[0]];
            let r = &mut m.kills[i];
            if role == Role::Victim {
                r.victim = Some(p.name.clone());
                r.victim_team = p.team.clone();
            } else {
                r.killer = Some(p.name.clone());
                r.killer_team = p.team.clone();
            }
            r.team_involved = r.killer_team.as_deref() == Some(OWN_SLOT) || r.victim_team.as_deref() == Some(OWN_SLOT);
            r.player_involved |= p.is_player;
        }
    }
}

#[cfg(test)]
mod tests {
    /// Skyway ranked, 2026-12-01: the killfeed read "Humbug_DinkIage", the
    /// board HUMBUG_DINKLAGE (and once HUMBUG_DLNKLAGE).
    /// Fangwai ranked, 2026-12-01: the board read FRODO (its tag after);
    /// the killfeed read "Frodo_O" four times and "Frodo" twice.
    #[test]
    fn a_name_the_board_cut_short_takes_its_ending() {
        let r = [("Frodo_O", 4.0), ("Frodo", 2.0), ("Frod0LO", 1.0)];
        assert_eq!(super::longer_ending("Frodo", r.into_iter()), "Frodo_O");
        // A single read of a longer one is a run-on, not the name.
        assert_eq!(super::longer_ending("Frodo", [("Frodo", 3.0), ("Frodos", 1.0)].into_iter()), "Frodo");
        assert_eq!(super::longer_ending("Frodo", [("Frodo", 3.0), ("FrodoXX", 2.0)].into_iter()), "Frodo");
    }

    /// Fortune ranked R2, 2026-12-01: your elim's row read once as
    /// "El-Cascadero -> HILL" (jish, read right a second later). HILL is no
    /// cut of FlightlessNerd; "ero" and "caaero" are cuts of El-Cascadero.
    #[test]
    fn a_loose_likeness_is_no_cut_off_name() {
        assert!(!super::cut_off_of("HILL", "FlightlessNerd"));
        assert!(super::cut_off_of("ero", "El-Cascadero") && super::cut_off_of("caaero", "El-Cascadero"));
        assert!(!super::cut_off_of("El-Cascadero", "El-Cascadero"));
    }

    /// Galaxy ranked, 2026-12-02: ranked board rows lead with the RS, then
    /// the club tag ("25469 EEP ZEAL" is [JEEP] Zeal); "OH" is a whole name.
    #[test]
    fn rs_then_club_tag_then_name() {
        assert_eq!(super::clean("25469 EEP ZEAL").as_deref(), Some("ZEAL"));
        assert_eq!(super::clean("*25469 EEP ZEAL").as_deref(), Some("ZEAL"));
        assert_eq!(super::clean("28,908 SKRAM MOLDYCHEESE").as_deref(), Some("MOLDYCHEESE"));
        assert_eq!(super::clean_min("OHT*1330", 2).as_deref(), Some("OH"));
        assert_eq!(super::clean("OH"), None);
    }

    #[test]
    fn board_capitals_settle_i_and_l() {
        let b = [("HUMBUG_DINKLAGE", 3.0), ("HUMBUG_DLNKLAGE", 1.0), ("HUMBUG DINKLAGE", 1.0)];
        assert_eq!(super::settle_i_l("Humbug_DinkIage", b.into_iter()), "Humbug_Dinklage");
        // Not inside a word towards a capital I: the board read
        // playedby.nick as PIAYEDBY.NICK ten times.
        assert_eq!(super::settle_i_l("playedby.nlck", [("PIAYEDBY.NICK", 10.0)].into_iter()), "playedby.nlck");
        assert_eq!(super::settle_i_l("lmBatmann", [("IMBATMANN", 3.0)].into_iter()), "ImBatmann");
        assert_eq!(super::settle_i_l("luiegast", [("LUIEGAST", 3.0)].into_iter()), "luiegast");
        // No board read of the same spelling: left alone.
        assert_eq!(super::settle_i_l("Ilya", [("IGOR", 1.0)].into_iter()), "Ilya");
    }

    use super::*;

    use crate::session::{Event, EventStatus, Stats};
    use crate::types::Source;

    const BLUE: [u8; 3] = [32, 121, 158];
    const ORANGE: [u8; 3] = [213, 114, 28];
    const PINK: [u8; 3] = [200, 52, 132];

    fn kill(t: i64, k: &str, kc: [u8; 3], v: &str, vc: [u8; 3]) -> KillRec {
        KillRec { t_ms: t, killer_raw: k.into(), victim_raw: v.into(), killer_rgb: Some(kc), victim_rgb: Some(vc), ..Default::default() }
    }
    fn row(name: &str, rgb: Option<[u8; 3]>, own: bool) -> RosterRow {
        RosterRow { name: name.into(), rgb, own, stats: ScoreRow::default(), build: None, tag: None, rs: None, cells: false }
    }
    fn base() -> Match {
        Match {
            index: 1,
            label: "Match 1".into(),
            started_ms: 0,
            ended_ms: Some(600_000),
            end_kind: None,
            end_text: None,
            events: vec![],
            scoreboards: vec![],
            stats: Stats::default(),
            kills: vec![],
            roster_reads: vec![],
            chat: vec![],
            own_wipes: vec![],
            lobby: Lobby::default(),
            map: None,
        }
    }
    fn scoreboard_read(t: i64) -> RosterRead {
        RosterRead {
            t_ms: t,
            rows: vec![
                row("EL-CASCADERO#2196", None, true),
                row("BIGHOLE#5084", Some([21, 146, 191]), false),
                row("SKILLEDATLAS#5348", Some([21, 146, 191]), false),
                row("MRH4Y#2331", Some([209, 117, 28]), false),
                row("LUCKY_7#2982", Some([209, 117, 28]), false),
                row("SOL1DSHAG_V_UHD#8990", Some([209, 117, 28]), false),
                row("RODARIUSMARCELL#3890", Some([211, 62, 157]), false),
                row("ICEBEAR#6911", Some([211, 62, 157]), false),
                row("GREATJOUDINI#3733", Some([211, 62, 157]), false),
            ],
            teams: vec![],
        }
    }

    #[test]
    fn own_row_is_you_and_uncoloured_rows_add_nobody() {
        let mut m = base();
        let mut r = scoreboard_read(5_000);
        r.rows[0].name = "28,039.1_EL-CASCADE-RO".into();
        r.rows.push(row("YIKES", None, false));
        r.rows.push(row("SPACE NEXT SCOREBOARD", None, false));
        m.roster_reads.push(r);
        rebuild(&mut m, "El-Cascadero");
        let names: Vec<&str> = m.lobby.players.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(m.lobby.players.iter().filter(|p| p.is_player).count(), 1, "{names:?}");
        assert!(!names.iter().any(|n| n.contains("YIKES") || n.contains("SCOREBOARD")), "{names:?}");
        assert_eq!(names.len(), 9, "{names:?}");
    }

    /// Real cases (2026-12-01): the row reader split "ERIC_THE" at its
    /// underscore into tag ERIC and name THE (Kyoto), and kept only the
    /// "#2128" of "FRODO_O" behind a tag FRODO (Fangwai). The other reads of
    /// the row settle both.
    #[test]
    fn row_reader_tags_that_were_names() {
        let mut m = base();
        let mut a = scoreboard_read(5_000);
        a.rows[7].name = "THE".into();
        a.rows[7].tag = Some("ERIC".into());
        a.rows[7].cells = true;
        a.rows[4].name = "OT*2128".into();
        a.rows[4].tag = Some("FRODO".into());
        a.rows[4].cells = true;
        let mut b = scoreboard_read(60_000);
        b.rows[7].name = "ERIC_THE".into();
        b.rows[4].name = "FRODO_O".into();
        m.roster_reads = vec![a, b];
        m.kills.push(kill(70_000, "Frodo_O", ORANGE, "El-Cascadero", BLUE));
        m.kills.push(kill(90_000, "Frodo_O", ORANGE, "BIGHOLE", BLUE));
        rebuild(&mut m, "El-Cascadero");
        let names: Vec<&str> = m.lobby.players.iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"ERIC_THE") && !names.contains(&"THE"), "{names:?}");
        assert!(names.iter().any(|n| n.starts_with("Frodo")) && !names.iter().any(|n| n.contains("2128")), "{names:?}");
        assert_eq!(names.len(), 9, "{names:?}");
    }

    /// Real cases (2026-12-01): a club tag glued on in front of a name
    /// ("ÖÖRASPHX", Skyway), and a row read as only its club tag ("BREEN",
    /// Kyoto) with the same E/A/D/R as the player's own row a second later.
    #[test]
    fn glued_tags_and_tag_only_rows_are_their_player() {
        assert!(crate::text::name_similarity("ÖÖRASPHX", "RASPHX") >= 0.72);
        let mut m = base();
        let stats = |e: i64, a: i64, d: i64, r: i64| ScoreRow { elims: Some(e), assists: Some(a), deaths: Some(d), revives: Some(r), ..Default::default() };
        let mut reads = Vec::new();
        for (t, name, st) in [(5_000, "ICEBEAR#6911", stats(1, 2, 1, 0)), (455_000, "BREEN.'", stats(4, 6, 2, 2)), (456_000, "ICEBEAR#6911", stats(4, 6, 2, 2)), (500_000, "BREEN", stats(5, 6, 2, 2)), (501_000, "ICEBEAR#6911", stats(5, 6, 2, 2))] {
            let mut r = scoreboard_read(t);
            r.rows[7].name = name.into();
            r.rows[7].stats = st;
            r.rows[3].name = if t == 455_000 { "ÖÖMRH4Y".into() } else { "MRH4Y#2331".into() };
            reads.push(r);
        }
        m.roster_reads = reads;
        rebuild(&mut m, "El-Cascadero");
        let names: Vec<&str> = m.lobby.players.iter().map(|p| p.name.as_str()).collect();
        assert!(!names.iter().any(|n| n.contains("BREEN") || n.contains("ÖÖ")), "{names:?}");
        assert_eq!(names.len(), 9, "{names:?}");
    }

    /// Real case (Kyoto, 2026-12-01): a pink row read twice as only its club
    /// tag ("BREEN"), never with the same numbers as anyone, while another
    /// read showed that tag in front of a teammate's name.
    #[test]
    fn a_tag_seen_in_front_of_a_teammate_is_nobody() {
        let mut m = base();
        let mut reads = vec![scoreboard_read(5_000), scoreboard_read(200_000)];
        for (r, name) in reads.iter_mut().zip(["BREEN.'", "29,250 BREEN"]) {
            r.rows[7].name = name.into();
        }
        let mut c = scoreboard_read(600_000);
        c.rows[7].name = "30,5N BREEV ICEBEAR".into();
        c.rows.push(row("ICEBEAR#6911", Some([211, 62, 157]), false));
        reads.push(c);
        reads.extend([400_000, 450_000, 500_000].map(scoreboard_read));
        m.roster_reads = reads;
        rebuild(&mut m, "El-Cascadero");
        let names: Vec<String> = m.lobby.players.iter().map(|p| format!("{} {:?} {} {:?}", p.name, p.team, p.confirmed, p.aliases)).collect();
        assert!(!names.iter().any(|n| n.starts_with("BREEN")), "{names:#?}");
    }

    #[test]
    fn two_names_run_together_in_the_killfeed_name_nobody() {
        let mut m = base();
        let mut r = scoreboard_read(5_000);
        r.rows[1].name = "EATFRONT".into();
        m.roster_reads.push(r);
        m.kills.push(kill(10_000, "LUCKY_7", ORANGE, "EATFRONT FizzySta", BLUE));
        m.kills.push(kill(20_000, "LUCKY_7", ORANGE, "EATFRONT FizzySta", BLUE));
        rebuild(&mut m, "El-Cascadero");
        assert!(m.lobby.players.iter().any(|p| p.name == "EATFRONT"), "{:?}", m.lobby.players.iter().map(|p| &p.name).collect::<Vec<_>>());
    }

    #[test]
    fn a_clipped_tag_read_as_a_name_is_its_player() {
        let mut m = base();
        let mut r = scoreboard_read(5_000);
        r.rows[7].name = "MINDLESSLYMAX".into();
        r.rows[7].tag = Some("4K1NZ".into());
        m.roster_reads.push(r);
        let mut r2 = scoreboard_read(9_000);
        r2.rows[7].name = "KIN".into();
        m.roster_reads.push(r2);
        rebuild(&mut m, "El-Cascadero");
        let names: Vec<&str> = m.lobby.players.iter().map(|p| p.name.as_str()).collect();
        assert!(!names.contains(&"KIN") && names.len() == 9, "{names:?}");
    }

    #[test]
    fn one_revive_row_read_three_ways_counts_once() {
        let mut m = base();
        // A teammate who left right after: never on a board read.
        m.kills.push(kill(10_000, "El-Cascadero", BLUE, "like-turtle-por", BLUE));
        m.kills.push(kill(10_340, "El-Cascadero", BLUE, "e-turtle- or", BLUE));
        m.kills.push(kill(16_700, "ascadero", BLUE, "like-nude-por", BLUE));
        // A different revive later is its own.
        m.kills.push(kill(40_000, "El-Cascadero", BLUE, "like-turtle-por", BLUE));
        rebuild(&mut m, "El-Cascadero");
        let real: Vec<i64> = m.kills.iter().filter(|k| k.revive && !k.duplicate).map(|k| k.t_ms).collect();
        assert_eq!(real, vec![10_000, 40_000]);
        assert!(loosely_same("like-nude-por", "e-turtle- or") || loosely_same("like-turtle-por", "like-nude-por"));
        assert!(!loosely_same("IntenseWeapon", "tiktok-lingtik"));
    }

    #[test]
    fn scoreboard_corrects_messy_killfeed_names() {
        let mut m = base();
        m.kills.push(kill(10_000, "El-Cascadero", BLUE, "LKky_7", ORANGE));
        // Before any scoreboard: the misread stands.
        rebuild(&mut m, "El-Cascadero");
        assert_eq!(m.kills[0].victim.as_deref(), Some("LKky_7"));
        // After a clean scoreboard read, the name is corrected (killfeed casing kept when exact).
        m.kills.push(kill(20_000, "Lucky_7", ORANGE, "Bighole", BLUE));
        m.roster_reads.push(scoreboard_read(30_000));
        rebuild(&mut m, "El-Cascadero");
        assert_eq!(m.kills[0].victim.as_deref(), Some("Lucky_7"));
        assert_eq!(m.kills[0].victim_team.as_deref(), Some("orange"));
        assert!(m.kills[0].player_involved && m.kills[0].team_involved);
        assert_eq!(m.lobby.teams.len(), 3);
        assert!(m.lobby.teams[0].own);
        let orange = m.lobby.teams.iter().find(|t| t.slot == "orange").unwrap();
        assert_eq!(orange.players.len(), 3);
        // A killfeed spelling with a misread glyph never names anyone.
        m.kills.push(kill(40_000, "Luck\u{2022}_7", ORANGE, "Bighole", BLUE));
        m.kills.push(kill(50_000, "Lucky\u{e9}7", ORANGE, "Bighole", BLUE));
        m.kills.push(kill(55_000, "Lucky\u{e9}7", ORANGE, "Bighole", BLUE));
        rebuild(&mut m, "El-Cascadero");
        assert_eq!(m.kills[0].victim.as_deref(), Some("Lucky_7"));
    }

    /// Club tags (Nozomi, 2026-11-30): the killfeed can read only a tag for
    /// the name, the board can glue a tag onto a name, and the killfeed's
    /// team-wipe rows drop "The".
    #[test]
    fn club_tags_and_short_team_names() {
        let mut m = base();
        let tagged = |name: &str, rgb: Option<[u8; 3]>, own: bool, tag: Option<&str>| RosterRow { tag: tag.map(String::from), ..row(name, rgb, own) };
        m.roster_reads.push(RosterRead {
            t_ms: 1_000,
            rows: vec![
                tagged("EL-CASCADERO", None, true, Some("FFOLK")),
                tagged("AGENT_BLACK00", Some(BLUE), false, Some("LRG")),
                tagged("IMPOSINGSNIPER", Some(BLUE), false, Some("DEEFM")),
                tagged("MAIP33N", Some(ORANGE), false, Some("NSERT")),
                tagged("FIRE", Some(ORANGE), false, Some("CALI6")),
                tagged("EPICPOINT", Some(PINK), false, None),
                tagged("PHAROAJ", Some(PINK), false, None),
                tagged("UOFLERCEHAT", Some(PINK), false, None),
            ],
            teams: vec![
                RosterTeam { name: Some("The High Notes".into()), rgb: Some(BLUE), cash: Some(0) },
                RosterTeam { name: Some("The Ultra-Rares".into()), rgb: Some(PINK), cash: Some(0) },
            ],
        });
        // Another read has the name in parts, behind the same tag.
        m.roster_reads.push(RosterRead { t_ms: 1_500, rows: vec![row("EL-CASCADERO", None, true), tagged("AGENT BLACK00", Some(BLUE), false, Some("LRG"))], teams: vec![] });
        // A later read caught only the tag box of Agent's row.
        m.roster_reads.push(RosterRead { t_ms: 2_000, rows: vec![row("EL-CASCADERO", None, true), row("LRG", Some(BLUE), false), row("IMPOSINGSNIPER", Some(BLUE), false)], teams: vec![] });
        m.kills.push(kill(10_000, "LRG", BLUE, "MaiP33n", ORANGE));
        m.kills.push(kill(20_000, "FierceHat", PINK, "ImposingSniper", BLUE));
        m.kills.push(kill(30_000, "Hi Notes", BLUE, "Ultra-Rares", PINK));
        rebuild(&mut m, "El-Cascadero");
        let names: Vec<&str> = m.lobby.players.iter().map(|p| p.name.as_str()).collect();
        assert!(!names.contains(&"LRG"), "{names:?}");
        let agent = m.lobby.players.iter().find(|p| p.tags.iter().any(|t| t == "LRG")).unwrap();
        assert_eq!(m.kills[0].killer.as_deref(), Some(agent.name.as_str()));
        assert!(names.contains(&"FierceHat"), "{names:?}");
        assert!(m.kills[2].team_wipe);
    }

    #[test]
    fn revive_detected_by_team_and_wipe_inferred() {
        let mut m = base();
        m.roster_reads.push(scoreboard_read(1_000));
        m.kills.push(kill(10_000, "SkilledAtlas", BLUE, "El-Cascadero", BLUE));
        m.kills.push(kill(20_000, "El-Cascadero", BLUE, "Rodariusmarcell", PINK));
        m.kills.push(kill(22_000, "Bighole", BLUE, "Icebear", PINK));
        m.kills.push(kill(25_000, "El-Cascadero", BLUE, "Greatjoudini", PINK));
        rebuild(&mut m, "El-Cascadero");
        assert!(m.kills[0].revive);
        let wipes: Vec<&LobbyEvent> = m.lobby.events.iter().filter(|e| e.kind == LobbyEventKind::Wipe).collect();
        assert_eq!(wipes.len(), 1, "{:?}", m.lobby.events);
        assert_eq!(wipes[0].team.as_deref(), Some("pink"));
        assert_eq!(wipes[0].by_team.as_deref(), Some("blue"));
    }

    #[test]
    fn post_match_summary_columns() {
        // The greyed summary has no revives column: deaths read as revives.
        // Points never go down (a short read lost a digit).
        let mut m = base();
        m.ended_ms = Some(300_000);
        let mut live = scoreboard_read(100_000);
        let st = |e, d, r, o| ScoreRow { elims: Some(e), deaths: Some(d), revives: r, objective: Some(o), ..Default::default() };
        live.rows[3].stats = st(5, 7, Some(2), 2200);
        let mut short = scoreboard_read(200_000);
        short.rows[3].stats = st(6, 1110, None, 200);
        let mut summary = scoreboard_read(320_000);
        for r in summary.rows.iter_mut().filter(|r| !r.own) {
            r.rgb = Some([45, 89, 110]);
        }
        summary.rows[3].stats = ScoreRow { elims: Some(7), revives: Some(9), objective: Some(1900), ..Default::default() };
        m.roster_reads = vec![live, short, summary];
        rebuild(&mut m, "El-Cascadero");
        let p = m.lobby.players.iter().find(|p| p.name.starts_with("MRH4Y")).unwrap();
        let s = p.stats.clone().unwrap();
        assert_eq!((s.elims, s.deaths, s.revives, s.objective), (Some(7), Some(9), Some(2), Some(2200)));
    }

    #[test]
    fn post_match_rows_read_cell_by_cell_keep_their_columns() {
        let mut m = base();
        m.ended_ms = Some(300_000);
        m.roster_reads.push(scoreboard_read(100_000));
        let mut post = scoreboard_read(320_000);
        for r in post.rows.iter_mut() {
            r.cells = true;
            if !r.own {
                r.rgb = Some([45, 89, 110]);
            }
        }
        post.rows[3].stats = ScoreRow { elims: Some(7), assists: Some(4), deaths: Some(9), revives: Some(2), objective: Some(1_900), ..Default::default() };
        m.roster_reads.push(post);
        rebuild(&mut m, "El-Cascadero");
        let p = m.lobby.players.iter().find(|p| p.name.starts_with("MRH4Y")).unwrap();
        let s = p.stats.clone().unwrap();
        assert_eq!((s.elims, s.deaths, s.revives, s.objective), (Some(7), Some(9), Some(2), Some(1_900)));
    }

    #[test]
    fn leavers_and_backfillers_stay_on_the_team() {
        // Quick Cash: ICEBEAR leaves pink and SKILLEDLUCK (a name close to
        // nobody) fills in; GREATJOUDINI's misread "GREATJOUDlNI" is one person.
        let mut m = base();
        for t in [10_000, 60_000, 90_000] {
            m.roster_reads.push(scoreboard_read(t));
        }
        m.chat.push(ChatRec { t_ms: 100_000, kind: ChatKind::Left, name_raw: "ICEBEAR".into() });
        m.chat.push(ChatRec { t_ms: 103_000, kind: ChatKind::Left, name_raw: "ICEBEAR".into() });
        for t in [200_000, 260_000, 320_000] {
            let mut r = scoreboard_read(t);
            r.rows.retain(|x| !x.name.starts_with("ICEBEAR"));
            r.rows.push(row("SKILLEDLUCK#1111", Some([211, 62, 157]), false));
            if t == 260_000 {
                for x in r.rows.iter_mut().filter(|x| x.name.starts_with("GREAT")) {
                    x.name = "GREATJOUDlNI#3733".into();
                }
            }
            m.roster_reads.push(r);
        }
        m.ended_ms = Some(400_000);
        rebuild(&mut m, "El-Cascadero");
        let pink = m.lobby.teams.iter().find(|t| t.slot == "pink").unwrap();
        assert_eq!(pink.players.len(), 4, "{:?}", pink.players);
        assert_eq!(pink.players.last().map(String::as_str), Some("ICEBEAR"), "leaver listed last");
        let ev = |k: LobbyEventKind| m.lobby.events.iter().filter(|e| e.kind == k).map(|e| e.player.clone().unwrap_or_default()).collect::<Vec<_>>();
        assert_eq!(ev(LobbyEventKind::Left), vec!["ICEBEAR"]);
        assert_eq!(ev(LobbyEventKind::Joined), vec!["SKILLEDLUCK"]);
    }

    #[test]
    fn misread_revives_are_dropped() {
        // Fangwai: one real revive (you on a teammate) read several ways as
        // the row faded in, plus a "revived you" while you were alive.
        let mut m = base();
        m.roster_reads.push(scoreboard_read(1_000));
        m.kills.push(kill(42_000, "FFOLK El- asca ero", BLUE, "Bighole", BLUE));
        m.kills.push(kill(43_000, "FFOL", BLUE, "Cascadero", BLUE));
        m.kills.push(kill(49_000, "El-Cascadero", BLUE, "Bighole", BLUE));
        // A death, then picked up by a teammate whose name didn't read.
        m.events.push(Event { id: 1, t_ms: 113_000, kind: EventKind::Death, detail: None, raw_detail: None, team: None, source: Source::Popup, confidence: 0.9, status: EventStatus::Confirmed, range_start_ms: None, user_locked: false, user_who: None });
        m.kills.push(kill(119_000, "sca", BLUE, "scader", BLUE));
        rebuild(&mut m, "El-Cascadero");
        let shown: Vec<(i64, &str, &str)> = m.kills.iter().filter(|k| !k.duplicate).map(|k| (k.t_ms, k.killer.as_deref().unwrap_or(""), k.victim.as_deref().unwrap_or(""))).collect();
        assert_eq!(shown.len(), 2, "{shown:?}");
        assert_eq!(shown[0], (42_000, "El-Cascadero", "Bighole"));
        assert_eq!((shown[1].0, shown[1].2), (119_000, "El-Cascadero"));
    }

    #[test]
    fn no_wipe_when_deaths_are_spread_out() {
        let mut m = base();
        m.roster_reads.push(scoreboard_read(1_000));
        m.kills.push(kill(20_000, "El-Cascadero", BLUE, "Rodariusmarcell", PINK));
        m.kills.push(kill(60_000, "Bighole", BLUE, "Icebear", PINK));
        m.kills.push(kill(100_000, "El-Cascadero", BLUE, "Greatjoudini", PINK));
        rebuild(&mut m, "El-Cascadero");
        assert!(m.lobby.events.iter().all(|e| e.kind != LobbyEventKind::Wipe));
    }

    #[test]
    fn leaver_from_scoreboard_and_chat() {
        let mut m = base();
        for t in [10_000, 60_000] {
            m.roster_reads.push(scoreboard_read(t));
        }
        for t in [120_000, 180_000, 240_000] {
            let mut r = scoreboard_read(t);
            r.rows.retain(|x| !x.name.starts_with("ICEBEAR"));
            m.roster_reads.push(r);
        }
        rebuild(&mut m, "El-Cascadero");
        let left: Vec<&LobbyEvent> = m.lobby.events.iter().filter(|e| e.kind == LobbyEventKind::Left).collect();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].player.as_deref(), Some("ICEBEAR"));
        assert_eq!(left[0].t_ms, 120_000);
        // Chat gives the precise time and replaces the scoreboard guess.
        m.chat.push(ChatRec { t_ms: 95_000, kind: ChatKind::Left, name_raw: "Icebear".into() });
        rebuild(&mut m, "El-Cascadero");
        let left: Vec<&LobbyEvent> = m.lobby.events.iter().filter(|e| e.kind == LobbyEventKind::Left).collect();
        assert_eq!(left.len(), 1);
        assert_eq!((left[0].t_ms, left[0].source.as_str()), (95_000, "chat"));
    }

    #[test]
    fn popup_elim_gets_victim_from_killfeed() {
        let mut m = base();
        m.roster_reads.push(scoreboard_read(1_000));
        m.events.push(Event { id: 1, t_ms: 50_000, kind: EventKind::Elim, detail: None, raw_detail: None, team: None, source: Source::Popup, confidence: 0.7, status: EventStatus::Unverified, range_start_ms: None, user_locked: false, user_who: None });
        m.kills.push(kill(52_000, "El-Cascadero", BLUE, "Lucky_7", ORANGE));
        rebuild(&mut m, "El-Cascadero");
        assert_eq!(m.events[0].detail.as_deref(), Some("Lucky_7"));
        assert_eq!(m.events[0].team.as_deref(), Some("orange"));
    }

    /// Your own elimination (a killer-less row naming you) is a death, never
    /// your elim: a nameless elim popup beside it doesn't take it.
    #[test]
    fn a_self_kill_row_is_not_your_elim() {
        let mut m = base();
        m.roster_reads.push(scoreboard_read(1_000));
        m.events.push(Event { id: 1, t_ms: 50_000, kind: EventKind::Elim, detail: None, raw_detail: None, team: None, source: Source::Popup, confidence: 0.7, status: EventStatus::Unverified, range_start_ms: None, user_locked: false, user_who: None });
        m.kills.push(KillRec { t_ms: 51_000, killer_raw: String::new(), victim_raw: "El-Cascadero".into(), victim_rgb: Some(BLUE), ..Default::default() });
        rebuild(&mut m, "El-Cascadero");
        assert!(m.kills[0].self_kill, "{:?}", m.kills[0]);
        assert_ne!(m.events[0].detail.as_deref(), Some("El-Cascadero"));
    }

    /// Galaxy ranked, 2026-12-02: purple's label never read on the board
    /// ("THESHOCK&AWE"); its team-wipe row in the killfeed names it.
    #[test]
    fn a_team_unnamed_on_the_board_takes_its_wipe_row_name() {
        let mut m = base();
        m.roster_reads.push(scoreboard_read(1_000));
        m.kills.push(KillRec { t_ms: 300_000, killer_raw: "The Shock Awe".into(), victim_raw: "The Overdogs".into(), killer_rgb: Some([151, 69, 252]), victim_rgb: Some([0, 140, 196]), ..Default::default() });
        m.roster_reads[0].rows.push(row("TURBO", Some([140, 82, 214]), false));
        rebuild(&mut m, "El-Cascadero");
        assert_eq!(m.lobby.teams.iter().find(|t| t.slot == "purple").and_then(|t| t.name.as_deref()), Some("The Shock & Awe"));
    }

    /// Galaxy ranked, 2026-12-02: the third pink row read twice as only its
    /// club tag box, "(CFIJ$]". It names nobody; the team stays three.
    #[test]
    fn a_tag_box_alone_is_no_player() {
        assert_eq!(super::tag_box_only("(CFIJ$]").as_deref(), Some("CFIJ"));
        assert_eq!(super::tag_box_only("[LRG]").as_deref(), Some("LRG"));
        assert_eq!(super::tag_box_only("[LRG] AGENT"), None);
        assert_eq!(super::tag_box_only("CFIJ"), None);
        let mut m = base();
        let mut r = scoreboard_read(1_000);
        r.rows.push(row("(CFIJ$]", Some([211, 62, 157]), false));
        m.roster_reads.push(r);
        rebuild(&mut m, "El-Cascadero");
        assert!(!m.lobby.players.iter().any(|p| norm_alnum(&p.name).contains("CFIJ")), "{:?}", m.lobby.players.iter().map(|p| &p.name).collect::<Vec<_>>());
        assert_eq!(m.lobby.teams.iter().find(|t| t.slot == "pink").map(|t| t.players.len()), Some(3));
    }

    /// A name the user gave while watching stands over every read, and
    /// handing it back lets the reads name it again.
    #[test]
    fn a_name_given_by_hand_stands() {
        let mut m = base();
        m.roster_reads.push(scoreboard_read(1_000));
        m.events.push(Event { id: 1, t_ms: 50_000, kind: EventKind::Elim, detail: None, raw_detail: None, team: None, source: Source::Popup, confidence: 0.7, status: EventStatus::Unverified, range_start_ms: None, user_locked: true, user_who: Some("ICEBEAR".into()) });
        m.kills.push(kill(52_000, "El-Cascadero", BLUE, "Lucky_7", ORANGE));
        rebuild(&mut m, "El-Cascadero");
        assert_eq!((m.events[0].detail.as_deref(), m.events[0].team.as_deref()), (Some("ICEBEAR"), Some("pink")));
        m.events[0].user_who = None;
        rebuild(&mut m, "El-Cascadero");
        assert_eq!(m.events[0].detail.as_deref(), Some("Lucky_7"));
    }

    #[test]
    fn killfeed_team_wipe_row_becomes_a_wipe() {
        let mut m = base();
        let mut r = scoreboard_read(1_000);
        r.teams = vec![
            RosterTeam { name: Some("The Jet Setters".into()), rgb: Some([21, 146, 191]), cash: Some(0) },
            RosterTeam { name: Some("The Overdogs".into()), rgb: Some([211, 62, 157]), cash: Some(0) },
        ];
        m.roster_reads.push(r);
        m.kills.push(kill(50_000, "te Jet Setters", BLUE, "The Overdogs", PINK));
        rebuild(&mut m, "El-Cascadero");
        rebuild(&mut m, "El-Cascadero"); // rebuilding must not lose evidence
        assert!(m.kills.iter().all(|k| k.team_wipe));
        assert!(m.lobby.players.iter().all(|p| !p.name.to_uppercase().contains("OVERDOGS")));
        let w: Vec<&LobbyEvent> = m.lobby.events.iter().filter(|e| e.kind == LobbyEventKind::Wipe).collect();
        assert_eq!(w.len(), 1);
        assert_eq!((w[0].team.as_deref(), w[0].by_team.as_deref()), (Some("pink"), Some("blue")));
    }

    #[test]
    fn slots_from_real_colours() {
        assert_eq!(slot_for(BLUE), Some("blue"));
        assert_eq!(slot_for(ORANGE), Some("orange"));
        assert_eq!(slot_for(PINK), Some("pink"));
        assert_eq!(slot_for([140, 82, 214]), Some("purple"));
        assert_eq!(slot_for([200, 200, 200]), None);
    }
}

/// How long one killfeed row stays up: a second revive row by the same
/// reviver of a similar name within this is the same row read again.
const REVIVE_ROW_MS: i64 = 10_000;

/// Two OCR spellings that may be one name: similar, or sharing a run of four
/// or more letters/digits.
fn loosely_same(a: &str, b: &str) -> bool {
    let (a, b) = (norm_alnum(a).to_lowercase(), norm_alnum(b).to_lowercase());
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if name_similarity(&a, &b) >= 0.6 {
        return true;
    }
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut best = 0;
    let mut prev = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        let mut cur = vec![0usize; b.len() + 1];
        for j in 1..=b.len() {
            if a[i - 1] == b[j - 1] {
                cur[j] = prev[j - 1] + 1;
                best = best.max(cur[j]);
            }
        }
        prev = cur;
    }
    best >= 4
}
