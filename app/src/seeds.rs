//! Team seeds in ranked tournaments.
//!
//! The game seeds the teams by RS and prints the seed after a team's name:
//! "THE KINGFISH (1)". Where it shows:
//! - the bracket, lobby, loading screen and round recap: your own team only,
//!   with its RS under the bracket label;
//! - the final TOURNAMENT RESULT tab: every team that has finished, with its RS
//!   in the SCORE column. Teams still playing (you went out early) show their
//!   RS but no seed.
//!
//! The seed is rank by team RS, highest first, so a team that has an RS but no
//! seed read gets one from that order, marked `inferred`, and only when the
//! seeds that were read agree with the RS order.
//!
//! The detector reads one frame at a time (`parse_reads`); a session keeps the
//! reads as tallies and works the seeds out from the majority (`resolve`).

use serde::{Deserialize, Serialize};

use crate::types::OcrLine;

/// Tournaments are 8 teams today; read seeds above this are misreads.
pub const MAX_SEED: u32 = 16;
/// Teams in a ranked tournament: seeds are inferred only when all have an RS.
const TOURNAMENT_TEAMS: usize = 8;
/// Distinct reads kept per game (garbled names make many).
const MAX_TALLIES: usize = 400;

/// One team label read off one frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedRead {
    /// The official team name, when the label could be matched to one.
    pub name: Option<String>,
    pub seed: Option<u32>,
    /// The team's RS, printed beside (final tab) or under (bracket) the label.
    pub rs: Option<i32>,
    /// The only seeded label on the frame, off the final tab: your own team.
    #[serde(default)]
    pub solo: bool,
}

/// A distinct read and how many frames gave it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedTally {
    pub read: SeedRead,
    pub n: u32,
}

/// A team's seed and RS as shown in the report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamSeed {
    pub name: String,
    pub seed: Option<u32>,
    pub rs: Option<i32>,
    /// Worked out from the RS order, not read on screen.
    #[serde(default)]
    pub inferred: bool,
}

/// What the reads add up to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolved {
    pub own_seed: Option<u32>,
    pub teams: Option<u32>,
    pub team_seeds: Vec<TeamSeed>,
}

/// Add reads to a game's tallies.
pub fn add_reads(tallies: &mut Vec<SeedTally>, reads: &[SeedRead]) {
    for r in reads {
        if let Some(t) = tallies.iter_mut().find(|t| t.read == *r) {
            t.n += 1;
        } else if tallies.len() < MAX_TALLIES {
            tallies.push(SeedTally { read: r.clone(), n: 1 });
        }
    }
}

/// "THE RETROS (4)" -> ("THE RETROS", 4). A lone "(1)" has an empty name.
fn split_seed(text: &str) -> Option<(String, u32)> {
    let t = text.trim().strip_suffix(')')?;
    let (head, num) = t.rsplit_once('(')?;
    let num = num.trim();
    if num.is_empty() || num.len() > 2 || !num.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n: u32 = num.parse().ok()?;
    (1..=MAX_SEED).contains(&n).then(|| (head.trim().to_string(), n))
}

/// A team RS as the result screens print it: "101,163 RS" ("101.163 R5",
/// "105, 135 RS"). RS has up to six digits here, past what the scoreboard's
/// `rs_value` takes. The unit has to be there: the same screens print other
/// numbers.
fn rs_of(text: &str) -> Option<i32> {
    let t: String = text.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_uppercase();
    let t = t.strip_suffix("RS").or_else(|| t.strip_suffix("R5"))?;
    let (hi, lo) = t.split_once([',', '.'])?;
    if !(1..=3).contains(&hi.len()) || lo.len() != 3 || !hi.chars().chain(lo.chars()).all(|c| c.is_ascii_digit()) {
        return None;
    }
    let v: i32 = format!("{hi}{lo}").parse().ok()?;
    (1_000..=999_999).contains(&v).then_some(v)
}

/// Garbled team names still start like "THE" ("THHE", "TH"); unrelated labels
/// that end in a number ("Online Friends (9)") don't.
fn team_like(raw: &str) -> bool {
    let u = raw.trim().to_uppercase();
    u.starts_with("TH") || u.starts_with("TE ") || u.starts_with("HE ")
}

struct Label {
    x: f32,
    cy: f32,
    name: Option<String>,
    seed: Option<u32>,
    /// Looks like a team's own label (a name, or a lone "(1)").
    teamish: bool,
}

/// The seeded team labels of one frame, with the RS beside or under each.
/// `names` is the official team list.
pub fn parse_reads(names: &[String], lines: &[OcrLine]) -> Vec<SeedRead> {
    let rs_lines: Vec<(f32, f32, i32)> = lines.iter().filter(|l| l.text.chars().count() <= 40).filter_map(|l| Some((l.words.first()?.x, l.cy(), rs_of(&l.text)?))).collect();
    let mut labels: Vec<Label> = Vec::new();
    for l in lines {
        let Some(w) = l.words.first() else { continue };
        if l.text.chars().count() > 40 || rs_of(&l.text).is_some() {
            continue;
        }
        let (raw, seed) = match split_seed(&l.text) {
            Some((r, s)) => (r, Some(s)),
            None => (l.text.clone(), None),
        };
        // Names without a seed only matter beside an RS (the final tab).
        if seed.is_none() && rs_lines.is_empty() {
            continue;
        }
        let name = crate::detector::snap_team(names, &raw);
        if seed.is_none() && name.is_none() {
            continue;
        }
        let teamish = name.is_some() || raw.is_empty() || team_like(&raw);
        labels.push(Label { x: w.x, cy: l.cy(), name, seed, teamish });
    }
    // Final tab: the RS sits on the label's row in the SCORE column. Bracket:
    // it is right under the label.
    let rs_for = |lab: &Label| -> Option<(i32, bool)> {
        let beside = rs_lines
            .iter()
            .filter(|r| (r.1 - lab.cy).abs() < 0.012 && r.0 > lab.x + 0.10 && r.0 < lab.x + 0.45)
            .min_by(|a, b| (a.0 - lab.x).total_cmp(&(b.0 - lab.x)));
        if let Some(r) = beside {
            return Some((r.2, true));
        }
        rs_lines
            .iter()
            .filter(|r| r.1 - lab.cy > 0.01 && r.1 - lab.cy < 0.045 && (r.0 - lab.x).abs() < 0.06)
            .min_by(|a, b| (a.1 - lab.cy).total_cmp(&(b.1 - lab.cy)))
            .map(|r| (r.2, false))
    };
    let seeded = labels.iter().filter(|l| l.seed.is_some() && l.teamish).count();
    let mut out: Vec<SeedRead> = Vec::new();
    for lab in &labels {
        let pair = rs_for(lab);
        let read = match lab.seed {
            Some(_) if lab.teamish || pair.is_some() => SeedRead {
                name: lab.name.clone(),
                seed: lab.seed,
                rs: pair.map(|p| p.0),
                solo: seeded == 1 && lab.teamish && !pair.is_some_and(|p| p.1),
            },
            // A team without a seed counts only on the final tab's RS column.
            None => match pair {
                Some((rs, true)) => SeedRead { name: lab.name.clone(), seed: None, rs: Some(rs), solo: false },
                _ => continue,
            },
            _ => continue,
        };
        if !out.contains(&read) {
            out.push(read);
        }
    }
    out
}

fn bump<T: PartialEq>(v: &mut Vec<(T, u32)>, k: T, n: u32) {
    match v.iter_mut().find(|x| x.0 == k) {
        Some(x) => x.1 += n,
        None => v.push((k, n)),
    }
}

/// The value most reads agree on (the earliest on a tie).
fn top<T: Copy>(v: &[(T, u32)]) -> Option<T> {
    let mut best: Option<(T, u32)> = None;
    for &(k, n) in v {
        if !matches!(best, Some(b) if n <= b.1) {
            best = Some((k, n));
        }
    }
    best.map(|b| b.0)
}

struct Entry {
    name: String,
    seeds: Vec<(u32, u32)>,
    rss: Vec<(i32, u32)>,
}

/// Work the seeds out from the tallies. `own` is your team's name when known.
pub fn resolve(tallies: &[SeedTally], own: Option<&str>) -> Resolved {
    let mut entries: Vec<Entry> = Vec::new();
    for t in tallies {
        let Some(name) = &t.read.name else { continue };
        let i = match entries.iter().position(|e| e.name.eq_ignore_ascii_case(name)) {
            Some(i) => i,
            None => {
                entries.push(Entry { name: name.clone(), seeds: Vec::new(), rss: Vec::new() });
                entries.len() - 1
            }
        };
        if let Some(s) = t.read.seed {
            bump(&mut entries[i].seeds, s, t.n);
        }
        if let Some(r) = t.read.rs {
            bump(&mut entries[i].rss, r, t.n);
        }
    }
    // A label cut short ("IGS (8)") still has the team's RS beside it.
    for t in tallies.iter().filter(|t| t.read.name.is_none()) {
        let (Some(seed), Some(rs)) = (t.read.seed, t.read.rs) else { continue };
        let mut hit = entries.iter_mut().filter(|e| top(&e.rss) == Some(rs));
        if let (Some(e), None) = (hit.next(), hit.next()) {
            bump(&mut e.seeds, seed, t.n);
        }
    }
    let mut solo_seeds: Vec<(u32, u32)> = Vec::new();
    let mut solo_rs: Vec<(i32, u32)> = Vec::new();
    for t in tallies.iter().filter(|t| t.read.solo) {
        if let Some(s) = t.read.seed {
            bump(&mut solo_seeds, s, t.n);
            if let Some(r) = t.read.rs {
                bump(&mut solo_rs, r, t.n);
            }
        }
    }

    let mut teams: Vec<TeamSeed> = entries
        .iter()
        .map(|e| TeamSeed { name: e.name.clone(), seed: top(&e.seeds), rs: top(&e.rss), inferred: false })
        .collect();
    let own_i = own.and_then(|o| teams.iter().position(|t| t.name.eq_ignore_ascii_case(o)));
    let own_seed = own_i.and_then(|i| teams[i].seed).or_else(|| top(&solo_seeds));
    // Your own label when it never read cleanly: the seed alone, off the bracket.
    if let Some(seed) = own_seed {
        match (own_i, own) {
            (Some(i), _) => {
                teams[i].seed.get_or_insert(seed);
                if teams[i].rs.is_none() {
                    teams[i].rs = top(&solo_rs);
                }
            }
            (None, Some(name)) => teams.push(TeamSeed { name: name.to_string(), seed: Some(seed), rs: top(&solo_rs), inferred: false }),
            _ => {}
        }
    }
    // Two teams can't share a seed: the one read more often keeps it.
    for s in 1..=MAX_SEED {
        let mut with: Vec<usize> = (0..teams.len()).filter(|&i| teams[i].seed == Some(s)).collect();
        if with.len() > 1 {
            let votes = |i: usize| entries.iter().find(|e| e.name == teams[i].name).and_then(|e| e.seeds.iter().find(|x| x.0 == s)).map_or(0, |x| x.1);
            with.sort_by_key(|&i| std::cmp::Reverse(votes(i)));
            for &i in &with[1..] {
                teams[i].seed = None;
            }
        }
    }

    infer(&mut teams, TOURNAMENT_TEAMS);
    teams.retain(|t| t.seed.is_some() || t.rs.is_some());
    teams.sort_by(|a, b| match (a.seed, b.seed) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => b.rs.cmp(&a.rs),
    });
    let known = teams.len() as u32;
    let count = (known >= 2).then(|| known.max(teams.iter().filter_map(|t| t.seed).max().unwrap_or(0)));
    Resolved { own_seed, teams: count, team_seeds: teams }
}

/// Seeds for the teams that have an RS and no read seed: their rank by RS,
/// highest first. Only when the seeds that were read agree with that order.
fn infer(teams: &mut [TeamSeed], expected: usize) {
    let mut by_rs: Vec<usize> = (0..teams.len()).filter(|&i| teams[i].rs.is_some()).collect();
    by_rs.sort_by_key(|&i| std::cmp::Reverse(teams[i].rs));
    // A team whose RS was never read would push every team below it down a
    // rank: rank only when every team of the tournament has an RS.
    if by_rs.len() != expected {
        return;
    }
    if by_rs.windows(2).any(|w| teams[w[0]].rs == teams[w[1]].rs) {
        return;
    }
    let rank = |pos: usize| pos as u32 + 1;
    for (pos, &i) in by_rs.iter().enumerate() {
        if teams[i].seed.is_some_and(|s| s != rank(pos)) {
            return;
        }
    }
    let read: Vec<u32> = teams.iter().filter_map(|t| t.seed).collect();
    let fills: Vec<(usize, u32)> = by_rs.iter().enumerate().filter(|&(_, &i)| teams[i].seed.is_none()).map(|(pos, &i)| (i, rank(pos))).collect();
    if fills.iter().any(|(_, r)| read.contains(r)) {
        return;
    }
    for (i, r) in fills {
        teams[i].seed = Some(r);
        teams[i].inferred = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Observation;
    use std::collections::HashMap;

    fn fixtures() -> HashMap<String, Vec<Observation>> {
        serde_json::from_str(include_str!("seeds_fixtures.json")).expect("fixtures parse")
    }

    fn names() -> Vec<String> {
        crate::hud::HudProfile::default_profile().def.rules.team_names
    }

    /// The reads of a set of observations, the way the detector feeds them
    /// (text upper-cased).
    fn tallies(obs: &[Observation]) -> Vec<SeedTally> {
        let names = names();
        let mut t = Vec::new();
        for o in obs {
            let lines: Vec<OcrLine> = o.lines.iter().cloned().map(|mut l| {
                l.text = l.text.to_uppercase();
                l
            }).collect();
            add_reads(&mut t, &parse_reads(&names, &lines));
        }
        t
    }

    fn seed_of(r: &Resolved, name: &str) -> Option<(Option<u32>, Option<i32>, bool)> {
        r.team_seeds.iter().find(|t| t.name == name).map(|t| (t.seed, t.rs, t.inferred))
    }

    #[test]
    fn own_seed_from_the_bracket_with_its_rs() {
        let f = fixtures();
        let t = tallies(&f["bracket_own"]);
        // Name unknown: the lone label on the screen is ours.
        let r = resolve(&t, None);
        assert_eq!(r.own_seed, Some(1));
        // The label's RS is read under it ("101.163 RS", "101,163 R5").
        assert!(t.iter().any(|x| x.read.rs == Some(101_163) && x.read.seed == Some(1)), "{t:?}");
        // Name known: the same seed, with the team's row.
        let r = resolve(&t, Some("The Kingfish"));
        assert_eq!(r.own_seed, Some(1));
        assert_eq!(seed_of(&r, "The Kingfish"), Some((Some(1), Some(101_163), false)));
    }

    #[test]
    fn own_seed_from_the_knocked_out_bracket_and_the_recap() {
        let f = fixtures();
        let r = resolve(&tallies(&f["out_bracket"]), None);
        assert_eq!(r.own_seed, Some(2));
        let r = resolve(&tallies(&f["recap"]), None);
        assert_eq!(r.own_seed, Some(1), "garbled name: {:?}", tallies(&f["recap"]));
    }

    #[test]
    fn all_eight_seeds_and_rs_from_the_final_tab() {
        let f = fixtures();
        let r = resolve(&tallies(&f["won_tab"]), Some("The Kingfish"));
        let want = [
            ("The Kingfish", 1, 101_163),
            ("The Overdogs", 8, 81_161),
            ("The Retros", 4, 91_182),
            ("The Steamrollers", 3, 93_626),
            ("The Jet Setters", 7, 81_433),
            ("The Vogues", 5, 90_118),
            ("The Powerhouses", 6, 84_966),
            ("The High Notes", 2, 96_071),
        ];
        for (name, seed, rs) in want {
            assert_eq!(seed_of(&r, name), Some((Some(seed), Some(rs), false)), "{name}: {:?}", r.team_seeds);
        }
        assert_eq!(r.team_seeds.len(), 8);
        assert_eq!(r.teams, Some(8));
        assert_eq!(r.own_seed, Some(1));
        let order: Vec<u32> = r.team_seeds.iter().filter_map(|t| t.seed).collect();
        assert_eq!(order, (1..=8).collect::<Vec<_>>());
    }

    #[test]
    fn knocked_out_tab_reads_four_and_infers_four_from_rs() {
        let f = fixtures();
        let mut t = tallies(&f["out_tab"]);
        add_reads(&mut t, &tallies(&f["out_bracket"]).into_iter().map(|x| x.read).collect::<Vec<_>>());
        let r = resolve(&t, Some("The Socialites"));
        let want = [
            ("The Overdogs", 1, 110_676, false),
            ("The Socialites", 2, 105_135, false),
            ("The Mighty", 3, 102_882, false),
            ("The Live Wires", 4, 102_768, false),
            ("The Boundless", 5, 101_346, true),
            ("The Tough Shells", 6, 94_865, true),
            ("The Steamrollers", 7, 94_247, true),
            ("The Big Splash", 8, 93_821, true),
        ];
        for (name, seed, rs, inferred) in want {
            assert_eq!(seed_of(&r, name), Some((Some(seed), Some(rs), inferred)), "{name}: {:?}", r.team_seeds);
        }
        assert_eq!(r.own_seed, Some(2));
        assert_eq!(r.teams, Some(8));
    }

    #[test]
    fn no_inference_when_read_seeds_disagree_with_rs_order() {
        let mut teams = vec![
            TeamSeed { name: "A".into(), seed: Some(1), rs: Some(100_000), inferred: false },
            TeamSeed { name: "B".into(), seed: Some(3), rs: Some(99_000), inferred: false },
            TeamSeed { name: "C".into(), seed: None, rs: Some(98_000), inferred: false },
        ];
        infer(&mut teams, 3);
        assert_eq!(teams[2].seed, None);
        // A tie in RS can't be ranked either.
        let mut teams = vec![
            TeamSeed { name: "A".into(), seed: Some(1), rs: Some(100_000), inferred: false },
            TeamSeed { name: "B".into(), seed: None, rs: Some(99_000), inferred: false },
            TeamSeed { name: "C".into(), seed: None, rs: Some(99_000), inferred: false },
        ];
        infer(&mut teams, 3);
        assert_eq!((teams[1].seed, teams[2].seed), (None, None));
    }

    #[test]
    fn no_inference_when_a_teams_rs_is_missing() {
        let f = fixtures();
        let mut t = tallies(&f["out_tab"]);
        add_reads(&mut t, &tallies(&f["out_bracket"]).into_iter().map(|x| x.read).collect::<Vec<_>>());
        // Drop one still-playing team's RS (an OCR miss).
        t.retain(|x| x.read.rs != Some(94_247));
        let r = resolve(&t, Some("The Socialites"));
        assert!(r.team_seeds.iter().all(|x| !x.inferred), "{:?}", r.team_seeds);
        assert_eq!(seed_of(&r, "The Boundless").map(|x| x.0), Some(None));
        assert_eq!(seed_of(&r, "The Overdogs").map(|x| x.0), Some(Some(1)));
    }

    #[test]
    fn garbled_names_still_resolve() {
        let names = names();
        for raw in ["THHE KINGFISH", "THE KINGFISH", "THE KINGFISH (1)"] {
            let raw = split_seed(raw).map_or(raw.to_string(), |s| s.0);
            assert_eq!(crate::detector::snap_team(&names, &raw).as_deref(), Some("The Kingfish"), "{raw}");
        }
        let f = fixtures();
        let t = tallies(&f["won_tab"]);
        assert!(t.iter().any(|x| x.read.name.as_deref() == Some("The Overdogs") && x.read.seed == Some(8)));
        // Cut-short labels ("IGS (8)") still get their seed through the RS.
        let r = resolve(&t, None);
        assert_eq!(seed_of(&r, "The Overdogs").map(|x| x.0), Some(Some(8)));
    }

    #[test]
    fn other_screens_give_no_seed() {
        let f = fixtures();
        let t = tallies(&f["plain"]);
        let r = resolve(&t, Some("The Kingfish"));
        assert_eq!(r, Resolved::default(), "{t:?}");
        assert!(t.is_empty(), "{t:?}");
    }

    #[test]
    fn seeds_split_and_rs_parse() {
        assert_eq!(split_seed("THE RETROS (4)"), Some(("THE RETROS".into(), 4)));
        assert_eq!(split_seed("(1)"), Some((String::new(), 1)));
        assert_eq!(split_seed("SH(12)"), Some(("SH".into(), 12)));
        assert_eq!(split_seed("X (0)"), None);
        assert_eq!(split_seed("X (17)"), None);
        assert_eq!(rs_of("101,163 RS"), Some(101_163));
        assert_eq!(rs_of("101.163 R5"), Some(101_163));
        assert_eq!(rs_of("105, 135 RS"), Some(105_135));
        assert_eq!(rs_of("93,626 RS"), Some(93_626));
        assert_eq!(rs_of("+552 RS"), None);
        assert_eq!(rs_of("33,247"), None);
    }
}
