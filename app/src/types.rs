//! Shared data types passed between OCR, detector, session manager and UI.

use serde::{Deserialize, Serialize};

/// A recognised word. Coordinates are fractions (0..1) of the full game frame,
/// so rules are resolution independent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrWord {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Dominant text colour (saturated, bright pixels) if the word is coloured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rgb: Option<[u8; 3]>,
}

impl OcrWord {
    pub fn cx(&self) -> f32 {
        self.x + self.w / 2.0
    }
    pub fn cy(&self) -> f32 {
        self.y + self.h / 2.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrLine {
    pub text: String,
    pub words: Vec<OcrWord>,
}

impl OcrLine {
    pub fn from_words(words: Vec<OcrWord>) -> Self {
        let text = words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
        Self { text, words }
    }
    pub fn bbox(&self) -> (f32, f32, f32, f32) {
        let mut x0 = f32::MAX;
        let mut y0 = f32::MAX;
        let mut x1 = f32::MIN;
        let mut y1 = f32::MIN;
        for w in &self.words {
            x0 = x0.min(w.x);
            y0 = y0.min(w.y);
            x1 = x1.max(w.x + w.w);
            y1 = y1.max(w.y + w.h);
        }
        if self.words.is_empty() {
            (0.0, 0.0, 0.0, 0.0)
        } else {
            (x0, y0, x1 - x0, y1 - y0)
        }
    }
    pub fn cy(&self) -> f32 {
        let (_, y, _, h) = self.bbox();
        y + h / 2.0
    }
}

/// One OCR pass over one HUD region at one instant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    /// Wall-clock time of the frame, unix epoch milliseconds.
    pub t_ms: i64,
    pub region: String,
    pub lines: Vec<OcrLine>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Centre-screen elimination / death popup.
    Popup,
    /// Kill feed line containing the player's name.
    Killfeed,
    /// Death / respawn screen.
    DeathScreen,
    /// Multiple sources agreed.
    Merged,
    /// Inferred from a scoreboard delta (no exact timestamp).
    Scoreboard,
    /// Added by the user.
    Manual,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EndKind {
    /// Won the match / tournament final.
    Victory,
    /// Knocked out of the tournament (or lost a single match).
    Out,
    /// Advanced to the next tournament round.
    Advance,
    /// A match ended but the outcome text wasn't recognised.
    Generic,
}

/// Values read from the player's scoreboard row.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ScoreRow {
    pub elims: Option<i64>,
    pub assists: Option<i64>,
    pub deaths: Option<i64>,
    pub revives: Option<i64>,
    pub combat: Option<i64>,
    pub support: Option<i64>,
    pub objective: Option<i64>,
    pub team_cash: Option<i64>,
}

impl ScoreRow {
    pub fn get(&self, stat: &str) -> Option<i64> {
        match stat {
            "elims" => self.elims,
            "assists" => self.assists,
            "deaths" => self.deaths,
            "revives" => self.revives,
            "combat" => self.combat,
            "support" => self.support,
            "objective" => self.objective,
            "team_cash" => self.team_cash,
            _ => None,
        }
    }
    pub fn set(&mut self, stat: &str, v: i64) {
        match stat {
            "elims" => self.elims = Some(v),
            "assists" => self.assists = Some(v),
            "deaths" => self.deaths = Some(v),
            "revives" => self.revives = Some(v),
            "combat" => self.combat = Some(v),
            "support" => self.support = Some(v),
            "objective" => self.objective = Some(v),
            "team_cash" => self.team_cash = Some(v),
            _ => {}
        }
    }
    /// Number of the core K/A/D/R fields present.
    pub fn core_count(&self) -> usize {
        [self.elims, self.assists, self.deaths, self.revives].iter().filter(|v| v.is_some()).count()
    }
}

/// What the detector concluded from the screen.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Signal {
    /// The in-match HUD (match timer) is visible.
    /// `clock`: the match clock in seconds, when it read at its own place.
    InMatch {
        t: i64,
        #[serde(default)]
        clock: Option<u32>,
    },
    RoundBanner { t: i64, label: String, number: Option<u8> },
    Mode { t: i64, name: String, tournament: bool },
    Elim { t: i64, victim: Option<String>, source: Source, confidence: f32 },
    Death { t: i64, killer: Option<String>, source: Source, confidence: f32 },
    Assist { t: i64 },
    Revive { t: i64 },
    Scoreboard { t: i64, row: ScoreRow },
    MatchEnd { t: i64, kind: EndKind, text: String },
    Menu { t: i64 },
    /// Any killfeed entry (all players), first time it is seen.
    /// `second`: an identical row appeared while the first was still on
    /// screen (the same player eliminated again after an instant revive).
    Kill {
        t: i64,
        killer: String,
        victim: String,
        killer_rgb: Option<[u8; 3]>,
        victim_rgb: Option<[u8; 3]>,
        #[serde(default)]
        second: bool,
    },
    /// Every player row read from a scoreboard.
    Roster { t: i64, rows: Vec<crate::lobby::RosterRow>, teams: Vec<crate::lobby::RosterTeam> },
    /// A player left or joined (chat box).
    Chat { t: i64, kind: crate::lobby::ChatKind, name: String },
    /// "TEAM RESPAWN IN": your whole team is down.
    OwnTeamWiped { t: i64 },
    /// The map, from the intro card or the post-match "WINNERS <MODE> / <MAP>" line.
    Map { t: i64, name: String },
    /// Final tournament placement ("2ND PLACE IN THE TOURNAMENT").
    Placement { t: i64, place: u8 },
    /// Ranked round-intro table: RS change by final placement (index 0 = 1st;
    /// None for a row that wasn't read).
    RankedTable { t: i64, table: Vec<Option<i32>>, skill: Option<String> },
    /// The post-tournament "RANK SCORE UPDATE": RS for the finishing
    /// position, the performance bonus, and the new RS (read once settled).
    ///
    /// `loss`: the finishing-position figure was drawn in the loss colour
    /// (the OCR can drop its minus sign), when its colour was read.
    RsUpdate {
        t: i64,
        base: Option<i32>,
        perf: Option<i32>,
        rs: Option<i32>,
        #[serde(default)]
        loss: Option<bool>,
    },
    /// Your RS, read off your scoreboard row (ranked).
    PlayerRs { t: i64, rs: i32 },
    /// The menu's "RANK SCORE n / 2,499": RS within the current division.
    MenuRs { t: i64, within: i32 },
    /// The post-match "PERSONAL PERFORMANCE" overview: your final
    /// eliminations, revives, support and objective, and deaths worked out
    /// from its K/D where only one count fits.
    FinalStats { t: i64, row: ScoreRow },
    /// The post-match scoreboard tab: every player's final row (yours marked
    /// own), read cell by cell.
    FinalBoard { t: i64, rows: Vec<crate::lobby::RosterRow> },
    /// Team labels with their tournament seed ("THE RETROS (4)") and RS, as
    /// read off one frame (bracket, lobby, recap, final result tab).
    TeamSeeds { t: i64, reads: Vec<crate::seeds::SeedRead> },
    /// The post-tournament TEAM PERFORMANCE tab: a card per teammate, read
    /// over several frames (`team::Reader`).
    TeamCards { t: i64, cards: Vec<crate::team::TeamCard> },
}

impl Signal {
    pub fn t(&self) -> i64 {
        match self {
            Signal::InMatch { t, .. }
            | Signal::RoundBanner { t, .. }
            | Signal::Mode { t, .. }
            | Signal::Elim { t, .. }
            | Signal::Death { t, .. }
            | Signal::Assist { t }
            | Signal::Revive { t }
            | Signal::Scoreboard { t, .. }
            | Signal::MatchEnd { t, .. }
            | Signal::Menu { t }
            | Signal::Kill { t, .. }
            | Signal::Roster { t, .. }
            | Signal::Chat { t, .. }
            | Signal::OwnTeamWiped { t }
            | Signal::Map { t, .. }
            | Signal::Placement { t, .. }
            | Signal::RankedTable { t, .. }
            | Signal::RsUpdate { t, .. }
            | Signal::PlayerRs { t, .. }
            | Signal::MenuRs { t, .. }
            | Signal::FinalStats { t, .. }
            | Signal::FinalBoard { t, .. }
            | Signal::TeamSeeds { t, .. }
            | Signal::TeamCards { t, .. } => *t,
        }
    }
}
