//! Reconcile OCR-detected events with scoreboard reads.
//!
//! The scoreboard is the source of truth whenever the player opens it. For each
//! interval between consecutive (accepted) scoreboard reads we compare the
//! scoreboard delta with the number of detected events:
//!   * more on the scoreboard  -> add `Inferred` markers spanning the interval
//!   * fewer on the scoreboard -> mark the least confident detections `Disputed`
//!   * equal                    -> detections become `Confirmed`
//! Events after the last read stay `Unverified` but still count.
//! The function is idempotent: it resets derived state before recomputing.

use crate::session::{Event, EventKind, EventStatus, Match, Stats};
use crate::types::Source;

const LATE_SLACK_MS: i64 = 12_000;
/// Teammate eliminations the killfeed may have missed, when bounding assists.
const ASSIST_SLACK: i64 = 4;
/// How long after a scoreboard read a "missed" event can still turn up (you
/// sat on the scoreboard while dead, so the death screen was read late).
const LATE_PAIR_MS: i64 = 30_000;

pub fn recalibrate(m: &mut Match) {
    // Reset derived state.
    m.events.retain(|e| e.status != EventStatus::Inferred || e.user_locked);
    for e in &mut m.events {
        if !matches!(e.status, EventStatus::Removed | EventStatus::Duplicate | EventStatus::Misread) && !(e.user_locked && e.status == EventStatus::Inferred) {
            e.status = EventStatus::Unverified;
        }
    }
    for s in &mut m.scoreboards {
        s.rejected = false;
    }

    // Every assist is a teammate's elimination you helped with, and your
    // team's eliminations all show in your killfeed. A read claiming more
    // assists than that (plus a few rows the feed may have missed) is a
    // misread: the infinity column read as "50".
    let me = m.lobby.players.iter().find(|p| p.is_player).map(|p| p.name.clone());
    let team_elims_by = |t: i64| {
        m.kills
            .iter()
            .filter(|k| k.t_ms <= t + LATE_SLACK_MS && !k.revive && !k.duplicate && !k.team_wipe)
            .filter(|k| k.killer_team.as_deref() == Some(crate::lobby::OWN_SLOT) && k.killer.is_some() && k.killer != me)
            .count() as i64
    };
    let lobby_known = !m.lobby.players.is_empty();
    let too_many: Vec<bool> = m.scoreboards.iter().map(|s| lobby_known && s.row.assists.is_some_and(|a| a > team_elims_by(s.t_ms) + ASSIST_SLACK)).collect();
    for (s, bad) in m.scoreboards.iter_mut().zip(too_many) {
        s.rejected |= bad;
    }

    // The post-match overview has the game's final numbers: a read above
    // them was misread, whatever came before it.
    if let Some(f) = m.scoreboards.iter().position(|s| s.final_screen) {
        let fin = m.scoreboards[f].row.clone();
        m.scoreboards[f].rejected = false;
        for (i, s) in m.scoreboards.iter_mut().enumerate() {
            if i != f && ["elims", "deaths", "revives", "support", "objective"].iter().any(|k| matches!((s.row.get(k), fin.get(k)), (Some(x), Some(y)) if x > y)) {
                s.rejected = true;
            }
        }
    }

    // Reject reads where a core value goes down (OCR misread) relative to the
    // previous accepted read.
    let mut last: Option<usize> = None;
    for i in 0..m.scoreboards.len() {
        if m.scoreboards[i].rejected {
            continue;
        }
        if let Some(j) = last {
            let (a, b) = (&m.scoreboards[j].row, &m.scoreboards[i].row);
            let decreased = ["elims", "deaths", "assists", "revives"]
                .iter()
                .any(|k| matches!((a.get(k), b.get(k)), (Some(x), Some(y)) if y < x));
            if decreased {
                m.scoreboards[i].rejected = true;
                continue;
            }
        }
        last = Some(i);
    }

    let mut next_id = m.events.iter().map(|e| e.id).max().unwrap_or(0) + 100_000;
    let mut stats = Stats::default();
    stats.scoreboard_reads = m.scoreboards.iter().filter(|s| !s.rejected).count() as u32;
    stats.calibrated = stats.scoreboard_reads > 0;
    stats.ocr_elims = m.events.iter().filter(|e| e.kind == EventKind::Elim && counts(e)).count() as i64;
    stats.ocr_deaths = m.events.iter().filter(|e| e.kind == EventKind::Death && counts(e)).count() as i64;

    let start = m.started_ms;
    // Revives you gave, from the killfeed: the "revived" popup is easy to
    // miss, the row isn't. Used for what happened after the last board read.
    let me = m.lobby.players.iter().find(|p| p.is_player).map(|p| p.name.clone());
    let feed_revives: Vec<i64> = m
        .kills
        .iter()
        .filter(|k| k.revive && !k.duplicate && !k.no_credit && !k.team_wipe && k.killer.is_some() && k.killer == me && k.victim != me)
        .map(|k| k.t_ms)
        .collect();
    let reads: Vec<(i64, crate::types::ScoreRow)> =
        m.scoreboards.iter().filter(|s| !s.rejected).map(|s| (s.t_ms, s.row.clone())).collect();

    for (stat, kind, markers) in [
        ("elims", EventKind::Elim, true),
        ("deaths", EventKind::Death, true),
        ("assists", EventKind::Assist, false),
        ("revives", EventKind::Revive, false),
    ] {
        let mut prev_v: i64 = 0;
        let mut prev_t: i64 = start - 1;
        let mut last_anchor: Option<(i64, i64)> = None;
        let mut inferred: Vec<Event> = Vec::new();
        let mut used = vec![false; m.events.len()];
        for (t, row) in &reads {
            let Some(v) = row.get(stat) else { continue };
            let delta = v - prev_v;
            let mut idx: Vec<usize> = m
                .events
                .iter()
                .enumerate()
                .filter(|(i, e)| !used[*i] && e.kind == kind && e.t_ms > prev_t && e.t_ms <= *t && counts(e))
                .map(|(i, _)| i)
                .collect();
            // Events are often detected a little after they happen (e.g. the
            // killfeed is hidden while the scoreboard is open, or you opened the
            // scoreboard on the respawn screen). If the scoreboard already counts
            // more than we saw, pull in detections from just after the read.
            if (idx.len() as i64) < delta {
                let late: Vec<usize> = m
                    .events
                    .iter()
                    .enumerate()
                    .filter(|(i, e)| !used[*i] && e.kind == kind && e.t_ms > *t && e.t_ms <= *t + LATE_SLACK_MS && counts(e))
                    .map(|(i, _)| i)
                    .take((delta - idx.len() as i64) as usize)
                    .collect();
                idx.extend(late);
            }
            for &i in &idx {
                used[i] = true;
            }
            let n = idx.len() as i64;
            if delta >= n {
                for &i in &idx {
                    m.events[i].status = EventStatus::Confirmed;
                }
                if markers {
                    for _ in 0..(delta - n) {
                        // A read on the results screens, after the round ended,
                        // still counts for the round: the event happened in
                        // it, no later than its end.
                        let range_start = prev_t.max(start);
                        let at = m.ended_ms.map_or(*t, |e| (*t).min(e)).max(range_start);
                        inferred.push(Event {
                            id: next_id,
                            t_ms: at,
                            kind,
                            detail: Some("Missed by screen detection; the scoreboard shows it happened in this window".into()),
                            raw_detail: None,
                            team: None,
                            source: Source::Scoreboard,
                            confidence: 0.5,
                            status: EventStatus::Inferred,
                            range_start_ms: Some(range_start),
                            user_locked: false,
                            user_who: None,
                        });
                        next_id += 1;
                    }
                }
            } else {
                // Too many detections: dispute the least confident, never user-locked ones.
                let mut order = idx.clone();
                order.sort_by(|&a, &b| {
                    let ea = &m.events[a];
                    let eb = &m.events[b];
                    eb.user_locked.cmp(&ea.user_locked).then(eb.confidence.partial_cmp(&ea.confidence).unwrap())
                });
                for (rank, &i) in order.iter().enumerate() {
                    m.events[i].status = if (rank as i64) < delta.max(0) || m.events[i].user_locked {
                        EventStatus::Confirmed
                    } else {
                        EventStatus::Disputed
                    };
                }
            }
            prev_v = v;
            prev_t = *t;
            last_anchor = Some((*t, v));
        }
        let after = m
            .events
            .iter()
            .enumerate()
            .filter(|(i, e)| !used[*i] && e.kind == kind && counts(e) && last_anchor.map(|(t, _)| e.t_ms > t).unwrap_or(true))
            .count() as i64;
        let after = after
            + if kind == EventKind::Revive {
                let popups: Vec<i64> = m.events.iter().filter(|e| e.kind == kind && counts(e)).map(|e| e.t_ms).collect();
                feed_revives
                    .iter()
                    .filter(|t| last_anchor.map(|(a, _)| **t > a).unwrap_or(true) && !popups.iter().any(|p| (p - **t).abs() <= 6_000))
                    .count() as i64
            } else {
                0
            };
        let total = match last_anchor {
            Some((_, v)) => v + after,
            None => after,
        };
        let manual_inferred = m.events.iter().filter(|e| e.kind == kind && e.user_locked && e.status == EventStatus::Inferred).count() as i64;
        let total = total + if last_anchor.is_none() { manual_inferred } else { 0 };
        match stat {
            "elims" => stats.elims = total,
            "deaths" => stats.deaths = total,
            "assists" => stats.assists = total,
            "revives" => stats.revives = total,
            _ => {}
        }
        m.events.extend(inferred);
    }

    // With every read in: a "missed" marker followed shortly by a surplus
    // detection of the same kind in the next window is one event read late.
    // Keep the detection (it's on video), drop the marker.
    let mut drop_ids = Vec::new();
    for kind in [EventKind::Elim, EventKind::Death] {
        let markers: Vec<(u32, i64)> = m.events.iter().filter(|e| e.kind == kind && e.status == EventStatus::Inferred && !e.user_locked).map(|e| (e.id, e.t_ms)).collect();
        for (id, t) in markers {
            if let Some(e) = m
                .events
                .iter_mut()
                .filter(|e| e.kind == kind && e.status == EventStatus::Disputed && e.t_ms > t && e.t_ms <= t + LATE_PAIR_MS)
                .min_by_key(|e| e.t_ms)
            {
                e.status = EventStatus::Confirmed;
                drop_ids.push(id);
            }
        }
    }
    m.events.retain(|e| !drop_ids.contains(&e.id));

    // Each score from the latest read that has it (the post-match overview
    // has no combat score).
    stats.combat = reads.iter().rev().find_map(|(_, r)| r.combat);
    stats.support = reads.iter().rev().find_map(|(_, r)| r.support);
    stats.objective = reads.iter().rev().find_map(|(_, r)| r.objective);
    stats.team_cash = m.scoreboards.iter().rev().filter(|s| !s.rejected).find_map(|s| s.row.team_cash);
    m.events.sort_by_key(|e| (e.t_ms, e.id));
    m.stats = stats;
}

fn counts(e: &Event) -> bool {
    matches!(e.status, EventStatus::Unverified | EventStatus::Confirmed | EventStatus::Disputed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::ScoreSnapshot;
    use crate::types::ScoreRow;

    fn ev(id: u32, t: i64, kind: EventKind, conf: f32) -> Event {
        Event { id, t_ms: t, kind, detail: None, raw_detail: None, team: None, source: Source::Killfeed, confidence: conf, status: EventStatus::Unverified, range_start_ms: None, user_locked: false, user_who: None }
    }
    fn sb(t: i64, e: i64, d: i64) -> ScoreSnapshot {
        ScoreSnapshot { t_ms: t, row: ScoreRow { elims: Some(e), deaths: Some(d), assists: Some(0), revives: Some(0), ..Default::default() }, rejected: false, final_screen: false }
    }
    fn mk(events: Vec<Event>, sbs: Vec<ScoreSnapshot>) -> Match {
        Match { index: 1, label: "R1".into(), started_ms: 0, ended_ms: Some(1_000_000), end_kind: None, end_text: None, events, scoreboards: sbs, stats: Stats::default(), kills: vec![], roster_reads: vec![], chat: vec![], own_wipes: vec![], lobby: Default::default(), map: None }
    }

    #[test]
    fn no_scoreboard_counts_detections() {
        let mut m = mk(vec![ev(1, 10, EventKind::Elim, 0.7), ev(2, 20, EventKind::Death, 0.8)], vec![]);
        recalibrate(&mut m);
        assert_eq!((m.stats.elims, m.stats.deaths), (1, 1));
        assert!(!m.stats.calibrated);
    }

    #[test]
    fn missed_elims_are_inferred() {
        let mut m = mk(vec![ev(1, 10_000, EventKind::Elim, 0.7)], vec![sb(60_000, 3, 0)]);
        recalibrate(&mut m);
        assert_eq!(m.stats.elims, 3);
        let inferred: Vec<_> = m.events.iter().filter(|e| e.status == EventStatus::Inferred).collect();
        assert_eq!(inferred.len(), 2);
        assert_eq!(inferred[0].range_start_ms, Some(0));
        assert_eq!(m.events[0].status, EventStatus::Confirmed);
    }

    #[test]
    fn inferred_event_is_stamped_inside_the_round() {
        // Real case (2026-12-10, final round): the last board read is on the
        // results screens 53 s after the round ended; the missed death was
        // stamped there, after the round's end.
        let mut m = mk(vec![ev(1, 10_000, EventKind::Death, 0.7)], vec![sb(60_000, 0, 1), sb(200_000, 0, 2)]);
        m.ended_ms = Some(120_000);
        m.scoreboards[1].final_screen = true;
        recalibrate(&mut m);
        let inferred: Vec<_> = m.events.iter().filter(|e| e.status == EventStatus::Inferred).collect();
        assert_eq!(inferred.len(), 1);
        assert_eq!((inferred[0].t_ms, inferred[0].range_start_ms), (120_000, Some(60_000)));
        // A read inside the round keeps its own time.
        let mut m = mk(vec![ev(1, 10_000, EventKind::Death, 0.7)], vec![sb(60_000, 0, 2)]);
        recalibrate(&mut m);
        assert_eq!(m.events.iter().find(|e| e.status == EventStatus::Inferred).map(|e| e.t_ms), Some(60_000));
    }

    #[test]
    fn false_positives_are_disputed() {
        let mut m = mk(
            vec![ev(1, 10_000, EventKind::Elim, 0.9), ev(2, 20_000, EventKind::Elim, 0.5), ev(3, 30_000, EventKind::Elim, 0.7)],
            vec![sb(60_000, 2, 0)],
        );
        recalibrate(&mut m);
        assert_eq!(m.stats.elims, 2);
        let disputed: Vec<u32> = m.events.iter().filter(|e| e.status == EventStatus::Disputed).map(|e| e.id).collect();
        assert_eq!(disputed, vec![2]);
    }

    #[test]
    fn events_after_last_read_count() {
        let mut m = mk(vec![ev(1, 10_000, EventKind::Elim, 0.7), ev(2, 90_000, EventKind::Elim, 0.7)], vec![sb(60_000, 1, 0)]);
        recalibrate(&mut m);
        assert_eq!(m.stats.elims, 2);
        assert_eq!(m.events.iter().find(|e| e.id == 2).unwrap().status, EventStatus::Unverified);
    }

    #[test]
    fn decreasing_read_rejected_and_idempotent() {
        let mut m = mk(vec![ev(1, 10_000, EventKind::Elim, 0.7)], vec![sb(60_000, 4, 1), sb(70_000, 1, 1)]);
        recalibrate(&mut m);
        assert!(m.scoreboards[1].rejected);
        assert_eq!(m.stats.elims, 4);
        let n = m.events.len();
        recalibrate(&mut m);
        assert_eq!(m.events.len(), n);
        assert_eq!(m.stats.elims, 4);
    }

    #[test]
    fn death_seen_just_after_read_is_not_double_counted() {
        // Real case: scoreboard opened on the respawn screen says 5 deaths;
        // the killfeed entry for that 5th death is only read 2 s later.
        let mut evs: Vec<Event> = (0..4).map(|i| ev(i + 1, 10_000 + i as i64 * 20_000, EventKind::Death, 0.8)).collect();
        evs.push(ev(9, 92_000, EventKind::Death, 0.75));
        let mut m = mk(evs, vec![sb(90_000, 0, 5)]);
        recalibrate(&mut m);
        assert_eq!(m.stats.deaths, 5);
        assert!(m.events.iter().all(|e| e.status != EventStatus::Inferred));
    }

    #[test]
    fn late_detection_pairs_with_missed_marker() {
        // Real case: dead with the scoreboard open; the death screen is read
        // 15 s after the read that already counted the death.
        let evs = vec![ev(1, 10_000, EventKind::Death, 0.8), ev(2, 75_000, EventKind::Death, 0.8)];
        let mut m = mk(evs, vec![sb(60_000, 0, 2), sb(120_000, 0, 2)]);
        recalibrate(&mut m);
        assert_eq!(m.stats.deaths, 2);
        assert!(m.events.iter().all(|e| e.status == EventStatus::Confirmed), "{:?}", m.events.iter().map(|e| e.status).collect::<Vec<_>>());
        assert_eq!(m.events.len(), 2);
    }

    /// Assists need teammates' eliminations: "50" (the infinity column misread)
    /// with three teammate kills in the feed is not a read to trust.
    #[test]
    fn assists_beyond_team_elims_are_rejected() {
        use crate::lobby::{KillRec, LobbyPlayer};
        let row = |a: i64| ScoreRow { elims: Some(0), deaths: Some(0), assists: Some(a), revives: Some(0), ..Default::default() };
        let mut m = mk(vec![], vec![ScoreSnapshot { t_ms: 100_000, row: row(2), rejected: false, final_screen: false }, ScoreSnapshot { t_ms: 200_000, row: row(50), rejected: false, final_screen: false }]);
        m.lobby.players = vec![LobbyPlayer { name: "Me".into(), is_player: true, ..Default::default() }];
        m.kills = (0..3)
            .map(|i| KillRec { t_ms: 20_000 + i * 10_000, killer: Some("Mate".into()), killer_team: Some("blue".into()), victim: Some("Foe".into()), ..Default::default() })
            .collect();
        recalibrate(&mut m);
        assert!(!m.scoreboards[0].rejected && m.scoreboards[1].rejected);
        assert_eq!(m.stats.assists, 2);
    }

    #[test]
    fn removed_events_do_not_count() {
        let mut m = mk(vec![ev(1, 10_000, EventKind::Elim, 0.7)], vec![]);
        m.events[0].status = EventStatus::Removed;
        recalibrate(&mut m);
        assert_eq!(m.stats.elims, 0);
    }
}
