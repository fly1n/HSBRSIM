//! Recorded random outcomes ("pins") for replay exploration.
//!
//! Two sides, one type:
//!
//! * **Recording** (playing a game): every pin-able random outcome — a default Tavern
//!   refill, a Discover offer, the round's pairing, the warbands that went into combat —
//!   is appended to [`Game::recorded_pins`]. The replay trace harvests that list each
//!   turn and stores it next to the turn's snapshot.
//! * **Consumption** (replaying a turn): the loader installs a turn's pins into
//!   [`Game::pins`]. A matching random event then replays the recorded outcome instead
//!   of drawing fresh, so the "already happened" rolls follow the original game while a
//!   deviated line falls back to ordinary randomness.
//!
//! Pins match on their identifying context — the seat for a Tavern refill (the turn's
//! k-th refill replays the k-th recorded outcome, so a deviated line keeps the original
//! luck as its anchor), the offering card for a Discover — and are consumed in recorded
//! order. Replaying the original action sequence reproduces the original outcomes
//! exactly; a deviation falls back to ordinary randomness once its pins run out. Empty
//! pin lists change nothing: games without replay behave exactly as before.

use crate::cards::CardId;
use crate::state::Minion;
use serde::{Deserialize, Serialize};

/// The kind of random outcome a pin stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PinKind {
    /// A default Tavern refill (turn start, the refresh button, an effect's refresh).
    Refill,
    /// A Discover offer built from the pool.
    Discover,
    /// A random card generation (random minion / random spell).
    Random,
    /// The Timewarped Tavern's visit offer.
    Timewarp,
    /// A Lesser or Greater Trinket offer.
    Trinket,
    /// The round's complete combat pairing (announced at turn start).
    Pairing,
    /// A seat's board as it went into combat.
    Warband,
    /// The recorded lobby roster at the start of a turn (online replay).
    Roster,
}

/// Which kind of Tavern refill a Refill pin belongs to. Matching on the trigger keeps a
/// turn-start refill from consuming a recorded Refresh-button outcome (and vice versa)
/// now that a replay carries pins for every later turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RefillTrigger {
    /// A pin recorded before triggers existed: matches the Refresh button or an effect's
    /// refresh, never a turn-start refill or the unfreeze top-up.
    #[default]
    Any,
    /// The turn-start Tavern (full refresh or the unfreeze top-up's filled slots).
    TurnStart,
    /// The Refresh button.
    Button,
    /// An effect's Refresh ("Refresh the Tavern").
    Effect,
}

/// One seat of a recorded lobby roster (online replay).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct RosterSeat {
    pub seat: usize,
    /// Fixed hero for this seat; `None` leaves the seat's hero alone.
    #[serde(default)]
    pub hero: Option<CardId>,
    pub health: i32,
    pub armor: i32,
    pub tier: u8,
    pub alive: bool,
    /// Final placement once eliminated (0 while alive).
    #[serde(default)]
    pub placement: u8,
    /// Recorded live leaderboard place at this turn's start (0 unknown). Alive seats
    /// tie-break in this order rather than seat order.
    #[serde(default)]
    pub leaderboard_place: u8,
    /// The human seat's recorded start-of-turn upgrade price.
    #[serde(default)]
    pub upgrade_cost: Option<i32>,
}

/// One recorded Deity snapshot for an online replay: the lobby's Old God card and,
/// when the kifu captured the Deity entity that turn, the recorded player's stats.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedDeity {
    pub card: CardId,
    /// The seat whose recorded stats these are (the local recorded player).
    #[serde(default)]
    pub seat: usize,
    #[serde(default)]
    pub attack: Option<i32>,
    #[serde(default)]
    pub health: Option<i32>,
    #[serde(default)]
    pub golden: bool,
}

/// One recorded random outcome.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinRecord {
    pub kind: PinKind,
    /// The engine turn the outcome happened in, stamped when recorded; a replay trace
    /// files a turn's pins by it.
    #[serde(default)]
    pub turn: u32,
    /// The seat the pin belongs to; `None` for lobby-wide pins (the pairing).
    #[serde(default)]
    pub player: Option<usize>,
    /// Refill: the Tavern just before it was cleared (frozen cards included).
    #[serde(default)]
    pub pre: Vec<CardId>,
    /// Discover: the card that offered the choice.
    #[serde(default)]
    pub source: Option<CardId>,
    /// Refill: minions drawn in slot order; Discover: offered minion cards.
    #[serde(default)]
    pub out_minions: Vec<CardId>,
    /// Refill: the Tavern spells drawn; Discover: offered spell cards.
    #[serde(default)]
    pub out_spells: Vec<CardId>,
    /// Pairing: the round's pairs (seat, opponent or `None` for the ghost fight).
    #[serde(default)]
    pub pairs: Vec<(usize, Option<usize>)>,
    /// Warband: the board the seat took into combat.
    #[serde(default)]
    pub warband: Vec<Minion>,
    /// Roster: the recorded lobby seats at this turn's start.
    #[serde(default)]
    pub roster: Vec<RosterSeat>,
    /// Roster: the recorded round history up to (not including) this turn.
    #[serde(default)]
    pub history: Vec<Vec<crate::engine::RoundPlayerResult>>,
    /// Roster: the stamped final lobby after the last recorded turn, rather than a
    /// turn the recording actually played.
    #[serde(default)]
    pub final_state: bool,
    /// Roster/Deity: the recorded Old God and local player's Deity snapshot.
    #[serde(default)]
    pub deity: Option<RecordedDeity>,
    /// Pairing: the eliminated seat whose warband is the ghost for a ghost fight.
    #[serde(default)]
    pub ghost: Option<usize>,
    /// Refill: which kind of refill this outcome belongs to.
    #[serde(default)]
    pub trigger: RefillTrigger,
    /// Refill: the owner's Tavern Tier when the refill happened (0 = any / legacy).
    #[serde(default)]
    pub tier: u8,
    /// Timewarp: whether this is the Major visit (the tier-5 offer).
    #[serde(default)]
    pub major: bool,
    /// Trinket: whether this is a Greater Trinket offer.
    #[serde(default)]
    pub greater: bool,
    /// Recorded before the turn's snapshot was taken (start-of-turn randomness already
    /// baked into that snapshot). A replay loaded at that snapshot drops these; a replay
    /// arriving from an earlier turn consumes them normally.
    #[serde(default)]
    pub baked: bool,
    /// Set when a replay pass has consumed the pin.
    #[serde(default)]
    pub consumed: bool,
}

impl Default for PinRecord {
    fn default() -> Self {
        PinRecord {
            kind: PinKind::Refill,
            turn: 0,
            player: None,
            pre: vec![],
            source: None,
            out_minions: vec![],
            out_spells: vec![],
            pairs: vec![],
            warband: vec![],
            roster: vec![],
            history: vec![],
            final_state: false,
            deity: None,
            ghost: None,
            trigger: RefillTrigger::Any,
            tier: 0,
            major: false,
            greater: false,
            baked: false,
            consumed: false,
        }
    }
}
