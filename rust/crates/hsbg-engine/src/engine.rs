//! Game container and the effect-resolution context shared by recruit and combat.
//!
//! `Ctx` owns up to two "arena" boards. In the recruit phase the acting player's board is
//! moved into side 0 (and moved back afterwards); in combat both warbands are cloned into
//! sides 0/1. All card scripts act through `Ctx` primitives, so the same deathrattle,
//! summon or buff code works in both phases (e.g. a Deathrattle triggered in the tavern).

use serde::{Deserialize, Serialize};

use crate::cards::{CardDef, CardId, CardKind, db};
use crate::config::{ContentMode, RulesConfig};
use crate::event::Event;
use crate::pins::{PinKind, PinRecord};
use crate::rng::Rng;
use crate::script::{Me, Script, TargetSpec, flag, script};
use crate::state::{BloodGemKind, BloodGemRecord, HandCard, Item, Minion, Pending, Player, Pool};
use crate::types::{EntityId, Kw, PlayerId, Races, Side};

thread_local! {
    /// The Quest completing on this thread, `(side, quest card)`, sentinel `(usize::MAX, 0)` when
    /// none. An endless Quest can re-enter its own completion through its Reward's "this game"
    /// stat re-sync (`bump_player_stat` -> `check_total_attack`); the re-entry is skipped.
    static COMPLETING_QUEST: std::cell::Cell<(usize, u32)> = const { std::cell::Cell::new((usize::MAX, 0)) };
}

struct CompletingQuestGuard((usize, u32));

impl CompletingQuestGuard {
    fn enter(key: (usize, u32)) -> Self {
        let prev = COMPLETING_QUEST.with(|c| c.replace(key));
        Self(prev)
    }
}

impl Drop for CompletingQuestGuard {
    fn drop(&mut self) {
        COMPLETING_QUEST.with(|c| c.set(self.0));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    HeroSelect,
    Recruit,
    GameOver,
}

/// A simulator driver stopped without a game-rule terminal result. This never gives
/// the survivors invented placements or changes Phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoppedReason {
    NoProgress,
    DriverGuard,
}

impl StoppedReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoProgress => "no_progress",
            Self::DriverGuard => "driver_guard",
        }
    }
}

fn diagnostic_is_zero(n: &u32) -> bool {
    *n == 0
}

/// Summary of one combat for logs/observations.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CombatRecord {
    pub turn: u32,
    pub a: PlayerId,
    /// None = ghost.
    pub b: Option<PlayerId>,
    /// 0 = a won, 1 = b won, 2 = tie.
    pub winner: u8,
    pub damage: i32,
    pub truncated: bool,
    /// Replay frames (only recorded when `cfg.record_log`).
    #[serde(default)]
    pub frames: Vec<CombatFrame>,
}

/// One player's public result for a completed round, excluding private combat frames.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoundPlayerResult {
    pub player: Option<PlayerId>,
    pub opponent: Option<PlayerId>,
    pub damage_taken: i32,
    pub dead: bool,
    pub died_this_round: bool,
}

/// One replay step: log lines since the previous frame and both boards afterwards.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CombatFrame {
    pub log: Vec<String>,
    pub boards: [Vec<Minion>; 2],
    /// Attacks made since the previous frame: (attacker, defender), for the replay.
    #[serde(default)]
    pub attacks: Vec<(EntityId, EntityId)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<EffectStep>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffectOrigin {
    pub card: CardId,
    pub source: EntityId,
    pub side: Side,
    pub resolution: u64,
    #[serde(default)]
    pub target: EntityId,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rally: bool,
    /// 由其他卡牌施放法术时，该卡牌的实际实例。
    #[serde(default)]
    pub caster: EntityId,
    /// 这次效果是在第几次攻击里结算的（0 = 不在任何攻击里）。零售把攻击引发的触发
    /// （含旁观随从的「友方随从攻击时」）放进那次攻击的 ATTACK 块里，渲染侧靠这个字段
    /// 把效果组绑回对应的攻击。
    #[serde(default)]
    pub attack: u32,
    /// 这次效果属于该次攻击的「伤害后」阶段（剧毒结算、顺劈引发的触发、Wildfire 溅射）。
    /// 零售把这些放在同个 ATTACK 块里伤害写完之后、1710 切换之前，渲染侧靠这个标记
    /// 区分组的位置（TASK 4，capture seq 1975）。
    #[serde(default)]
    pub after_damage: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffectStep {
    pub origin: EffectOrigin,
    pub change: EffectChange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum YoggWheelOutcome {
    Mysterybox,
    HandOfFate,
    CurseOfFlesh,
    MindflayerGoggles,
    DevouringHunger,
    RodOfRoasting,
}

/// 召唤事件触发其他随从之前的属性。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SummonStats {
    pub attack: i32,
    pub health: i32,
    pub max_health: i32,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum EffectChange {
    TriggeredBattlecry { target: EntityId },
    GoldCounter { remaining: i32, payouts: i32 },
    ElementalPlayCounter { remaining: i32, tavern_minion: Option<EntityId> },
    GreyboughTaunt { target: EntityId },
    CombatKeywordsGranted { target: EntityId, keywords: Kw },
    RecruitHeroDamage { amount: i32, health: i32, armor: i32 },
    Consumed { victim: EntityId, eater: EntityId, tavern: bool },
    Stats {
        target: EntityId,
        attack: i32,
        health: i32,
        max_health: i32,
    },
    Summon {
        target: EntityId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initial_stats: Option<SummonStats>,
    },
    Destroy {
        target: EntityId,
    },
    CombatHit {
        target: EntityId,
        damage: i32,
        shield_lost: bool,
    },
    TavernPrice {
        target: EntityId,
    },
    GemBonus {
        hand_card: EntityId,
    },
    BloodGemsTransferred {
        donor: EntityId,
        recipient: EntityId,
        donor_attack: i32,
        donor_health: i32,
        recipient_attack: i32,
        recipient_health: i32,
    },
    /// 一颗鲜血宝石打在 `target` 上（零售每颗宝石一个实体 + 一个 POWER 块）。
    BloodGem {
        target: EntityId,
        atk: i32,
        hp: i32,
        permanent: bool,
    },
    SpellBonus,
    DeityBonus { attack: i32, health: i32 },
    TavernOffer { target: EntityId },
    CombatHandCard { target: EntityId },
}

/// Where a triple part came from when the merge collected it, so the presentation layer
/// never has to guess it from the zone the client happens to hold the card in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TripleOrigin {
    /// A hand card, at `position` (0-based) in the hand at that moment.
    Hand { position: usize },
    /// A board minion, at `position` (0-based) on the board at that moment.
    Board { position: usize },
}

/// One part of a triple, as it was when the merge collected it.
#[derive(Clone, Debug)]
pub struct TriplePart {
    pub minion: Minion,
    pub origin: TripleOrigin,
}

/// Transient recruit events whose source or inputs are lost in the final state.
#[derive(Clone, Debug)]
pub enum RecruitEvent {
    MagnetizedFromHand { source: EntityId, host: Minion },
    HeroPowerStarted { slot: usize, target: EntityId },
    HeroPowerResolved { target: EntityId, added: Vec<EntityId> },
    CookiePot { minion: EntityId, remaining: i32 },
    HeroPowerDiscover { card: CardId, added: EntityId },
    HeroPowerHandCards { giver: PlayerId, card: CardId, added: Vec<EntityId> },
    VooneUpbeat { ticked: bool, turns_left: i32, copied: Option<EntityId> },
    SnakeEyesRolled { roll: i32 },
    EverbloomPaid { gold_before: i32, gold_after: i32 },
    AzsharaEvolved,
    FodderBeforeFeeding { offers: Vec<crate::state::ShopSlot> },
    FodderConsumed { fodder: EntityId, eater: EntityId },
    HandSpell(ResolvedHandSpell),
    /// A spell cast by an effect rather than played from hand (`you_cast`, a start-of-turn
    /// cast, a card whose text casts another spell). Recorded *before* its effects run, so
    /// the presentation layer can show the spell and play its animation before the changes
    /// it causes; `HandSpell` only exists for a card played from hand.
    SpellCast {
        card: CardId,
        /// The entity that cast it: the outer spell for a nested cast, 0 when no card on the
        /// board is the source (a start-of-turn effect).
        caster: EntityId,
        target: EntityId,
        data: i32,
    },
    HandDiscarded { entity: EntityId, source: Option<EntityId> },
    MutanusDevoured { victim: EntityId, recipients: Vec<(EntityId, i32, i32)> },
    TimewarpPurchase { hand: Option<EntityId> },
    SpellPurchase {
        offer: EntityId,
        slot: usize,
        hand: Option<EntityId>,
    },
    /// A merge of copies into a golden card. The parts are gone from the state by the time
    /// the event is presented, so each one travels as a snapshot (with the zone it came
    /// from) instead of an id to look up.
    Triple {
        parts: Vec<TriplePart>,
        golden: EntityId,
        /// The golden minion as the merge built it, for a presentation layer that renders
        /// after the state moved on (the card may already have left the hand).
        golden_minion: Minion,
    },
    TripleReward {
        source: EntityId,
        reward: EntityId,
    },
    GeneratedHandCard {
        source: EntityId,
        card: CardId,
        added: EntityId,
        target: EntityId,
        rally: bool,
    },
    Effect(EffectStep),
    Lockbox {
        source: EntityId,
        golden: EntityId,
    },
    LockboxTick { source: EntityId },
    YoggWheel { source: EntityId, outcome: YoggWheelOutcome },
    BlazerBattlecry { source: EntityId, stacks: i32 },
    BlazerRefresh {
        slot: usize,
        offer: crate::state::ShopSlot,
        row: Vec<EntityId>,
        attack: i32,
        health: i32,
        stacks: i32,
    },
}

#[derive(Clone, Debug)]
pub struct ResolvedHandSpell {
    pub source: EntityId,
    pub card: CardId,
    pub target: EntityId,
    pub gained: Kw,
    pub attack: Option<i32>,
    pub health: Option<i32>,
    pub armor: Option<i32>,
    pub applied_attachment: bool,
    pub transformed: bool,
}

#[derive(Clone, Debug)]
pub struct RecruitTrace {
    pub player: PlayerId,
    pub events: Vec<RecruitEvent>,
    resolution: u64,
}

impl RecruitTrace {
    pub fn new(player: PlayerId) -> Self {
        Self { player, events: Vec::new(), resolution: 0 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Game {
    pub cfg: RulesConfig,
    pub seed: u64,
    pub rng: Rng,
    /// Random-outcome pins to consume on this replay pass (see `pins`); empty otherwise,
    /// which leaves every random draw exactly as it was.
    #[serde(default)]
    pub pins: Vec<PinRecord>,
    /// Random-outcome pins recorded while playing, harvested into the replay trace.
    #[serde(default)]
    pub recorded_pins: Vec<PinRecord>,
    /// Scripted Tavern minion draws left over from a consumed refill pin; consumed by
    /// the ordinary pool draws before any fresh randomness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shop_script: Option<std::collections::VecDeque<CardId>>,
    /// Scripted Tavern spell draws left over from a consumed refill pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spell_script: Option<std::collections::VecDeque<CardId>>,
    pub turn: u32,
    pub phase: Phase,
    pub players: Vec<Player>,
    pub pool: Pool,
    pub next_eid: EntityId,
    /// Minion types in this lobby.
    pub lobby_races: Races,
    /// Lobby deity (Aberration system).
    pub deity: Option<CardId>,
    /// The Dark Paradox variant enabled in this lobby.
    pub paradox: Option<CardId>,
    /// Normal-form minions that can be offered/generated in this lobby.
    pub universe: Vec<CardId>,
    /// Combat random-generation pool: `universe` plus typeless type-associated minions
    /// that BobsBuddy keeps in every lobby (its card data has no race for them).
    /// Built on demand; never serialized.
    #[serde(skip)]
    pub combat_universe: Vec<CardId>,
    /// Compact index over `universe` for pool draws; rebuilt on demand (`universe_index`),
    /// never serialized.
    #[serde(skip)]
    pub uidx: UniverseIndex,
    /// Tavern spells that can be offered in this lobby.
    pub spell_universe: Vec<CardId>,
    pub trinket_universe: Vec<CardId>,
    pub gift_universe: Vec<CardId>,
    /// Player ids in elimination order.
    pub eliminated: Vec<PlayerId>,
    /// Set by the round for its next ghost combat: whose warband the ghost is.
    #[serde(default)]
    pub ghost_player: Option<PlayerId>,
    /// A player's end of turn is resolving: no triples until the next turn start.
    #[serde(default)]
    pub ending_turn: bool,
    pub last_combats: Vec<CombatRecord>,
    #[serde(default)]
    pub round_history: Vec<Vec<RoundPlayerResult>>,
    /// Online replay: the recorded roster applied at this turn's start.
    #[serde(default)]
    pub recorded_roster: Vec<crate::pins::RosterSeat>,
    /// Online replay: the latest recorded battle history, kept so a post-death bot
    /// fast-forward cannot append simulated rounds to the recorded history.
    #[serde(default)]
    pub recorded_history: Vec<Vec<RoundPlayerResult>>,
    /// Combats of this game that a simulator guard cut short (attack, effect-depth or
    /// death-loop limit): they end as ties, which is not a game rule. Counted so that
    /// callers can report how often it happens.
    #[serde(default)]
    pub truncated_combats: u32,
    /// Non-combat effect contexts cut short by a safety guard. At most one count per
    /// context, regardless of how many effects subsequently hit that same guard.
    #[serde(default, skip_serializing_if = "diagnostic_is_zero")]
    pub truncated_recruit_contexts: u32,

    /// A driver failure, distinct from normal game over / max-turn rankings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_reason: Option<StoppedReason>,
    /// The game was ended by `max_turns` (survivors ranked by Health), not by the rules.
    #[serde(default)]
    pub turn_limit_end: bool,
    /// `CardDb::fingerprint` of the card table this game was created with (0 = a state
    /// saved before the field existed). Card ids are positions in that table.
    #[serde(default)]
    pub card_table: u64,
    /// This turn's pairings, decided at turn start (None = ghost opponent).
    #[serde(default)]
    pub pairs: Vec<(PlayerId, Option<PlayerId>)>,
    /// Players alive at the start of this turn's recruit phase: the damage cap is lifted from that
    /// point, not mid-round. 0 = unknown (old snapshots).
    #[serde(default)]
    pub turn_alive: usize,
    pub log: Vec<String>,
    /// Frames of the most recent simulated combat (moved into its `CombatRecord`).
    #[serde(skip)]
    pub last_frames: Vec<CombatFrame>,
    /// Optional action trace for the local client. A snapshot represents a fresh
    /// view and must never replay these already resolved effects.
    #[serde(skip)]
    pub recruit_trace: Option<RecruitTrace>,
}

impl Game {
    /// First unconsumed pin of `kind` whose matcher accepts it; the pin stays in the
    /// list but is marked used, so a later event of the same kind moves on to the next.
    pub fn take_pin(
        &mut self,
        kind: PinKind,
        accept: impl Fn(&PinRecord) -> bool,
    ) -> Option<PinRecord> {
        // A pin belongs to the recorded turn it was stamped with; a replay carrying every
        // later turn keeps future pins out of this turn and ignores pins a deviated line
        // left behind.
        let turn = self.turn;
        let i = self.pins.iter().position(|p| {
            p.kind == kind
                && !p.consumed
                && (p.turn == 0 || p.turn == turn)
                && accept(p)
        })?;
        self.pins[i].consumed = true;
        Some(self.pins[i].clone())
    }

    /// Log a random outcome for the replay trace, stamped with the turn it happened in.
    pub fn record_pin(&mut self, mut pin: PinRecord) {
        pin.turn = self.turn;
        self.recorded_pins.push(pin);
    }

    /// Harvest (and clear) the pins recorded since the last harvest.
    pub fn take_recorded_pins(&mut self) -> Vec<PinRecord> {
        std::mem::take(&mut self.recorded_pins)
    }

    /// Install the pins a replay pass should consume (one turn's worth).
    pub fn set_pins(&mut self, pins: Vec<PinRecord>) {
        self.pins = pins;
    }

    pub(crate) fn record_recruit(&mut self, player: PlayerId, event: RecruitEvent) {
        if let Some(trace) = self.recruit_trace.as_mut().filter(|t| t.player == player) {
            trace.events.push(event);
        }
    }

    /// Whether this build can play a game that was just read from a saved state: its
    /// configuration is valid and it was written with this card table. A state from another
    /// table would be read as other cards, or panic at the first pool access.
    pub fn check_loaded(&self) -> Result<(), String> {
        self.cfg.validate()?;
        let d = db();
        if self.card_table != 0 && self.card_table != d.fingerprint {
            return Err(format!(
                "the state was saved with another card table ({:016x}; this build has {:016x})",
                self.card_table, d.fingerprint
            ));
        }
        if self.pool.counts.len() != d.len() {
            return Err(format!(
                "the state's pool table has {} entries, the card table {}",
                self.pool.counts.len(),
                d.len()
            ));
        }
        Ok(())
    }

    pub fn alloc_eid(&mut self) -> EntityId {
        self.next_eid += 1;
        self.next_eid
    }

    /// Build the BobsBuddy-compatible combat random pool if needed. BobsBuddy's
    /// `MinionPoolOptionsPlayer` filters only by Race/SecondaryRace, so typeless minions
    /// with a client type association (for example `BGS_012`) stay in every lobby.
    pub fn ensure_combat_universe(&mut self) {
        if !self.combat_universe.is_empty() {
            return;
        }
        let d = db();
        let all_vanilla = self.cfg.content == ContentMode::AllVanilla;
        let max_tier = self.cfg.max_regular_tier;
        let mut v = self.universe.clone();
        for c in d.iter() {
            let t7 = c.pools.tier7 && c.normal.is_none();
            if !(c.pools.minion || t7) || c.kind != CardKind::Minion {
                continue;
            }
            if c.tier < 1 || !(c.tier <= max_tier || c.pools.tier7) {
                continue;
            }
            if c.id.starts_with("BG36_360t") {
                continue;
            }
            if !c.races.is_none() || c.assoc.is_none() {
                continue;
            }
            if !all_vanilla && !crate::script::implemented(c.cid) {
                continue;
            }
            if self.cfg.strict_pool_tag && c.pool_tag > 1 {
                continue;
            }
            if self.cfg.excluded_cards.contains(&c.id) {
                continue;
            }
            if !v.contains(&c.cid) {
                v.push(c.cid);
            }
        }
        v.sort_by_key(|c| (d.get(*c).tier, *c));
        self.combat_universe = v;
    }

    /// The universe index (built lazily; a snapshot loses it).
    pub fn universe_index(&mut self) -> &UniverseIndex {
        if self.uidx.meta.len() != self.universe.len() {
            self.uidx = UniverseIndex::build(&self.universe);
        }
        &self.uidx
    }

    /// 按座位注入「上一局战队」快照（跨局状态）。训练默认空；连续对局/人类环境在开局前调用。
    pub fn set_last_warband(&mut self, seat: PlayerId, entries: &[(CardId, i32, i32, u32)]) {
        if let Some(p) = self.players.get_mut(seat) {
            p.last_warband = entries
                .iter()
                .map(|&(card, atk, hp, kw)| crate::state::LastWarbandEntry { card, atk, hp, kw })
                .collect();
        }
    }

    /// 清空某座位的「上一局战队」快照。
    pub fn clear_last_warband(&mut self, seat: PlayerId) {
        if let Some(p) = self.players.get_mut(seat) {
            p.last_warband.clear();
        }
    }

    pub fn log(&mut self, f: impl FnOnce() -> String) {
        if self.cfg.record_log {
            let s = f();
            self.log.push(format!("[t{}] {}", self.turn, s));
        }
    }

    /// Deliver queued protected cards while the hand has space.
    pub fn flush_hand_queue(&mut self, p: PlayerId) {
        while !self.players[p].hand_queue.is_empty()
            && self.players[p].hand.len() < self.cfg.hand_size
        {
            let (item, mark) = self.players[p].queue_take(0);
            self.with_recruit(p, |c| c.deliver_queued(0, item, mark));
        }
    }

    pub fn alive_count(&self) -> usize {
        self.players.iter().filter(|p| p.alive).count()
    }

    /// Tavern spell copies left in the pool: the tier's copies minus those in any Tavern or hand.
    /// Cast, discarded or refreshed-away spells return by themselves; extra copies made with none
    /// left keep the count at 0 until enough are gone.
    pub fn spell_copies_left(&self, card: CardId) -> u64 {
        let t = db().get(card).tier as usize;
        if t == 0 || t > 7 {
            return 0;
        }
        let total = self.cfg.spell_copies_by_tier[t.min(6) - 1] as usize;
        let used: usize = self
            .players
            .iter()
            .map(|p| {
                p.shop.iter().filter(|s| s.item.card() == card).count()
                    + p.hand.iter().filter(|h| h.item.card() == card).count()
            })
            .sum();
        total.saturating_sub(used) as u64
    }

    /// Run `f` with player `p`'s board moved into a recruit-phase context.
    pub fn with_recruit<R>(&mut self, p: PlayerId, f: impl FnOnce(&mut Ctx) -> R) -> R {
        let board = std::mem::take(&mut self.players[p].board);
        let mut ctx = Ctx::new(self, [board, Vec::new()], [Some(p), None], false);
        ctx.bump_player_stat(0, |_| {});
        let r = f(&mut ctx);
        ctx.bump_player_stat(0, |_| {});
        ctx.keep_tavern_full(0);
        let board = std::mem::take(&mut ctx.boards[0]);
        drop(ctx);
        self.players[p].board = board;
        self.trim_shop(p);
        r
    }

    /// Remove one card of the default Refresh fill from `p`'s Tavern (the newest minion,
    /// else the newest spell) and return its pool copy. None when there is no such card.
    pub fn drop_filled_card(&mut self, p: PlayerId) -> Option<EntityId> {
        let shop = &self.players[p].shop;
        let pick = |minion: bool| {
            shop.iter()
                .rposition(|s| s.filled && s.item.as_minion().is_some() == minion)
        };
        let i = pick(true).or_else(|| pick(false))?;
        let s = self.players[p].shop.remove(i);
        if let Item::Minion(m) = s.item {
            self.pool.return_minion(&m);
        }
        Some(s.sid)
    }

    /// The Tavern holds at most `shop_max_cards` (7) cards, whatever happens. Over the
    /// limit, cards of the default fill go first (they have the lowest priority), then the
    /// newest of the others; pool copies go back.
    fn trim_shop(&mut self, p: PlayerId) {
        let cap = self.cfg.shop_max_cards.min(crate::actions::N_SHOP);
        while self.players[p].shop.len() > cap {
            if self.drop_filled_card(p).is_some() {
                continue;
            }
            if let Some(s) = self.players[p].shop.pop()
                && let Item::Minion(m) = s.item
            {
                self.pool.return_minion(&m);
            }
        }
    }

    pub fn player_tier(&self, p: PlayerId) -> u8 {
        self.players[p].tier
    }
}

/// Compact per-entry data of `Game::universe` for pool draws: they run for every Tavern
/// slot of every Refresh and must not walk the full card definitions.
#[derive(Clone, Debug, Default)]
pub struct UniverseIndex {
    /// (tier, races) of each `universe` entry.
    pub meta: Vec<(u8, u16)>,
    /// `universe` index range `[start, end)` of tier `t` (index 1..=7) when the universe is
    /// sorted by tier (as `Game::new` builds it); an unsorted universe (an old snapshot)
    /// makes every range the whole universe.
    pub tier_range: [(usize, usize); 8],
}

impl UniverseIndex {
    pub fn build(universe: &[CardId]) -> UniverseIndex {
        let d = db();
        let meta: Vec<(u8, u16)> = universe
            .iter()
            .map(|&c| {
                let def = d.get(c);
                (def.tier, def.races.0)
            })
            .collect();
        let sorted = meta.windows(2).all(|w| w[0].0 <= w[1].0);
        let mut tier_range = [(0, meta.len()); 8];
        if sorted {
            for (t, r) in tier_range.iter_mut().enumerate().skip(1) {
                let start = meta.partition_point(|m| (m.0 as usize) < t);
                let end = meta.partition_point(|m| (m.0 as usize) <= t);
                *r = (start, end);
            }
        }
        UniverseIndex { meta, tier_range }
    }

    /// `universe` index range covering tiers `min..=max`.
    pub fn range(&self, min: u8, max: u8) -> std::ops::Range<usize> {
        if min > max || max == 0 {
            return 0..0;
        }
        let lo = self.tier_range[min.clamp(1, 7) as usize].0;
        let hi = self.tier_range[max.clamp(1, 7) as usize].1;
        lo..hi.max(lo)
    }
}

/// Copies of `card` the player needs for a Golden one (Mister Clocksworth and two other
/// effects lower it to 2).
pub fn triple_need_of(p: &Player, cfg: &RulesConfig, card: CardId) -> usize {
    if p.has_power_id(crate::cardid!("BG34_HERO_002p"))
        || p.has_reward_id(crate::cardid!("BG24_Reward_350"))
    {
        return 2;
    }
    if p.has_trinket_id(crate::cardid!("BG30_MagicItem_439"))
        && db().get(card).races.intersects(Races::PIRATE)
    {
        return 2;
    }
    cfg.triple_copies
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MergeHint {
    Pair,
    Triple,
}

struct MergeCopies {
    counts: Vec<(CardId, usize)>,
    golden_wild: usize,
}

impl MergeCopies {
    fn owned(board: &[Minion], hand: &[HandCard]) -> Self {
        let mut copies = Self { counts: Vec::new(), golden_wild: 0 };
        for minion in board.iter().filter(|m| !m.combat_only)
            .chain(hand.iter().filter(|h| h.locked == 0).filter_map(|h| h.item.as_minion()))
        {
            copies.add(minion);
        }
        copies
    }

    fn add(&mut self, minion: &Minion) {
        if minion.card == db().golden_of(crate::cardid!("BG26_175")) {
            self.golden_wild += 1;
        }
        if minion.golden || db().get(minion.card).golden.is_none() {
            return;
        }
        if let Some((_, count)) = self.counts.iter_mut().find(|(card, _)| *card == minion.card) {
            *count += 1;
        } else {
            self.counts.push((minion.card, 1));
        }
    }

    fn eligible(&self, card: CardId, exact: usize) -> usize {
        let surprise = crate::cardid!("BG26_175");
        if card == surprise {
            return exact + self.golden_wild;
        }
        if !db().get(card).races.intersects(Races::ELEMENTAL) {
            return exact;
        }
        let normal_wild = self.counts.iter().find(|(c, _)| *c == surprise).map_or(0, |x| x.1);
        exact + normal_wild + self.golden_wild
    }

    fn first_merge(&self, player: &Player, cfg: &RulesConfig) -> Option<CardId> {
        let surprise = crate::cardid!("BG26_175");
        let need = |card| triple_need_of(player, cfg, card);
        self.counts.iter()
            .find(|(card, count)| *card != surprise && *count >= need(*card))
            .or_else(|| self.counts.iter().find(|(card, count)|
                *card == surprise && self.eligible(*card, *count) >= need(*card)))
            .or_else(|| self.counts.iter().find(|(card, count)|
                *card != surprise && self.eligible(*card, *count) >= need(*card)))
            .map(|(card, _)| *card)
    }
}

/// 预览此牌解锁后加入手牌时，对合成进度的影响。
pub fn acquisition_merge_hint(player: &Player, cfg: &RulesConfig, offered: &Minion) -> Option<MergeHint> {
    if offered.combat_only {
        return None;
    }
    let before = MergeCopies::owned(&player.board, &player.hand);
    let mut after = MergeCopies { counts: before.counts.clone(), golden_wild: before.golden_wild };
    after.add(offered);
    after.counts.iter().filter_map(|&(card, exact)| {
        let old_exact = before.counts.iter().find(|(c, _)| *c == card).map_or(0, |x| x.1);
        let old = before.eligible(card, old_exact);
        let new = after.eligible(card, exact);
        let need = triple_need_of(player, cfg, card);
        // With only wildcards owned, the first ordinary Elemental opens a new merge.
        if new == old || (old_exact > 0 && old >= need) {
            None
        } else if new >= need {
            Some(MergeHint::Triple)
        } else if new >= 2 {
            Some(MergeHint::Pair)
        } else {
            None
        }
    }).max()
}

/// A friendly minion that died (for "died this combat" memory, e.g. Y'Shaarj).
#[derive(Clone, Debug)]
pub struct DeadRecord {
    pub eid: EntityId,
    pub card: CardId,
    pub atk: i32,
    pub max_hp: i32,
    pub peak_atk: i32,
    pub peak_hp: i32,
    /// Stats it had from Blood Gems.
    pub gem_atk: i32,
    pub gem_hp: i32,
    /// Its script counter when it died ("improve this" on a Deathrattle).
    pub counter: i32,
    /// It had a Deathrattle (its own, attached or gained) when it died.
    pub had_deathrattle: bool,
    /// All actual Deathrattles carried by the dead entity, preserving repeated sources.
    pub deathrattle_cards: Vec<CardId>,
    /// Its minion types when it died (may differ from the card's printed types).
    pub races: Races,
    /// Board position it died at (among the survivors).
    pub pos: usize,
    /// BobsBuddy's LastKnownPosition: like `pos`, but shifted by every later summon at
    /// or left of it (updated in `summon`), so it keeps naming the same slot in the
    /// current board.
    pub lkp: usize,
    /// It had already acted this attack cycle when it died (Summon attack-order rule).
    pub attacked: bool,
    /// It was SkipAttack when it died.
    pub skipped: bool,
    pub was_reborn: bool,
    pub reborn_from: EntityId,
    pub summoned_attacker: EntityId,
    pub attacks_made: u32,
    /// BobsBuddy OriginalMinion eid and attacks it had made when the clone appeared.
    pub original: EntityId,
    pub copied_attacks_made: u32,
    /// BobsBuddy RotationPointerMinion when it died.
    pub rotation_ptr: EntityId,
    /// It died on a second+ Windfury hit to a minion summoned during its attack.
    pub died_after_first_windfury: bool,
    /// Board neighbours (eids) just before the death batch was removed.
    pub left_neighbor: EntityId,
    pub right_neighbor: EntityId,
    pub killed_by: EntityId,
}

/// Minions whose class implements BobsBuddy's `IDeathrattleSummons` (their own Deathrattle
/// summons minions). Soul Fermenter waits while such a friendly Deathrattle is pending.
const DEATHRATTLE_SUMMON_MINIONS: &[&str] = &[
    "BG30_125", "BG31_835", "BG25_009", "BG26_RLK_833", "BG25_010", "BG28_300",
    "BG31_999", "BG34_Giant_618", "BG34_Giant_590", "BG32_431", "BG32_430", "BG26_018",
    "BGS_061", "BG27_081", "BGS_012", "BG37_Giant_900", "BG34_Giant_328", "BG26_350",
    "BG34_Giant_071", "BG34_Giant_017", "BG26_ETC_321", "BG32_172", "BG29_611", "BG_EX1_556",
    "BOT_537", "BOT_445", "BG21_025", "BG_BOT_312", "BG33_802", "BGS_006",
    "BGDUO_105", "BG29_864", "BG36_360t9", "BG27_008", "BG27_008t", "BG34_731",
    "BG34_630", "BG21_029", "BGS_014", "BG_AV_309", "BG_DMF_533", "BG34_Giant_674",
    "BG33_157", "BG_LOOT_368", "TB_BaconShop_HERO_43_Buddy", "BG25_HERO_100_Buddy", "TB_BaconShop_HERO_702_Buddy", "BG21_HERO_030t",
    "BG31_803", "BG31_801", "BGS_008", "BG30_105", "OG_216", "BG_KAR_005",
    "BG26_800", "BG31_807", "BG26_804", "BG_CFM_316", "BG36_209", "BG31_808",
    "BG_EX1_534", "BG35_604", "BG19_010", "BG32_204", "BG25_806", "EX1_577",
    "BG34_Giant_687", "BG31_809", "BG37_330", "BG37_515", "BG37_051", "BG36_116",
    "BGFYM_011",
];

fn is_deathrattle_summon_minion(card: CardId) -> bool {
    let id = &db().get(db().normal_of(card)).id;
    DEATHRATTLE_SUMMON_MINIONS.contains(&id.as_str())
}

impl Ctx<'_> {
    /// Death record of a minion that died this combat (most recent first).
    pub fn dead_record(&self, side: Side, eid: EntityId) -> Option<&DeadRecord> {
        self.cs[side].dead.iter().rev().find(|d| d.eid == eid)
    }

    /// Attack and maximum Health that "this minion's stats" means in a Deathrattle of `eid`:
    /// the living minion's when the Deathrattle is triggered without a death (Deathstrider,
    /// Wolfhead Flail..., in the Tavern as well as in combat), else its death record.
    pub fn deathrattle_stats(&self, side: Side, eid: EntityId) -> Option<(i32, i32)> {
        match self.minion(eid) {
            Some(m) => Some((m.atk, m.max_hp)),
            None => self.dead_record(side, eid).map(|d| (d.atk, d.max_hp)),
        }
    }
}

/// A summon that waits until the board has space ("When you have space...").
#[derive(Clone, Debug)]
pub enum SpaceReq {
    /// A prebuilt minion (tokens...).
    Minion(Minion),
    /// A prebuilt minion queued only because the board was full: once space opens it is summoned
    /// and skipped by the next attack's target choice (Ozumat's Tentacle).
    MinionPending(Minion),
    /// Teron Gorefiend's copy. BobsBuddy places it right of the minion its destroyed target
    /// summoned (the Reborn body or last Deathrattle summon) and otherwise at the target's
    /// old slot; a full board at Start of Combat freezes the anchor's slot in `anchor_defer`.
    InPlace {
        m: Minion,
        target_index: usize,
        anchor: EntityId,
        anchor_at_summon: usize,
        anchor_defer: Option<usize>,
    },
    /// An awakening deity (runs its "after this awakens" effect once summoned).
    Deity(Minion),
    /// A hand card summoned "for this combat only".
    FromHand(EntityId),
    /// The highest-Attack hand minion of a type, chosen when space appears (Diremuck Forager).
    FromHandBest(Races, EntityId),
    /// A copy of your highest-Attack (or highest-Health) minion, chosen when space appears.
    CopyHighest { by_health: bool },
    /// A minion that attacks immediately once summoned, placed at `AttackPos`.
    AttackNow(Minion, AttackPos),
    /// A minion owed by a player effect `card` ("(2 left!)"): each one summoned uses up one
    /// stack of that effect.
    Tracked(Minion, CardId),
    /// An owed minion (`Player::owed`, matched by eid): removed from the list once summoned;
    /// `fire` = it then attacks a random enemy minion.
    Owed(Minion, bool),
}

/// Where an immediate-attack Avenge summon is placed once it is served.
#[derive(Clone, Copy, Debug)]
pub enum AttackPos {
    /// The rightmost slot.
    Right,
    /// A dead minion's BobsBuddy `LastKnownPosition`, clamped to the board.
    DeadLkp(EntityId),
    /// Immediately right of a living minion (BobsBuddy `BoardPosition() + 1`).
    RightOf(EntityId),
}

/// Per-side combat bookkeeping.
#[derive(Clone, Debug, Default)]
pub struct SideState {
    pub deaths: u32,
    pub summoned: bool,
    pub aberration_deaths: u32,
    pub deity_awakened: bool,
    /// The Deity has awakened and returned to sleep this combat (BobsBuddy
    /// `_reawakenDeathsRequired`): the ghost Kel'Thuzad frozen-sigil shortcut no longer applies.
    pub deity_reawaken: bool,
    /// The minion whose attack turn is (or was last) running: summons left of it wait for the next
    /// round.
    pub last_attacker: EntityId,
    /// BobsBuddy GameState.PlayerState.ResolvedDeathsFirstAnyDied: whether this side's dead
    /// minions were processed first in the current death batch.
    pub resolved_deaths_first_any_died: bool,
    /// The dead minion whose Deathrattles are running: (side, eid, it had acted this cycle).
    /// BobsBuddy's TrySummonMinion decides by the source's attack status whether a Deathrattle
    /// summon attacks this cycle.
    pub dr_src: Option<(Side, EntityId, bool)>,
    /// The next summon is a DeitySigil awakening (BobsBuddy's non-Minion source branch).
    pub deity_summon: bool,
    /// The awakened Deity on the board this combat (0 = none).
    pub deity_eid: EntityId,
    pub deity_waiting: bool,
    /// Friendly minions that died this combat, in order.
    pub dead: Vec<DeadRecord>,
    pub tier: u8,
    pub attacks_made: u32,
    /// "When you have space" requests, served first-in first-out as the board frees up.
    pub waiting: Vec<SpaceReq>,
    /// Teron's destroyed target being watched for a summon sourced from it (its Reborn body
    /// or Deathrattle summon), which becomes the anchor for the returning copy.
    pub watch_dead: EntityId,
    pub watch_anchor: EntityId,
    pub watch_anchor_pos: usize,
    /// Summons made after the start-of-combat check that the next AfterAttackStep marks
    /// NotTargetableByNextAttack.
    pub pending_untargetable: Vec<EntityId>,
    /// Trinket per-combat counters (e.g. Reinforced Shield uses).
    pub trinket_uses: u32,
    /// Per-combat progress of player-level cards (trinket Avenge, "first... each combat").
    pub card_data: Vec<(CardId, i32)>,
    /// Hand cards already summoned "for this combat only" (can't be summoned twice).
    pub from_hand: Vec<EntityId>,
    /// Mishmash bookkeeping for this combat (`Ctx::mishmash_sync`; `Player::mishmash_seen`
    /// is the Tavern's).
    pub mishmash_seen: Option<crate::state::SeenStats>,
    /// Deathly Striker: hand ids gained by each Striker this combat (summoned on death).
    pub striker_refs: std::collections::HashMap<EntityId, Vec<EntityId>>,
    /// Exact copies stored by a minion this combat (Stitched Salvager).
    pub stored: std::collections::HashMap<EntityId, Vec<Minion>>,
    /// Minions summoned by Soul Fermenter's resummon (for the Reborn SkipAttack rule).
    pub fermenter_resummoned: Vec<EntityId>,
    /// Full death snapshots only when Timewarped Radio Star can copy a dead killer.
    pub dead_copies: std::collections::HashMap<EntityId, Minion>,
    /// 蜂鸟：本场战斗中的所有友方随从获得攻击力，包括后来召唤的随从。
    pub combat_atk_aura: i32,
    /// Saronite Colossus excess-summon gains waiting for the trigger batch and any
    /// friendly Reborn to resolve (BobsBuddy's `WritePendingGains`).
    pub saronite_pending: Vec<(EntityId, i32)>,
    /// Friendly Reborn minions from the current death batch still waiting to resolve.
    pub pending_reborn: u32,
    /// Their eids, for BobsBuddy's pending-Reborn attack-status check.
    pub pending_reborn_eids: Vec<EntityId>,
    /// Dead/triggered minions whose Deathrattle is currently resolving (for BobsBuddy's
    /// pending-deathrattle-summoner attack-status check).
    pub dr_active: Vec<EntityId>,
    /// Unresolved Deathrattle trigger groups per source (BobsBuddy trigger-scope
    /// `IsDeathrattle && !Resolved`, used by `SourceHasPendingDeathrattle`).
    pub pending_dr: Vec<(EntityId, u32)>,
}

/// Log label of a side's owner: prints as "p3" or "ghost". It is `Copy` and formats lazily,
/// so building one costs nothing when logging is off.
#[derive(Clone, Copy, Debug)]
pub struct Who(pub Option<PlayerId>);

impl std::fmt::Display for Who {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(p) => write!(f, "p{p}"),
            None => f.write_str("ghost"),
        }
    }
}

/// One event listener: (eid, card, golden, where: 0 = player-level, 1 = board, 2 = hand,
/// 3 = persistent effect).
type Listener = (EntityId, CardId, bool, u8);

/// Listeners of one event side, kept on the stack (a board of 7 with attachments and a
/// few player-level cards fits; anything beyond spills to the heap).
struct Listeners {
    inline: [Listener; 24],
    len: usize,
    spill: Vec<Listener>,
}

impl Listeners {
    fn new() -> Self {
        Listeners {
            inline: [(0, CardId(0), false, 0); 24],
            len: 0,
            spill: Vec::new(),
        }
    }
    #[inline]
    fn push(&mut self, l: Listener) {
        if self.len < self.inline.len() {
            self.inline[self.len] = l;
            self.len += 1;
        } else {
            self.spill.push(l);
        }
    }
    fn clear(&mut self) {
        self.len = 0;
        self.spill.clear();
    }
    fn iter(&self) -> impl Iterator<Item = &Listener> {
        self.inline[..self.len].iter().chain(self.spill.iter())
    }
}

pub struct Ctx<'g> {
    pub g: &'g mut Game,
    pub boards: [Vec<Minion>; 2],
    pub owner: [Option<PlayerId>; 2],
    pub combat: bool,
    pub cs: [SideState; 2],
    /// Per-side combat counters (`CombatOutcome::stats`).
    pub cstats: [crate::combat::CombatStats; 2],
    pub depth: u32,
    /// Re-entrancy depth of KwGained dispatch (a listener that grants another keyword).
    pub kw_gain_depth: u8,
    /// Diagnostic count of KwGained events emitted (tests / debugging).
    pub kw_gain_events: u32,
    /// Diagnostic count of SummonExcess events emitted (tests / debugging).
    pub excess_summon_events: u32,
    /// Summon batches in progress that keep Saronite Colossus's pending gains deferred.
    saronite_defer: u32,
    /// The minion removed by the most recent sell (its stats/keywords for on_sell scripts).
    pub last_sold: Option<Minion>,
    /// Replay frames being recorded (combat with logging only).
    pub frames: Vec<CombatFrame>,
    /// Card whose effect is currently resolving (for log attribution).
    pub src: Option<CardId>,
    /// Physical actor of the innermost card effect tracked for presentation.
    effect_actor: Option<EffectOrigin>,
    /// 正在结算的攻击在当前帧里的序号（0 = 不在任何攻击里）。
    pub current_attack: u32,
    /// 这次效果是否属于该次攻击的伤害后阶段（见 `EffectOrigin::after_damage`）。
    pub attack_after_damage: bool,
    /// Spell being cast from hand: the Spellcraft minion that gave it (0 = none).
    pub cast_src: EntityId,
    /// The card the player is casting from hand right now (None otherwise).
    pub cast_card: Option<CardId>,
    /// The spell being cast was played from hand (not a copy / effect cast).
    pub cast_from_hand: bool,
    /// Physical hand card behind this cast, shared by its extra casts.
    pub cast_hid: EntityId,
    /// Includes the final Timewarp purchase, after its menu has already closed.
    pub timewarp_purchase: [bool; 2],
    physical_spell_uses: Vec<(EntityId, EntityId, bool)>,
    /// A spell is resolving (casts started inside it are effect casts).
    pub in_cast: bool,
    /// Which half of a cast / of playing a minion is being announced: 1 = "whenever you cast /
    /// play" (before the spell's effect / the Battlecry), 2 = "after you..."; 0 = no split (every
    /// listener hears the event). See `content::acts_whenever`.
    pub spell_phase: u8,
    pub play_phase: u8,
    /// The next `cast_spell` is a cast the card text has you make (set by `you_cast`).
    pub cast_by_you: bool,
    /// The spell being cast was aimed at a living friendly minion when the cast began: "after
    /// you cast a spell on a friendly minion" still knows it when the spell destroyed or moved
    /// its target (Lovely Locket after Butchering).
    pub cast_on_friendly: bool,
    /// The hand id reserved by the last `add_to_hand` that put its card in the waiting
    /// queue (None: the card is in the hand, or was lost). `None` from `add_to_hand` alone
    /// does not tell the two apart.
    pub queued: Option<EntityId>,
    /// The hand id a waiting card was promised (`Player::hand_queue_marks`), used by the
    /// `add_to_hand` that delivers it.
    deliver_hid: Option<EntityId>,
    /// Hero damage being resolved that can still be rewound: (side, armor, health) lost.
    pub rewind: Option<(Side, i32, i32)>,
    /// A Polarizing Beatboxer echo Magnetization is resolving (no further echoes).
    pub echo_magnetize: bool,
    /// The Tentacle of C'Thun being paid right now (see `stat_watchers`), restored on return.
    tentacle_paid: Option<EntityId>,
    /// The side that attacks first this combat: it also resolves first at Start of Combat, for
    /// simultaneous deaths and for queued summons.
    pub first: Side,
    /// A combat exchange is dealing its damage: Damaged / ShieldLost wait until both sides dealt
    /// theirs.
    pub defer_hits: bool,
    deferred: Vec<Event>,
    /// Tavern spells cast by Avenge triggers wait for the end of the Avenge trigger pass
    /// (BobsBuddy's CastTavernSpell registers the spell effect as a cast-spell trigger, so
    /// other triggers of the same death batch, e.g. Ribbiting Magician's +2/+1, run first).
    deferred_tavern_casts: Vec<(Side, CardId, i32, EntityId, u8)>,
    defer_tavern_casts: u32,
    /// Cleave hits keep the attacker's Venomous for every target.
    pub keep_venom: bool,
    /// Cleave + Venomous already applied lethal venom to its first non-shielded target.
    pub venom_spent: bool,
    /// Triples wait during a summon effect batch, or until next turn after turn end.
    pub no_triples: bool,
    /// Depth of `resolve_deaths` calls in progress: a "when you have space" summon asked for
    /// inside a death batch only joins the queue and is served after the batch.
    pub death_depth: u32,
    /// A Start of Combat phase is resolving: "once you have space" requests asked for
    /// during it wait until the whole phase has run (a later effect or death in the phase may
    /// fill the board first, e.g. Teron Gorefiend and Flighty Scout).
    pub in_start_of_combat: bool,
    /// BobsBuddy `GameState.ActiveSide`: the side taking its attack turn (None outside an attack loop).
    pub active_side: Option<Side>,
    /// BobsBuddy `Simulator.InWindfuryAttack`: the active attacker still has another Windfury
    /// attack coming, so "when you have space" checks wait for the attack step to finish.
    pub in_windfury_attack: bool,
    /// The Start of Combat phase is over and attacks have begun: "once you have space"
    /// summons from then on are marked NotTargetableByNextAttack for the next attack
    /// (BobsBuddy's OnAfterAttackStepOnceYouHaveSpace).
    pub combat_started: bool,
    /// Depth of Battlecries triggered by another effect (`trigger_battlecry_ext`): a Discover
    /// offered meanwhile is picked at random, in the recruit phase too.
    pub triggered_battlecries: u32,
    /// A safety limit (death loop / effect depth) cut resolution short.
    pub truncated: bool,
    /// The eliminated player a ghost side stands for: it has no player-level effects, but permanent
    /// gains stay on its warband.
    pub ghost_of: [Option<PlayerId>; 2],
    /// The Played event being dispatched is a Magnetization from hand: listeners that also react to
    /// Magnetized skip it (one trigger per action).
    pub magnet_play: bool,
    /// Replaces cards of the Refresh in progress before "after Refresh" effects see the
    /// Tavern (Knockoff Wisdomball, Warband Whistle); taken by the next Refresh.
    pub shop_fixup: Option<fn(&mut Ctx, Side)>,
    /// Put into the Tavern by a Refresh before its default fill (Warband Whistle's copies).
    pub shop_prefill: Option<fn(&mut Ctx, Side)>,
    /// The default fill of this Refresh may use every Tavern slot (Warband Whistle: its
    /// copies come first, then the usual cards while there is room).
    pub shop_fill_cap: Option<usize>,
    /// Cards of this Refresh that extra offers may not displace (Warband Whistle's copies).
    pub shop_priority: Vec<EntityId>,
    /// A gift offer that ignores the game state's gating (Tras'tath's start-of-game list: no
    /// Tavern Tier, trigger-count or turn conditions).
    pub gift_start: bool,
    /// Number of the event being dispatched, and the random pick shared within that event by the
    /// stacks and the cards of one kind of effect (every "after the Tavern is Refreshed, give a
    /// random minion" buff lands on the same minion).
    pub emit_seq: u32,
    next_seq: u32,
    pub event_picks: Vec<(u32, CardId, EntityId)>,
    /// While a hero damage event is dispatched: the card whose effect dealt it (None: a
    /// cost paid with Health, combat damage). Listeners run with `src` set to themselves.
    pub hero_hit_by: Option<CardId>,
    /// The Hero Power offer being made is Power of the Storm's own choice of the turn (any
    /// other offer for its slot replaces the Storm itself).
    pub storm_offer: bool,
    frame_log_start: usize,
    /// Attacks since the last replay frame (combat with logging only).
    pub frame_attacks: Vec<(EntityId, EntityId)>,
    /// BobsBuddy AttackWithMinion scopes: (attacker, minions summoned during that attack).
    pub attack_scopes: Vec<(EntityId, Vec<EntityId>)>,
    /// Dead minions flagged DiedAfterFirstWindfuryHit before their death record was made.
    pub died_after_first_pending: Vec<EntityId>,
    frame_effects: Vec<EffectStep>,
    /// Lowest stack address this context's calls may reach, and the last entry points
    /// entered with the number entered (`guard`).
    pub(crate) stack_floor: usize,
    pub(crate) trail: [(u8, u32); crate::guard::TRAIL],
    pub(crate) trail_n: u32,
}

/// What `Ctx::mission_goal_of` accepts: a mission's card id or a board minion's entity id.
pub trait MissionGoalArg {
    fn mission_card(self, c: &Ctx<'_>) -> Option<CardId>;
}

impl MissionGoalArg for CardId {
    fn mission_card(self, _: &Ctx<'_>) -> Option<CardId> {
        Some(self)
    }
}

impl MissionGoalArg for EntityId {
    fn mission_card(self, c: &Ctx<'_>) -> Option<CardId> {
        c.minion(self).map(|m| m.card)
    }
}

impl<'g> Ctx<'g> {
    pub fn new(
        g: &'g mut Game,
        boards: [Vec<Minion>; 2],
        owner: [Option<PlayerId>; 2],
        combat: bool,
    ) -> Ctx<'g> {
        let frame_log_start = g.log.len();
        let mut ctx = Ctx {
            g,
            boards,
            owner,
            combat,
            cs: [SideState::default(), SideState::default()],
            depth: 0,
            kw_gain_depth: 0,
            kw_gain_events: 0,
            excess_summon_events: 0,
            saronite_defer: 0,
            last_sold: None,
            frames: Vec::new(),
            frame_log_start,
            frame_attacks: Vec::new(),
            attack_scopes: Vec::new(),
            died_after_first_pending: Vec::new(),
            src: None,
            effect_actor: None,
            frame_effects: Vec::new(),
            current_attack: 0,
            attack_after_damage: false,
            cast_src: 0,
            cast_card: None,
            cast_from_hand: false,
            cast_hid: 0,
            timewarp_purchase: [false; 2],
            physical_spell_uses: Vec::new(),
            in_cast: false,
            spell_phase: 0,
            play_phase: 0,
            cast_by_you: false,
            cast_on_friendly: false,
            queued: None,
            deliver_hid: None,
            rewind: None,
            echo_magnetize: false,
            tentacle_paid: None,
            magnet_play: false,
            shop_fixup: None,
            shop_prefill: None,
            shop_fill_cap: None,
            shop_priority: Vec::new(),
            first: 0,
            defer_hits: false,
            deferred: Vec::new(),
            deferred_tavern_casts: Vec::new(),
            defer_tavern_casts: 0,
            keep_venom: false,
            venom_spent: false,
            truncated: false,
            cstats: Default::default(),
            no_triples: false,
            death_depth: 0,
            in_start_of_combat: false,
            active_side: None,
            in_windfury_attack: false,
            combat_started: false,
            triggered_battlecries: 0,
            ghost_of: [None, None],
            gift_start: false,
            emit_seq: 0,
            next_seq: 0,
            event_picks: Vec::new(),
            hero_hit_by: None,
            storm_offer: false,
            stack_floor: crate::guard::floor(),
            trail: [(0, 0); crate::guard::TRAIL],
            trail_n: 0,
        };
        if combat {
            // A Mishmash watches its Amalgam from the start of the combat. The one in the
            // Tavern stops here and looks afresh next turn: permanent changes made during
            // the combat reach the warband copies directly, with no Mishmash to see them.
            for p in owner.into_iter().flatten() {
                ctx.g.players[p].mishmash_seen = None;
            }
            ctx.mishmash_sync(0);
            ctx.mishmash_sync(1);
        }
        ctx
    }

    /// Record a replay frame (no-op unless logging).
    pub fn frame(&mut self) {
        if !self.g.cfg.record_log {
            return;
        }
        let start = self.frame_log_start.min(self.g.log.len());
        let log = self.g.log[start..].to_vec();
        self.frame_log_start = self.g.log.len();
        let attacks = std::mem::take(&mut self.frame_attacks);
        self.frames.push(CombatFrame {
            log,
            attacks,
            effects: std::mem::take(&mut self.frame_effects),
            boards: [self.boards[0].clone(), self.boards[1].clone()],
        });
    }

    // ------------------------------------------------------------------ accessors

    pub fn rng(&mut self) -> &mut Rng {
        &mut self.g.rng
    }
    pub fn cfg(&self) -> &RulesConfig {
        &self.g.cfg
    }
    pub fn player(&mut self, side: Side) -> Option<&mut Player> {
        self.owner[side].map(|p| &mut self.g.players[p])
    }
    pub fn player_ref(&self, side: Side) -> Option<&Player> {
        self.owner[side].map(|p| &self.g.players[p])
    }
    /// Read-only player state of `side`: its owner's `Player`, or in a combat the dead
    /// player a ghost side stands for. A ghost keeps the part of its state the game puts
    /// into BobsBuddy's opponent input (stats, Deity, hand, quests/rewards, effects,
    /// secrets, Health); its hero powers and trinkets are not part of that input, so
    /// `player_ref` stays owner-only for those.
    pub fn state_ref(&self, side: Side) -> Option<&Player> {
        self.player_ref(side).or_else(|| {
            if self.combat {
                self.ghost_of[side].and_then(|g| self.g.players.get(g))
            } else {
                None
            }
        })
    }

    /// BobsBuddy `SelfAttackPassiveWithEnchantments`: the passive Attack that is counted
    /// again by Banana Slamma, Slamma Sticker and `MultiplyStats`. It is the minion's own
    /// `SelfAttackPassive` plus attached Dark Gift `IPassiveAttackBonus` enchantments. Global
    /// modifier, aura and trinket bonuses are already part of the minion's Attack and are not
    /// included.
    pub fn bb_passive_attack(&self, side: Side, m: &Minion) -> i32 {
        let Some(p) = self.state_ref(side) else { return 0 };
        let st = &p.stats;
        let ids = bonus_ids();
        let d = db();
        let normal = d.normal_of(m.card);
        let g: i64 = if m.golden { 2 } else { 1 };
        let mut atk = 0i64;
        if normal == ids.beetle {
            atk += st.beetle_atk as i64;
        } else if normal == crate::cardid!("BG37_007") {
            let sd = &d.get(m.card).script_data;
            if sd.len() >= 2 {
                atk += i64::from(st.damage_taken_total.max(0)) * i64::from(sd[0]);
            }
        } else if normal == crate::cardid!("BG36_372") && p.health <= 15 {
            atk += 30 * g;
        } else if normal == ids.extortionist {
            atk += 7 * g * st.golden_played as i64;
        } else if normal == ids.malorne {
            atk += g * (st.gold_spent_total as i64 / 3);
        } else if normal == ids.golem {
            atk += 4 * g * st.deathrattles_triggered as i64;
        } else if normal == ids.frostling {
            // BobsBuddy: DoubleIfGolden(2 * ElementalPlayCounter) + ElementalsGiveExtraAttack * Counter.
            let n = st.elementals_played as i64;
            atk += (2 * g + st.elem_give_atk as i64) * n;
        } else if normal == ids.gnoll {
            // BobsBuddy: DoubleIfGolden(DeadMinions.Count).
            atk += g * st.friendly_dead_combat.max(0) as i64;
        } else if normal == ids.knight {
            atk += 4 * g * st.eternal_knight_deaths as i64 + 4 * st.knight_bonus as i64;
        } else if normal == ids.paradox_t6 {
            atk += 4 * g * st.battlecries_triggered as i64;
        } else if normal == ids.boom_monster {
            atk += 2 * g * st.magnetized as i64;
        } else if normal == crate::cardid!("BG_TTN_401") {
            let others = (st.automatons_summoned.max(0) - 1).max(0) as i64;
            atk += 4 * g * others;
        }
        if let Some(aura) = script(m.card).and_then(|s| s.aura) {
            atk += i64::from(aura(st, m).0);
        }
        for a in &m.attached {
            if let Some(&(_, pa, _, kind)) = ids.gifts.iter().find(|x| x.0 == *a) {
                let n = match kind {
                    0 => st.battlecries_triggered as i64,
                    1 => st.deathrattles_triggered as i64,
                    2 => st.tavern_spells_cast as i64,
                    _ => st.cards_discarded as i64,
                };
                atk += i64::from(pa) * n;
            }
        }
        atk.clamp(i32::MIN as i64, i32::MAX as i64) as i32
    }
    /// Log label of a side's owner ("p3", or "ghost"); formats lazily.
    #[inline]
    pub fn who(&self, side: Side) -> Who {
        Who(self.owner[side])
    }
    pub fn other(side: Side) -> Side {
        1 - side
    }
    pub fn tier(&self, side: Side) -> u8 {
        match self.player_ref(side) {
            Some(p) => p.tier,
            None => self.cs[side].tier.max(1),
        }
    }
    pub fn board_full(&self, side: Side) -> bool {
        self.boards[side].len() >= self.g.cfg.board_size
    }
    pub fn locate(&self, eid: EntityId) -> Option<(Side, usize)> {
        if eid == 0 {
            return None;
        }
        for s in 0..2 {
            if let Some(i) = self.boards[s].iter().position(|m| m.eid == eid) {
                return Some((s, i));
            }
        }
        None
    }
    pub fn minion(&self, eid: EntityId) -> Option<&Minion> {
        self.locate(eid).map(|(s, i)| &self.boards[s][i])
    }
    pub fn minion_mut(&mut self, eid: EntityId) -> Option<&mut Minion> {
        self.locate(eid).map(|(s, i)| &mut self.boards[s][i])
    }
    pub fn on_board(&self, eid: EntityId) -> bool {
        self.locate(eid).is_some()
    }
    /// Run `f` with `side`'s arena board back on its player. Game-level code (trinket offers
    /// and their eligibility rules) reads `Player::board`, which is empty while the recruit
    /// context owns the board.
    pub fn board_home<R>(&mut self, side: Side, f: impl FnOnce(&mut Ctx) -> R) -> R {
        let home = match self.owner[side] {
            Some(p) if !self.combat && self.g.players[p].board.is_empty() => Some(p),
            _ => None,
        };
        let Some(p) = home else { return f(self) };
        self.g.players[p].board = std::mem::take(&mut self.boards[side]);
        let r = f(self);
        self.boards[side] = std::mem::take(&mut self.g.players[p].board);
        r
    }

    /// Live friendly minions (eids) on `side`, left to right.
    pub fn friendly(&self, side: Side) -> Vec<EntityId> {
        self.boards[side]
            .iter()
            .filter(|m| m.alive())
            .map(|m| m.eid)
            .collect()
    }
    pub fn friendly_where(&self, side: Side, f: impl Fn(&Minion) -> bool) -> Vec<EntityId> {
        self.boards[side]
            .iter()
            .filter(|m| m.alive() && f(m))
            .map(|m| m.eid)
            .collect()
    }
    pub fn random_friendly(&mut self, side: Side, f: impl Fn(&Minion) -> bool) -> Option<EntityId> {
        let c = self.friendly_where(side, f);
        self.g.rng.pick(&c).copied()
    }
    pub fn random_friendly_other(
        &mut self,
        me: Me,
        f: impl Fn(&Minion) -> bool,
    ) -> Option<EntityId> {
        let c = self.friendly_where(me.side, |m| m.eid != me.eid && f(m));
        self.g.rng.pick(&c).copied()
    }
    pub fn leftmost(&self, side: Side) -> Option<EntityId> {
        self.boards[side].iter().find(|m| m.alive()).map(|m| m.eid)
    }
    pub fn rightmost(&self, side: Side) -> Option<EntityId> {
        self.boards[side]
            .iter()
            .rev()
            .find(|m| m.alive())
            .map(|m| m.eid)
    }
    pub fn neighbors(&self, eid: EntityId) -> Vec<EntityId> {
        let Some((s, i)) = self.locate(eid) else {
            return vec![];
        };
        let b = &self.boards[s];
        let mut v = vec![];
        if i > 0 {
            v.push(b[i - 1].eid);
        }
        if i + 1 < b.len() {
            v.push(b[i + 1].eid);
        }
        v
    }
    /// Most common minion type on the side's board (ties broken randomly; ALL counts for
    /// every type).
    /// "Your most common type": a type counts only if some minion that is not an Amalgam has it
    /// (single or dual type); then every minion having it, Amalgams and multi-type minions
    /// included, counts toward it. Ties are random. `with_hand` also counts hand minions
    /// (trinkets).
    pub fn most_common_race(&mut self, side: Side) -> Option<Races> {
        self.most_common_race_ex(side, false)
    }

    pub fn most_common_race_ex(&mut self, side: Side, with_hand: bool) -> Option<Races> {
        let mut races: Vec<Races> = self.boards[side]
            .iter()
            .filter(|m| m.alive())
            .map(|m| m.races)
            .collect();
        if with_hand {
            races.extend(self.hand_minions(side).into_iter().map(|x| x.2));
        }
        // Only the lobby's types count: a dual-type minion's other type (Ominous Seer is
        // also a Naga) can't be "your most common type" when it isn't in the game.
        let lobby = self.g.lobby_races;
        let mut present = Races::NONE;
        for r in &races {
            if *r != Races::ALL {
                present = Races(present.0 | (r.0 & lobby.0));
            }
        }
        let keyed: Vec<(Races, i64)> = present
            .iter()
            .map(|t| (t, races.iter().filter(|r| r.intersects(t)).count() as i64))
            .collect();
        self.pick_max(keyed)
    }

    // ------------------------------------------------------------------ creation

    pub fn timewarp_suspended(&self, side: Side) -> bool {
        !self.combat
            && (self.timewarp_purchase[side]
                || self.player_ref(side).is_some_and(|p| {
                    p.pending
                        .iter()
                        .any(|q| matches!(q, Pending::Timewarp { .. }))
                }))
    }

    /// New minion instance for `side` with the owner's "this game" bonuses applied.
    pub fn new_minion(&mut self, side: Side, card: CardId) -> Minion {
        let eid = self.g.alloc_eid();
        let mut m = Minion::new(eid, card);
        if let Some(s) = script(card) {
            m.give(s.innate);
            m.bonus_kw = Kw::NONE;
            if let Some(f) = s.on_create {
                f(&mut m);
            }
        }
        if let Some(p) = self.owner[side] {
            apply_bonuses(&self.g.cfg, &self.g.players[p], &mut m);
            crate::content::trinket_on_create(&self.g.players[p], &mut m);
        } else if self.combat {
            // A ghost's combat summons still get the dead player's "this game" stat bonuses
            // (e.g. Goldrinn's Deathrattle), without player-level effects.
            if let Some(g) = self.ghost_of[side] {
                let p = &self.g.players[g];
                apply_bonuses_to(
                    self.g.cfg.volumizer_attached_grow,
                    &p.stats,
                    &[],
                    &[],
                    &p.rewards,
                    &p.effects,
                    p.health,
                    Place::Board,
                    &mut m,
                );
            }
        }
        m
    }

    /// Track the Attack that Ride-or-Die (`BG33_115`) contributes to each other friendly Undead
    /// on the starting boards. The imported stats already include it; only the share is recorded
    /// so it can follow the source in and out of play.
    pub fn init_combat_ride_auras(&mut self) {
        if !self.combat {
            return;
        }
        for side in 0..2 {
            let bonuses = self.ride_aura_bonuses(side);
            for (m, b) in self.boards[side].iter_mut().zip(bonuses) {
                m.aura_atk = b;
            }
        }
    }

    /// Clear the combat-only friendly-death counter behind Rot Hide Gnoll's passive. A Game
    /// reused across combats must not inherit the last fight's dead.
    pub fn reset_combat_dead_counters(&mut self) {
        if !self.combat {
            return;
        }
        for side in 0..2 {
            if let Some(p) = self.owner[side].or(self.ghost_of[side]) {
                self.g.players[p].stats.friendly_dead_combat = 0;
            }
        }
    }

    /// Reconcile Ride-or-Die's dynamic +Attack aura with the current board.
    pub fn sync_ride_aura(&mut self) {
        if !self.combat {
            return;
        }
        for side in 0..2 {
            let bonuses = self.ride_aura_bonuses(side);
            for (m, b) in self.boards[side].iter_mut().zip(bonuses) {
                let delta = b - m.aura_atk;
                if delta != 0 {
                    m.atk = m.atk.saturating_add(delta).max(0);
                    m.aura_atk = b;
                }
            }
        }
    }

    fn ride_aura_bonuses(&self, side: Side) -> Vec<i32> {
        let ride = db().normal_of(crate::cardid!("BG33_115"));
        let board = &self.boards[side];
        let mut out = vec![0i32; board.len()];
        for i in 0..board.len() {
            if !board[i].is(Races::UNDEAD) {
                continue;
            }
            let creation = db().normal_of(crate::cardid!("BG25_HERO_100pt"));
            let mut b = 0;
            for (j, src) in board.iter().enumerate() {
                if j == i {
                    continue;
                }
                // BobsBuddy's Festergut/Putricide Creation clones the pool-1 base minion, so a
                // Creation whose base is Ride-or-Die keeps its Undead aura.
                let is_ride = db().normal_of(src.card) == ride
                    || (db().normal_of(src.card) == creation
                        && src.attached.first().is_some_and(|c| db().normal_of(*c) == ride));
                if is_ride {
                    b += if src.golden { 2 } else { 1 };
                }
            }
            out[i] = b;
        }
        out
    }

    /// Summon a minion at `pos` (clamped). Returns its eid, or None if the board is full.
    pub fn summon(&mut self, side: Side, pos: usize, m: Minion) -> Option<EntityId> {
        self.summon_ex(side, pos, m, false, None)
    }

    /// Summon as one of a batch whose BobsBuddy insertIndex was raw (before the
    /// SummonScope counter moved the actual board slot to pos).
    pub fn summon_batch(&mut self, side: Side, pos: usize, raw: usize, m: Minion) -> Option<EntityId> {
        self.summon_ex(side, pos, m, false, Some(raw))
    }

    /// BobsBuddy SummonedDuringAttackOf: was the summon made while the attacker's
    /// AttackWithMinion scope was running?
    pub fn summoned_during_attack_of(&self, attacker: EntityId, summoned: EntityId) -> bool {
        self.attack_scopes
            .iter()
            .rev()
            .find(|(a, _)| *a == attacker)
            .is_some_and(|(_, list)| list.contains(&summoned))
    }

    /// `planned` = the caller already computed BobsBuddy's attack status (`attacked`,
    /// `skipped`, `rotation_ptr`, `summoned_attacker`) before the board changed (Drek'Thar's
    /// copy); the generic left-of-the-last-attacker rule must not overwrite it.
    fn summon_ex(&mut self, side: Side, pos: usize, mut m: Minion, planned: bool, raw_insert: Option<usize>) -> Option<EntityId> {
        self.guard(crate::guard::Site::Summon, u32::from(m.card.0));
        if self.board_full(side) {
            // The minion is dropped: a pool copy it holds goes back (found by the fuzzer:
            // a copy summoned onto a full board leaked its pool copy).
            if !self.combat {
                self.g.pool.return_minion(&m);
            }
            self.excess_summon_events = self.excess_summon_events.saturating_add(1);
            self.emit(Event::SummonExcess { side, card: m.card });
            return None;
        }
        let insert_raw = raw_insert.unwrap_or(pos).min(7);
        let pos = pos.min(self.boards[side].len());
        let mut dr_minion_src: Option<(EntityId, EntityId)> = None;
        // BobsBuddy TrySummonMinion marks every combat summon as CreatedDuringCombat.
        if self.combat {
            m.created_in_combat = true;
            self.cs[side].summoned = true;
            let la_pre = self.cs[side].last_attacker;
            let deity_summon = std::mem::take(&mut self.cs[side].deity_summon);
            let flag = self.boards[side].iter().any(|x| x.alive())
                || self.cs[side].pending_reborn_eids.iter().any(|&pe| {
                    pe != la_pre
                        && self.dead_record(side, pe).is_some_and(|d| !d.attacked && !d.skipped)
                })
                || self.cs[side].dr_active.iter().any(|&de| {
                    de != la_pre
                        && self.dead_record(side, de).is_some_and(|d| !d.attacked && !d.skipped)
                });
            if !flag && self.combat_started {
                let flag2 = deity_summon
                    && la_pre != 0
                    && self.cs[side].pending_reborn_eids.contains(&la_pre);
                if !self.cs[1 - side].resolved_deaths_first_any_died && !flag2 {
                    self.cs[side].last_attacker = 0;
                }
            }
            let la = self.cs[side].last_attacker;
            if !planned {
                m.summoned_attacker = la;
            }
            if !planned {
                let dr_src = self.cs[side].dr_src.filter(|x| x.0 == side);
                if deity_summon {
                    if la != 0 {
                        // BobsBuddy TrySummonMinion non-Minion source branch (DeitySigil):
                        // SkipAttack, with the rotation pointer it was placed past, unless it
                        // lands right after the last attacker, fills a dead not-yet-attacked
                        // slot, or lands where the last attacker just died.
                        let num2 = self.boards[side]
                            .iter()
                            .position(|x| x.alive() && !x.attacked && !x.skipped);
                        let flag5 = (num2 == Some(pos) || num2.is_none())
                            && pos > 0
                            && self.boards[side][pos - 1].eid == la;
                        let flag6 = num2.is_some_and(|n2| pos > n2);
                        let num3 = num2.unwrap_or(self.boards[side].len());
                        let mut flag7 = num3 > pos;
                        let mut i = pos;
                        while i < num3 && flag7 {
                            if !self.boards[side][i].skipped {
                                flag7 = false;
                            }
                            i += 1;
                        }
                        let flag8 = if num2 == Some(pos)
                            || flag7
                            || (num2.is_none() && pos == self.boards[side].len())
                        {
                            self.cs[side]
                                .dead
                                .iter()
                                .rev()
                                .find(|d| d.lkp == pos)
                                .is_some_and(|d| {
                                    !d.attacked
                                        && !d.skipped
                                        && d.eid != la
                                        && (!d.was_reborn
                                            || d.reborn_from == la
                                            || d.summoned_attacker != la
                                            || num2.is_none())
                                        && !(d.killed_by != 0
                                            && self.summoned_during_attack_of(d.killed_by, d.eid))
                                })
                        } else {
                            false
                        };
                        let flag9 = !self.boards[side].iter().any(|x| x.eid == la && x.alive())
                            && self.cs[side].dead.last().is_some_and(|d| d.eid == la && d.lkp == pos)
                            && (flag
                                || !self.cs[side].pending_reborn_eids.contains(&la)
                                || self.cs[side].dead.iter().any(|d| d.eid != la && d.attacks_made > 0)
                                || self.boards[side].iter().any(|x| x.eid != la && x.attacks_made > 0));
                        if !flag5 && !flag8 && !flag9 {
                            m.skipped = true;
                            if flag6 && let Some(n2) = num2 {
                                m.rotation_ptr = self.boards[side][n2].eid;
                            }
                        } else if flag5 && num2 == Some(pos) {
                            m.skipped = true;
                            if let Some(n2) = num2 {
                                m.rotation_ptr = self.boards[side][n2].eid;
                            }
                        }
                    }
                } else if let Some((_, s_eid, _)) = dr_src {
                    // Minion source (Deathrattle summon): the source's own attack status and
                    // the first not-yet-attacked friendly minion decide SkipAttack/pointer.
                    let src = self.dead_record(side, s_eid)
                        .map(|d| (d.attacked, d.skipped, d.rotation_ptr, d.summoned_attacker, d.reborn_from, d.attacks_made, d.original))
                        .or_else(|| {
                            self.minion(s_eid).map(|x| {
                                (x.attacked, x.skipped, x.rotation_ptr, x.summoned_attacker, x.reborn_from, x.attacks_made, x.original)
                            })
                        });
                    let src_orig = src
                        .map(|x| if x.6 != 0 { x.6 } else { s_eid })
                        .unwrap_or(s_eid);
                    dr_minion_src = Some((s_eid, src_orig));
                    if flag
                        && let Some((s_attacked, s_skipped, s_ptr, _s_summoner, s_reborn_from, s_attacks_made, _)) = src
                    {
                        let num = self.boards[side].iter().position(|x| x.alive() && !x.attacked && !x.skipped);
                        let flag3 = num.is_some_and(|n| insert_raw > n);
                        if la != 0 && s_attacked && s_attacks_made > 0 && s_eid != la && !flag3 {
                            m.skipped = true;
                        } else if s_skipped && s_ptr != 0 && s_eid != la {
                            m.skipped = true;
                            m.rotation_ptr = s_ptr;
                        } else if la != 0 && s_skipped && s_ptr == 0 {
                            let rf = if s_reborn_from != 0 {
                                self.dead_record(side, s_reborn_from)
                                    .map(|x| x.attacks_made)
                                    .or_else(|| self.minion(s_reborn_from).map(|x| x.attacks_made))
                                    .unwrap_or(0)
                            } else {
                                0
                            };
                            if rf > 0 && !flag3 {
                                m.skipped = true;
                            }
                        }
                    }
                } else if la != 0 {
                    // Generic triggered/first summon: older position approximation.
                    let alive_at = self.boards[side].iter().position(|x| x.eid == la);
                    let waits = match alive_at {
                        Some(i) => pos <= i,
                        None => self.cs[side]
                            .dead
                            .iter()
                            .rev()
                            .find(|d| d.eid == la)
                            .is_some_and(|d| pos < d.pos),
                    };
                    if waits {
                        m.attacked = true;
                    }
                }
            }
        }
        let eid = m.eid;
        let aura = if self.combat {
            self.cs[side].combat_atk_aura
        } else {
            0
        };
        // Entering the board is no stat gain: a Mishmash starts watching here, and an
        // Amalgam is noted with the stats it comes with (also when it was here before).
        let watched = {
            let (_, mishmash, amalgam) = stat_watcher_ids();
            let n = db().normal_of(m.card);
            n == mishmash || n == amalgam
        };
        let is_automaton = db().normal_of(m.card) == crate::cardid!("BG_TTN_401");
        let initial_stats = SummonStats { attack: m.atk, health: m.hp, max_health: m.max_hp };
        // BobsBuddy TrySummonMinion: a fresh HasNotAttacked summon from a Minion source takes
        // over a skipped neighbour that was copied from that source as its rotation pointer.
        if self.combat
            && !planned
            && !m.attacked
            && !m.skipped
            && let Some((_, s_orig)) = dr_minion_src
            && pos < self.boards[side].len()
        {
            let target = &mut self.boards[side][pos];
            let t_orig = if target.original != 0 { target.original } else { target.eid };
            if target.skipped && t_orig == s_orig {
                target.rotation_ptr = eid;
            }
        }
        self.boards[side].insert(pos, m);
        for (_, list) in self.attack_scopes.iter_mut() {
            list.push(eid);
        }
        if self.combat
            && let Some((s_eid, _)) = dr_minion_src
            && let Some(d) = self.cs[side].dead.iter_mut().rev().find(|d| d.eid == s_eid)
        {
            d.right_neighbor = eid;
        }
        let anchor_watch = self.cs[side].watch_dead;
        let dr_source = self.cs[side].dr_src.filter(|x| x.0 == side).map(|x| x.1);
        if anchor_watch != 0 && dr_source == Some(anchor_watch) {
            self.cs[side].watch_anchor = eid;
            self.cs[side].watch_anchor_pos = pos;
        }
        if self.combat {
            self.sync_ride_aura();
        }
        if self.combat {
            // BobsBuddy shifts every dead minion's LastKnownPosition at or right of the
            // summon, so a dead minion's remembered slot follows the current board.
            for d in self.cs[side].dead.iter_mut() {
                if d.lkp >= pos {
                    d.lkp += 1;
                }
            }
        }
        self.record_effect(EffectChange::Summon { target: eid, initial_stats: Some(initial_stats) });
        if is_automaton {
            self.bump_player_stat(side, |st| {
                st.automatons_summoned = st.automatons_summoned.saturating_add(1);
            });
        }
        crate::content::check_total_attack(self, side);
        if watched {
            if let Some(Some(seen)) = self.mishmash_seen(side) {
                seen.retain(|x| x.0 != eid);
            }
            self.mishmash_sync(side);
        }
        if aura != 0 {
            self.buff(eid, aura, 0);
        }
        let name = self.boards[side][pos].name();
        let who = self.who(side);
        self.g.log(|| format!("{who} summons {name} at {pos}"));
        self.emit(Event::Summoned { side, eid });
        if !self.combat {
            self.check_triples(side);
        }
        Some(eid)
    }

    /// Run one complete summon/effect batch before triples may free any board slots.
    /// Nested effects inherit the outer suppression; combat never checks triples.
    fn with_deferred_triples<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        if self.combat {
            return f(self);
        }
        let previous = std::mem::replace(&mut self.no_triples, true);
        let result = f(self);
        self.no_triples = previous;
        if !previous {
            for side in 0..2 {
                self.check_triples(side);
            }
        }
        result
    }

    /// Summon `n` new minions of `card` starting at `pos`, as one batch.
    pub fn summon_card(&mut self, side: Side, pos: usize, card: CardId, n: usize) -> Vec<EntityId> {
        self.with_deferred_triples(|ctx| {
            ctx.saronite_defer += 1;
            let mut out = vec![];
            for i in 0..n {
                if ctx.board_full(side) {
                    for _ in i..n {
                        ctx.excess_summon_events = ctx.excess_summon_events.saturating_add(1);
                        ctx.emit(Event::SummonExcess { side, card });
                    }
                    break;
                }
                let m = ctx.new_minion(side, card);
                if let Some(e) = ctx.summon(side, pos + i, m) {
                    out.push(e);
                }
            }
            ctx.saronite_defer -= 1;
            if ctx.saronite_defer == 0 && ctx.death_depth == 0 && ctx.depth == 0 {
                ctx.flush_saronite_pending(0);
                ctx.flush_saronite_pending(1);
            }
            out
        })
    }

    /// Minions in the side owner's hand, as (hand id, attack, types), skipping cards already
    /// summoned from hand this combat.
    pub fn hand_minions(&self, side: Side) -> Vec<(EntityId, i32, Races)> {
        let Some(p) = self.state_ref(side) else {
            return vec![];
        };
        // Read/count effects include locked cards. Summoning selectors separately exclude them, as
        // does summon_from_hand.
        p.hand
            .iter()
            .filter(|h| !self.cs[side].from_hand.contains(&h.hid))
            .filter_map(|h| h.item.as_minion().map(|m| (h.hid, m.atk, m.races)))
            .collect()
    }

    /// Highest-Attack hand minion(s) matching `f` (ties: random), up to `n`.
    pub fn highest_attack_in_hand(
        &mut self,
        side: Side,
        n: usize,
        f: impl Fn(Races) -> bool,
    ) -> Vec<EntityId> {
        let mut v: Vec<(usize, EntityId, i32)> = self
            .summonable_hand_minions(side)
            .into_iter()
            .enumerate()
            .filter(|(_, (_, _, r))| f(*r))
            .map(|(i, (h, a, _))| (i, h, a))
            .collect();
        // Highest Attack first; ties in random order.
        self.g.rng.shuffle(&mut v);
        v.sort_by_key(|(_, _, a)| -a);
        v.into_iter().take(n).map(|(_, h, _)| h).collect()
    }

    /// Hand minions eligible to be summoned: locked/held cards still cannot leave hand.
    fn summonable_hand_minions(&self, side: Side) -> Vec<(EntityId, i32, Races)> {
        let Some(p) = self.state_ref(side) else {
            return vec![];
        };
        p.hand
            .iter()
            .filter(|h| h.locked == 0 && !self.cs[side].from_hand.contains(&h.hid))
            .filter_map(|h| h.item.as_minion().map(|m| (h.hid, m.atk, m.races)))
            .collect()
    }

    /// Summon a copy of a hand minion "for this combat only": the card stays in hand and a
    /// combat-only copy (fresh entity) joins the board. Each hand card at most once per combat.
    pub fn summon_from_hand(&mut self, side: Side, hid: EntityId, pos: usize) -> Option<EntityId> {
        if self.cs[side].from_hand.contains(&hid) || self.board_full(side) {
            return None;
        }
        // A ghost's hand is part of its combat input too: cards in hand can summon for
        // the combat (start-of-combat / rally hand effects), though the dead player has no
        // seat whose hand would be mutated.
        let p = self.owner[side].or_else(|| {
            if self.combat {
                self.ghost_of[side]
            } else {
                None
            }
        })?;
        let m = self.g.players[p]
            .hand
            .iter()
            .find(|h| h.hid == hid && h.locked == 0)
            .and_then(|h| h.item.as_minion())?
            .clone();
        let mut copy = m;
        copy.eid = self.g.alloc_eid();
        copy.combat_only = true;
        copy.pool_copies = 0;
        copy.attacked = false;
        copy.skipped = false;
        copy.rotation_ptr = 0;
        copy.summoned_attacker = 0;
        copy.was_reborn = false;
        copy.reborn_from = 0;
        copy.attacks_made = 0;
        copy.original = 0;
        copy.copied_attacks_made = 0;
        self.cs[side].from_hand.push(hid);
        self.summon(side, pos, copy)
    }

    /// Position just right of a minion (for "summon a copy of this").
    pub fn pos_right_of(&self, eid: EntityId) -> usize {
        self.locate(eid).map(|(_, i)| i + 1).unwrap_or(usize::MAX)
    }

    // ------------------------------------------------------------------ stats & keywords

    /// Queue a Saronite Colossus gain picked when an excess summon failed. BobsBuddy
    /// picks the target immediately and applies the buff from its `WritePendingGains`
    /// trigger: after the current trigger batch, and only once no friendly Reborn is
    /// pending (state.Reborn).
    pub fn queue_saronite(&mut self, side: Side, target: EntityId, amount: i32) {
        self.cs[side].saronite_pending.push((target, amount));
    }

    fn flush_saronite_pending(&mut self, side: Side) {
        if self.cs[side].saronite_pending.is_empty() || self.cs[side].pending_reborn > 0 {
            return;
        }
        let pending = std::mem::take(&mut self.cs[side].saronite_pending);
        for (target, amount) in pending {
            // A target that died before the pending trigger resolved is off the board
            // (BobsBuddy buffs the dead object, which never returns to the board).
            if self.minion(target).is_some_and(|m| m.alive()) {
                self.buff(target, amount, amount);
            }
        }
    }

    /// Give stats to a minion wherever it is (arena boards, owners' hands, tavern).
    pub fn buff(&mut self, eid: EntityId, atk: i32, hp: i32) {
        self.buff_with_enchantment(eid, atk, hp, None);
    }

    /// 在结算数值时记录该效果已确认的客户端附魔 ID。
    pub(crate) fn buff_with_enchantment(
        &mut self, eid: EntityId, atk: i32, hp: i32, client_card_id: Option<&str>,
    ) {
        let (atk, hp) = self.elemental_extra(eid, atk, hp);
        self.buff_inner(eid, atk, hp, true, client_card_id);
    }

    fn buff_inner(&mut self, eid: EntityId, atk: i32, hp: i32, keep: bool, client_card_id: Option<&str>) {
        let (atk, hp) = self.combat_gain(eid, atk, hp);
        let combat = self.combat;
        let record = self.g.cfg.record_log && (atk != 0 || hp != 0);
        let logging = record && !combat;
        let owner = if logging {
            self.owner_label(eid)
        } else {
            String::new()
        };
        let src = self.src;
        let in_tavern = if atk > 0 || hp > 0 {
            self.mark_tavern_buff(eid)
        } else {
            false
        };
        let held = if in_tavern || (!combat && (atk < 0 || hp < 0)) {
            self.tavern_aura_of(eid).2
        } else {
            0
        };
        let (got_atk, got_hp);
        if let Some(m) = self.find_any_mut(eid) {
            if script(m.card).is_some_and(|s| s.has_flag(flag::NO_STAT_GAIN)) {
                return;
            }
            let before = (m.atk, m.max_hp);
            m.add_stats_under_tavern_held(atk, hp, held);
            // What the minion really got (nothing past the i32 limit): the listeners hear that (a
            // capped Gem still fed Titanic Guardian).
            got_atk = m.atk.saturating_sub(before.0);
            got_hp = m.max_hp.saturating_sub(before.1);
            if record {
                m.record_with_client_id(src, crate::state::ModKind::Add, atk, hp, client_card_id);
            }
            if logging {
                // Recruit-phase stat changes are permanent: log them with their source.
                let from = src
                    .map(|c| format!(" (from {})", db().get(c).name))
                    .unwrap_or_default();
                let line = format!(
                    "    ↳ {owner} {} {:+}/{:+} → {}/{}{from}",
                    m.name(),
                    atk,
                    hp,
                    m.atk,
                    m.hp
                );
                self.g.log(|| line);
            }
        } else {
            return;
        }
        // The kept copy saturates on its own: it may still have room for the gain.
        if combat && keep && (atk > 0 || hp > 0) {
            self.keep_combat_gain(eid, atk.max(0), hp.max(0), Kw::NONE, client_card_id);
        }
        self.stats_changed(eid, got_atk, got_hp);
    }

    /// What follows a change of a minion's stats by `atk`/`hp`: the stat quests, the minions that
    /// watch stat gains, the minion's own `on_stats` and the buddies. Every way of raising stats
    /// ends here: a plain buff, stats set to a higher value and a Magnetization (a buff until next
    /// turn has its own short path).
    pub(crate) fn stats_changed(&mut self, eid: EntityId, atk: i32, hp: i32) {
        if self.effect_actor.is_some() && (atk != 0 || hp != 0)
            && let Some(m) = self.find_any(eid)
        {
            self.record_effect(EffectChange::Stats {
                target: eid,
                attack: m.atk,
                health: m.hp,
                max_health: m.max_hp,
            });
        }
        if (atk > 0 || hp > 0)
            && let Some((s, _)) = self.locate(eid)
            && self.state_ref(s).is_some_and(|p| !p.quests.is_empty())
        {
            crate::content::on_stats_gained(self, s, eid);
        }
        if let Some((side, _)) = self.locate(eid)
            && self.timewarp_suspended(side)
        {
            // Discard the paused gain while keeping the next active comparison current.
            self.mishmash_sync(side);
            return;
        }
        if atk > 0 || hp > 0 {
            self.stat_watchers(eid);
            self.timewarp_stat_watchers(eid, atk.max(0));
        }
        self.after_stats(eid);
        // Buddies reacting to stat gains (Titanic Guardian, Sinestra).
        crate::content::on_stat_gain(self, eid, atk.max(0), hp.max(0));
        if let Some((s, _)) = self.locate(eid) {
            self.mishmash_sync(s);
        }
    }

    /// Tentacle of C'Thun: after a different friendly minion gains stats, +1/+1 (+2/+2) until
    /// next turn. Its own gains and Mishmash's don't trigger it again.
    fn stat_watchers(&mut self, eid: EntityId) {
        let (tentacle, mishmash, _) = stat_watcher_ids();
        if self.src.is_some_and(|s| {
            let n = db().normal_of(s);
            n == tentacle || n == mishmash
        }) {
            return;
        }
        let Some((s, _)) = self.locate(eid) else {
            return;
        };
        if self.timewarp_suspended(s) {
            return;
        }
        let watchers: Vec<(EntityId, bool)> = self.boards[s]
            .iter()
            .filter(|m| m.eid != eid && m.alive() && db().normal_of(m.card) == tentacle)
            .map(|m| (m.eid, m.golden))
            .collect();
        // The Attack a payout gives makes a Timewarped Whelp Smuggler give the same Tentacle
        // Health, with the Smuggler as the source: unchecked, two Tentacles would pay each other
        // for that forever. The Health stays; only its trigger is dropped.
        if self.tentacle_paid == Some(eid) && self.src == Some(db().id("BG34_Giant_064")) {
            return;
        }
        for (w, golden) in watchers {
            let g = if golden { 2 } else { 1 };
            let prev = self.src.replace(tentacle);
            let outer = self.tentacle_paid.replace(w);
            self.buff_temp(w, g, g);
            self.tentacle_paid = outer;
            self.src = prev;
        }
    }

    /// Mishmash: "Whenever your Amalgam gains stats, this gains them too" (golden: twice). Mishmash
    /// follows the Amalgam's stats themselves, whatever raised them - a buff, stats until next
    /// turn, stats set to a higher value, a Magnetization, a "this game" bonus. It gains the rise
    /// in Attack and in maximum Health for good; a drop changes nothing (a later rise counts from
    /// the lower value).
    ///
    /// The stats each Amalgam had at the last look are kept per side (`mishmash_seen`); this
    /// compares and hands out the difference. It runs after every stat change made through
    /// the context, when a Mishmash or an Amalgam enters the board, and at the start and end
    /// of every recruit context (`bump_player_stat`), which catches a stat written directly.
    /// A Mishmash that just arrived only starts watching, and an Amalgam that just arrived
    /// is only noted: nothing from before counts.
    pub(crate) fn mishmash_sync(&mut self, side: Side) {
        let paused = self.timewarp_suspended(side);
        let (_, mishmash, amalgam) = stat_watcher_ids();
        let any = self.boards[side]
            .iter()
            .any(|m| m.alive() && db().normal_of(m.card) == mishmash);
        if !any {
            if let Some(seen) = self.mishmash_seen(side)
                && seen.is_some()
            {
                *seen = None;
            }
            return;
        }
        let now: Vec<(EntityId, i32, i32)> = self.boards[side]
            .iter()
            .filter(|m| m.alive() && db().normal_of(m.card) == amalgam)
            .map(|m| (m.eid, m.atk, m.max_hp))
            .collect();
        let Some(seen) = self.mishmash_seen(side) else {
            return;
        };
        let Some(old) = seen.replace(now.clone()) else {
            return;
        };
        if paused {
            return;
        }
        let (mut atk, mut hp) = (0i32, 0i32);
        for (eid, a, h) in now {
            if let Some((_, a0, h0)) = old.iter().find(|x| x.0 == eid) {
                atk = atk.saturating_add((a - a0).max(0));
                hp = hp.saturating_add((h - h0).max(0));
            }
        }
        if atk == 0 && hp == 0 {
            return;
        }
        let watchers: Vec<(EntityId, bool)> = self.boards[side]
            .iter()
            .filter(|m| m.alive() && db().normal_of(m.card) == mishmash)
            .map(|m| (m.eid, m.golden))
            .collect();
        for (w, golden) in watchers {
            let g = if golden { 2 } else { 1 };
            let prev = self.src.replace(mishmash);
            self.buff(w, atk.saturating_mul(g), hp.saturating_mul(g));
            self.src = prev;
        }
    }

    /// Where `mishmash_sync` keeps what it saw: the combat's side state, or the player in
    /// the Tavern.
    fn mishmash_seen(&mut self, side: Side) -> Option<&mut Option<crate::state::SeenStats>> {
        if self.combat {
            return Some(&mut self.cs[side].mishmash_seen);
        }
        let p = self.owner[side]?;
        Some(&mut self.g.players[p].mishmash_seen)
    }

    /// Timewarped Whelp Smuggler ("whenever a friendly minion gains Attack, give it +3 (+6)
    /// Health") and Timewarped Astrogill ("while this is in your hand, after a different
    /// friendly Murloc gains stats, gain +3/+2 (+6/+4)").
    fn timewarp_stat_watchers(&mut self, eid: EntityId, atk: i32) {
        static IDS: std::sync::OnceLock<(CardId, CardId)> = std::sync::OnceLock::new();
        let (smuggler, astrogill) =
            *IDS.get_or_init(|| (db().id("BG34_Giant_064"), db().id("BG34_Giant_801")));
        let Some((s, i)) = self.locate(eid) else {
            return;
        };
        if self.timewarp_suspended(s) {
            return;
        }
        let murloc = self.boards[s][i].is(Races::MURLOC);
        if atk > 0 {
            let hp: i32 = self.boards[s]
                .iter()
                .filter(|m| m.alive() && db().normal_of(m.card) == smuggler)
                .map(|m| if m.golden { 6 } else { 3 })
                .sum();
            if hp > 0 {
                let prev = self.src.replace(smuggler);
                self.buff(eid, 0, hp);
                self.src = prev;
            }
        }
        if murloc && let Some(p) = self.owner[s] {
            // Hand cards summoned for this combat are not in the hand any more.
            let away = self.cs[s].from_hand.clone();
            for h in self.g.players[p].hand.iter_mut() {
                if away.contains(&h.hid) {
                    continue;
                }
                if let Item::Minion(m) = &mut h.item
                    && db().normal_of(m.card) == astrogill
                {
                    let g = if m.golden { 2 } else { 1 };
                    m.add_stats(3 * g, 2 * g);
                }
            }
        }
    }

    /// "Your Elementals give an extra +N/+N this game" (Timewarped Swirler): added to every
    /// stat gain whose source card is an Elemental minion, except what a minion gives
    /// itself.
    fn elemental_extra(&self, eid: EntityId, atk: i32, hp: i32) -> (i32, i32) {
        if atk <= 0 && hp <= 0 {
            return (atk, hp);
        }
        let Some(src) = self.src.map(|c| db().get(db().normal_of(c))) else {
            return (atk, hp);
        };
        if src.kind != CardKind::Minion || !src.races.intersects(Races::ELEMENTAL) {
            return (atk, hp);
        }
        let side = self.locate(eid).map_or(0, |x| x.0);
        let Some(st) = self.state_ref(side).map(|p| &p.stats) else {
            return (atk, hp);
        };
        if st.elem_give_atk == 0 && st.elem_give_hp == 0 {
            return (atk, hp);
        }
        if self
            .find_any(eid)
            .is_some_and(|m| db().normal_of(m.card) == src.cid)
        {
            return (atk, hp);
        }
        (
            atk.saturating_add(st.elem_give_atk),
            hp.saturating_add(st.elem_give_hp),
        )
    }

    /// Run the `on_stats` hook of a board minion whose stats changed (Scarlet Survivor).
    fn after_stats(&mut self, eid: EntityId) {
        let Some((side, i)) = self.locate(eid) else {
            return;
        };
        if self.timewarp_suspended(side) {
            return;
        }
        let m = &self.boards[side][i];
        let Some(f) = script(m.card).and_then(|s| s.on_stats) else {
            return;
        };
        let me = Me {
            side,
            eid,
            card: m.card,
            golden: m.golden,
            opt: 0,
            pos: i,
            data: 0,
        };
        f(self, me);
    }

    /// Tarecgosa / Persistent Poet / Timewarped Poet: stats and Bonus Keywords gained in
    /// combat are kept on the warband copy (golden: double stats). Multiple sources take the
    /// largest multiplier.
    fn combat_retention_multiplier(&self, eid: EntityId) -> i32 {
        static IDS: std::sync::OnceLock<(CardId, CardId, CardId)> = std::sync::OnceLock::new();
        let (tarecgosa, poet, tw_poet) = *IDS.get_or_init(|| {
            (
                db().id("BG21_015"),
                db().id("BG29_813"),
                db().id("BG34_Giant_314"),
            )
        });
        let Some((s, i)) = self.locate(eid) else {
            return 0;
        };
        let b = &self.boards[s];
        let g = |m: &Minion| if m.golden { 2 } else { 1 };
        let mut k = 0;
        if db().normal_of(b[i].card) == tarecgosa {
            k = g(&b[i]);
        }
        // Tarecgosa's Blessing (Dark Gift): keeps double the stats.
        if b[i]
            .attached
            .contains(&crate::cardid!("BG36_MidGameEffect_000t50"))
        {
            k = k.max(2);
        }
        if b[i].is(Races::DRAGON) {
            for j in [i.wrapping_sub(1), i + 1] {
                if let Some(n) = b.get(j)
                    && n.alive()
                    && db().normal_of(n.card) == poet
                {
                    k = k.max(g(n));
                }
            }
            // Timewarped Poet: all your Dragons (itself included), wherever they stand.
            for n in b.iter() {
                if n.alive() && db().normal_of(n.card) == tw_poet {
                    k = k.max(g(n));
                }
            }
        }
        k
    }

    /// A combat gain as it happens: "double stats gained in combat" (golden Tarecgosa and Poets,
    /// Tarecgosa's Blessing) doubles the gain on the fighting minion at once, not only on the copy
    /// it keeps (a Blessed Runic Arcanist's two Shiny Rings made 4/5 8/9; Training Certificate on a
    /// golden Tarecgosa tripled it). Losses are unchanged.
    fn combat_gain(&self, eid: EntityId, atk: i32, hp: i32) -> (i32, i32) {
        if !self.combat || (atk <= 0 && hp <= 0) || self.combat_retention_multiplier(eid) < 2 {
            return (atk, hp);
        }
        let double = |x: i32| if x > 0 { x.saturating_mul(2) } else { x };
        (double(atk), double(hp))
    }

    /// The warband copy keeps the combat gain as it was made (`combat_gain` doubled it).
    fn keep_combat_gain(&mut self, eid: EntityId, atk: i32, hp: i32, kw: Kw, client_card_id: Option<&str>) {
        if self.combat_retention_multiplier(eid) == 0 {
            return;
        }
        let Some((s, _)) = self.locate(eid) else {
            return;
        };
        let (src, record) = (self.src, self.g.cfg.record_log);
        if let Some(m) = self.warband_minion_mut(s, eid) {
            if atk > 0 || hp > 0 {
                m.add_stats(atk, hp);
                if record {
                    m.record_with_client_id(src, crate::state::ModKind::Add, atk, hp, client_card_id);
                }
            }
            let kept = crate::content::bonus_keywords(kw);
            let fresh = Kw(kept.0 & !m.kw.0);
            m.give(kept);
            if record && fresh != Kw::NONE {
                for (id, kws) in crate::state::keyword_enchantment_rows(src, fresh, false) {
                    m.record_keyword(src, id, kws, false);
                }
            }
        }
    }

    /// The lasting copy of a minion that is fighting on `side`: on its owner's warband, or
    /// on the ghost's (`last_board` of the dead player: what a ghost gains for good
    /// stays on its warband). None outside combat and for a minion made in this combat.
    fn warband_minion_mut(&mut self, side: Side, eid: EntityId) -> Option<&mut Minion> {
        if !self.combat {
            return None;
        }
        let board = match (self.owner[side], self.ghost_of[side]) {
            (Some(p), _) => &mut self.g.players[p].board,
            (None, Some(g)) => &mut self.g.players[g].last_board,
            (None, None) => return None,
        };
        board.iter_mut().find(|m| m.eid == eid)
    }

    /// Owner label of an entity on a board / in a hand / in a tavern ("p3", "p3 hand"...).
    pub fn owner_label(&self, eid: EntityId) -> String {
        if let Some((s, _)) = self.locate(eid) {
            return self.who(s).to_string();
        }
        for s in 0..2 {
            let Some(p) = self.owner[s] else { continue };
            let pl = &self.g.players[p];
            if pl.hand.iter().any(|h| h.hid == eid) {
                return format!("p{p} hand:");
            }
            if pl.shop.iter().any(|x| x.sid == eid) {
                return format!("p{p} tavern:");
            }
        }
        "?".to_string()
    }

    /// " on <name>" for logs (empty when there is no target).
    pub fn target_name(&self, eid: EntityId) -> String {
        if eid == 0 {
            return String::new();
        }
        if let Some(m) = self.minion(eid) {
            return format!(" on {}", m.name());
        }
        for s in 0..2 {
            let Some(p) = self.owner[s] else { continue };
            let pl = &self.g.players[p];
            if let Some(x) = pl.shop.iter().find(|x| x.sid == eid) {
                return format!(" on {} (tavern)", db().get(x.item.card()).name);
            }
            if let Some(x) = pl.hand.iter().find(|x| x.hid == eid) {
                return format!(" on {} (hand)", db().get(x.item.card()).name);
            }
        }
        String::new()
    }

    /// Permanent buff: in combat also applies to the persistent warband copy.
    pub fn buff_perm(&mut self, side: Side, eid: EntityId, atk: i32, hp: i32) {
        let (atk, hp) = self.elemental_extra(eid, atk, hp);
        // "Can't gain stats": nothing is kept either.
        if self
            .find_any(eid)
            .is_some_and(|m| script(m.card).is_some_and(|s| s.has_flag(flag::NO_STAT_GAIN)))
        {
            return;
        }
        self.buff_inner(eid, atk, hp, false, None);
        if self.combat {
            let (a, h) = self.combat_gain(eid, atk, hp);
            let (src, record) = (self.src, self.g.cfg.record_log);
            if let Some(m) = self.warband_minion_mut(side, eid) {
                m.add_stats(a, h);
                if record {
                    m.record(src, crate::state::ModKind::Add, a, h);
                }
            }
        }
    }

    /// Buff until the start of the owner's next turn.
    /// A recruit-phase buff on a Tavern minion: its owner "buffed the Tavern" this game.
    fn mark_tavern_buff(&mut self, eid: EntityId) -> bool {
        if self.combat {
            return false;
        }
        for p in self.owner.into_iter().flatten() {
            if self.g.players[p].shop.iter().any(|s| s.sid == eid) {
                self.g.players[p].stats.tavern_buffed = true;
                return true;
            }
        }
        false
    }

    pub fn buff_temp(&mut self, eid: EntityId, atk: i32, hp: i32) {
        let (atk, hp) = self.elemental_extra(eid, atk, hp);
        let (atk, hp) = self.combat_gain(eid, atk, hp);
        let in_tavern = if atk > 0 || hp > 0 {
            self.mark_tavern_buff(eid)
        } else {
            !self.combat
                && self
                    .owner
                    .into_iter()
                    .flatten()
                    .any(|p| self.g.players[p].shop.iter().any(|s| s.sid == eid))
        };
        if let Some(m) = self.find_any_mut(eid) {
            // "Can't gain stats" (Fishbait) covers temporary stats too.
            if script(m.card).is_some_and(|s| s.has_flag(flag::NO_STAT_GAIN)) {
                return;
            }
            m.add_temp_stats(atk, hp, in_tavern);
        }
        if self.combat {
            self.keep_combat_gain(eid, atk.max(0), hp.max(0), Kw::NONE, None);
        }
        // A temporary gain is a stat gain too (Find the Murder Weapon, Pressure the
        // Authorities, Tentacle of C'Thun; Mishmash keeps what its Amalgam gained).
        if (atk > 0 || hp > 0)
            && let Some((s, _)) = self.locate(eid)
            && self.state_ref(s).is_some_and(|p| !p.quests.is_empty())
        {
            crate::content::on_stats_gained(self, s, eid);
        }
        if let Some((side, _)) = self.locate(eid)
            && self.timewarp_suspended(side)
        {
            // Discard the paused gain while keeping the next active comparison current.
            self.mishmash_sync(side);
            return;
        }
        if atk > 0 || hp > 0 {
            // A gain until next turn is a gain: the same watchers as `stats_changed`, in its order
            // - Tentacle, Whelp Smuggler, the minion's own "once this reaches..." hook, Titanic
            // Guardian and Sinestra. Makeshift Master's Deity is left to permanent gains.
            self.stat_watchers(eid);
            self.timewarp_stat_watchers(eid, atk.max(0));
            self.after_stats(eid);
            crate::content::on_temp_stat_gain(self, eid, atk.max(0), hp.max(0));
        }
        if let Some((s, _)) = self.locate(eid) {
            self.mishmash_sync(s);
        }
    }

    /// "Set its stats to X/Y" on a minion in play. What the set adds to its Attack and to its
    /// maximum Health counts as stats gained (Tyrael's 50/50 on the Amalgam makes Mishmash grow by
    /// the difference).
    pub fn set_stats(&mut self, eid: EntityId, atk: i32, hp: i32) {
        let (record, src) = (self.g.cfg.record_log, self.src);
        // In the Tavern the Tavern's "this game" buffs stay on top of a "set to": the client
        // recomputes them after it (Perfect Vision with +9/+5 on a Tavern minion with +5/+4: set
        // 29/25, shown 34/29).
        let (ta, th, held) = self.tavern_aura_of(eid);
        let Some(m) = self.find_any_mut(eid) else {
            return;
        };
        if script(m.card).is_some_and(|s| s.has_flag(flag::NO_STAT_GAIN)) {
            return;
        }
        let atk = atk.saturating_add(m.pbonus_atk).saturating_add(ta);
        let hp = hp.saturating_add(m.pbonus_hp).saturating_add(th);
        let before = (m.atk, m.max_hp);
        m.set_stats(atk, hp);
        m.tavern_held_atk = 0;
        m.tavern_held_hp = 0;
        m.sync_tavern_held(held);
        let (da, dh) = (
            m.atk.saturating_sub(before.0).max(0),
            m.max_hp.saturating_sub(before.1).max(0),
        );
        if record {
            m.record(src, crate::state::ModKind::Set, m.atk, m.max_hp);
        }
        if da > 0 || dh > 0 {
            self.stats_changed(eid, da, dh);
        } else if let Some((s, _)) = self.locate(eid) {
            self.mishmash_sync(s);
        }
    }

    pub fn give_kw(&mut self, eid: EntityId, k: Kw) {
        let newly = self.find_any(eid).is_some_and(|m| !m.kw.has(k));
        let (src, record) = (self.src, self.g.cfg.record_log);
        let mut granted = Kw::NONE;
        if let Some(m) = self.find_any_mut(eid) {
            granted = Kw(k.0 & !m.kw.0);
            m.give(k);
            if record && granted != Kw::NONE {
                for (id, kw) in crate::state::keyword_enchantment_rows(src, granted, false) {
                    m.record_keyword(src, id, kw, false);
                }
            }
        }
        if self.combat {
            if granted != Kw::NONE {
                self.record_effect(EffectChange::CombatKeywordsGranted { target: eid, keywords: granted });
            }
            self.keep_combat_gain(eid, 0, 0, k, None);
        }
        if newly {
            self.announce_kw_gain(eid, k, false);
        }
    }

    /// Announce a Bonus Keyword gained by a board minion ("whenever a friendly minion gains a
    /// Bonus Keyword"). A listener may grant another keyword: the depth cap keeps such chains
    /// bounded (`max_effect_depth` still guards the general effect depth).
    fn announce_kw_gain(&mut self, eid: EntityId, k: Kw, temp: bool) {
        if !Kw::BONUS.iter().any(|b| k.has(*b)) {
            return;
        }
        let Some((side, _)) = self.locate(eid) else {
            return;
        };
        if self.kw_gain_depth >= 16 {
            return;
        }
        self.kw_gain_events = self.kw_gain_events.saturating_add(1);
        self.kw_gain_depth += 1;
        self.emit(Event::KwGained {
            side,
            eid,
            kw: k,
            temp,
        });
        self.kw_gain_depth -= 1;
    }

    pub fn give_kw_perm(&mut self, side: Side, eid: EntityId, k: Kw) {
        self.give_kw(eid, k);
        if self.combat
            && let Some(g) = self.ghost_of[side]
            && let Some(m) = self.g.players[g]
                .last_board
                .iter_mut()
                .find(|m| m.eid == eid)
        {
            m.give(k);
        }
        if self.combat
            && let Some(p) = self.owner[side]
            && let Some(m) = self.g.players[p].board.iter_mut().find(|m| m.eid == eid)
        {
            m.give(k);
        }
    }

    /// Give keywords until the start of the owner's next turn. Only the ones the minion
    /// does not have yet are temporary; what it has for good stays for good, and what it
    /// had until next turn still ends then.
    pub fn give_kw_temp(&mut self, eid: EntityId, k: Kw) {
        let mut newly = false;
        let (src, record) = (self.src, self.g.cfg.record_log);
        if let Some(m) = self.find_any_mut(eid) {
            newly = !m.kw.has(k);
            let fresh = Kw(k.0 & !m.kw.0);
            let temp = Kw(m.temp_kw.0 | (k.0 & !m.kw.0));
            let bonus = m.bonus_kw;
            m.give(k);
            m.bonus_kw = bonus;
            m.temp_kw = temp;
            if record && fresh != Kw::NONE {
                for (id, kw) in crate::state::keyword_enchantment_rows(src, fresh, true) {
                    m.record_keyword(src, id, kw, true);
                }
            }
        }
        if newly {
            self.announce_kw_gain(eid, k, true);
        }
    }

    /// Find a minion instance in arena boards, owner hands or the recruit tavern.
    /// A minion anywhere the side owners can see: board, hand or tavern.
    pub fn find_any(&self, eid: EntityId) -> Option<&Minion> {
        if eid == 0 {
            return None;
        }
        if let Some(m) = self.minion(eid) {
            return Some(m);
        }
        for s in 0..2 {
            let Some(p) = self.owner[s] else { continue };
            let pl = &self.g.players[p];
            if let Some(m) = pl
                .hand
                .iter()
                .find(|h| h.hid == eid)
                .and_then(|h| h.item.as_minion())
            {
                return Some(m);
            }
            if !self.combat
                && let Some(m) = pl
                    .shop
                    .iter()
                    .find(|x| x.sid == eid)
                    .and_then(|x| x.item.as_minion())
            {
                return Some(m);
            }
        }
        None
    }

    pub fn find_any_mut(&mut self, eid: EntityId) -> Option<&mut Minion> {
        if eid == 0 {
            return None;
        }
        if let Some((s, i)) = self.locate(eid) {
            return Some(&mut self.boards[s][i]);
        }
        // Locate first, then borrow mutably once (keeps the borrow checker happy).
        let mut found: Option<(PlayerId, bool, usize)> = None;
        for s in 0..2 {
            let Some(p) = self.owner[s] else { continue };
            let pl = &self.g.players[p];
            if let Some(i) = pl.hand.iter().position(|h| h.hid == eid) {
                found = Some((p, true, i));
                break;
            }
            if !self.combat
                && let Some(i) = pl.shop.iter().position(|x| x.sid == eid)
            {
                found = Some((p, false, i));
                break;
            }
        }
        let (p, in_hand, i) = found?;
        let pl = &mut self.g.players[p];
        if in_hand {
            pl.hand[i].item.as_minion_mut()
        } else {
            pl.shop[i].item.as_minion_mut()
        }
    }

    /// Change a player-level "this game, wherever they are" counter and re-sync every
    /// instance it shows on (arena board, persistent board in combat, hand, and the minions
    /// in the player's Tavern, which carry these bonuses from the moment they are offered).
    pub fn bump_player_stat(&mut self, side: Side, f: impl FnOnce(&mut crate::state::PlayerStats)) {
        let Some(p) = self.owner[side] else {
            // A ghost side has no player of its own, but "this game" stat bonuses still
            // apply to the warband it fights with and to the last warband it mirrors.
            let Some(g) = self.ghost_of[side] else { return };
            let grow = self.g.cfg.volumizer_attached_grow;
            let Player {
                stats,
                rewards,
                effects,
                health,
                last_board,
                ..
            } = &mut self.g.players[g];
            f(stats);
            for m in self.boards[side].iter_mut() {
                apply_bonuses_to(
                    grow,
                    stats,
                    &[],
                    &[],
                    rewards.as_slice(),
                    effects.as_slice(),
                    *health,
                    Place::Board,
                    m,
                );
            }
            for m in last_board.iter_mut() {
                apply_bonuses_to(
                    grow,
                    stats,
                    &[],
                    &[],
                    rewards.as_slice(),
                    effects.as_slice(),
                    *health,
                    Place::Board,
                    m,
                );
            }
            return;
        };
        // Makeshift Master's marked minions, as they are before the re-sync.
        let marked = crate::content::makeshift_marked(self, side);
        let combat = self.combat;
        let grow = self.g.cfg.volumizer_attached_grow;
        let Player {
            stats,
            trinkets,
            powers,
            rewards,
            effects,
            board,
            hand,
            shop,
            health,
            ..
        } = &mut self.g.players[p];
        f(stats);
        for m in self.boards[side].iter_mut() {
            apply_bonuses_to(
                grow,
                stats,
                trinkets,
                powers,
                rewards.as_slice(),
                effects.as_slice(),
                *health,
                Place::Board,
                m,
            );
        }
        if combat {
            for m in board.iter_mut() {
                apply_bonuses_to(
                    grow,
                    stats,
                    trinkets,
                    powers,
                    rewards.as_slice(),
                    effects.as_slice(),
                    *health,
                    Place::Board,
                    m,
                );
            }
        }
        for h in hand.iter_mut() {
            if let Item::Minion(m) = &mut h.item {
                apply_bonuses_to(
                    grow,
                    stats,
                    trinkets,
                    powers,
                    rewards.as_slice(),
                    effects.as_slice(),
                    *health,
                    Place::Hand,
                    m,
                );
            }
        }
        // A minion that was in the Tavern before the counter changed (one offered later is
        // made with the bonus): what reads Tavern stats - consuming, Arcane Absorption -
        // sees the same numbers the player does. This also takes the own-minion auras off a
        // minion that came into the Tavern carrying them (`with_recruit` runs it after every
        // action).
        for slot in shop.iter_mut() {
            if let Item::Minion(m) = &mut slot.item {
                apply_bonuses_to(
                    grow,
                    stats,
                    trinkets,
                    powers,
                    rewards.as_slice(),
                    effects.as_slice(),
                    *health,
                    Place::Tavern,
                    m,
                );
            }
        }
        // A "this game" bonus that raised the Amalgam's stats is a rise like any other; so is
        // one that raised a minion Makeshift Master marked.
        if !marked.is_empty() {
            crate::content::makeshift_resynced(self, side, &marked);
        }
        self.mishmash_sync(side);
        crate::content::check_total_attack(self, side);
    }

    // ------------------------------------------------------------------ damage & death

    /// Deal damage from `source` (minion eid or 0). Returns damage actually dealt.
    pub fn damage(&mut self, source: EntityId, target: EntityId, amount: i32) -> i32 {
        self.damage_with_origin(source, target, amount, None)
    }

    /// Damage dealt by the effect that is resolving right now (`effect_actor`): the hit is
    /// recorded as a `CombatHit` step, so the renderer can source its trigger and target
    /// list. Plain `damage` stays origin-less for hits that are not an effect's own.
    pub(crate) fn damage_from_actor(
        &mut self, source: EntityId, target: EntityId, amount: i32,
    ) -> i32 {
        let origin = self.effect_actor.filter(|origin| Some(origin.card) == self.src);
        self.damage_with_origin(source, target, amount, origin)
    }

    pub(crate) fn damage_with_origin(
        &mut self,
        source: EntityId,
        target: EntityId,
        amount: i32,
        origin: Option<EffectOrigin>,
    ) -> i32 {
        if amount <= 0 {
            return 0;
        }
        self.guard(crate::guard::Site::Damage, u32::MAX);
        let (src_venom, src_poison) = match self.minion(source) {
            Some(m) => (m.has(Kw::VENOMOUS), m.has(Kw::POISONOUS)),
            None => (false, false),
        };
        let Some((side, i)) = self.locate(target) else {
            return 0;
        };
        let m = &mut self.boards[side][i];
        if !m.alive() || m.has(Kw::IMMUNE) {
            return 0;
        }
        if m.has(Kw::DIVINE_SHIELD) {
            m.shield_hits = m.shield_hits.saturating_sub(1);
            let shield_lost = m.shield_hits == 0;
            if shield_lost {
                m.remove(Kw::DIVINE_SHIELD);
            }
            if let Some(origin) = origin {
                self.frame_effects.push(EffectStep {
                    origin,
                    change: EffectChange::CombatHit { target, damage: 0, shield_lost },
                });
            }
            if shield_lost {
                self.emit(Event::ShieldLost { side, eid: target, amount });
            }
            return 0;
        }
        let visible_damage = amount.min(m.hp);
        m.hp = m.hp.saturating_sub(amount);
        // Cleave carries Venomous to only the first target that is not shielded; later targets
        // take normal damage, and the keyword is removed only after the whole Cleave resolves.
        let lethal = if src_venom {
            !self.keep_venom || !self.venom_spent
        } else {
            src_poison
        };
        if m.hp <= 0 || lethal {
            m.killed_by = source;
        }
        if lethal {
            m.destroyed = true;
            if self.combat {
                let c = &mut self.cstats[1 - side].venom_kills;
                *c = c.saturating_add(1);
            }
        }
        if src_venom && lethal {
            if self.keep_venom {
                self.venom_spent = true;
            } else if let Some(s) = self.minion_mut(source) {
                s.remove(Kw::VENOMOUS);
            }
        }
        if let Some(origin) = origin {
            self.frame_effects.push(EffectStep {
                origin,
                change: EffectChange::CombatHit { target, damage: visible_damage, shield_lost: false },
            });
        }
        self.emit(Event::Damaged {
            side,
            eid: target,
            amount,
            source,
        });
        amount
    }

    pub fn destroy(&mut self, eid: EntityId) {
        if let Some(m) = self.minion_mut(eid) {
            let was_alive = m.alive();
            m.destroyed = true;
            if was_alive {
                self.record_effect(EffectChange::Destroy { target: eid });
            }
        }
    }

    /// Deathrattle trigger count. Titus Rivendare says "trigger an extra time" (golden: two
    /// extra), so copies add up. Brann / Drakkari say "trigger twice" and take the maximum.
    pub fn deathrattle_mult(&self, side: Side) -> u32 {
        let mut n = 1;
        let mut multiplier = 1;
        for m in &self.boards[side] {
            if script(m.card).is_some_and(|s| s.has_flag(flag::EXTRA_DEATHRATTLE)) {
                if script(m.card).is_some_and(|s| s.has_flag(flag::EXTRA_BATTLECRY)) {
                    multiplier = multiplier.max(if m.golden { 3 } else { 2 });
                } else {
                    n += if m.golden { 2 } else { 1 };
                }
            }
        }
        n += multiplier - 1;
        // Turbulent Tombs: your Deathrattles trigger an extra time.
        if self
            .state_ref(side)
            .is_some_and(|p| p.has_reward_id(crate::cardid!("BG27_Reward_803")))
        {
            n += 1;
        }
        n
    }

    /// Rally trigger count (Rallying Cry: an extra time).
    pub fn rally_mult(&self, side: Side) -> u32 {
        let mut n = 1 + u32::from(
            self.state_ref(side)
                .is_some_and(|p| p.has_reward_id(crate::cardid!("BG33_Reward_021"))),
        );
        for m in &self.boards[side] {
            if script(m.card).is_some_and(|s| s.has_flag(flag::EXTRA_RALLY)) {
                n = n.max(if m.golden { 3 } else { 2 });
            }
        }
        n
    }

    pub fn battlecry_mult(&self, side: Side) -> u32 {
        let mut n = 1;
        for m in &self.boards[side] {
            if script(m.card).is_some_and(|s| s.has_flag(flag::EXTRA_BATTLECRY)) {
                n = n.max(if m.golden { 3 } else { 2 });
            }
        }
        if let Some(p) = self.state_ref(side) {
            // Gilnean War Horn: an extra time.
            if p.has_reward_id(crate::cardid!("BG27_Reward_802")) {
                n += 1;
            }
            // Big Brann Play: an extra time this turn, per copy cast.
            if !p.turn_data.is_empty() {
                let brann = crate::cardid!("BGS_Treasures_030");
                n += p
                    .turn_data
                    .iter()
                    .find(|x| x.0 == brann)
                    .map_or(0, |x| x.1.max(0) as u32);
            }
            // Exquisite Conch: your first Battlecry each turn triggers 2 extra times.
            if p.stats.battlecries_turn == 0 && p.has_reward_id(crate::cardid!("BG24_Reward_123")) {
                n += 2;
            }
        }
        n
    }

    pub fn end_of_turn_mult(&self, side: Side) -> u32 {
        let mut n = 1;
        for m in &self.boards[side] {
            if script(m.card).is_some_and(|s| s.has_flag(flag::EXTRA_END_OF_TURN)) {
                n = n.max(if m.golden { 3 } else { 2 });
            }
        }
        if let Some(p) = self.player_ref(side) {
            n += p
                .trinket_effects()
                .filter(|t| t.base() == crate::cardid!("BG32_MagicItem_367"))
                .count() as u32;
            n += u32::from(p.has_reward_id(crate::cardid!("BG24_Reward_130")));
        }
        // Lucifron: an extra time (golden: 2 extra); copies add up.
        let lucifron = crate::cardid!("TB_BaconShop_HERO_11_Buddy");
        for m in &self.boards[side] {
            if m.is_card_id(lucifron) {
                n += if m.golden { 2 } else { 1 };
            }
        }
        n
    }

    /// Register one pending Deathrattle trigger group for a source.
    pub fn pending_dr_inc(&mut self, side: Side, eid: EntityId) {
        if let Some((_, n)) = self.cs[side]
            .pending_dr
            .iter_mut()
            .find(|(e, _)| *e == eid)
        {
            *n = n.saturating_add(1);
        } else {
            self.cs[side].pending_dr.push((eid, 1));
        }
    }

    /// Resolve one pending Deathrattle trigger group for a source.
    pub fn pending_dr_dec(&mut self, side: Side, eid: EntityId) {
        if let Some(i) = self.cs[side]
            .pending_dr
            .iter()
            .rposition(|(e, _)| *e == eid)
        {
            if self.cs[side].pending_dr[i].1 <= 1 {
                self.cs[side].pending_dr.remove(i);
            } else {
                self.cs[side].pending_dr[i].1 -= 1;
            }
        }
    }

    /// BobsBuddy Soul Fermenter guard: a friendly minion with `IDeathrattleSummons` still has
    /// an unresolved Deathrattle trigger in the current scope (excluding the Deathrattle
    /// currently executing, whose trigger is already marked resolved).
    pub fn friendly_pending_summon_deathrattle(&self, side: Side) -> bool {
        self.cs[side].pending_dr.iter().any(|&(eid, n)| {
            n > 0
                && !self.cs[side].dr_active.contains(&eid)
                && (self
                    .dead_record(side, eid)
                    .is_some_and(|d| is_deathrattle_summon_minion(d.card))
                    || self
                        .minion(eid)
                        .is_some_and(|m| is_deathrattle_summon_minion(m.card)))
        })
    }

    /// BobsBuddy `SourceHasPendingDeathrattle`: a Deathrattle trigger of this source (or an
    /// enchantment attached to it) is registered in a trigger scope and not resolved yet.
    pub fn source_has_pending_deathrattle(&self, side: Side, eid: EntityId) -> bool {
        self.cs[side]
            .pending_dr
            .iter()
            .any(|(e, n)| *e == eid && *n > 0)
    }

    /// Run all deathrattles of a (dead or "triggered") minion.
    pub fn run_deathrattles(&mut self, side: Side, m: &Minion, pos: usize) {
        self.guard(crate::guard::Site::Deathrattles, u32::from(m.card.0));
        self.with_deferred_triples(|ctx| ctx.run_deathrattles_inner(side, m, pos));
    }

    fn run_deathrattles_inner(&mut self, side: Side, m: &Minion, pos: usize) {
        enum Step {
            Card(CardId),
            Reflected(usize),
            Magnanimoose,
        }
        let turn = self.g.turn;
        let n_attached = m.attached.len();
        let mut plan: Vec<Step> = Vec::new();
        if script(m.card).is_some_and(|s| s.deathrattle.is_some()) {
            plan.push(Step::Card(m.card));
        }
        // Enchantments resolve in attachment order; a Fading Reflection sits at the slot it
        // was attached at and precedes any later attached script.
        for slot in 0..=n_attached {
            for (ri, r) in m.fading_reflections.iter().enumerate() {
                let active = r.until == 0 || r.until > turn;
                if active && (r.attachment_before as usize).min(n_attached) == slot {
                    plan.push(Step::Reflected(ri));
                }
            }
            if slot < n_attached {
                let card = m.attached[slot];
                if script(card).is_some_and(|s| s.deathrattle.is_some()) {
                    plan.push(Step::Card(card));
                }
            }
        }
        for card in m
            .gained_dr
            .iter()
            .copied()
            .chain(m.temp_dr.iter().copied())
        {
            if script(card).is_some_and(|s| s.deathrattle.is_some()) {
                plan.push(Step::Card(card));
            }
        }
        // Timewarped Magnanimoose: the attached fake enchantment summons and hands out its
        // stored pool (BACON_FAKE_Magnanimoose_Enchantment).
        if !m.magnanimoose_pool.is_empty() {
            plan.push(Step::Magnanimoose);
        }
        // Custom "Deathrattle: summon ..." attached without an enchantment card id (37.2:
        // Recurring Nightmare gives another Undead "Deathrattle: summon a Recurring Nightmare").
        let summons: Vec<_> = m
            .summon_dr
            .iter()
            .filter(|dr| dr.until == 0 || dr.until > turn)
            .copied()
            .collect();
        if plan.is_empty() && summons.is_empty() {
            return;
        }
        self.pending_dr_inc(side, m.eid);
        let prev_src = self.cs[side].dr_src.replace((side, m.eid, m.attacked));
        self.cs[side].dr_active.push(m.eid);
        let mult = self.deathrattle_mult(side);
        // Deathly Phylactery: your first Deathrattle each combat triggers an extra time -- one
        // Deathrattle effect, not every Deathrattle of the first minion.
        let phylactery = crate::cardid!("BG30_MagicItem_700");
        let mut first = 0;
        if self.combat
            && self
                .player_ref(side)
                .is_some_and(|p| p.has_trinket_id(phylactery))
            && self.combat_data(side, phylactery) == 0
        {
            self.add_combat_data(side, phylactery, 1);
            first = self.player_ref(side).map_or(0, |p| {
                p.trinket_effects()
                    .filter(|t| t.base() == phylactery)
                    .count() as u32
            });
        }
        for step in plan {
            match step {
                Step::Card(card) => {
                    let Some(s) = script(card) else { continue };
                    let Some(dr) = s.deathrattle else { continue };
                    let golden = if card == m.card {
                        m.golden
                    } else {
                        db().get(card).is_golden()
                    };
                    for _ in 0..mult + std::mem::take(&mut first) {
                        let me = Me {
                            side,
                            eid: m.eid,
                            card,
                            golden,
                            opt: 0,
                            pos,
                            data: m.killed_by as i32,
                        };
                        self.with_effect_actor(me, me.eid, |ctx| dr(ctx, me));
                        self.bump_player_stat(side, |st| st.deathrattles_triggered += 1);
                        self.emit(Event::DeathrattleTriggered { side, eid: m.eid });
                    }
                }
                Step::Reflected(idx) => {
                    let dr = m.fading_reflections[idx].clone();
                    for _ in 0..mult + std::mem::take(&mut first) {
                        let mut at = pos;
                        for _ in 0..dr.copies.max(1) {
                            let copy = self.reflected_copy(side, &dr);
                            if self.summon(side, at, copy).is_some() {
                                at += 1;
                            }
                        }
                        self.bump_player_stat(side, |st| st.deathrattles_triggered += 1);
                        self.emit(Event::DeathrattleTriggered { side, eid: m.eid });
                    }
                }
                Step::Magnanimoose => {
                    let pool: Vec<Minion> = m.magnanimoose_pool.clone();
                    for _ in 0..mult + std::mem::take(&mut first) {
                        let mut at = pos;
                        for t in &pool {
                            let sm = self.full_copy(t);
                            if self.summon(side, at, sm).is_some() {
                                at += 1;
                            }
                            let hc = self.full_copy(t);
                            self.add_to_hand(side, Item::Minion(hc));
                        }
                        self.bump_player_stat(side, |st| st.deathrattles_triggered += 1);
                        self.emit(Event::DeathrattleTriggered { side, eid: m.eid });
                    }
                }
            }
        }
        for dr in summons {
            for _ in 0..mult {
                let eids = self.summon_card(side, pos, dr.card, dr.n as usize);
                for e in eids {
                    if dr.atk != 0 || dr.hp != 0 {
                        if let Some(x) = self.minion_mut(e) {
                            let (a, h) = (dr.atk, dr.hp);
                            x.set_stats(
                                if a != 0 { a } else { x.atk },
                                if h != 0 { h } else { x.hp },
                            );
                        }
                    }
                    if dr.kw != Kw::NONE {
                        if let Some(x) = self.minion_mut(e) {
                            x.give(dr.kw);
                        }
                    }
                }
            }
        }
        self.cs[side].dr_active.pop();
        self.cs[side].dr_src = prev_src;
        self.pending_dr_dec(side, m.eid);
    }

    /// Build one summoned copy for a Fading Reflection deathrattle, matching BobsBuddy's
    /// clone / RemovePassiveEffects / GlobalModifier handling.
    fn reflected_copy(&mut self, side: Side, dr: &crate::state::ReflectedDr) -> Minion {
        let mut copy = (*dr.template).clone();
        copy.eid = self.g.alloc_eid();
        copy.pool_copies = 0;
        copy.pool_parts.clear();
        copy.destroyed = false;
        copy.attacked = false;
        copy.skipped = false;
        copy.rotation_ptr = 0;
        copy.summoned_attacker = 0;
        copy.was_reborn = false;
        copy.reborn_from = 0;
        copy.attacks_made = 0;
        copy.original = 0;
        copy.copied_attacks_made = 0;
        copy.combat_only = false;
        copy.created_in_combat = false;
        copy.killed_by = 0;
        copy.avenge = 0;
        copy.attacks = 0;
        copy.not_targetable_next = false;
        copy.aura_atk = 0;
        let own = self.owner[side];
        let owner = own.or_else(|| {
            if self.combat {
                self.ghost_of[side]
            } else {
                None
            }
        });
        if let Some(pidx) = owner {
            let pl = &self.g.players[pidx];
            let st = &pl.stats;
            let mut gm_a = 0i64;
            let mut gm_h = 0i64;
            if copy.races.intersects(Races::UNDEAD) {
                gm_a += st.undead_atk as i64;
                gm_h += st.undead_hp as i64;
            }
            for (r, a, h) in &st.race_bonus {
                if copy.races.intersects(Races(*r)) {
                    gm_a += *a as i64;
                    gm_h += *h as i64;
                }
            }
            let (trinkets, powers): (&[CardId], &[crate::state::HeroPowerState]) = if own.is_some() {
                (&pl.trinkets, &pl.powers)
            } else {
                (&[], &[])
            };
            let (pa, ph) = bonus_of(
                self.g.cfg.volumizer_attached_grow,
                st,
                trinkets,
                powers,
                &pl.rewards,
                &pl.effects,
                pl.health,
                Place::Board,
                &copy,
            );
            if !dr.captured_in_combat {
                copy.atk = copy
                    .atk
                    .saturating_add(gm_a.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
                    .max(0);
                let gh = gm_h.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                copy.hp = copy.hp.saturating_add(gh);
                copy.max_hp = copy.max_hp.saturating_add(gh).max(1);
            }
            copy.pbonus_atk = pa;
            copy.pbonus_hp = ph;
        }
        copy.peak_atk = copy.atk;
        copy.peak_hp = copy.hp;
        copy.aura_atk = self.ride_aura_share_for(side, &copy);
        copy
    }

    /// Current Ride-or-Die Attack share for a not-yet-summoned minion of side.
    fn ride_aura_share_for(&self, side: Side, m: &Minion) -> i32 {
        if !self.combat || !m.is(Races::UNDEAD) {
            return 0;
        }
        let ride = db().normal_of(crate::cardid!("BG33_115"));
        let creation = db().normal_of(crate::cardid!("BG25_HERO_100pt"));
        self.boards[side]
            .iter()
            .filter(|src| {
                db().normal_of(src.card) == ride
                    || (db().normal_of(src.card) == creation
                        && src.attached.first().is_some_and(|c| db().normal_of(*c) == ride))
            })
            .map(|src| if src.golden { 2 } else { 1 })
            .sum()
    }

    /// Remove dead minions, trigger death events, deathrattles, reborn and deity; repeat until the
    /// boards are stable. Order inside one batch of deaths: the deaths are announced, then
    /// Deathrattles, then Reborn, then Avenge. "When you have space" summons asked for meanwhile
    /// (an Avenge that summons, a Deity) wait in the queue until the outermost resolution has
    /// settled (after Deathrattles, then Reborn).
    pub fn resolve_deaths(&mut self) {
        // In the Tavern no triple frees a slot between the Deathrattles and the Reborn of a batch:
        // the whole resolution, nested effects and waiting summons included, is one batch. Calls
        // with nothing dead (most actions) skip the extra triple scan.
        if !self.combat && self.boards.iter().flatten().any(|m| !m.alive()) {
            self.with_deferred_triples(|ctx| ctx.resolve_deaths_inner());
        } else {
            self.resolve_deaths_inner();
        }
    }

    fn resolve_deaths_inner(&mut self) {
        self.guard(crate::guard::Site::Deaths, self.death_depth);
        let mut settled = false;
        self.death_depth += 1;
        for _ in 0..64 {
            self.cs[0].resolved_deaths_first_any_died = false;
            self.cs[1].resolved_deaths_first_any_died = false;
            let radio = crate::cardid!("BG34_Giant_330");
            let has_radio = self.boards.iter().flatten().any(|m| {
                std::iter::once(m.card)
                    .chain(m.attached.iter().copied())
                    .chain(m.gained_dr.iter().copied())
                    .any(|card| db().normal_of(card) == radio)
            });
            let mut dead: Vec<(Side, usize, Minion)> = vec![];
            // BobsBuddy ResolveDeaths picks the first side with a random coin during combat;
            // outside combat keep the attacker-side order. It records each dead minion's last
            // board neighbours while the whole dead batch is still listed.
            let mut neighbors: Vec<(EntityId, EntityId, EntityId)> = Vec::new();
            for s in 0..2 {
                for i in 0..self.boards[s].len() {
                    if !self.boards[s][i].alive() {
                        let left = if i > 0 { self.boards[s][i - 1].eid } else { 0 };
                        let right = if i + 1 < self.boards[s].len() {
                            self.boards[s][i + 1].eid
                        } else {
                            0
                        };
                        neighbors.push((self.boards[s][i].eid, left, right));
                    }
                }
            }
            let both_dead = self.boards[0].iter().any(|m| !m.alive())
                && self.boards[1].iter().any(|m| !m.alive());
            let d0 = if both_dead && self.combat && self.g.rng.coin() { 0 } else { self.first };
            // BobsBuddy ResolveDeathsForSide inserts the original board minions first (in board
            // order) and appends minions created during combat (in board order); the dead list
            // order decides their graveyard order, Deathrattles and Reborn.
            for s in [d0, 1 - d0] {
                let mut originals = Vec::new();
                let mut created = Vec::new();
                let mut i = 0;
                while i < self.boards[s].len() {
                    if !self.boards[s][i].alive() {
                        let m = self.boards[s].remove(i);
                        if m.created_in_combat {
                            created.push((s, i, m));
                        } else {
                            originals.push((s, i, m));
                        }
                    } else {
                        i += 1;
                    }
                }
                dead.extend(originals);
                dead.extend(created);
            }
            if dead.is_empty() {
                settled = true;
                break;
            }
            // Timewarped Warghoul can re-trigger a neighbour that died in the same batch:
            // keep the dead minion bodies (like Radio Star keeps the minion that killed it).
            let warghoul = crate::cardid!("BG34_Giant_331");
            let warghoul_batch = dead
                .iter()
                .any(|(_, _, m)| db().normal_of(m.card) == warghoul);
            let needs_dead_copy = has_radio || warghoul_batch;
            if dead.iter().any(|(s, _, _)| *s == d0) {
                self.cs[d0].resolved_deaths_first_any_died = true;
            }
            // BobsBuddy registers a Reborn trigger for each dead minion with Reborn;
            // Saronite Colossus waits while a friendly Reborn trigger is pending.
            let mut batch_reborn = [0u32; 2];
            for (s, _, m) in &dead {
                if m.has(Kw::REBORN) {
                    self.cs[*s].pending_reborn = self.cs[*s].pending_reborn.saturating_add(1);
                    self.cs[*s].pending_reborn_eids.push(m.eid);
                    batch_reborn[*s] += 1;
                }
            }
            if self.combat {
                self.sync_ride_aura();
            }
            if needs_dead_copy {
                for (side, _, m) in &dead {
                    self.cs[*side].dead_copies.insert(m.eid, m.clone());
                }
            }
            // Avenge counts on the minions there at the deaths: ids up to the newest one now
            // (`alloc_eid` hands out `next_eid` itself). Bodies this batch makes, by its death
            // events, Deathrattles or Reborn, did not see them.
            let born = self.g.next_eid.saturating_add(1);
            for (s, pos, m) in &dead {
                let (s, pos) = (*s, *pos);
                self.cs[s].deaths += 1;
                let name = m.name();
                let who = self.who(s);
                self.g.log(|| format!("{who}'s {name} dies"));
                let died_after = self.died_after_first_pending.contains(&m.eid);
                if died_after {
                    self.died_after_first_pending.retain(|&x| x != m.eid);
                }
                let (left_neighbor, right_neighbor) = neighbors
                    .iter()
                    .find(|x| x.0 == m.eid)
                    .map_or((0, 0), |x| (x.1, x.2));
                self.cs[s].dead.push(DeadRecord {
                    eid: m.eid,
                    card: m.card,
                    atk: m.atk,
                    max_hp: m.max_hp,
                    peak_atk: m.peak_atk,
                    peak_hp: m.peak_hp,
                    gem_atk: m.gem_atk,
                    gem_hp: m.gem_hp,
                    counter: m.counter,
                    had_deathrattle: crate::script::minion_has(m, crate::script::Hook::Deathrattle)
                        || !m.gained_dr.is_empty(),
                    deathrattle_cards: std::iter::once(m.card)
                        .chain(m.attached.iter().copied())
                        .chain(m.gained_dr.iter().copied())
                        .filter(|&card| script(card).is_some_and(|s| s.deathrattle.is_some()))
                        .collect(),
                    races: m.races,
                    pos,
                    lkp: pos,
                    attacked: m.attacked,
                    skipped: m.skipped,
                    was_reborn: m.was_reborn,
                    reborn_from: m.reborn_from,
                    summoned_attacker: m.summoned_attacker,
                    attacks_made: m.attacks_made,
                    original: if m.original != 0 { m.original } else { m.eid },
                    copied_attacks_made: m.copied_attacks_made,
                    rotation_ptr: m.rotation_ptr,
                    died_after_first_windfury: died_after,
                    left_neighbor,
                    right_neighbor,
                    killed_by: m.killed_by,
                });
                if self.combat {
                    // BobsBuddy graveyards the dead before triggers run: Rot Hide Gnoll's
                    // SelfAttackPassive counts every friendly minion that died this combat.
                    self.bump_player_stat(s, |st| st.friendly_dead_combat += 1);
                }
                if m.is_card_id(crate::cardid!("BG25_008")) {
                    self.bump_player_stat(s, |st| st.eternal_knight_deaths += 1);
                }
                self.emit(Event::Died {
                    side: s,
                    eid: m.eid,
                    card: m.card,
                    races: m.races,
                });
                if m.killed_by != 0 {
                    // `Killed.side` is the killer's side: a minion killed by a friendly
                    // effect (Boom-in-a-Box...) was killed by its own side. The killer may
                    // have died in the same exchange, so the death records are checked too.
                    let k = m.killed_by;
                    let killer_side = self
                        .locate(k)
                        .map(|(ks, _)| ks)
                        .or_else(|| dead.iter().find(|d| d.2.eid == k).map(|d| d.0))
                        .or_else(|| (0..2).find(|&ks| self.cs[ks].dead.iter().any(|d| d.eid == k)))
                        .unwrap_or(1 - s);
                    // "Kills an enemy minion" effects: a minion killed by its own side
                    // (Boom-in-a-Box...) is not a kill (card texts).
                    if killer_side != s {
                        let killed = Event::Killed {
                            side: killer_side,
                            killer: k,
                            victim: m.eid,
                        };
                        self.emit(killed.clone());
                        // A killer that died in the same exchange is off the board and hears no
                        // events: its own "when this kills" still counts.
                        if self.locate(k).is_none() {
                            let card = dead
                                .iter()
                                .find(|d| d.2.eid == k)
                                .map(|d| d.2.card)
                                .or_else(|| self.dead_record(killer_side, k).map(|d| d.card));
                            if let Some(card) = card
                                && let Some(sc) = script(card)
                                && sc.listens & crate::event::ev::KILLED != 0
                                && let Some(f) = sc.on_event
                            {
                                let me = Me {
                                    side: killer_side,
                                    eid: k,
                                    card,
                                    golden: db().get(card).is_golden(),
                                    opt: 0,
                                    pos: 0,
                                    data: 0,
                                };
                                let prev = self.src.replace(card);
                                f(self, me, &killed);
                                self.src = prev;
                            }
                        }
                    }
                }
            }
            // Outside combat a dead minion leaves the game: return its pool copies.
            if !self.combat {
                for (_, _, m) in &dead {
                    self.g.pool.return_minion(m);
                }
            }
            // Deathrattles resolve before Reborn (client tip GLUE_TIP_BACON_21). Each summons where its
            // minion died: `pos` counts the survivors left of it, shifted by what earlier (lefter)
            // deaths already summoned.
            // BobsBuddy registers every dead minion's Deathrattle triggers in the batch scope
            // before resolving them, so a later batch member is still pending until its turn.
            let pending_flags: Vec<bool> = dead
                .iter()
                .map(|(_, _, m)| crate::script::has_deathrattle(m))
                .collect();
            for ((s, _, m), pending) in dead.iter().zip(&pending_flags) {
                if *pending {
                    self.pending_dr_inc(*s, m.eid);
                }
            }
            let mut off = [0usize; 2];
            let mut made = Vec::with_capacity(dead.len());
            // BobsBuddy's DeitySigil fires its OnAfterFriendlyMinionDied trigger right after
            // each dead minion's own Deathrattles (before the rest of the batch's Deathrattles
            // and before Reborn): the Deity is summoned then, with the board space of that
            // moment; its "after this awakens" split still resolves after the batch's
            // Deathrattles and Reborn.
            let mut splits: Vec<Me> = Vec::new();
            for ((s, pos, m), pending) in dead.iter().zip(&pending_flags) {
                let p = pos + off[*s];
                let before = self.boards[*s].len();
                if !(m.combat_only && !self.combat) {
                    self.run_deathrattles(*s, m, p);
                }
                if *pending {
                    self.pending_dr_dec(*s, m.eid);
                }
                let mut own = self.boards[*s].len().saturating_sub(before);
                if self.combat {
                    let n = db().normal_of(m.card);
                    let is_deity = crate::flow::DEITIES
                        .iter()
                        .any(|id| db().find(id).is_some_and(|c| db().normal_of(c) == n));
                    if m.races.intersects(Races::ABERRATION) && !is_deity {
                        self.cs[*s].aberration_deaths += 1;
                        // BobsBuddy's DeitySigil.OnAfterFriendlyMinionDied skips TryAwaken
                        // while this aberration still has a pending Reborn trigger when (a)
                        // the opponent is the active side, this was the last friendly minion
                        // and it was killed by a living minion with no side last attacker, or
                        // (b) an awakening is already held for board space. Reborn then fills
                        // the slot first; OnAfterAttackStepOnceYouHaveSpace retries later.
                        let pending_reborn = self.cs[*s].pending_reborn_eids.contains(&m.eid);
                        let skip_awaken = pending_reborn
                            && (self.cs[*s].deity_waiting
                                || (self.active_side != Some(*s)
                                    && m.killed_by != 0
                                    && self.minion(m.killed_by).is_some_and(|k| k.alive())
                                    && !self.boards[*s].iter().any(|x| x.alive())
                                    && self.cs[*s].last_attacker == 0));
                        if !skip_awaken {
                            // BobsBuddy's DeitySigil reads the dead minion's LastKnownPosition after
                            // its own Deathrattles: summons at or left of that slot shift it right.
                            let lkp = self.cs[*s]
                                .dead
                                .iter()
                                .rev()
                                .find(|d| d.eid == m.eid)
                                .map_or(*pos, |d| d.lkp);
                            if let Some(me) = self.try_awaken_deity(*s, Some(lkp)) {
                                splits.push(me);
                                own += 1;
                            }
                        }
                    }
                }
                if !(m.combat_only && !self.combat) {
                    self.emit(Event::FriendlyMinionDied {
                        side: *s,
                        eid: m.eid,
                        card: m.card,
                        races: m.races,
                    });
                }
                off[*s] += own;
                made.push(own);
            }
            // Saronite Colossus's pending gains trigger resolves after the batch's
            // Deathrattles when no friendly Reborn is pending (BobsBuddy WritePendingGains).
            for s in [self.first, 1 - self.first] {
                if self.cs[s].pending_reborn == 0 {
                    self.flush_saronite_pending(s);
                }
            }
            // Reborn goes right of the Deathrattle summons at its place: its own and those of the
            // minions that died beside it with no survivor between them (Handless Forsaken's
            // Helping Hand stood left of the Reborn Mummifier that had died left of it).
            let at: Vec<usize> = dead
                .iter()
                .map(|(s, pos, _)| {
                    let summoned: usize = dead
                        .iter()
                        .zip(&made)
                        .filter(|((t, q, _), _)| t == s && q <= pos)
                        .map(|(_, n)| n)
                        .sum();
                    pos + summoned
                })
                .collect();
            // BobsBuddy's ResolveReborn removes every ready Reborn trigger from
            // state.Reborn before invoking them, so a successful reborn's
            // OnAfterFriendlyMinionReborn sees no friendly Reborn left.
            for s in 0..2 {
                let ready = batch_reborn[s];
                if ready > 0 {
                    self.cs[s].pending_reborn = self.cs[s].pending_reborn.saturating_sub(ready);
                }
            }
            let mut back = [0usize; 2];
            for ((s, _, m), p) in dead.iter().zip(at) {
                if m.has(Kw::REBORN) {
                    let before = self.boards[*s].len();
                    self.reborn(*s, p + back[*s], m);
                    let grew = self.boards[*s].len() > before;
                    back[*s] += self.boards[*s].len().saturating_sub(before);
                    if grew && self.cs[*s].pending_reborn == 0 {
                        self.flush_saronite_pending(*s);
                    }
                }
            }
            // A failed Reborn still calls OnFriendlyMinionFailedToSummonNoSpace and
            // registers WritePendingGains, which resolves after ResolveReborn returns.
            for s in 0..2 {
                if self.cs[s].pending_reborn == 0 {
                    self.flush_saronite_pending(s);
                }
            }
            // The awakened Deity's "after this awakens" split resolves after the batch's
            // Deathrattles and Reborn, before Avenge.
            for me in splits {
                crate::content::deity_awakened(self, me);
            }
            // Reborn precedes Avenge. New Deathrattle/Reborn bodies do not count the
            // deaths that created them; the existing birth cutoff still applies.
            for (s, _, _) in &dead {
                self.avenge_tick(*s, born);
            }
        }
        if !settled {
            self.mark_truncated();
        }
        self.death_depth -= 1;
        if self.death_depth == 0 && !self.in_start_of_combat && !self.in_windfury_attack {
            self.flush_waiting();
        }
    }

    fn reborn(&mut self, side: Side, pos: usize, dead: &Minion) {
        // BobsBuddy RebornBehavior flags, from the card and its attached enchantments:
        // - Ultra-Capacitor / Timewarped Hag: KeepEnchantments + KeepMaxHealth;
        // - Persisting Horror, Sinrunner Blanchy: KeepBonusKeywords + KeepMaxAttack +
        //   KeepMaxHealth;
        // - Wannabe Gargoyle: KeepMaxAttack (golden also KeepMaxHealth).
        let normal_card = db().normal_of(dead.card);
        let keep_enchantments = dead.has_attached("BG31_HERO_801ptj")
            || dead.has_attached("BG31_HERO_801ptj2");
        let persisting_horror = dead.has_attached("BG36_MidGameEffect_000t12");
        let blanchy = normal_card == crate::cardid!("BG24_005");
        let gargoyle = normal_card == crate::cardid!("BG30_109");
        let keep_bonus_keywords = keep_enchantments || persisting_horror || blanchy;
        let keep_max_attack = persisting_horror || blanchy || gargoyle;
        let keep_max_health = keep_enchantments
            || persisting_horror
            || blanchy
            || (gargoyle && dead.golden);
        // Putricide's Creation is its two cards: the fresh copy has them too (a bare Creation
        // card would be a 1/1 with no text).
        let mut m = match crate::content::fresh_copy(self, side, dead) {
            Some(m) => m,
            None => self.new_minion(side, dead.card),
        };
        if keep_enchantments {
            // BobsBuddy Clone: same stats, enchantments, attachments, counters and keyword history.
            m.aura_atk = dead.aura_atk;
            m.modular = dead.modular.clone();
            m.set_stats(dead.atk.saturating_sub(dead.aura_atk), dead.max_hp);
            m.kw = dead.kw;
            m.attached = dead.attached.clone();
            m.attachment_data = dead.attachment_data.clone();
            m.gift_data = dead.gift_data;
            m.races = dead.races;
            m.bonus_kw = dead.bonus_kw;
            m.ever_kw = dead.ever_kw;
            m.temp_atk = dead.temp_atk;
            m.temp_hp = dead.temp_hp;
            m.tavern_temp_atk = dead.tavern_temp_atk;
            m.tavern_temp_hp = dead.tavern_temp_hp;
            m.temp_kw = dead.temp_kw;
            m.gained_dr = dead.gained_dr.clone();
            m.summon_dr = dead.summon_dr.clone();
            m.fading_reflections = dead.fading_reflections.clone();
            m.gained_rally = dead.gained_rally.clone();
            m.shield_max = dead.shield_max;
        } else {
            // BobsBuddy CloneAsVanilla: a fresh card with 1 Health; enchantments and Dark Gifts are
            // gone. It keeps the attached Magnetic (modular) minion: stats and keywords return to
            // the fresh body, its scripts are reattached, and then Health is set below. (A
            // Creation's two cards are the card itself.) A bonus it has "wherever it is" is an
            // aura and applies on top of that Health: a Reborn Eternal Knight has 1 + its Health
            // bonus.
            if let Some(mp) = &dead.modular {
                // CloneAsVanilla attaches the modular stats before doubling a golden card's stats
                // (BG32_236 is the exception that skips the doubling).
                let mult = if dead.golden && db().normal_of(dead.card) != crate::cardid!("BG32_236") { 2 } else { 1 };
                m.atk = m.atk.saturating_add(mp.atk.saturating_mul(mult));
                m.max_hp = m.max_hp.saturating_add(mp.hp.saturating_mul(mult));
                m.hp = m.max_hp;
                let mask = Kw(Kw::TAUNT.0 | Kw::DIVINE_SHIELD.0 | Kw::CLEAVE.0 | Kw::POISONOUS.0
                    | Kw::VENOMOUS.0 | Kw::WINDFURY.0 | Kw::MEGA_WINDFURY.0 | Kw::STEALTH.0
                    | Kw::REBORN.0 | Kw::RESILIENT.0);
                let k = Kw(mp.kw.0 & mask.0);
                if k != Kw::NONE { m.give(k); }
                // The modular entity's own triggers (e.g. Deathrattles) are part of it.
                m.attach(mp.card, 0);
                m.modular = Some(mp.clone());
            }
        }
        if keep_bonus_keywords {
            // Taunt / Windfury / Resilient follow the dead minion's current flags; Venomous,
            // Divine Shield and Stealth are restored when they were ever true. Stealth is only
            // restored when the dead minion was not stealthed (BobsBuddy OnReborn).
            for k in [Kw::TAUNT, Kw::WINDFURY, Kw::RESILIENT] {
                if dead.kw.has(k) { m.kw.set(k); } else { m.kw.clear(k); }
            }
            if !keep_enchantments {
                m.bonus_kw = Kw(dead.bonus_kw.0 & Kw::BONUS_MASK.0);
            }
            let ever = Kw((dead.ever_kw.0 | dead.kw.0) & Kw::EVER_TRACKED.0);
            if ever.has(Kw::VENOMOUS) {
                m.kw.set(Kw::VENOMOUS);
                m.ever_kw.set(Kw::VENOMOUS);
            }
            if ever.has(Kw::DIVINE_SHIELD) {
                m.kw.set(Kw::DIVINE_SHIELD);
                m.ever_kw.set(Kw::DIVINE_SHIELD);
            }
            if ever.has(Kw::STEALTH) && !dead.kw.has(Kw::STEALTH) {
                m.kw.set(Kw::STEALTH);
                m.ever_kw.set(Kw::STEALTH);
            }
        }
        if keep_enchantments {
            // KeepMaxHealth: Clone already carries the dead minion's full Health. Every current
            // KeepEnchantments card also keeps Max Health; without it a Clone would set base
            // Health to 1 while keeping its Max Health.
            if !keep_max_health {
                m.hp = 1i32.saturating_add(m.pbonus_hp.max(0)).min(m.max_hp);
            }
        } else {
            // BobsBuddy applies these to CloneAsVanilla's base stats; this minion's continuous
            // player bonus (pbonus) is added on top when it is displayed.
            if keep_max_health {
                let pbonus = m.pbonus_hp.max(0);
                let fresh_base = m.max_hp.saturating_sub(pbonus);
                m.max_hp = fresh_base.max(dead.max_hp).saturating_add(pbonus);
                m.hp = m.max_hp;
            } else {
                m.hp = 1i32.saturating_add(m.pbonus_hp.max(0)).min(m.max_hp);
            }
            if keep_max_attack {
                let pbonus = m.pbonus_atk.max(0);
                let fresh_base = m.atk.saturating_sub(pbonus);
                m.atk = fresh_base.max(dead.atk).saturating_add(pbonus);
            }
        }
        m.peak_atk = m.peak_atk.max(m.atk);
        m.peak_hp = m.peak_hp.max(m.hp);
        if m.has(Kw::DIVINE_SHIELD) {
            m.shield_hits = m.shield_max;
        }
        m.remove(Kw::REBORN);
        m.combat_only = dead.combat_only;
        let is_deity = self.cs[side].deity_eid == dead.eid;
        if is_deity {
            // Summoned listeners must already see the replacement body.
            self.cs[side].deity_eid = m.eid;
        }
        self.cs[side].pending_reborn_eids.retain(|&x| x != dead.eid);
        let la_pre = self.cs[side].last_attacker;
        // BobsBuddy TrySummonMinion with a Minion source and isReborn: the dead body's
        // attack status decides whether the Reborn body steps into this cycle's rotation.
        let pending_not_attacked = self.cs[side].pending_reborn_eids.iter().any(|&pe| {
            pe != la_pre
                && self.dead_record(side, pe).is_some_and(|d| !d.attacked && !d.skipped)
        });
        let pending_dr = self.cs[side].dr_active.iter().any(|&de| {
            de != la_pre
                && self.dead_record(side, de).is_some_and(|d| !d.attacked && !d.skipped)
        });
        let flag = self.boards[side].iter().any(|x| x.alive())
            || pending_not_attacked
            || pending_dr;
        if !flag && self.combat_started && !self.cs[1 - side].resolved_deaths_first_any_died {
            self.cs[side].last_attacker = 0;
        }
        let side_la = self.cs[side].last_attacker;
        let num = self.boards[side].iter().position(|x| x.alive() && !x.attacked && !x.skipped);
        let flag3 = num.is_some_and(|n| pos > n);
        let mut skip = false;
        let mut ptr = 0;
        if flag {
            if side_la != 0 && dead.attacked && dead.attacks_made > 0 && dead.eid != side_la && !flag3 {
                skip = true;
            } else if dead.skipped && side_la != dead.summoned_attacker && dead.eid != side_la {
                skip = true;
                ptr = dead.rotation_ptr;
            } else if dead.skipped && dead.rotation_ptr != 0 && dead.eid != side_la {
                skip = true;
                ptr = dead.rotation_ptr;
            }
        }
        m.attacked = false;
        m.skipped = skip;
        m.rotation_ptr = ptr;
        m.summoned_attacker = side_la;
        m.attacks_made = 0;
        if keep_enchantments {
            m.original = if dead.original != 0 { dead.original } else { dead.eid };
            m.copied_attacks_made = if dead.original != 0 && dead.original != dead.eid {
                self.dead_record(side, dead.original)
                    .map(|d| d.attacks_made)
                    .or_else(|| self.minion(dead.original).map(|x| x.attacks_made))
                    .unwrap_or(0)
            } else {
                dead.attacks_made
            };
        } else {
            m.original = m.eid;
            m.copied_attacks_made = 0;
        }
        m.was_reborn = true;
        m.reborn_from = dead.eid;
        // BobsBuddy TrySummonMinion: a Reborn body of a minion killed during an attack by a
        // minion summoned in that attack is SkipAttack while the side has a last attacker.
        let kb = dead.killed_by;
        if side_la != 0
            && kb != 0
            && (self.minion(kb).is_some()
                || (0..2).any(|s| self.dead_record(s, kb).is_some()))
            && self.summoned_during_attack_of(kb, dead.eid)
        {
            m.skipped = true;
        }
        if let Some(e) = self.summon_ex(side, pos, m, true, None) {
            if let Some(d) = self.cs[side].dead.iter_mut().rev().find(|d| d.eid == dead.eid) {
                d.right_neighbor = e;
            }
            // BobsBuddy redirects rotation pointers aimed at the dead source to the Reborn body.
            if dead.eid != side_la {
                for x in self.boards[side].iter_mut() {
                    if x.rotation_ptr == dead.eid {
                        x.rotation_ptr = e;
                    }
                }
            }
            if self.cs[side].watch_dead == dead.eid {
                let at = self.locate(e).map_or(pos, |(_, i)| i);
                self.cs[side].watch_anchor = e;
                self.cs[side].watch_anchor_pos = at;
            }
            // Soul Fermenter: a Reborn body of one of its resummoned minions with the side's
            // last attacker cleared makes the friendly minions left of it SkipAttack.
            if self.cs[side].fermenter_resummoned.contains(&dead.eid)
                && self.cs[side].last_attacker == 0
                && self
                    .player_ref(side)
                    .is_some_and(|p| p.has_trinket_id(crate::cardid!("BG35_MagicItem_732")))
                && let Some((s, idx)) = self.locate(e)
                && s == side
                && self.boards[side]
                    .get(idx)
                    .is_some_and(|x| !x.attacked && !x.skipped)
            {
                for i in 0..idx {
                    if self.boards[side][i].alive()
                        && !self.boards[side][i].attacked
                        && !self.boards[side][i].skipped
                    {
                        self.boards[side][i].skipped = true;
                    }
                }
            }
            self.emit(Event::Reborn { side, eid: e });
        } else if is_deity {
            self.cs[side].deity_eid = 0;
        }
    }

    /// Damage events held back during a combat exchange.
    pub fn take_deferred(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.deferred)
    }

    /// Dispatch the held-back exchange events in order (the buffer is reused).
    pub fn flush_deferred(&mut self) {
        let mut evs = std::mem::take(&mut self.deferred);
        for e in evs.drain(..) {
            self.emit(e);
        }
        // Keep the buffer's capacity unless a nested exchange left its own behind.
        if self.deferred.capacity() < evs.capacity() {
            self.deferred = evs;
        }
    }

    /// Per-combat progress of a player-level card (`SideState::card_data`).
    pub fn combat_data(&self, side: Side, card: CardId) -> i32 {
        self.cs[side]
            .card_data
            .iter()
            .find(|x| x.0 == card)
            .map_or(0, |x| x.1)
    }

    pub fn add_combat_data(&mut self, side: Side, card: CardId, d: i32) -> i32 {
        let v = &mut self.cs[side].card_data;
        match v.iter_mut().find(|x| x.0 == card) {
            Some(x) => {
                x.1 = x.1.saturating_add(d);
                x.1
            }
            None => {
                v.push((card, d));
                d
            }
        }
    }

    /// One friendly death counted for Avenge on `side`: its trinkets, and its living minions
    /// that were on the board when the minion died (entity id below `born`).
    fn avenge_tick(&mut self, side: Side, born: EntityId) {
        // Trinket Avenge (combat only; counts reset each combat like minions').
        if self.combat
            && let Some(p) = self.player_ref(side)
        {
            let cards: Vec<CardId> = p
                .trinket_effects()
                .filter(|c| script(*c).is_some_and(|s| s.avenge.is_some()))
                .collect();
            for card in cards {
                let (n, _, fx) = script(card).unwrap().avenge.unwrap();
                if self.add_combat_data(side, card, 1) >= n as i32 {
                    self.add_combat_data(side, card, -(n as i32));
                    let me = Me {
                        side,
                        eid: 0,
                        card,
                        golden: false,
                        opt: 0,
                        pos: 0,
                        data: 0,
                    };
                    let prev_src = self.src.replace(me.card);
                    fx(self, me);
                    self.src = prev_src;
                }
            }
        }
        // Avenge is a combat keyword: deaths in the Tavern don't count.
        if !self.combat {
            return;
        }
        let ids: Vec<(EntityId, CardId)> = self.boards[side]
            .iter()
            .filter(|m| m.alive() && m.eid < born)
            .flat_map(|m| {
                std::iter::once(m.card)
                    .chain(m.attached.iter().copied())
                    .filter(|c| script(*c).is_some_and(|s| s.avenge.is_some()))
                    .map(move |c| (m.eid, c))
            })
            .collect();
        self.defer_tavern_casts += 1;
        for (eid, card) in ids {
            let s = script(card).unwrap();
            let (tn, tg, fx) = s.avenge.unwrap();
            let Some(m) = self.minion_mut(eid) else {
                continue;
            };
            let golden = m.golden;
            let threshold = if golden { tg } else { tn };
            m.avenge += 1;
            if m.avenge >= threshold {
                m.avenge = 0;
                // 37.2.1：同一批死亡唤醒克苏恩时，无情守望者使用增益后的攻击力。
                if db().normal_of(card) == crate::cardid!("BG37_510")
                    && self.state_ref(side).and_then(|p| p.deity.as_ref())
                        .is_some_and(|d| db().normal_of(d.card) == crate::cardid!("BGFYM_000"))
                {
                    self.check_deity(side);
                }
                let me = Me {
                    side,
                    eid,
                    card,
                    golden,
                    opt: 0,
                    pos: 0,
                    data: 0,
                };
                let prev_src = self.src.replace(me.card);
                fx(self, me);
                self.src = prev_src;
            }
        }
        self.defer_tavern_casts -= 1;
        if self.defer_tavern_casts == 0 {
            let casts = std::mem::take(&mut self.deferred_tavern_casts);
            for (side, card, data, target, opt) in casts {
                self.you_cast_now(side, card, data, target, opt);
            }
        }
    }

    /// BobsBuddy `DestroyedThenResummonedIncrementAvenge`: a minion summoned by Soul
    /// Fermenter's resummon has itself been destroyed then resummoned, so its own Avenge count
    /// advances once.
    pub fn avenge_resummoned(&mut self, side: Side, list: &[EntityId]) {
        if !self.combat {
            return;
        }
        self.defer_tavern_casts += 1;
        for &eid in list {
            let Some(m) = self.minion(eid) else { continue };
            let golden = m.golden;
            let cards: Vec<CardId> = std::iter::once(m.card)
                .chain(m.attached.iter().copied())
                .filter(|c| script(*c).is_some_and(|s| s.avenge.is_some()))
                .collect();
            for card in cards {
                let Some(s) = script(card) else { continue };
                let Some((tn, tg, fx)) = s.avenge else { continue };
                let threshold = if golden { tg } else { tn };
                let ready = if let Some(m) = self.minion_mut(eid) {
                    m.avenge += 1;
                    if m.avenge >= threshold {
                        m.avenge = 0;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if ready {
                    let me = Me {
                        side,
                        eid,
                        card,
                        golden,
                        opt: 0,
                        pos: 0,
                        data: 0,
                    };
                    let prev_src = self.src.replace(me.card);
                    fx(self, me);
                    self.src = prev_src;
                }
            }
        }
        self.defer_tavern_casts -= 1;
        if self.defer_tavern_casts == 0 {
            let casts = std::mem::take(&mut self.deferred_tavern_casts);
            for (side, card, data, target, opt) in casts {
                self.you_cast_now(side, card, data, target, opt);
            }
        }
    }

    /// The `Deity (x)` threshold of the player's Deity (`cfg.deity_threshold` when the card has
    /// no 37.2 `deity` value).
    pub fn deity_threshold(&self, side: Side) -> u32 {
        self.state_ref(side)
            .and_then(|p| p.deity.as_ref())
            .map(|d| db().get(db().normal_of(d.card)).deity as u32)
            .filter(|t| *t > 0)
            .unwrap_or(self.g.cfg.deity_threshold)
    }

    /// N'Zoth: "Return to sleep. Reawakens after N friendly Aberrations die." Reset this combat's
    /// Deity bookkeeping so `check_deity` can summon it again in the same combat.
    /// BobsBuddy `OpponentInput.HeroIsKelThuzad`: the ghost opponent's Deity Sigil is
    /// frozen before its first awakening, so its `TryAwaken` ignores the Aberration death
    /// threshold. BobsBuddy `DeitySigil.KelThuzadFrozenSigil` clears once the Deity returns
    /// to sleep (`_reawakenDeathsRequired` is set), after which the normal threshold applies.
    fn deity_frozen(&self, side: Side) -> bool {
        self.combat
            && !self.cs[side].deity_reawaken
            && self.owner[side].is_none()
            && self.ghost_of[side].is_some()
    }

    pub fn deity_to_sleep(&mut self, side: Side) {
        if !self.combat {
            return;
        }
        self.cs[side].deity_awakened = false;
        self.cs[side].deity_reawaken = true;
        self.cs[side].aberration_deaths = 0;
        self.cs[side].deity_eid = 0;
        self.cs[side].deity_waiting = false;
    }

    /// BobsBuddy's DeitySigil.TryAwaken: summon the side's Deity when enough friendly
    /// Aberrations died and there is board space. Returns the newly summoned Deity (the
    /// caller runs its "after this awakens" split when the trigger order reaches it).
    /// When the board is full the awakening is held for space (`deity_waiting`) and retried
    /// by later Aberration deaths or after an attack step.
    fn try_awaken_deity(&mut self, side: Side, last_aberration_lkp: Option<usize>) -> Option<Me> {
        // N'Zoth can reawaken in the same combat; this cap only guards an effect loop.
        if self.cstats[side].deity_wakes >= 16 {
            return None;
        }
        let thr = self.deity_threshold(side);
        let frozen = self.deity_frozen(side);
        if self.cs[side].deity_awakened || (!frozen && self.cs[side].aberration_deaths < thr) {
            return None;
        }
        let Some(d) = self.state_ref(side).and_then(|p| p.deity.clone()) else {
            return None;
        };
        if self.board_full(side) {
            self.cs[side].deity_waiting = true;
            return None;
        }
        let waiting = self.cs[side].deity_waiting;
        let card = if d.golden {
            db().golden_of(d.card)
        } else {
            d.card
        };
        let mut m = self.new_minion(side, card);
        m.set_base_stats(d.atk, d.hp);
        if d.reborn {
            m.give(Kw::REBORN);
        }
        // BobsBuddy's DeitySigil.AwakenPosition: where the last friendly Aberration died
        // (its LastKnownPosition, clamped to the living board), or the far right when there
        // is no such death or the awakening was held for space.
        let pos = if waiting || frozen {
            self.boards[side].len()
        } else {
            last_aberration_lkp
                .or_else(|| {
                    self.cs[side]
                        .dead
                        .iter()
                        .rev()
                        .find(|d| d.races.intersects(Races::ABERRATION))
                        .map(|d| d.lkp)
                })
                .map_or(self.boards[side].len(), |p| p.min(self.boards[side].len()))
        };
        let awakening = Me { side, eid: m.eid, card, golden: d.golden, opt: 0, pos, data: 0 };
        // BobsBuddy's DeitySigil.TryAwaken sets IsAwakened before TrySummonMinion, so the
        // summon triggers (Erupting Eyestalk: give this and your Deity +2/+1) already see the
        // awakened Deity on board and buff it too, not just the sleeping Deity state.
        let old_eid = self.cs[side].deity_eid;
        let old_awakened = self.cs[side].deity_awakened;
        self.cs[side].deity_eid = m.eid;
        self.cs[side].deity_awakened = true;
        self.cs[side].deity_summon = true;
        let summoned = self.with_effect_actor(awakening, m.eid, |ctx| ctx.summon(side, pos, m));
        self.cs[side].deity_summon = false;
        let Some(e) = summoned else {
            self.cs[side].deity_eid = old_eid;
            self.cs[side].deity_awakened = old_awakened;
            return None;
        };
        self.cs[side].deity_awakened = true;
        self.cs[side].deity_waiting = false;
        self.cstats[side].deity_wakes += 1;
        self.cs[side].deity_eid = e;
        let who = self.who(side);
        self.g.log(|| format!("{who}'s deity awakens"));
        Some(Me {
            side,
            eid: e,
            card,
            golden: d.golden,
            opt: 0,
            pos,
            data: 0,
        })
    }

    /// Immediate awaken-and-split (triggers outside the death batch, e.g. Ruthless Sentinel).
    pub fn check_deity(&mut self, side: Side) {
        if let Some(me) = self.try_awaken_deity(side, None) {
            crate::content::deity_awakened(self, me);
        }
    }

    /// BobsBuddy's DeitySigil.OnAfterAttackStepOnceYouHaveSpace: every attack step retries
    /// TryAwaken for both sides, so an awakening skipped while a dead aberration still had a
    /// pending Reborn trigger (or one held for board space) fires here once there is room.
    pub fn deity_after_attack_step(&mut self, side: Side) {
        if let Some(me) = self.try_awaken_deity(side, None) {
            crate::content::deity_awakened(self, me);
        }
    }

    /// A recruit-phase attack (e.g. a Beast attacking Fishbait in the Tavern): the tavern minion is
    /// placed on the empty enemy side of the recruit arena, the attack resolves like a combat
    /// attack (Rally and "whenever attacks" fire), deaths resolve, and any survivor goes back to
    /// the tavern. Venomous is not consumed by these attacks.
    pub fn tavern_attack(&mut self, side: Side, attacker: EntityId, sid: EntityId) {
        let Some(p) = self.owner[side] else { return };
        let Some(i) = self.g.players[p].shop.iter().position(|s| s.sid == sid) else {
            return;
        };
        let Item::Minion(target) = self.g.players[p].shop.remove(i).item else {
            return;
        };
        let venom = self.minion(attacker).is_some_and(|m| m.has(Kw::VENOMOUS));
        let who = self.who(side);
        let (a, d) = (
            self.minion(attacker).map(|m| m.name()).unwrap_or("?"),
            target.name(),
        );
        self.g
            .log(|| format!("{who}'s {a} attacks {d} in the Tavern"));
        let other = 1 - side;
        self.boards[other].push(target);
        crate::combat::do_attack(self, side, attacker, sid);
        self.resolve_deaths();
        if venom && let Some(m) = self.minion_mut(attacker) {
            m.give(Kw::VENOMOUS);
        }
        // Survivors return to the tavern.
        for m in std::mem::take(&mut self.boards[other]) {
            let sid = m.eid;
            let shop = &mut self.g.players[p].shop;
            let at = i.min(shop.len());
            shop.insert(at, crate::state::ShopSlot::new(sid, Item::Minion(m)));
        }
    }

    /// Trigger a board minion's Deathrattles now (BG34_Giant_500 Huhuran: "Whenever you play a
    /// Deathrattle or Rally minion, trigger its Deathrattles and Rallies").
    pub fn trigger_deathrattles_now(&mut self, side: Side, eid: EntityId, pos: usize) {
        let Some(m) = self.minion(eid).cloned() else {
            return;
        };
        self.run_deathrattles(side, &m, pos);
        self.resolve_deaths();
    }

    /// Trigger a minion's Rally without it attacking (target = defender if any, else 0).
    pub fn trigger_rally(&mut self, side: Side, eid: EntityId, target: EntityId) {
        // Rallies that need a real attack can't be triggered by effects (hsdata tag
        // BACON_RALLY_CANT_BE_ARTIFICIALLY_TRIGGERED).
        if self
            .minion(eid)
            .is_some_and(|m| crate::script::rally_untriggerable(m.card))
        {
            return;
        }
        // Triggered without an attack in combat: a random enemy minion is the target.
        let target = if target == 0 && self.combat {
            let foes: Vec<EntityId> = self.boards[1 - side]
                .iter()
                .filter(|m| m.alive())
                .map(|m| m.eid)
                .collect();
            self.g.rng.pick(&foes).copied().unwrap_or(0)
        } else {
            target
        };
        crate::combat::run_rally(self, side, eid, target);
        self.resolve_deaths();
    }

    /// Trigger a minion's Battlecry from another effect: a targeted Battlecry takes a random legal
    /// target (none: it does nothing); a Choose One card has no Battlecry to trigger. Its Discovers
    /// are picked at random (`offer_discover`).
    pub fn trigger_battlecry_ext(&mut self, side: Side, eid: EntityId) {
        let Some(card) = self.minion(eid).map(|m| m.card) else {
            return;
        };
        self.guard(crate::guard::Site::TriggeredBattlecry, u32::from(card.0));
        // Attached Battlecries only when the card has no script.
        let target = match script(card) {
            None => 0,
            Some(s) if s.choose_one => return,
            Some(s) if s.battlecry_target == TargetSpec::None => 0,
            Some(s) => {
                let opts = self.legal_targets(side, s.battlecry_target, eid);
                match self.g.rng.pick(&opts) {
                    Some(&t) => t,
                    None => return,
                }
            }
        };
        // Its random picks triple once every trigger of it is done, as a played Battlecry's picks
        // do (Brann's second Discover comes before a triple).
        let prev_no_triples = std::mem::replace(&mut self.no_triples, true);
        self.triggered_battlecries += 1;
        self.trigger_battlecry(side, eid, target, 0);
        self.triggered_battlecries -= 1;
        self.no_triples = prev_no_triples;
        self.check_triples(side);
    }

    /// Trigger a living minion's Deathrattles (it does not die; counts as triggered).
    pub fn trigger_deathrattles(&mut self, side: Side, eid: EntityId) {
        let Some((s, i)) = self.locate(eid) else {
            return;
        };
        let m = self.boards[s][i].clone();
        let _ = side;
        self.run_deathrattles(s, &m, i + 1);
        self.resolve_deaths();
    }

    /// Script counter of the Hero Power `card` owned by `side` (0 if it isn't there).
    pub fn power_counter(&self, side: Side, card: CardId) -> i32 {
        self.player_ref(side)
            .and_then(|p| p.power_of(card))
            .map_or(0, |h| h.counter)
    }

    /// State of the Hero Power `card` owned by `side` (for its script's counters).
    pub fn power_mut(
        &mut self,
        side: Side,
        card: CardId,
    ) -> Option<&mut crate::state::HeroPowerState> {
        self.player(side).and_then(|p| p.power_of_mut(card))
    }

    /// Put Hero Power `card` in `slot` (replacing it, or adding one past the end) and run its
    /// `on_attach` ("At the start of the game..." / on gaining it).
    pub fn set_hero_power(&mut self, side: Side, slot: usize, card: CardId) {
        let Some(p) = self.owner[side] else { return };
        let old = self.g.players[p].powers.get(slot).map(|h| h.card);
        self.g.players[p].set_hero_power(slot, card);
        if let Some(old) = old
            && old != card
            && !self.g.players[p].has_power_id(old)
        {
            crate::content::hero_power_removed(self, side, old);
            if db().get(old).kind.is_trinket()
                && let Some(pl) = self.player(side)
            {
                pl.cube_sources.retain(|source| *source != old);
            }
        }
        if db().get(card).kind.is_trinket() {
            crate::content::initialize_instance(self, side, card);
        }
        crate::content::sync_held_trinket_auras(self, side);
        self.bump_player_stat(side, |_| {});
        let name = &db().get(card).name;
        let who = self.who(side);
        self.g.log(|| format!("{who} gets Hero Power {name}"));
        if let Some(fx) = script(card).and_then(|s| s.on_attach) {
            let me = Me {
                side,
                eid: 0,
                card,
                golden: false,
                opt: 0,
                pos: 0,
                data: 0,
            };
            let prev_src = self.src.replace(card);
            fx(self, me);
            self.src = prev_src;
        }
    }

    /// Offer a choice of `n` distinct Quests, each paired with a random Reward (by offer
    /// weight). The pair fixes the Quest's goal (`content::quest_goal`).
    pub fn offer_quests(&mut self, side: Side, n: usize) {
        let Some(p) = self.owner[side] else { return };
        let all = self.g.cfg.content == crate::config::ContentMode::AllVanilla;
        let lobby = self.g.lobby_races;
        let usable = |kind: CardKind| -> Vec<CardId> {
            db().iter()
                .filter(|c| c.kind == kind && c.normal.is_none())
                .filter(|c| crate::content::quest_offerable(lobby, &c.id))
                .filter(|c| all || script(c.cid).is_some())
                .map(|c| c.cid)
                .collect()
        };
        let (quests, rewards) = (usable(CardKind::Quest), usable(CardKind::QuestReward));
        // Not a Quest already active, nor a Reward already owned or already promised.
        let pl = &self.g.players[p];
        let active: Vec<CardId> = pl.quests.iter().map(|q| q.card).collect();
        let mut owned: Vec<CardId> = pl.rewards.clone();
        owned.extend(pl.quests.iter().map(|q| q.reward));
        let quests: Vec<CardId> = quests.into_iter().filter(|q| !active.contains(q)).collect();
        let endless =
            |r: &CardId| crate::content::ENDLESS_REWARDS.contains(&db().get(*r).id.as_str());
        let rewards: Vec<CardId> = rewards
            .into_iter()
            .filter(|r| !owned.contains(r) || endless(r))
            .collect();
        // Quests uniformly (no pool Quest has a weight); Rewards by their offer weight.
        let qi = self.g.rng.sample_indices(quests.len(), n);
        let rewards = rewards
            .into_iter()
            .map(|r| (r, crate::content::reward_weight(r)))
            .collect();
        let options: Vec<(CardId, CardId)> = qi
            .into_iter()
            .zip(self.weighted_distinct(rewards, n))
            .map(|(a, r)| (quests[a], r))
            .collect();
        if options.is_empty() {
            return;
        }
        if self.combat {
            let (q, r) = options[self.g.rng.below(options.len())];
            self.start_quest(side, q, r);
            return;
        }
        let choice = self.quest_choice(options);
        self.g.players[p].pending.push(choice);
    }

    /// The choice between the Quest / Reward pairs `options`, with the minion types of each pair
    /// drawn now: the offered cards show them.
    pub fn quest_choice(&mut self, options: Vec<(CardId, CardId)>) -> Pending {
        self.quest_choice_from(options, None)
    }

    pub(crate) fn quest_choice_from(
        &mut self,
        options: Vec<(CardId, CardId)>,
        reveal_source: Option<CardId>,
    ) -> Pending {
        let types = options
            .iter()
            .map(|(q, r)| {
                (
                    crate::content::draw_quest_types(self, *q),
                    crate::content::draw_quest_types(self, *r),
                )
            })
            .collect();
        Pending::Quest { options, types, reveal_source }
    }

    /// Take Quest `quest` with reward `reward`.
    pub fn start_quest(&mut self, side: Side, quest: CardId, reward: CardId) {
        self.start_quest_typed(side, quest, reward, (0, 0));
    }

    /// `start_quest` with the minion types the offer showed for the Quest and for the
    /// Reward (0 = none, or to be drawn now).
    pub fn start_quest_typed(
        &mut self,
        side: Side,
        quest: CardId,
        reward: CardId,
        types: (u16, u16),
    ) {
        let goal = crate::content::quest_goal(self.g.lobby_races, quest, reward);
        let who = self.who(side);
        let (qn, rn) = (&db().get(quest).name, &db().get(reward).name);
        self.g
            .log(|| format!("{who} takes Quest {qn} ({goal}) for {rn}"));
        if let Some(pl) = self.player(side) {
            pl.quests.push(crate::state::QuestState {
                card: quest,
                reward,
                progress: 0,
                goal,
                data: types.0 as i32,
                reward_data: types.1 as i32,
            });
        }
        if let Some(f) = script(quest).and_then(|s| s.on_attach) {
            let me = Me {
                side,
                eid: 0,
                card: quest,
                golden: false,
                opt: 0,
                pos: 0,
                data: types.0 as i32,
            };
            f(self, me);
        }
    }

    /// Advance Quest `quest` by `n`; on completion, gain its Reward (runs `on_attach`).
    pub fn quest_progress(&mut self, side: Side, quest: CardId, n: i32) {
        let Some(pl) = self.player(side) else { return };
        let Some(i) = pl.quests.iter().position(|q| q.card == quest) else {
            return;
        };
        let key = (side, quest.0);
        if COMPLETING_QUEST.with(|c| c.get()) == key {
            return;
        }
        pl.quests[i].progress += n;
        if pl.quests[i].progress < pl.quests[i].goal {
            return;
        }
        let _completing = CompletingQuestGuard::enter(key);
        // "Can be earned endlessly" (Perpetual Incantation, Another Hidden Body): the Quest
        // starts over and its Reward is earned again at every completion.
        let endless =
            crate::content::ENDLESS_REWARDS.contains(&db().get(pl.quests[i].reward).id.as_str());
        let q = if endless {
            pl.quests[i].progress = 0;
            pl.quests[i].clone()
        } else {
            pl.quests.remove(i)
        };
        if !(endless && pl.rewards.contains(&q.reward)) {
            pl.rewards.push(q.reward);
        }
        // Continuous Reward passives (Smoking Gun, Volatile Venom) reach existing minions at once.
        self.bump_player_stat(side, |_| {});
        let who = self.who(side);
        let rn = &db().get(q.reward).name;
        self.g.log(|| format!("{who} completes a Quest: {rn}"));
        if let Some(fx) = script(q.reward).and_then(|s| s.on_attach) {
            let me = Me {
                side,
                eid: 0,
                card: q.reward,
                golden: false,
                opt: 0,
                pos: 0,
                data: q.reward_data,
            };
            let prev_src = self.src.replace(q.reward);
            fx(self, me);
            self.src = prev_src;
        }
    }

    /// Offer a choice of `n` distinct Hero Powers (from the heroes' pool, excluding the ones
    /// `side` already has and `exclude`) for power slot `slot` (past the end = add one).
    pub fn offer_hero_powers(
        &mut self,
        side: Side,
        n: usize,
        slot: usize,
        exclude: &[CardId],
    ) -> Vec<CardId> {
        let Some(p) = self.owner[side] else {
            return vec![];
        };
        let owned: Vec<CardId> = self.g.players[p].power_cards().collect();
        let content = self.g.cfg.content;
        // The configured exclusions and powers still locked behind a Tier are not offered; neither
        // are powers whose moment has passed (`hero_power_in_time`).
        let tier = self.g.players[p].tier;
        let turn = self.g.turn;
        let banned: Vec<CardId> = self
            .g
            .cfg
            .hero_power_discover_excluded
            .iter()
            .filter_map(|id| db().find(id))
            .collect();
        let cands: Vec<CardId> = crate::content::hero_power_pool(self.g)
            .into_iter()
            .filter(|c| !owned.contains(c) && !exclude.contains(c) && !banned.contains(c))
            .filter(|c| crate::content::hero_power_unlock_tier(*c) <= tier)
            .filter(|c| crate::content::hero_power_in_time(*c, turn))
            .filter(|c| script(*c).is_some() || content == crate::config::ContentMode::AllVanilla)
            .collect();
        let picks = self.g.rng.sample_indices(cands.len(), n);
        let options: Vec<CardId> = picks.into_iter().map(|i| cands[i]).collect();
        if options.is_empty() {
            return options;
        }
        // A power swap for the slot Power of the Storm sits in replaces the Storm: no more
        // choices at the turn start. Not its own choice of the turn, and not a Hero Power
        // that replaces itself (the Storm stays underneath it).
        if !self.storm_offer
            && !self
                .src
                .is_some_and(|s| db().get(s).kind == CardKind::HeroPower)
        {
            crate::content::storm_replaced(self, side, slot);
        }
        if self.combat {
            let c = options[self.g.rng.below(options.len())];
            self.set_hero_power(side, slot, c);
            return options;
        }
        self.g.players[p]
            .pending
            .push(crate::state::Pending::HeroPowerChoice {
                options: options.clone(),
                slot: slot as u8,
            });
        options
    }

    /// Improvement level of a non-minion card.
    pub fn card_level(&self, side: Side, card: CardId) -> i32 {
        self.player_ref(side)
            .and_then(|p| p.levels.iter().find(|x| x.0 == card))
            .map_or(0, |x| x.1)
    }

    pub fn improve_card(&mut self, side: Side, card: CardId) {
        let Some(p) = self.player(side) else { return };
        match p.levels.iter_mut().find(|x| x.0 == card) {
            Some(x) => x.1 += 1,
            None => p.levels.push((card, 1)),
        }
    }

    /// Use up Secret `card` of `side` (it fired). Returns false if it wasn't in play.
    pub fn use_secret(&mut self, side: Side, card: CardId) -> bool {
        let Some(p) = self.player(side) else {
            return false;
        };
        let Some(i) = p.secrets.iter().position(|s| *s == card) else {
            return false;
        };
        p.secrets.remove(i);
        let who = self.who(side);
        let name = &db().get(card).name;
        self.g.log(|| format!("{who}'s Secret is revealed: {name}"));
        true
    }

    /// Value stored for a non-minion card (reward parameters: chosen minion type...).
    /// Per-turn progress of a non-minion card (`Player::turn_data`, reset each turn).
    pub fn turn_data(&self, side: Side, card: CardId) -> i32 {
        self.player_ref(side)
            .and_then(|p| p.turn_data.iter().find(|x| x.0 == card))
            .map_or(0, |x| x.1)
    }

    /// Apply an asymmetric Tavern bonus that expires next turn if not acquired.
    pub fn add_tavern_turn_bonus(&mut self, side: Side, attack: i32, health: i32) {
        self.add_turn_data(side, crate::cardid!("BG32_873"), attack);
        if let Some(p) = self.player(side) {
            p.tavern_turn_health = p.tavern_turn_health.saturating_add(health);
        }
        self.buff_tavern_temp(side, attack, health);
    }

    pub fn add_turn_data(&mut self, side: Side, card: CardId, d: i32) -> i32 {
        let Some(p) = self.player(side) else { return 0 };
        match p.turn_data.iter_mut().find(|x| x.0 == card) {
            Some(x) => {
                x.1 = x.1.saturating_add(d);
                x.1
            }
            None => {
                p.turn_data.push((card, d));
                d
            }
        }
    }

    pub fn card_data(&self, side: Side, card: CardId) -> i32 {
        self.player_ref(side)
            .and_then(|p| p.counters.iter().find(|x| x.0 == card))
            .map_or(0, |x| x.1)
    }

    pub fn set_card_data(&mut self, side: Side, card: CardId, v: i32) {
        let Some(p) = self.player(side) else { return };
        match p.counters.iter_mut().find(|x| x.0 == card) {
            Some(x) => x.1 = v,
            None => p.counters.push((card, v)),
        }
    }

    /// "Every N turns" counts turns, not triggers (n = 2 goes no, yes, no, yes... from the turn the
    /// count starts). `tick` advances the count of a player-level card (hero power, trinket,
    /// Reward) and says whether it fired: it runs once a turn, and every further call in that turn
    /// repeats its answer -- an end of turn effect that triggers several times fires that many
    /// times in the firing turn, and the count does not move faster.
    pub fn turn_cycle(
        &mut self,
        side: Side,
        card: CardId,
        tick: impl FnOnce(&mut Self) -> bool,
    ) -> bool {
        match self.turn_data(side, card) {
            0 => {
                let fired = tick(self);
                self.add_turn_data(side, card, if fired { 2 } else { 1 });
                fired
            }
            x => x == 2,
        }
    }

    /// The same for a minion's "at the end of every `n` turns" (its own effect or a Dark
    /// Gift on it): the turn it starts counting is the first of the cycle, each turn counts
    /// once, and every call in a firing turn answers true (a second copy of the same gift,
    /// extra end of turn triggers).
    pub fn minion_turn_cycle(&mut self, eid: EntityId, n: u32) -> bool {
        let turn = self.g.turn;
        let Some(m) = self.minion_mut(eid) else {
            return false;
        };
        if m.cycle_turn != turn {
            m.cycle_turn = turn;
            m.cycle += 1;
        }
        m.cycle % n.max(1) == 0
    }

    /// Advance the progress counter of a non-minion card ("After N...: X. (N left!)"). Returns true
    /// (and resets) each time it reaches `every`.
    /// "Every N turns" on the game's turns (Xavius's and Tickatus's powers count the whole game,
    /// also when gained later - from a swap or Genn's offer, whose new powers wait for their next
    /// start of turn): it fires on Turns N, 2N... The card data is the turns since the last one
    /// (card text).
    pub fn period_turn(&mut self, side: Side, card: CardId, every: i32) -> bool {
        let t = self.g.turn as i32;
        self.set_card_data(side, card, t % every);
        t > 0 && t % every == 0
    }

    pub fn tick_counter(&mut self, side: Side, card: CardId, every: i32) -> bool {
        let Some(p) = self.player(side) else {
            return false;
        };
        let i = match p.counters.iter().position(|x| x.0 == card) {
            Some(i) => i,
            None => {
                p.counters.push((card, 0));
                p.counters.len() - 1
            }
        };
        p.counters[i].1 += 1;
        if p.counters[i].1 >= every {
            p.counters[i].1 = 0;
            true
        } else {
            false
        }
    }

    /// Add stacks of a persistent "this game" effect (merged per source card, normal form).
    pub fn add_player_effect(&mut self, side: Side, card: CardId, stacks: i32) {
        let card = db().normal_of(card);
        let name = &db().get(card).name;
        let who = self.who(side);
        self.g
            .log(|| format!("{who} gains a 'this game' effect: {name} (x{stacks})"));
        let Some(p) = self.player(side) else { return };
        let total = match p.effects.iter_mut().find(|x| x.card == card) {
            Some(x) => {
                x.stacks += stacks;
                x.stacks
            }
            None => {
                p.effects.push(crate::state::PlayerEffect { card, stacks });
                stacks
            }
        };
        if !self.combat && card == crate::cardid!("BG34_865")
            && let (Some(player), Some(origin)) = (self.owner[side], self.effect_actor)
        {
            self.g.record_recruit(player, RecruitEvent::BlazerBattlecry {
                source: origin.source,
                stacks: total,
            });
        }
    }

    /// Queue a "when you have space" summon and serve the queue right away if possible.
    /// Inside a death batch it only waits: the batch's Deathrattles and Reborn come first
    /// (`resolve_deaths` serves the queue when it has settled).
    pub fn when_space(&mut self, side: Side, req: SpaceReq) {
        self.cs[side].waiting.push(req);
        if self.death_depth == 0 && !self.in_start_of_combat && !self.in_windfury_attack {
            self.flush_waiting();
        }
    }

    /// Serve "when you have space" requests while there is room (first in, first out).
    pub fn flush_waiting(&mut self) {
        for s in [self.first, 1 - self.first] {
            if self.board_full(s) {
                let anchors: Vec<EntityId> = self.cs[s]
                    .waiting
                    .iter()
                    .filter_map(|req| match req {
                        SpaceReq::InPlace { anchor, anchor_defer: None, .. } if *anchor != 0 => {
                            Some(*anchor)
                        }
                        _ => None,
                    })
                    .collect();
                for anchor in anchors {
                    let Some(i) = self.boards[s].iter().position(|m| m.eid == anchor) else {
                        continue;
                    };
                    for req in &mut self.cs[s].waiting {
                        if let SpaceReq::InPlace { anchor: a, anchor_defer, .. } = req {
                            if *a == anchor && anchor_defer.is_none() {
                                *anchor_defer = Some(i);
                            }
                        }
                    }
                }
            }
            while !self.cs[s].waiting.is_empty() && !self.board_full(s) {
                let req = self.cs[s].waiting.remove(0);
                let pos = self.boards[s].len();
                match req {
                    SpaceReq::Minion(m) => {
                        self.summon(s, pos, m);
                    }
                    SpaceReq::MinionPending(m) => {
                        if let Some(e) = self.summon(s, pos, m) {
                            if self.combat_started {
                                self.cs[s].pending_untargetable.push(e);
                            }
                        }
                    }
                    SpaceReq::InPlace {
                        m,
                        target_index,
                        anchor,
                        anchor_at_summon,
                        anchor_defer,
                    } => {
                        let raw = if anchor == 0 {
                            target_index
                        } else if let Some(i) = anchor_defer {
                            i + 1
                        } else {
                            match self.boards[s].iter().position(|x| x.eid == anchor) {
                                Some(i) => anchor_at_summon.min(i) + 1,
                                None => self
                                    .cs[s]
                                    .dead
                                    .iter()
                                    .rev()
                                    .find(|d| d.eid == anchor)
                                    .map_or(target_index + 1, |d| d.lkp + 1),
                            }
                        };
                        let at = raw.min(pos);
                        if let Some(e) = self.summon(s, at, m) {
                            if self.combat_started {
                                self.cs[s].pending_untargetable.push(e);
                            }
                        }
                    }
                    SpaceReq::Owed(m, fire) => {
                        let eid = m.eid;
                        if let Some(e) = self.summon(s, pos, m) {
                            if let Some(p) = self.owner[s] {
                                self.g.players[p].owed.retain(|x| x.1.eid != eid);
                            }
                            if fire {
                                let foes: Vec<EntityId> = self.boards[1 - s]
                                    .iter()
                                    .filter(|m| m.alive())
                                    .map(|m| m.eid)
                                    .collect();
                                if let Some(&t) = self.g.rng.pick(&foes) {
                                    crate::combat::do_attack(self, s, e, t);
                                    // Like `attack_now`: its kills resolve right away.
                                    self.resolve_deaths();
                                }
                            }
                        }
                    }
                    SpaceReq::Tracked(m, card) => {
                        if self.summon(s, pos, m).is_some()
                            && let Some(p) = self.owner[s]
                        {
                            let fx = &mut self.g.players[p].effects;
                            if let Some(i) = fx.iter().position(|x| x.card == card) {
                                fx[i].stacks -= 1;
                                if fx[i].stacks <= 0 {
                                    fx.remove(i);
                                }
                            }
                        }
                    }
                    SpaceReq::Deity(m) => {
                        let (card, golden) = (m.card, m.golden);
                        let me = Me { side: s, eid: m.eid, card, golden, opt: 0, pos, data: 0 };
                        self.cs[s].deity_summon = true;
                        let summoned = self.with_effect_actor(me, m.eid, |ctx| ctx.summon(s, pos, m));
                        self.cs[s].deity_summon = false;
                        if let Some(e) = summoned {
                            self.cs[s].deity_eid = e;
                            let me = Me {
                                side: s,
                                eid: e,
                                card,
                                golden,
                                opt: 0,
                                pos,
                                data: 0,
                            };
                            crate::content::deity_awakened(self, me);
                        }
                    }
                    SpaceReq::FromHand(hid) => {
                        self.summon_from_hand(s, hid, pos);
                    }
                    SpaceReq::FromHandBest(race, src) => {
                        // BobsBuddy binds the summon to the Forager: if it dies before space
                        // opens its trigger is gone, and the hand Murloc goes right of it.
                        if let Some(idx) = self.boards[s].iter().position(|m| m.eid == src && m.alive()) {
                            let pick = self.highest_attack_in_hand(s, 1, |r| r.intersects(race));
                            if let Some(&hid) = pick.first() {
                                if let Some(e) = self.summon_from_hand(s, hid, idx + 1) {
                                    if self.combat_started {
                                        self.cs[s].pending_untargetable.push(e);
                                    }
                                }
                            }
                        }
                    }
                    SpaceReq::CopyHighest { by_health } => {
                        let keyed: Vec<(usize, i64)> = self.boards[s]
                            .iter()
                            .enumerate()
                            .filter(|(_, m)| m.alive())
                            .map(|(i, m)| (i, if by_health { m.hp } else { m.atk } as i64))
                            .collect();
                        let best = self.pick_max(keyed).map(|i| (i, self.boards[s][i].clone()));
                        if let Some((bi, mut copy)) = best {
                            let source = copy.eid;
                            copy.eid = self.g.alloc_eid();
                            copy.combat_only = true;
                            copy.pool_copies = 0;
                            copy.attacked = false;
                            copy.skipped = false;
                            copy.rotation_ptr = 0;
                            copy.was_reborn = false;
                            copy.reborn_from = 0;
                            copy.attacks_made = 0;
                            let source_original = self.boards[s][bi].original;
                            let orig_eid = if source_original != 0 { source_original } else { source };
                            let orig_attacks = self.boards[s].iter().find(|x| x.eid == orig_eid)
                                .map(|x| x.attacks_made)
                                .or_else(|| self.dead_record(s, orig_eid).map(|d| d.attacks_made))
                                .unwrap_or(0);
                            copy.original = orig_eid;
                            copy.copied_attacks_made = orig_attacks;
                            let card = if by_health { crate::cardid!("BG22_HERO_003p") }
                                else { crate::cardid!("BG22_HERO_002p") };
                            let me = Me { side: s, eid: source, card, golden: false, opt: 0, pos, data: 0 };
                            // BobsBuddy summons at highestAttackMinion.BoardPosition() + 1.
                            let at = (bi + 1).min(self.boards[s].len());
                            // BobsBuddy Simulator.TrySummonMinion, non-Minion source during combat:
                            // the copy's attack status and rotation pointer are decided against the
                            // board and dead-minion slots as they stand before this summon.
                            let la = self.cs[s].last_attacker;
                            let board = &self.boards[s];
                            let num2 = board.iter().position(|m| m.alive() && !m.attacked && !m.skipped);
                            let flag4 = la != 0;
                            let flag5 = (Some(at) == num2 || num2.is_none())
                                && at > 0
                                && board[at - 1].eid == la;
                            let flag6 = num2.is_some_and(|n2| at > n2);
                            let num3 = num2.unwrap_or(board.len());
                            let flag7 = num3 > at && board[at..num3].iter().all(|m| m.skipped);
                            let mut flag8 = false;
                            if Some(at) == num2 || flag7 || (num2.is_none() && at == board.len()) {
                                if let Some(d) = self.cs[s].dead.iter().rev().find(|d| d.lkp == at) {
                                    let not_attacked = !d.attacked && !d.skipped;
                                    let killed_by_summoned = d.killed_by != 0
                                        && (self.minion(d.killed_by).is_some()
                                            || (0..2).any(|s| self.dead_record(s, d.killed_by).is_some()))
                                        && self.summoned_during_attack_of(d.killed_by, d.eid);
                                    if not_attacked
                                        && d.eid != la
                                        && !killed_by_summoned
                                        && (!d.was_reborn
                                            || d.reborn_from == la
                                            || d.summoned_attacker == la
                                            || num2.is_none())
                                    {
                                        flag8 = true;
                                    }
                                }
                            }
                            let mut skip = false;
                            let mut ptr = 0;
                            if flag4 && !flag5 && !flag8 {
                                skip = true;
                                if flag6 {
                                    ptr = board[num2.unwrap()].eid;
                                }
                            } else if flag4 && flag5 && Some(at) == num2 {
                                skip = true;
                                if at < board.len() {
                                    ptr = board[at].eid;
                                }
                            } else if !flag4 && flag6 {
                                if board[num2.unwrap() + 1..at].iter().all(|m| m.skipped) {
                                    skip = true;
                                }
                            } else if !flag4 && num2.is_some_and(|n2| at <= n2) {
                                skip = true;
                            }
                            copy.summoned_attacker = la;
                            copy.skipped = skip;
                            copy.rotation_ptr = ptr;
                            let _ = self.with_effect_actor(me, source, |ctx| {
                                ctx.summon_ex(s, at, copy, true, None)
                            });
                        }
                    }
                    SpaceReq::AttackNow(m, at) => {
                        let at_pos = match at {
                            AttackPos::Right => pos,
                            AttackPos::DeadLkp(eid) => self.cs[s]
                                .dead
                                .iter()
                                .rev()
                                .find(|d| d.eid == eid)
                                .map_or(pos, |d| d.lkp.min(pos)),
                            AttackPos::RightOf(eid) => self.boards[s]
                                .iter()
                                .position(|x| x.eid == eid)
                                .map_or(pos, |i| (i + 1).min(pos)),
                        };
                        if let Some(e) = self.summon(s, at_pos, m) {
                            crate::combat::attack_now(self, s, e);
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------ hero

    pub fn hero_damage(&mut self, side: Side, amount: i32) {
        self.hero_damage_ex(side, amount, false);
    }

    /// Hero damage. `end_of_combat` = the damage for losing a combat (dealt after the fight,
    /// when the loser has no minions left to react). Every instance can be rewound.
    pub fn hero_damage_ex(&mut self, side: Side, amount: i32, end_of_combat: bool) {
        if amount <= 0 {
            return;
        }
        let combat = self.combat || end_of_combat;
        // Ice Block: prevent fatal damage (the Secret is used up).
        let ice = crate::cardid!("TB_Bacon_Secrets_12");
        if let Some(p) = self.player(side)
            && p.health + p.armor <= amount
            && let Some(i) = p.secrets.iter().position(|s| *s == ice)
        {
            p.secrets.remove(i);
            let who = self.who(side);
            self.g
                .log(|| format!("{who}'s Ice Block prevents fatal damage"));
            return;
        }
        let Some(p) = self.player(side) else { return };
        let absorbed = amount.min(p.armor);
        p.armor -= absorbed;
        p.health -= amount - absorbed;
        p.stats.damage_taken_total = p.stats.damage_taken_total.saturating_add(amount);
        if !combat {
            p.stats.damage_taken_outside_combat += amount;
        }
        let (health, armor) = (p.health, p.armor);
        if !combat {
            self.record_effect(EffectChange::RecruitHeroDamage { amount, health, armor });
        }
        self.bump_player_stat(side, |_| {});
        let prev = self.rewind.replace((side, absorbed, amount - absorbed));
        let prev_by = std::mem::replace(&mut self.hero_hit_by, self.src);
        self.emit(Event::HeroDamaged {
            side,
            amount,
            in_combat: combat,
        });
        self.hero_hit_by = prev_by;
        self.rewind = prev;
    }

    /// "After your hero takes damage, rewind it": undo the damage being resolved (once).
    pub fn rewind_hero_damage(&mut self, side: Side) -> bool {
        let Some((s, armor, health)) = self.rewind else {
            return false;
        };
        if s != side {
            return false;
        }
        self.rewind = Some((s, 0, 0));
        if armor == 0 && health == 0 {
            return false;
        }
        let who = self.who(side);
        self.g
            .log(|| format!("{who} rewinds {} damage", armor + health));
        // The damage was taken all the same: "damage your hero has taken this game" keeps it.
        if let Some(p) = self.player(side) {
            p.armor += armor;
            p.health += health;
        }
        self.bump_player_stat(side, |_| {});
        true
    }

    // ------------------------------------------------------------------ hand & gold

    /// Add an item to the side owner's hand. Returns the hand id, or None if full/no owner.
    pub fn add_to_hand(&mut self, side: Side, item: Item) -> Option<EntityId> {
        self.add_to_hand_impl(side, item, false)
    }

    pub fn add_timewarp_purchase(&mut self, side: Side, item: Item) -> Option<EntityId> {
        self.add_to_hand_impl(side, item, true)
    }

    fn add_to_hand_impl(&mut self, side: Side, mut item: Item, expand: bool) -> Option<EntityId> {
        self.guard(crate::guard::Site::AddToHand, u32::from(item.card().0));
        self.queued = None;
        if let Item::Minion(m) = &mut item {
            m.keep_tavern_buffs();
        }
        let Some(p) = self.owner[side] else {
            // No hand (the ghost): the card is lost and its pool copies go back.
            if let Item::Minion(m) = &item {
                self.g.pool.return_minion(m);
            }
            return None;
        };
        // Trinkets and Quest Rewards have hand protection: with a full hand their cards wait for
        // space (`Player::hand_queue`, delivered by `Game::flush_hand_queue`; official trinket
        // rules 2026-04-06); everything else is lost.
        let overflow = self.g.cfg.experimental_mode || self.g.cfg.timewarp_hand_overflow;
        let expand = expand && overflow;
        if expand {
            self.g.players[p].timewarp_hand_limit = self.g.players[p]
                .timewarp_hand_limit
                .max(self.g.players[p].hand.len() + 1)
                .max(self.g.cfg.hand_size);
        }
        let hand_limit = if overflow {
            self.g
                .cfg
                .hand_size
                .max(self.g.players[p].timewarp_hand_limit)
        } else {
            self.g.cfg.hand_size
        };
        let protected = self.src.is_some_and(hand_protected);
        if !expand && self.g.players[p].hand.len() >= hand_limit && protected {
            let name = &db().get(item.card()).name;
            self.g
                .log(|| format!("p{p}: hand full, {name} waits for space"));
            // The card keeps the hand id it will have, so that a link can name it.
            let hid = match &mut item {
                Item::Minion(m) => {
                    if m.eid == 0 {
                        m.eid = self.g.alloc_eid();
                    }
                    m.eid
                }
                _ => self.g.alloc_eid(),
            };
            let pl = &mut self.g.players[p];
            pl.queue_marks().push(crate::state::QueueMark {
                hid,
                ..Default::default()
            });
            pl.hand_queue.push(item);
            self.queued = Some(hid);
            return None;
        }
        if !expand && self.g.players[p].hand.len() >= hand_limit {
            // The card is lost (hand overflow); its pool copies go back.
            if let Item::Minion(m) = &item {
                self.g.pool.return_minion(m);
            }
            return None;
        }
        let hid = match &mut item {
            Item::Minion(m) => {
                if m.eid == 0 {
                    m.eid = self.g.alloc_eid();
                }
                apply_bonuses_at(&self.g.cfg, &self.g.players[p], Place::Hand, m);
                // A minion made before the player's Portrait came (a Brann bought from the
                // Tavern) is theirs now (Bronzebeard Portrait's types).
                crate::content::trinket_on_create(&self.g.players[p], m);
                m.eid
            }
            _ => match self.deliver_hid.take() {
                Some(hid) => hid,
                None => self.g.alloc_eid(),
            },
        };
        let name = &db().get(item.card()).name;
        self.g.log(|| format!("p{p} gets {name}"));
        self.g.players[p].hand.push(HandCard {
            hid,
            item,
            locked: 0,
            link: 0,
            group: 0,
            group_left: 0,
            temporary: false,
            src: 0,
            combined: false,
            held: false,
            held_gold: 0,
        });
        if self.combat {
            self.record_effect(EffectChange::CombatHandCard { target: hid });
        }
        if !self.combat
            && let Some(EffectOrigin { card, source, target, rally, .. }) = self.effect_actor
            && source != 0 && self.src == Some(card)
        {
            self.g.record_recruit(p, RecruitEvent::GeneratedHandCard {
                source, card, added: hid, target, rally,
            });
        }
        self.emit(Event::CardAdded { side, hid });
        if !self.combat {
            self.check_triples(side);
        }
        Some(hid)
    }

    /// Put a card that waited for hand space into the hand, with what it kept
    /// (`QueueMark`): its hand id, its link and the Dark Gifts still to attach.
    pub fn deliver_queued(&mut self, side: Side, item: Item, mark: crate::state::QueueMark) {
        // The card triples only once its marks are on it.
        let prev_no_triples = std::mem::replace(&mut self.no_triples, true);
        self.deliver_hid = (mark.hid != 0).then_some(mark.hid);
        let hid = self.add_to_hand(side, item);
        self.deliver_hid = None;
        if let Some(hid) = hid {
            self.set_hand_link(side, hid, mark.link);
            if mark.temporary
                && let Some(h) = self
                    .player(side)
                    .and_then(|p| p.hand.iter_mut().find(|h| h.hid == hid))
            {
                h.temporary = true;
                h.src = mark.src;
            }
            self.attach_gifts(side, hid, &mark.gifts);
        }
        self.no_triples = prev_no_triples;
        self.check_triples(side);
    }

    /// Run the "when attached" effects of Dark Gifts `gifts` on hand card `hid`: a gifted
    /// Discover's pick, or a card that waited for hand space with them.
    pub fn attach_gifts(&mut self, side: Side, hid: EntityId, gifts: &[CardId]) {
        for &g in gifts {
            if let Some(fx) = script(g).and_then(|s| s.on_attach) {
                let me = Me {
                    side,
                    eid: hid,
                    card: g,
                    golden: false,
                    opt: 0,
                    pos: 0,
                    data: 0,
                };
                let prev_src = self.src.replace(me.card);
                fx(self, me);
                self.src = prev_src;
            }
        }
    }

    /// Link hand card `hid` to its partner `link` (0 = none); a card still waiting for hand
    /// space keeps the link in its mark.
    pub fn set_hand_link(&mut self, side: Side, hid: EntityId, link: EntityId) {
        if link == 0 {
            return;
        }
        let Some(pl) = self.player(side) else { return };
        if let Some(h) = pl.hand.iter_mut().find(|h| h.hid == hid) {
            h.link = link;
        } else if let Some(m) = pl.queue_marks().iter_mut().find(|m| m.hid == hid) {
            m.link = link;
        }
    }

    /// Give a card that is removed from hand at the end of the turn (Spellcraft spells).
    /// `src` = the Spellcraft minion that gave it (0 = none).
    pub fn give_temp_spell(&mut self, side: Side, card: CardId, src: EntityId) -> Option<EntityId> {
        // With a full hand a temporary card waits for space only when its giver has hand
        // protection: a trinket's Spellcraft spell ("ALL cards generated by Trinkets will
        // wait", official trinket rules 2026-04-06). It stays temporary while it waits
        // (`QueueMark::temporary`) and leaves with the turn as it would from the hand. Other
        // temporary cards are lost.
        if !self.src.is_some_and(hand_protected)
            && self
                .player_ref(side)
                .is_some_and(|p| p.hand.len() >= self.g.cfg.hand_size)
        {
            return None;
        }
        let hid = self.give_card(side, card);
        let queued = self.queued;
        let pl = self.player(side)?;
        if let Some(hid) = hid {
            if let Some(h) = pl.hand.iter_mut().find(|h| h.hid == hid) {
                h.temporary = true;
                h.src = src;
            }
        } else if let Some(q) = queued
            && let Some(m) = pl.queue_marks().iter_mut().find(|m| m.hid == q)
        {
            m.temporary = true;
            m.src = src;
        }
        hid
    }

    /// Give a minion's Spellcraft spell (golden minions give the golden spell).
    pub fn give_spellcraft(&mut self, side: Side, eid: EntityId) {
        let Some(m) = self.minion(eid) else { return };
        let source_card = m.card;
        if let Some(spell) = db().get(source_card).spellcraft {
            let already_attributed = self.has_effect_actor();
            if let Some(added) = self.give_temp_spell(side, spell, eid)
                && !self.combat && !already_attributed && let Some(player) = self.owner[side]
            {
                self.g.record_recruit(player, RecruitEvent::GeneratedHandCard {
                    source: eid, card: source_card, added, target: 0, rally: false,
                });
            }
        }
    }

    /// Add a fresh copy of `card` (minion or spell) to hand.
    pub fn give_card(&mut self, side: Side, card: CardId) -> Option<EntityId> {
        self.guard(crate::guard::Site::GiveCard, u32::from(card.0));
        let item = if db().get(card).kind == CardKind::Minion {
            let mut m = self.new_minion(side, card);
            self.take_pool_copy(&mut m);
            Item::Minion(m)
        } else if card == crate::cardid!("BG36_520t") {
            Item::Spell {
                card,
                data: crate::content::LOCKBOX_TURNS,
            }
        } else {
            Item::spell(card)
        };
        self.add_to_hand(side, item)
    }

    /// A full copy of `m` as a new card ("a copy" keeps stats, enchantments, golden and
    /// attachments; "a plain copy" is the base card): new id and one pool copy when one is left. A
    /// Golden copy gives its Triple Reward when played like any Golden minion, unless the
    /// original's text denies one (the flag is copied).
    pub fn full_copy(&mut self, m: &Minion) -> Minion {
        let mut x = m.clone();
        x.eid = self.g.alloc_eid();
        x.pool_copies = 0;
        x.attacked = false;
        x.skipped = false;
        x.rotation_ptr = 0;
        x.summoned_attacker = 0;
        x.was_reborn = false;
        x.reborn_from = 0;
        x.attacks_made = 0;
        x.original = 0;
        x.copied_attacks_made = 0;
        x.combat_only = false;
        self.take_pool_copy(&mut x);
        x
    }

    /// Get a full copy of hand card `hid` (a spell: the same spell and data). A card still
    /// waiting for hand space (`hid` = the hand id it was promised) is copied too, with the
    /// Dark Gifts it has yet to get.
    pub fn give_copy_of_hand(&mut self, side: Side, hid: EntityId) -> Option<EntityId> {
        self.queued = None;
        let pl = self.player(side)?;
        let in_hand = pl
            .hand
            .iter()
            .find(|h| h.hid == hid)
            .map(|h| h.item.clone());
        let (item, gifts) = match in_hand {
            Some(item) => (item, Vec::new()),
            None => {
                let i = pl.queue_marks().iter().position(|m| m.hid == hid)?;
                (
                    pl.hand_queue[i].clone(),
                    pl.hand_queue_marks[i].gifts.clone(),
                )
            }
        };
        let item = match item {
            Item::Minion(m) => Item::Minion(self.full_copy(&m)),
            Item::Spell { card, .. } if card == crate::cardid!("BG36_520t") => Item::Spell {
                card,
                data: crate::content::LOCKBOX_TURNS,
            },
            spell => spell,
        };
        let new = self.add_to_hand(side, item);
        if gifts.is_empty() {
            return new;
        }
        match new {
            Some(h) => self.attach_gifts(side, h, &gifts),
            None => {
                if let Some(q) = self.queued
                    && let Some(m) = self
                        .player(side)
                        .and_then(|pl| pl.queue_marks().iter_mut().find(|m| m.hid == q))
                {
                    m.gifts = gifts;
                }
            }
        }
        new
    }

    /// The newest hand card of `card` (the one just gained).
    pub fn newest_in_hand(&self, side: Side, card: CardId) -> Option<EntityId> {
        self.player_ref(side)?
            .hand
            .iter()
            .rev()
            .find(|h| h.item.card() == card)
            .map(|h| h.hid)
    }

    /// A generated pool minion takes one copy from the shared pool when one is left; otherwise it
    /// is an extra copy (0 copies: selling it doesn't grow the pool). A golden instance holds one
    /// copy too.
    pub fn take_pool_copy(&mut self, m: &mut Minion) {
        // Cards outside the lobby universe never have copies, so the pool answers alone.
        let n = db().normal_of(m.card);
        if m.pool_copies == 0 && self.g.pool.take(n) {
            m.pool_copies = 1;
            m.pool_parts.clear();
        }
    }

    pub fn gain_gold(&mut self, side: Side, n: i32) {
        let Some(p) = self.player(side) else { return };
        p.gold += n;
        // Splinter of Aurum: "when you have 15 Gold" holds the moment the Gold comes, from
        // whatever gives it (a Hero Power, another trinket...).
        if n > 0 && p.gold >= 15 && p.has_trinket_id(crate::cardid!("BG32_MagicItem_350")) {
            crate::content::aurum_gold_check(self, side);
        }
    }
    pub fn gold_next_turn(&mut self, side: Side, n: i32) {
        if let Some(p) = self.player(side) {
            p.gold_next_turn += n;
        }
    }
    pub fn add_max_gold(&mut self, side: Side, n: i32) {
        if let Some(p) = self.player(side) {
            p.max_gold_bonus += n;
        }
    }
    pub fn spend_gold(&mut self, side: Side, n: i32) {
        if self.pay_gold(side, n) {
            self.emit(Event::GoldSpent { side, amount: n });
        }
    }

    /// `spend_gold` without its "after you spend Gold" event, which the caller announces
    /// itself (a purchase: after its "after you buy" effects). Whether anything was paid.
    pub fn pay_gold(&mut self, side: Side, n: i32) -> bool {
        if n <= 0 {
            return false;
        }
        if let Some(p) = self.player(side) {
            p.gold -= n;
            p.buy_lock_until_gold = p.buy_lock_until_gold.saturating_sub(n);
        }
        // Via bump_player_stat: "for every N Gold you've spent" auras (Malorne).
        self.bump_player_stat(side, |st| {
            st.gold_spent_total += n;
            st.gold_spent_turn += n;
        });
        crate::content::release_ready_held(self, side, n);
        true
    }

    // ------------------------------------------------------------------ triples

    pub fn triple_need(&self, side: Side, card: CardId) -> usize {
        match self.player_ref(side) {
            Some(p) => triple_need_of(p, &self.g.cfg, card),
            None => usize::MAX,
        }
    }

    /// Merge copies of a non-golden minion (board side 0 of the recruit ctx + hand) into a
    /// golden one in hand.
    pub fn check_triples(&mut self, side: Side) {
        self.guard(crate::guard::Site::Triples, side as u32);
        let Some(p) = self.owner[side] else { return };
        // Only in the recruit phase, not during combat or the end of turn, nor once the player has
        // ended the turn: a card that reaches the hand then (a queued card finding space, a
        // Discover answered late) triples at the next turn start - the warband for this round's
        // combat is already set.
        if self.combat || self.no_triples || self.g.ending_turn || self.g.players[p].ended_turn {
            return;
        }
        // Triples wait until every open Discover is answered: Brann's second Discover follows the
        // first without a triple in between. An open target or Choose One menu holds them too: its
        // source and targets must not be tripled away by a card arriving meanwhile (`Game::choose`
        // checks again once the menu is answered or cancelled).
        let pending = &self.g.players[p].pending;
        if pending
            .iter()
            .any(|x| matches!(x, Pending::Target { .. } | Pending::ChooseOne { .. }))
        {
            self.g.players[p].triples_held = true;
            return;
        }
        if pending
            .iter()
            .any(|x| matches!(x, Pending::Discover { .. }))
        {
            return;
        }
        loop {
            let player = &self.g.players[p];
            let copies = MergeCopies::owned(&self.boards[side], &player.hand);
            let Some(card) = copies.first_merge(player, &self.g.cfg) else {
                return;
            };
            let surprise = crate::cardid!("BG26_175");
            let gsurprise = db().golden_of(surprise);
            let need = self.triple_need(side, card);
            let mut parts: Vec<Minion> = vec![];
            let mut origins: Vec<TripleOrigin> = vec![];
            for want in [card, surprise, gsurprise] {
                // The copies owned longest merge first, on the board or in hand: with one on the
                // board, one in hand and two more arriving together (a Discover and Sinstone's
                // extra copy), the last one stays in hand. Entity ids grow in the order the cards
                // were made.
                let mut have: Vec<EntityId> = self.g.players[p]
                    .hand
                    .iter()
                    .filter(|h| {
                        h.locked == 0 && matches!(&h.item, Item::Minion(m) if m.card == want)
                    })
                    .map(|h| h.hid)
                    .chain(
                        self.boards[side]
                            .iter()
                            .filter(|m| m.card == want && !m.combat_only)
                            .map(|m| m.eid),
                    )
                    .collect();
                have.sort_unstable();
                have.truncate(need - parts.len());
                for eid in have {
                    let hand = &mut self.g.players[p].hand;
                    if let Some(i) = hand.iter().position(|h| h.hid == eid) {
                        if let Item::Minion(m) = hand.remove(i).item {
                            origins.push(TripleOrigin::Hand { position: i });
                            parts.push(m);
                        }
                    } else if let Some(i) = self.boards[side].iter().position(|m| m.eid == eid) {
                        origins.push(TripleOrigin::Board { position: i });
                        parts.push(self.boards[side].remove(i));
                    }
                }
            }
            let golden = self.merge_golden(side, card, &parts);
            // Effects scheduled against a merged part (Incubation's doubling) follow the
            // golden minion.
            for s in self.g.players[p].scheduled.iter_mut() {
                if parts.iter().any(|x| x.eid == s.target) {
                    s.target = golden.eid;
                }
            }
            // Asher the Haberdasher's hats and Dancin' Deryl's follow it too.
            for h in self.g.players[p].hats.iter_mut() {
                if parts.iter().any(|x| x.eid == *h) {
                    *h = golden.eid;
                }
            }
            let hats = crate::cardid!("TB_BaconShop_HP_042");
            for h in self.g.players[p]
                .powers
                .iter_mut()
                .filter(|h| h.card == hats)
            {
                for v in h.values.iter_mut() {
                    if parts.iter().any(|x| x.eid as i32 == *v) {
                        *v = golden.eid as i32;
                    }
                }
            }
            let name = golden.name();
            self.g.log(|| format!("p{p} triples into golden {name}"));
            if self.g.recruit_trace.as_ref().is_some_and(|t| t.player == p) {
                self.g.record_recruit(p, RecruitEvent::Triple {
                    parts: parts
                        .iter()
                        .zip(origins.iter())
                        .map(|(minion, origin)| TriplePart {
                            minion: minion.clone(),
                            origin: *origin,
                        })
                        .collect(),
                    golden: golden.eid,
                    golden_minion: golden.clone(),
                });
            }
            // No hand-size protection: with a full hand the golden card is lost.
            self.add_to_hand(side, Item::Minion(golden));
        }
    }

    fn merge_golden(&mut self, side: Side, card: CardId, parts: &[Minion]) -> Minion {
        let d = db();
        let base = d.get(card);
        let gcard = d.golden_of(card);
        let mut g = self.new_minion(side, gcard);
        let (mut ea, mut eh) = (0i64, 0i64);
        // What the parts had "this turn" / "until next turn": the Golden inherits it too and loses
        // it when it would have ended (a triple drops nothing).
        let (mut ta, mut th, mut tkw) = (0i32, 0i32, Kw::NONE);
        let mut copies = 0u8;
        let mut origins: Vec<(CardId, u8)> = vec![];
        for m in parts {
            // A golden part (Elemental of Surprise merges) keeps only its gains above its own
            // golden base.
            let pb = d.get(m.card);
            // Golden base + every part's extra stats, losses included.
            ea += m.atk as i64 - pb.atk as i64 - m.pbonus_atk as i64 - m.temp_atk as i64;
            eh += m.max_hp as i64 - pb.hp as i64 - m.pbonus_hp as i64 - m.temp_hp as i64;
            copies += m.pool_copies;
            m.visit_pool_parts(|c, n| {
                if let Some(part) = origins.iter_mut().find(|part| part.0 == c) {
                    part.1 += n as u8;
                } else {
                    origins.push((c, n as u8));
                }
            });
            g.gems = g.gems.saturating_add(m.gems);
            g.gem_atk = g.gem_atk.saturating_add(m.gem_atk);
            g.gem_hp = g.gem_hp.saturating_add(m.gem_hp);
            g.blood_gems.extend_from_slice(&m.blood_gems);
            g.kw.set(Kw(m.kw.0 & !m.temp_kw.0 & !base.kw.0));
            g.ever_kw
                .set(Kw((m.ever_kw.0 | m.kw.0) & Kw::EVER_TRACKED.0));
            ta = ta.saturating_add(m.temp_atk);
            th = th.saturating_add(m.temp_hp);
            tkw.set(m.temp_kw);
            let attached_base = g.attached.len().min(u16::MAX as usize) as u16;
            g.extend_attachments_from(m);
            for r in &m.fading_reflections {
                let mut r = r.clone();
                r.attachment_before = attached_base.saturating_add(r.attachment_before);
                g.fading_reflections.push(r);
            }
            g.bonus_kw.set(m.bonus_kw);
            g.gained_dr.extend(m.gained_dr.iter().copied());
            g.temp_dr.extend(m.temp_dr.iter().copied());
            g.summon_dr.extend(m.summon_dr.iter().copied());
            g.gained_rally.extend(m.gained_rally.iter().copied());
            g.temp_dr_until = g.temp_dr_until.max(m.temp_dr_until);
            // Dark Gift state outside `attached` and the stat sums (all gifts of the parts stack):
            // Steady Growth stage / Replication counters, Toreth's 3-hit shield, Amalgamation's
            // all-types.
            g.gift_data = g.gift_data.max(m.gift_data);
            g.shield_max = g.shield_max.max(m.shield_max);
            if m.races == Races::ALL {
                g.races = Races::ALL;
            }
        }
        let ea = ea.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let eh = eh.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        g.add_stats(ea, eh);
        // Retail carries the enchantments of every part onto the golden minion, one entity
        // each, and never emits an anonymous merge row (capture: 5 games, 36 triples). The
        // recorded mods of the parts are those enchantments, so copying them keeps the
        // provenance the hover list needs. mods is presentation-only: no rule reads it, so
        // this cannot change the stats computed above.
        g.mods.extend(parts.iter().flat_map(|m| m.mods.iter().cloned()));
        let (old_a, old_h) = (g.atk, g.max_hp);
        g.add_stats(ta, th);
        g.temp_atk = g.atk.saturating_sub(old_a);
        g.temp_hp = g.max_hp.saturating_sub(old_h);
        // Temporary only where no part (nor the card) has the keyword for good.
        let tkw = Kw(tkw.0 & !g.kw.0);
        g.kw.set(tkw);
        g.temp_kw = tkw;
        // A fresh golden has a full shield, including a multi-hit one carried over from a part
        // (the new instance starts at 1 hit when its card has Divine Shield).
        if g.has(Kw::DIVINE_SHIELD) {
            g.shield_hits = g.shield_max.max(1);
        }
        g.pool_copies = copies;
        if origins.iter().any(|part| part.0 != card) {
            g.pool_parts = origins;
        }
        g.triple_reward = true;
        // "Improve this" growth of the parts adds up on the Golden (`flag::IMPROVES`).
        if script(gcard).is_some_and(|s| s.has_flag(flag::IMPROVES)) {
            g.counter = parts.iter().fold(0i32, |n, m| n.saturating_add(m.counter));
        }
        // A triple of a Mission minion can complete its Mission again: a finished part starts
        // over, unfinished partial progress is kept.
        if g.mission_done || parts.iter().any(|m| m.mission_done) {
            g.mission_progress = 0;
        } else {
            g.mission_progress = parts.iter().map(|m| m.mission_progress).max().unwrap_or(0);
        }
        g.mission_done = false;
        if crate::content::starcraft::is_zerg(gcard) && parts.iter().any(|m| m.counter < 0) {
            g.counter = -1;
        }
        if let Some(f) = script(gcard).and_then(|s| s.on_merge) {
            f(&mut g, parts);
        }
        g
    }

    // ------------------------------------------------------------------ spells

    pub fn spell_buff(&mut self, me: Me, target: EntityId, atk: i32, hp: i32) {
        let (a, h) = self.spell_stats_extra(me);
        self.buff(target, atk.saturating_add(a), hp.saturating_add(h));
    }

    /// The extra stats this cast of a spell gives.
    pub fn spell_stats_extra(&self, me: Me) -> (i32, i32) {
        let (ea, eh) = if crate::content::is_tavern_spell_instance(me.card, me.data) {
            self.spell_extra(me.side)
        } else {
            (0, 0)
        };
        // Squirky: the chosen hand Tavern spell gives extra stats on this cast.
        let (ba, bh) = if self.cast_hid != 0 {
            self.hand_spell_bonus(me.side, self.cast_hid)
        } else {
            (0, 0)
        };
        (ea.saturating_add(ba), eh.saturating_add(bh))
    }

    /// Extra stats a specific hand spell gives on its cast (Squirky).
    pub fn hand_spell_bonus(&self, side: Side, hid: EntityId) -> (i32, i32) {
        self.player_ref(side)
            .and_then(|p| p.hand_spell_bonus.iter().find(|x| x.0 == hid).copied())
            .map(|x| (x.1, x.2))
            .unwrap_or((0, 0))
    }

    /// "Choose a Tavern spell in your hand that gives stats. It gives an extra +X/+X"
    /// (BG37_862 Squirky): mark the hand card, consumed by its next cast.
    pub fn boost_hand_spell(&mut self, side: Side, hid: EntityId, atk: i32, hp: i32) {
        let Some(p) = self.player(side) else { return };
        match p.hand_spell_bonus.iter_mut().find(|x| x.0 == hid) {
            Some(x) => {
                x.1 = x.1.saturating_add(atk);
                x.2 = x.2.saturating_add(hp);
            }
            None => p.hand_spell_bonus.push((hid, atk, hp)),
        }
    }

    /// Temporary Deathrattle until the owner's next turn (BG37_321 "Copy its Deathrattle").
    pub fn give_temp_deathrattle(&mut self, eid: EntityId, card: CardId) {
        let until = self.g.turn.saturating_add(1);
        if let Some(m) = self.minion_mut(eid) {
            if !m.temp_dr.contains(&card) {
                m.temp_dr.push(card);
            }
            m.temp_dr_until = m.temp_dr_until.max(until);
        }
    }

    /// Expire temporary Deathrattles at the start of `side`'s turn (called by `flow`).
    pub fn expire_temp_deathrattles(&mut self, side: Side, turn: u32) {
        for m in self.boards[side].iter_mut() {
            if !m.temp_dr.is_empty() && m.temp_dr_until <= turn {
                m.temp_dr.clear();
                m.temp_dr_until = 0;
            }
            m.summon_dr.retain(|dr| dr.until == 0 || dr.until > turn);
            m.fading_reflections
                .retain(|dr| dr.until == 0 || dr.until > turn);
        }
    }

    /// "Your <type> have +a/+h this game (wherever they are)" (Goldrinn's Blessing /
    /// Elder Moonbeast). Re-syncs every instance through `bump_player_stat`.
    pub fn bump_race_bonus(&mut self, side: Side, race: Races, atk: i32, hp: i32) {
        if race.is_none() {
            return;
        }
        self.bump_player_stat(side, |st| {
            if let Some(x) = st.race_bonus.iter_mut().find(|x| x.0 == race.0) {
                x.1 = x.1.saturating_add(atk);
                x.2 = x.2.saturating_add(hp);
            } else {
                st.race_bonus.push((race.0, atk, hp));
            }
        });
    }

    /// "Minions in the Tavern from Tier N and below have +a/+h this game" (BG35_152).
    pub fn buff_tavern_tier(&mut self, side: Side, max_tier: u8, atk: i32, hp: i32) {
        self.bump_player_stat(side, |st| {
            st.tavern_tier_max = st.tavern_tier_max.max(max_tier);
            st.tavern_tier_atk = st.tavern_tier_atk.saturating_add(atk);
            st.tavern_tier_hp = st.tavern_tier_hp.saturating_add(hp);
        });
    }

    /// Append `n` random Bounty spells at `price` to the Tavern (SYS-BOUNTY:
    /// BG37_232 Ruthless Pursuer, BG37_Giant_233 Looter).
    pub fn append_bounty_slots(&mut self, side: Side, n: usize, price: i32) {
        let Some(p) = self.owner[side] else { return };
        const BOUNTIES: [&str; 5] = ["BG33_811", "BG33_812", "BG33_813", "BG33_814", "BG33_815"];
        for _ in 0..n {
            let id = BOUNTIES[self.g.rng.below(BOUNTIES.len())];
            let card = db().id(id);
            let sid = self.g.alloc_eid();
            let mut slot = crate::state::ShopSlot::new(sid, Item::spell(card));
            slot.price = Some(price);
            self.g.players[p].shop.push(slot);
        }
    }

    /// "Refresh the Tavern with N extra Bounties that cost (1)" (BG37_232).
    pub fn refresh_with_bounties(&mut self, side: Side, n: usize, price: i32) {
        self.refresh_shop(side);
        self.append_bounty_slots(side, n, price);
    }

    /// A Growing Ooze (BG36_305) was discarded: "If you discard this, give your minions and Deity
    /// +2/+1. Improve future Growing Oozes." Each Ooze discarded before adds the base again; the
    /// Oozes themselves stay 2/1.
    pub fn growing_ooze_discarded(&mut self, side: Side) {
        let k = 1 + self
            .state_ref(side)
            .map_or(0, |p| p.stats.growing_ooze_bonus.max(0));
        for t in self.friendly(side) {
            self.buff(t, 2 * k, k);
        }
        crate::content::buff_deity(self, side, 2 * k, k);
        if let Some(p) = self.player(side) {
            p.stats.growing_ooze_bonus += 1;
        }
    }

    /// Give a custom "Deathrattle: summon `n` copies of `card` (`golden`)" without an
    /// enchantment card id (BG26_055 Recurring Nightmare and its Timewarped twin).
    pub fn give_summon_deathrattle(&mut self, eid: EntityId, card: CardId, golden: bool, n: u8) {
        if let Some(m) = self.minion_mut(eid) {
            let card = if golden {
                db().golden_of(card)
            } else {
                card
            };
            m.summon_dr.push(crate::state::SummonDr {
                card,
                n: n.max(1),
                atk: 0,
                hp: 0,
                kw: Kw::NONE,
                until: 0,
            });
        }
    }

    /// Sell snapshot for `on_sell` scripts (the minion is already off the board): atk/hp/kw.
    pub fn last_sold(&self) -> Option<&Minion> {
        self.last_sold.as_ref()
    }

    /// Copy all Rally abilities of `source` onto `target` (BG34_Giant_601 Stoneshell).
    pub fn copy_rally_from(&mut self, target: EntityId, source: EntityId) {
        let Some(src) = self.minion(source) else { return };
        let cards: Vec<CardId> = std::iter::once(src.card)
            .chain(src.attached.iter().copied())
            .chain(src.gained_rally.iter().copied())
            .filter(|c| script(*c).is_some_and(|s| s.rally.is_some()))
            .collect();
        if let Some(dst) = self.minion_mut(target) {
            for c in cards {
                if !dst.gained_rally.contains(&c) {
                    dst.gained_rally.push(c);
                }
            }
        }
    }

    /// Fading Reflection (BG37_Giant_825e / BG37_Giant_825_Ge): full minion copy summoned
    /// when the host dies. A snapshot captured during combat skips the extra GlobalModifier
    /// bonus BobsBuddy adds for snapshots taken before combat.
    pub fn give_reflected_deathrattle(&mut self, eid: EntityId, template: Minion, copies: u8) {
        let until = self.g.turn.saturating_add(1);
        let captured_in_combat = self.combat;
        if let Some(m) = self.minion_mut(eid) {
            let attachment_before = m.attached.len().min(u16::MAX as usize) as u16;
            m.fading_reflections.push(crate::state::ReflectedDr {
                template: Box::new(template),
                copies: copies.max(1),
                until,
                captured_in_combat,
                attachment_before,
            });
        }
    }

    /// Temporary "Deathrattle: summon that minion" carrying the destroyed instance's
    /// stats/keywords until the owner's next turn (BG37_Giant_825 Graverobber).
    #[allow(clippy::too_many_arguments)]
    pub fn give_temp_summon_deathrattle(
        &mut self,
        eid: EntityId,
        card: CardId,
        n: u8,
        atk: i32,
        hp: i32,
        kw: Kw,
    ) {
        let until = self.g.turn.saturating_add(1);
        if let Some(m) = self.minion_mut(eid) {
            m.summon_dr.push(crate::state::SummonDr {
                card,
                n: n.max(1),
                atk,
                hp,
                kw,
                until,
            });
        }
    }

    /// "Get a random Chromadrake and trigger its Battlecry" (BG37_Giant_307 Traverser): run a
    /// card's Battlecry without it staying on the board.
    pub fn trigger_battlecry_of_card(&mut self, side: Side, card: CardId) {
        if self.board_full(side) {
            return;
        }
        let m = self.new_minion(side, card);
        let eid = m.eid;
        self.boards[side].push(m);
        self.trigger_battlecry_ext(side, eid);
        if let Some(pos) = self.boards[side].iter().position(|x| x.eid == eid) {
            let gone = self.boards[side].remove(pos);
            if !self.combat {
                self.g.pool.return_minion(&gone);
            }
        }
        self.check_triples(side);
        self.resolve_deaths();
    }

    /// "The next N Tavern spells this turn cost `amount` less" (BG34_Giant_008 Seer).
    pub fn arm_spell_discount(&mut self, side: Side, amount: i32, uses: i32) {
        if let Some(p) = self.player(side) {
            p.stats.spell_discount_amount = amount;
            p.stats.spell_discount_uses = uses.max(0);
        }
    }

    /// "The next Battlecry minion you buy costs (1) less" (BG37_009 Future Fighter).
    pub fn discount_next_battlecry(&mut self, side: Side, n: i32) {
        if let Some(p) = self.player(side) {
            p.next_battlecry_discount = p.next_battlecry_discount.saturating_add(n);
        }
    }

    /// Highest-Health living friendly minion (ties: leftmost), for SYS-EXCESS cards.
    pub fn highest_health_friendly(&self, side: Side) -> Option<EntityId> {
        self.boards[side]
            .iter()
            .filter(|m| m.alive())
            .max_by_key(|m| m.hp)
            .map(|m| m.eid)
    }

    /// "Refresh this" for an Activate minion (BG37_011 Scaled Sovereign).
    pub fn refresh_activations(&mut self, eid: EntityId) {
        if let Some(m) = self.minion_mut(eid) {
            m.activations = 0;
        }
    }

    /// "Your Tavern spells give an extra +a/+h": this-game bonuses plus board auras
    /// (Humon'gozz, Enchanted Sentinel incl. magnetized).
    pub fn spell_extra(&self, side: Side) -> (i32, i32) {
        // A ghost side has no owner seat, but the dead player's this-game bonuses still
        // apply to the warband it fights with (like `bump_player_stat`). Its trinkets do
        // not: a ghost has no trinkets in BobsBuddy's opponent input.
        let player = self.state_ref(side);
        let (mut a, mut h) = player
            .map(|p| (p.stats.spell_atk, p.stats.spell_hp))
            .unwrap_or((0, 0));
        static IDS: std::sync::OnceLock<(CardId, CardId, CardId, CardId)> =
            std::sync::OnceLock::new();
        let (gozz, sentinel, sentinel_g, lubber) = *IDS.get_or_init(|| {
            let s = db().id("BG35_341");
            (
                db().id("BG32_341"),
                s,
                db().golden_of(s),
                db().id("BG34_Giant_066"),
            )
        });
        for m in self.boards[side].iter().filter(|m| m.alive()) {
            // Timewarped Lubber (37.2): your Tavern spells give an extra +2/+2 (+4/+4).
            if db().normal_of(m.card) == lubber {
                let g = if m.golden { 2 } else { 1 };
                a = a.saturating_add(2 * g);
                h = h.saturating_add(2 * g);
            }
            if db().normal_of(m.card) == gozz {
                let g = if m.golden { 2 } else { 1 };
                a = a.saturating_add(g);
                h = h.saturating_add(2 * g);
            }
            // Enchanted Sentinel: on the board or Magnetized to a minion.
            for c in std::iter::once(m.card).chain(m.attached.iter().copied()) {
                if c == sentinel {
                    a = a.saturating_add(1);
                    h = h.saturating_add(1);
                } else if c == sentinel_g {
                    a = a.saturating_add(2);
                    h = h.saturating_add(2);
                }
            }
        }
        // Trinkets: Heart of the Forest (+1/+1, improved), Honeycomb Ring (+1/+1, improved
        // for the turn), Multilayered Shield (+1/+2 per different type, plus the base).
        if let Some(p) = self.owner[side].map(|pid| &self.g.players[pid])
            && p.trinket_effects().next().is_some()
        {
            static T: std::sync::OnceLock<[CardId; 3]> = std::sync::OnceLock::new();
            let [heart, honey, shield] = *T.get_or_init(|| {
                [
                    db().id("BG32_MagicItem_801t"),
                    db().id("BG36_MagicItem_371"),
                    db().id("BG36_MagicItem_373"),
                ]
            });
            // A Souvenir Stand copy is a trinket of its own: it is matched by its card (`base`) and
            // keeps its own level / turn count under its own id.
            for t in p.trinket_effects() {
                if t.base() == heart {
                    let k = self.card_level(side, t).saturating_add(1);
                    a = a.saturating_add(k);
                    h = h.saturating_add(k);
                } else if t.base() == honey {
                    let k = self.turn_data(side, t).saturating_add(1);
                    a = a.saturating_add(k);
                    h = h.saturating_add(k);
                } else if t.base() == shield {
                    let races: Vec<Races> = self.boards[side]
                        .iter()
                        .filter(|m| m.alive())
                        .map(|m| m.races)
                        .collect();
                    let k = 1 + crate::content::distinct_types_of(&races);
                    a = a.saturating_add(k);
                    h = h.saturating_add(2 * k);
                }
            }
        }
        (a, h)
    }

    /// Add `delta` to a minion's counter; in combat the warband copy keeps it too
    /// ("improve this permanently", damage dealt "(35 left!)"). Returns the new value.
    pub fn counter_perm(&mut self, side: Side, eid: EntityId, delta: i32) -> i32 {
        let combat = self.combat;
        let v = match self.minion_mut(eid) {
            Some(m) => {
                m.counter = m.counter.saturating_add(delta);
                m.counter
            }
            None => return 0,
        };
        if combat && let Some(m) = self.warband_minion_mut(side, eid) {
            m.counter = v;
        }
        v
    }

    /// The printed Mission goal of `card` (37.2: `mission=true`, goal = `script_data[0]`).
    pub fn mission_goal(&self, card: CardId) -> i32 {
        let d = db().get(db().normal_of(card));
        if !d.mission {
            return 0;
        }
        d.script_data.first().copied().unwrap_or(0).max(0)
    }

    /// The Mission goal of a minion, addressed either by `EntityId` (a board minion) or by
    /// `CardId` (a card / a `Shown`); 0 when it is not a Mission.
    pub fn mission_goal_of<T: MissionGoalArg>(&self, target: T) -> i32 {
        target
            .mission_card(self)
            .map(|card| self.mission_goal(card))
            .unwrap_or(0)
    }

    /// Advance a Mission and return true exactly when it completes (the reward fires once).
    /// Must be called only while the minion is on the board (scripts listen on it).
    pub fn mission_advance(&mut self, eid: EntityId, amount: i32) -> bool {
        let Some((side, _)) = self.locate(eid) else {
            return false;
        };
        let Some(card) = self.minion(eid).map(|m| m.card) else {
            return false;
        };
        let goal = self.mission_goal(card);
        let Some(m) = self.minion_mut(eid) else {
            return false;
        };
        if goal <= 0 || m.mission_done || amount <= 0 {
            return false;
        }
        m.mission_progress = m.mission_progress.saturating_add(amount);
        let done = m.mission_progress >= goal;
        if done {
            m.mission_progress = goal;
            m.mission_done = true;
        }
        let (progress, done_now) = (m.mission_progress, m.mission_done);
        // Combat runs on a copy: write the Mission state back to the real warband so a Mission
        // completed (or advanced) in combat keeps its progress after the fight.
        if self.combat
            && let Some(w) = self.warband_minion_mut(side, eid)
        {
            w.mission_progress = progress;
            w.mission_done = done_now;
        }
        done
    }

    /// Mission progress still needed (0 when done or not a Mission).
    pub fn mission_left(&self, eid: EntityId) -> i32 {
        let Some(m) = self.minion(eid) else {
            return 0;
        };
        let goal = self.mission_goal(m.card);
        (goal - m.mission_progress).max(0)
    }

    /// Cast a spell a card's text has YOU cast ("Cast Shiny Ring twice", "cast it again": no "this
    /// casts"). It is your spell -- it counts toward your spell counters, triggers "after you cast"
    /// and is multiplied by "your spells cast an extra time" effects -- but it is not played from
    /// hand.
    pub fn you_cast(&mut self, side: Side, card: CardId, data: i32, target: EntityId, opt: u8) {
        if self.combat
            && self.defer_tavern_casts > 0
            && crate::content::is_tavern_spell_instance(card, data)
        {
            self.deferred_tavern_casts.push((side, card, data, target, opt));
            return;
        }
        self.you_cast_now(side, card, data, target, opt);
    }

    fn you_cast_now(&mut self, side: Side, card: CardId, data: i32, target: EntityId, opt: u8) {
        let times = self.spell_cast_times(side, card, data, target, false);
        for _ in 0..times {
            self.cast_by_you = true;
            self.cast_spell(side, card, data, target, opt);
        }
    }

    /// Cast a spell for `side` (not paying; callers handle cost and hand removal).
    pub fn cast_spell(&mut self, side: Side, card: CardId, data: i32, target: EntityId, opt: u8) {
        self.guard(crate::guard::Site::Cast, u32::from(card.0));
        // A Boon of Beetles cast while its effect is pending doesn't happen, the effect's cast
        // included (the two a Magicfin Apprentice cast with Brann stayed set aside, 2 Beetles left
        // before and after) - as a hand play is refused (`Game::apply`).
        if script(card).is_some_and(|s| s.has_flag(flag::ONE_PENDING))
            && self
                .state_ref(side)
                .is_some_and(|p| p.effects.iter().any(|x| x.card == db().normal_of(card)))
        {
            let name = &db().get(card).name;
            let who = self.who(side);
            self.g
                .log(|| format!("{who}'s {name} isn't cast: its effect is already pending"));
            return;
        }
        let tavern = crate::content::is_tavern_spell_instance(card, data);
        if self.g.cfg.record_log {
            let name = &db().get(card).name;
            let who = self.who(side);
            let on = self.target_name(target);
            self.g.log(|| format!("{who} casts {name}{on}"));
        }
        // "You cast a spell" is a cast you make from hand, or one a card's text has you make ("cast
        // X": `you_cast`). A cast the text gives to the card itself ("this casts", "this plays") --
        // also when nested inside your cast -- resolves normally but neither counts toward spell
        // counters nor triggers "after you cast" (`effect_casts_count` makes every cast count).
        let hand = self.cast_from_hand && !self.in_cast;
        let yours = std::mem::take(&mut self.cast_by_you);
        let counts = hand || yours || self.g.cfg.effect_casts_count;
        let prev_cast = (self.in_cast, self.cast_from_hand, self.cast_on_friendly);
        self.in_cast = true;
        self.cast_from_hand = hand;
        self.cast_on_friendly = target != 0
            && self.boards[side]
                .iter()
                .any(|m| m.eid == target && m.alive());
        let cast = Event::SpellCast {
            side,
            card,
            target,
            tavern,
            data,
            opt,
        };
        // "Whenever you cast" acts before the spell's effect, "after you cast" after it
        // (Hooktail's +1 Attack is in before the spell reads stats).
        if counts {
            let prev = std::mem::replace(&mut self.spell_phase, 1);
            self.emit(cast.clone());
            self.spell_phase = prev;
        }
        // The card that made this cast: the outer spell for a nested cast, 0 when an effect
        // with no card on the board cast it (a start-of-turn hero power or reward).
        let caster = if hand {
            0
        } else {
            self.effect_actor.map_or(0, |origin| {
                if origin.source != 0 { origin.source } else { origin.caster }
            })
        };
        if let Some(player) = self.owner[side].filter(|&p| {
            !hand && !self.combat
                && self.g.recruit_trace.as_ref().is_some_and(|t| t.player == p)
        }) {
            self.g.record_recruit(player, RecruitEvent::SpellCast {
                card,
                caster,
                target,
                data,
            });
        }
        if let Some(s) = script(card)
            && let Some(fx) = s.spell
        {
            let observed = self.owner[side].filter(|&p| {
                hand && !self.combat
                    && self.g.recruit_trace.as_ref().is_some_and(|t| t.player == p)
            });
            let target_before = observed.and_then(|_| self.spell_target_stats(side, target));
            let card_before = observed.and_then(|_| self.find_any(target).map(|m| m.card));
            let attached_before = observed.is_some() && self.find_any(target)
                .is_some_and(|m| m.attached.contains(&card));
            let armor_before = observed.map(|p| self.g.players[p].armor);
            let me = Me {
                side,
                eid: 0,
                card,
                golden: false,
                opt,
                pos: 0,
                data,
            };
            let actor = if hand { self.cast_hid } else { 0 };
            self.with_effect_target(me, actor, target, false, |ctx| {
                if let Some(origin) = ctx.effect_actor.as_mut() {
                    origin.caster = caster;
                }
                fx(ctx, me, target);
            });
            if let Some(player) = observed {
                let (gained, attack, health) =
                    match (target_before, self.spell_target_stats(side, target)) {
                        (Some((before_kw, before_atk, before_hp)), Some((kw, atk, hp))) => (
                            Kw(kw.0 & !before_kw.0),
                            (before_atk != atk).then_some(atk),
                            (before_hp != hp).then_some(hp),
                        ),
                        _ => (Kw::NONE, None, None),
                    };
                let armor = self.g.players[player].armor;
                let applied_attachment = !attached_before && self.find_any(target)
                    .is_some_and(|m| m.attached.contains(&card));
                self.g.record_recruit(player, RecruitEvent::HandSpell(ResolvedHandSpell {
                    source: self.cast_hid,
                    card,
                    target,
                    gained,
                    attack,
                    health,
                    armor: (armor_before != Some(armor)).then_some(armor),
                    applied_attachment,
                    transformed: card_before.zip(self.find_any(target).map(|m| m.card))
                        .is_some_and(|(before, after)| before != after),
                }));
            }
        }
        if counts {
            let spellcraft = db().get(card).spellcraft_spell;
            self.bump_player_stat(side, |st| {
                st.spells_cast += 1;
                st.spells_cast_turn += 1;
                if spellcraft {
                    st.spellcraft_cast += 1;
                }
                if tavern {
                    st.tavern_spells_cast += 1;
                    st.tavern_spells_cast_turn += 1;
                    st.last_spell_cast = Some(card);
                    st.last_spell_cast_data = data;
                }
            });
            let prev = std::mem::replace(&mut self.spell_phase, 2);
            self.emit(cast);
            self.spell_phase = prev;
        }
        (self.in_cast, self.cast_from_hand, self.cast_on_friendly) = prev_cast;
        self.resolve_deaths();
    }

    fn spell_target_stats(&self, side: Side, eid: EntityId) -> Option<(Kw, i32, i32)> {
        if eid == 0 {
            return None;
        }
        let minion = self.minion(eid).or_else(|| {
            self.player_ref(side)?.shop.iter()
                .filter_map(|slot| slot.item.as_minion())
                .find(|minion| minion.eid == eid)
        })?;
        Some((minion.kw, minion.atk, minion.hp))
    }

    /// Once per physical card, while all extra casts share the same eligibility.
    pub fn use_physical_spell_allowance(&mut self, eid: EntityId) -> bool {
        if !self.cast_from_hand || self.cast_hid == 0 {
            return false;
        }
        if let Some(&(_, _, eligible)) = self
            .physical_spell_uses
            .iter()
            .find(|&&(source, hid, _)| source == eid && hid == self.cast_hid)
        {
            return eligible;
        }
        let eligible = self.minion_mut(eid).is_some_and(|m| {
            if m.counter > 0 {
                m.counter -= 1;
                true
            } else {
                false
            }
        });
        self.physical_spell_uses
            .push((eid, self.cast_hid, eligible));
        eligible
    }

    /// Current stats of one Blood Gem for `side` (base +1/+1 plus "this game" bonuses).
    pub fn gem_stats(&self, side: Side) -> (i32, i32) {
        let Some(p) = self.state_ref(side) else {
            return (1, 1);
        };
        let (mut a, mut h) = (
            p.stats.gem_atk.saturating_add(1),
            p.stats.gem_hp.saturating_add(1),
        );
        // Surveyor Portrait: Blood Gems played from your hand give an extra +6/+6. Only the
        // gem card itself: gems an effect plays while another hand spell resolves don't.
        let from_hand = self.cast_from_hand
            && self
                .cast_card
                .is_some_and(|c| db().get(c).id.starts_with("BG20_GEM"));
        for trinket in p.trinket_effects() {
            let (da, dh) = match db().get(trinket).id.as_str() {
                "BG30_MagicItem_988" => (2, 1),
                "BG30_MagicItem_988t" => (3, 3),
                "BG30_MagicItem_943" if from_hand => (6, 6),
                _ => (0, 0),
            };
            a = a.saturating_add(da);
            h = h.saturating_add(dh);
        }
        (a, h)
    }

    /// "Play a Blood Gem on" a minion (in combat this lasts for the combat only).
    pub fn play_gem(&mut self, side: Side, target: EntityId) {
        self.play_gem_with_kind(side, target, BloodGemKind::Basic);
    }

    /// 按原始变体记录血宝石。关键词效果仍由对应的法术脚本结算。
    pub(crate) fn play_gem_with_kind(&mut self, side: Side, target: EntityId, kind: BloodGemKind) {
        let (a, h) = self.gem_stats(side);
        self.apply_blood_gem(side, target, a, h, false, kind);
    }

    /// "Play a permanent Blood Gem on" a minion (combat gems also stick to the warband).
    pub fn play_gem_perm(&mut self, side: Side, target: EntityId) {
        let (a, h) = self.gem_stats(side);
        self.play_gem_sized(side, target, a, h, true);
    }

    /// Play one Blood Gem of the given size (Blood Gem Barrage's gem carries more than the
    /// usual stats).
    pub fn play_gem_sized(
        &mut self,
        side: Side,
        target: EntityId,
        a: i32,
        h: i32,
        permanent: bool,
    ) {
        self.apply_blood_gem(side, target, a, h, permanent, BloodGemKind::Basic);
    }

    fn apply_blood_gem(
        &mut self,
        side: Side,
        target: EntityId,
        a: i32,
        h: i32,
        permanent: bool,
        kind: BloodGemKind,
    ) {
        let record_log = self.g.cfg.record_log;
        let source = self.src;
        if permanent {
            self.buff_perm(side, target, a, h);
        } else {
            self.buff(target, a, h);
        }
        let combat = self.combat;
        let track = |m: &mut Minion| {
            m.gems = m.gems.saturating_add(1);
            m.gem_atk = m.gem_atk.saturating_add(a);
            m.gem_hp = m.gem_hp.saturating_add(h);
            if record_log {
                m.blood_gems.push(BloodGemRecord {
                    kind,
                    source,
                    original_target: m.eid,
                    atk: a,
                    hp: h,
                });
            }
        };
        if let Some(m) = self.find_any_mut(target) {
            track(m);
        }
        if combat
            && permanent
            && let Some(p) = self.owner[side]
            && let Some(m) = self.g.players[p].board.iter_mut().find(|m| m.eid == target)
        {
            track(m);
        }
        self.record_effect(EffectChange::BloodGem { target, atk: a, hp: h, permanent });
        self.emit(Event::GemPlayed { side, target });
    }

    // ------------------------------------------------------------------ pools & discover

    /// The minion whose effect is resolving (its normal card), if any. A minion's random and
    /// Discover minion generation never yields the minion's own card (Primalfin Lookout Discovers
    /// no Primalfin Lookout, a sold Tad gives no Tad). Spells, Hero Powers and trinkets have no
    /// such limit (Boundless Potential can Discover itself).
    pub fn generating_minion(&self) -> Option<CardId> {
        let d = db();
        self.src
            .filter(|c| d.get(*c).kind == CardKind::Minion)
            .map(|c| d.normal_of(c))
    }

    /// Random lobby minion (normal form) matching f. Generation does not consume the
    /// shared pool (a simulator assumption).
    /// Recruit draws are weighted by the copies left; a card with no copy left is picked
    /// uniformly among the matching cards (an extra copy). Combat draws follow BobsBuddy:
    /// every matching lobby card is equally likely and the shared pool is ignored. This
    /// only chooses the card: give_card takes the copy.
    pub fn random_minion(&mut self, f: impl Fn(&CardDef) -> bool) -> Option<CardId> {
        let d = db();
        let own = self.generating_minion();
        let f = |x: &CardDef| Some(x.cid) != own && f(x);
        let source = self.src;
        // Replay pin: the recorded card is reused while it still fits this draw condition
        // (the predicate carries the tribe and tier limits). The pin is consumed either way
        // so the following draws stay in recorded order; a miss falls back to a fresh draw.
        if !self.combat {
            let turn = self.g.turn;
            let idx = self.g.pins.iter().position(|p| {
                p.kind == PinKind::Random
                    && !p.consumed
                    && (p.turn == 0 || p.turn == turn)
                    && p.source == source
                    && p.out_minions.len() == 1
            });
            if let Some(i) = idx {
                self.g.pins[i].consumed = true;
                let card = self.g.pins[i].out_minions[0];
                if self.g.universe.contains(&card) && f(d.get(card)) {
                    self.g.record_pin(PinRecord {
                        kind: PinKind::Random,
                        source,
                        out_minions: vec![card],
                        ..PinRecord::default()
                    });
                    return Some(card);
                }
            }
        }
        // Two passes over the universe instead of collecting the candidates.
        let (mut total, mut count) = (0u64, 0usize);
        if self.combat {
            self.g.ensure_combat_universe();
        }
        if self.combat {
            for &c in &self.g.combat_universe {
                if f(d.get(c)) {
                    total += self.g.pool.get(c) as u64;
                    count += 1;
                }
            }
        } else {
            for &c in &self.g.universe {
                if f(d.get(c)) {
                    total += self.g.pool.get(c) as u64;
                    count += 1;
                }
            }
        }
        if count == 0 {
            return None;
        }
        // Combat random generation follows BobsBuddy: every card in the lobby pool is
        // equally likely and no shared-pool copy is spent (only recruit generation is
        // weighted by the copies left).
        let picked = if self.combat || total == 0 {
            let k = self.g.rng.below(count);
            if self.combat {
                self.g
                    .combat_universe
                    .iter()
                    .copied()
                    .filter(|c| f(d.get(*c)))
                    .nth(k)
            } else {
                self.g
                    .universe
                    .iter()
                    .copied()
                    .filter(|c| f(d.get(*c)))
                    .nth(k)
            }
        } else {
            let mut r = self.g.rng.next_u64() % total;
            let mut pick = None;
            for &c in &self.g.universe {
                if !f(d.get(c)) {
                    continue;
                }
                let n = self.g.pool.get(c) as u64;
                if r < n {
                    pick = Some(c);
                    break;
                }
                r -= n;
            }
            pick
        };
        if let Some(card) = picked {
            if !self.combat {
                self.g.record_pin(PinRecord {
                    kind: PinKind::Random,
                    source,
                    out_minions: vec![card],
                    ..PinRecord::default()
                });
            }
        }
        picked
    }

    /// A random lobby Tavern spell matching `f`, drawn by copies left (effects take copies too).
    /// With no copies left, uniform: the result is an extra copy.
    pub fn random_spell(&mut self, f: impl Fn(&CardDef) -> bool) -> Option<CardId> {
        // 完美形象可以从酒馆购买，但 34.2.2 起不能被随机生成或施放。
        let f = |d: &CardDef| d.cid != crate::cardid!("BG28_838") && f(d);
        let source = self.src;
        // Replay pin: reuse the recorded spell while it still fits this draw condition,
        // consuming the pin either way (see `random_minion`).
        if !self.combat {
            let turn = self.g.turn;
            let idx = self.g.pins.iter().position(|p| {
                p.kind == PinKind::Random
                    && !p.consumed
                    && (p.turn == 0 || p.turn == turn)
                    && p.source == source
                    && p.out_spells.len() == 1
            });
            if let Some(i) = idx {
                self.g.pins[i].consumed = true;
                let card = self.g.pins[i].out_spells[0];
                if self.g.spell_universe.contains(&card) && f(db().get(card)) {
                    self.g.record_pin(PinRecord {
                        kind: PinKind::Random,
                        source,
                        out_spells: vec![card],
                        ..PinRecord::default()
                    });
                    return Some(card);
                }
            }
        }
        let cands = self.spell_cands(|d| f(d));
        let picked = if let Some(&c) = self.weighted_distinct(cands.clone(), 1).first() {
            Some(c)
        } else {
            let all: Vec<CardId> = cands.into_iter().map(|x| x.0).collect();
            self.g.rng.pick(&all).copied()
        };
        if let Some(card) = picked {
            if !self.combat {
                self.g.record_pin(PinRecord {
                    kind: PinKind::Random,
                    source,
                    out_spells: vec![card],
                    ..PinRecord::default()
                });
            }
        }
        picked
    }

    /// 37.2.1：激流涌动可以生成到手牌，但不能被随机施放。
    pub(crate) fn random_castable_spell(&mut self, tier: u8) -> Option<CardId> {
        self.random_spell(|d| d.tier <= tier && d.cid != crate::cardid!("BG37_901"))
    }

    /// A Tavern spell for a Tavern slot: strictly by copies left (none left = no spell).
    pub fn draw_pool_spell(&mut self, f: impl Fn(&CardDef) -> bool) -> Option<CardId> {
        // Replay pin: a scripted Tavern spell replaces the ordinary draw (see `pins`).
        if let Some(card) = self.g.spell_script.as_mut().and_then(|q| q.pop_front()) {
            return Some(card);
        }
        // Bob-blehead also keeps Tier 1-2 spells out of the Tavern.
        let floor = self.tavern_tier_floor(0);
        let cands = self.spell_cands(|d| d.tier >= floor && f(d));
        self.weighted_distinct(cands, 1).first().copied()
    }

    fn spell_cands(&self, f: impl Fn(&CardDef) -> bool) -> Vec<(CardId, u64)> {
        let d = db();
        let mut cands: Vec<(CardId, u64)> = self
            .g
            .spell_universe
            .iter()
            .copied()
            .filter(|c| f(d.get(*c)))
            .map(|c| {
                let t = d.get(c).tier as usize;
                // Tier 7 spells (Tier 7 Taverns only) have as many copies as Tier 6 ones (no count
                // is published).
                let n = if (1..=7).contains(&t) {
                    self.g.cfg.spell_copies_by_tier[t.min(6) - 1] as u64
                } else {
                    0
                };
                (c, n)
            })
            .collect();
        // One pass over Taverns and hands (as `Game::spell_copies_left`).
        for p in &self.g.players {
            let items = p
                .shop
                .iter()
                .map(|s| &s.item)
                .chain(p.hand.iter().map(|h| &h.item));
            for it in items {
                if let Item::Spell { card, .. } = it
                    && let Some(x) = cands.iter_mut().find(|x| x.0 == *card)
                {
                    x.1 = x.1.saturating_sub(1);
                }
            }
        }
        cands
    }

    /// Up to `n` distinct cards drawn by weight without replacement (zero weights never).
    pub fn weighted_distinct(&mut self, cands: Vec<(CardId, u64)>, n: usize) -> Vec<CardId> {
        let mut cands: Vec<(CardId, u64)> = cands.into_iter().filter(|x| x.1 > 0).collect();
        let mut out = vec![];
        while out.len() < n && !cands.is_empty() {
            let total: u64 = cands.iter().map(|x| x.1).sum();
            let mut r = self.g.rng.next_u64() % total;
            let mut i = 0;
            while r >= cands[i].1 {
                r -= cands[i].1;
                i += 1;
            }
            out.push(cands.swap_remove(i).0);
        }
        out
    }

    /// Offer a Discover of up to `n` distinct lobby minions matching `f` (taken from the
    /// pool when chosen).
    /// Discover minions matching `f` from the pool: options are drawn by copies left, distinct;
    /// fewer kinds left = fewer options; none = no Discover.
    pub fn discover_minion(
        &mut self,
        side: Side,
        source: CardId,
        n: usize,
        f: impl Fn(&CardDef) -> bool,
    ) {
        // Replay pin: offer exactly the recorded options while they are still in the pool
        // (recruit phase only; combat discovers are re-rolled freely).
        let owner = self.owner[side];
        let pinned = if !self.combat {
            self.g
                .take_pin(PinKind::Discover, |p| p.player == owner && p.source == Some(source))
                .map(|p| p.out_minions)
                .unwrap_or_default()
        } else {
            vec![]
        };
        let options = self.minion_options_pinned(side, n, f, &pinned);
        self.offer_discover(side, source, options);
    }

    pub fn minion_options(
        &mut self,
        side: Side,
        n: usize,
        f: impl Fn(&CardDef) -> bool,
    ) -> Vec<Item> {
        self.minion_options_pinned(side, n, f, &[])
    }

    /// `minion_options` with replay pins: the recorded cards come first (those still in
    /// the pool), any missing slot is filled by the ordinary weighted draw.
    pub fn minion_options_pinned(
        &mut self,
        side: Side,
        n: usize,
        f: impl Fn(&CardDef) -> bool,
        pinned: &[CardId],
    ) -> Vec<Item> {
        let d = db();
        let own = self.generating_minion();
        let f = |x: &CardDef| Some(x.cid) != own && f(x);
        let cands: Vec<(CardId, u64)> = self
            .g
            .universe
            .iter()
            .copied()
            .filter(|c| f(d.get(*c)))
            .map(|c| (c, self.g.pool.get(c) as u64))
            .collect();
        let mut picks: Vec<CardId> = vec![];
        for c in pinned.iter().copied() {
            // Recorded cards, kept in recorded order, distinct, only those still in the pool.
            if !picks.contains(&c)
                && cands.iter().any(|x| x.0 == c && x.1 > 0)
                && f(d.get(c))
            {
                picks.push(c);
            }
        }
        if picks.len() < n {
            let rest: Vec<(CardId, u64)> = cands
                .iter()
                .copied()
                .filter(|x| x.1 > 0 && !picks.contains(&x.0))
                .collect();
            picks.extend(self.weighted_distinct(rest, n - picks.len()));
        }
        picks.into_iter().map(|card| Item::Minion(self.new_minion(side, card))).collect()
    }

    /// Discover a Tier 7 minion (`n` options) from the pool.
    pub fn discover_tier7(&mut self, side: Side, source: CardId, n: usize) {
        self.discover_minion(side, source, n, |d| d.pools.tier7);
    }

    pub fn discover_spell(
        &mut self,
        side: Side,
        source: CardId,
        n: usize,
        f: impl Fn(&CardDef) -> bool,
    ) {
        // By copies left; spells with none left only fill missing options.
        // Replay pin: the recorded spells come first (recruit phase only).
        let owner = self.owner[side];
        let mut picks: Vec<CardId> = if !self.combat {
            self.g
                .take_pin(PinKind::Discover, |p| p.player == owner && p.source == Some(source))
                .map(|p| p.out_spells)
                .unwrap_or_default()
        } else {
            vec![]
        };
        let cands = self.spell_cands(f);
        picks.retain(|c| cands.iter().any(|x| x.0 == *c && x.1 > 0));
        picks.truncate(n);
        let rest: Vec<CardId> = cands
            .into_iter()
            .map(|x| x.0)
            .filter(|c| !picks.contains(c))
            .collect();
        if picks.len() < n {
            for i in self.g.rng.sample_indices(rest.len(), n - picks.len()) {
                picks.push(rest[i]);
            }
        }
        let options = picks.into_iter().map(Item::spell).collect();
        self.offer_discover(side, source, options);
    }

    /// Present a Discover choice (auto-picked at random in combat).
    pub fn offer_discover(&mut self, side: Side, source: CardId, options: Vec<Item>) {
        self.guard(crate::guard::Site::Discover, u32::from(source.0));
        if options.is_empty() {
            return;
        }
        // Trace: log the offer for the replay. Recruit-phase offers only; combat picks
        // are re-rolled freely on a replayed line.
        if !self.combat {
            let mut out_minions = vec![];
            let mut out_spells = vec![];
            for item in &options {
                match item {
                    Item::Minion(_) => out_minions.push(item.card()),
                    Item::Spell { .. } => out_spells.push(item.card()),
                }
            }
            self.g.record_pin(PinRecord {
                kind: PinKind::Discover,
                player: self.owner[side],
                source: Some(source),
                out_minions,
                out_spells,
                ..PinRecord::default()
            });
        }
        // A Battlecry triggered by another effect (Kelp Keeper, Snicker-snack, Young Murk-Eye...)
        // can't ask, in the recruit phase either: the pick is random and taken like the player's
        // pick.
        if self.triggered_battlecries > 0 && !self.combat {
            let i = self.g.rng.below(options.len());
            let item = options.into_iter().nth(i).unwrap();
            self.take_discover_pick(side, source, item);
            return;
        }
        if self.combat {
            let i = self.g.rng.below(options.len());
            let item = options.into_iter().nth(i).unwrap();
            let item = match script(source).and_then(|s| s.discover_pick) {
                Some(f) => match f(self, side, source, item) {
                    Some(item) => item,
                    None => return,
                },
                None => item,
            };
            let Some(item) = crate::content::consume_discover_choice(self, side, source, item)
            else {
                return;
            };
            let mut item = item;
            // The pick takes a pool copy when one is left, like the recruit-phase pick.
            if let Item::Minion(m) = &mut item {
                self.take_pool_copy(m);
            }
            let card = item.card();
            let data = if let Item::Spell { data, .. } = &item {
                *data
            } else {
                0
            };
            let hid = self.add_to_hand(side, item);
            let promised = hid.or(self.queued).unwrap_or(0);
            self.emit(Event::Discovered {
                side,
                card,
                hid: promised,
            });
            crate::content::after_discover(self, side, source, card, hid, data);
            return;
        }
        if let Some(p) = self.player(side) {
            p.pending.push(Pending::Discover { source, options });
        }
    }

    // ------------------------------------------------------------------ targets

    pub fn legal_targets(&self, side: Side, spec: TargetSpec, source: EntityId) -> Vec<EntityId> {
        let b = &self.boards[side];
        match spec {
            TargetSpec::None => vec![],
            TargetSpec::Friendly => b.iter().map(|m| m.eid).collect(),
            TargetSpec::FriendlyOther => b
                .iter()
                .filter(|m| m.eid != source)
                .map(|m| m.eid)
                .collect(),
            TargetSpec::FriendlyRace(r) => b.iter().filter(|m| m.is(r)).map(|m| m.eid).collect(),
            TargetSpec::FriendlyRaceOther(r) => b
                .iter()
                .filter(|m| m.is(r) && m.eid != source)
                .map(|m| m.eid)
                .collect(),
            TargetSpec::FriendlyNonGoldenMaxTier(t) => b
                .iter()
                .filter(|m| !m.golden && m.tier <= t && db().get(m.card).golden.is_some())
                .map(|m| m.eid)
                .collect(),
            TargetSpec::FriendlyEligiblePirate => b
                .iter()
                .filter(|m| {
                    m.eid != source
                        && m.is(Races::PIRATE)
                        && !m.golden
                        && m.tier <= 4
                        && db().get(m.card).golden.is_some()
                })
                .map(|m| m.eid)
                .collect(),
            TargetSpec::Tavern => self.tavern_minions(side),
            TargetSpec::TavernCard => self
                .player_ref(side)
                .map(|p| {
                    p.shop
                        .iter()
                        .filter(|s| s.item.as_minion().is_none_or(|m| !m.golden))
                        .map(|s| s.sid)
                        .collect()
                })
                .unwrap_or_default(),
            TargetSpec::TavernAny => self
                .player_ref(side)
                .map(|p| p.shop.iter().map(|s| s.sid).collect())
                .unwrap_or_default(),
            TargetSpec::FriendlyOrTavernAny => {
                let mut v: Vec<EntityId> = b.iter().map(|m| m.eid).collect();
                if let Some(p) = self.player_ref(side) {
                    v.extend(p.shop.iter().map(|s| s.sid));
                }
                v
            }
            TargetSpec::FriendlyRallyTriggerable => b
                .iter()
                .filter(|m| {
                    crate::script::minion_has(m, crate::script::Hook::Rally)
                        && !crate::script::rally_untriggerable(m.card)
                        && m.eid != source
                })
                .map(|m| m.eid)
                .collect(),
            TargetSpec::FriendlyHas(h) => b
                .iter()
                .filter(|m| crate::script::minion_has(m, h) && m.eid != source)
                .map(|m| m.eid)
                .collect(),
            // Locked cards can't be chosen (to discard) either. The hand card to discard (the only
            // use of this spec).
            TargetSpec::Hand => self
                .player_ref(side)
                .map(|p| {
                    p.hand
                        .iter()
                        .filter(|h| crate::recruit::discardable(h))
                        .map(|h| h.hid)
                        .collect()
                })
                .unwrap_or_default(),
            TargetSpec::HandMinion => self
                .player_ref(side)
                .map(|p| {
                    p.hand
                        .iter()
                        .filter(|h| h.item.as_minion().is_some())
                        .map(|h| h.hid)
                        .collect()
                })
                .unwrap_or_default(),
            TargetSpec::HandStatSpell => self
                .player_ref(side)
                .map(|p| {
                    p.hand
                        .iter()
                        .filter(|h| match &h.item {
                            Item::Spell { card, data } => {
                                crate::content::is_tavern_spell_instance(*card, *data)
                                    && crate::script::is_stat_spell(*card)
                            }
                            Item::Minion(_) => false,
                        })
                        .map(|h| h.hid)
                        .collect()
                })
                .unwrap_or_default(),
            TargetSpec::FriendlyOrTavern => {
                let mut v: Vec<EntityId> = b.iter().map(|m| m.eid).collect();
                v.extend(self.tavern_minions(side));
                v
            }
            TargetSpec::AnyNonGolden => {
                self.any_where(side, |m| !m.golden && db().get(m.card).golden.is_some())
            }
            TargetSpec::AnyMaxTier(t) => self.any_where(side, |m| m.tier <= t),
            TargetSpec::AnyOther => self.any_where(side, |m| m.eid != source),
            TargetSpec::AnyRace(r) => self.any_where(side, |m| m.is(r)),
            TargetSpec::AnyRaceOther(r) => self.any_where(side, |m| m.is(r) && m.eid != source),
            TargetSpec::AnyTyped => self.any_where(side, |m| !m.races.is_none()),
            TargetSpec::AnyNoDivineShield => self.any_where(side, |m| !m.has(Kw::DIVINE_SHIELD)),
            TargetSpec::BuddyNonGolden => self.any_where(side, |m| {
                m.eid != source && crate::script::gildable_buddy(m)
            }),
        }
    }

    /// The item with the largest key; ties are broken at random ("highest / lowest X" picks
    /// randomly among equals unless the text says left- / right-most).
    pub fn pick_max<T: Copy>(&mut self, items: impl IntoIterator<Item = (T, i64)>) -> Option<T> {
        let items: Vec<(T, i64)> = items.into_iter().collect();
        let best = items.iter().map(|x| x.1).max()?;
        let ties: Vec<T> = items.iter().filter(|x| x.1 == best).map(|x| x.0).collect();
        self.g.rng.pick(&ties).copied()
    }

    /// Friendly board and Tavern minions matching `f`.
    fn any_where(&self, side: Side, f: impl Fn(&Minion) -> bool) -> Vec<EntityId> {
        let mut v: Vec<EntityId> = self.boards[side]
            .iter()
            .filter(|m| f(m))
            .map(|m| m.eid)
            .collect();
        v.extend(
            self.tavern_minions(side)
                .into_iter()
                .filter(|e| self.find_any(*e).is_some_and(&f)),
        );
        v
    }

    pub fn tavern_minions(&self, side: Side) -> Vec<EntityId> {
        match self.player_ref(side) {
            Some(p) if !self.combat => p
                .shop
                .iter()
                .filter(|s| matches!(s.item, Item::Minion(_)))
                .map(|s| s.sid)
                .collect(),
            _ => vec![],
        }
    }

    // ------------------------------------------------------------------ battlecries

    /// Fix the multiplier once for a minion's complete Battlecry play/trigger. A composite
    /// minion's sources share War Drum's consumed allowance instead of spending it per part.
    pub fn battlecry_play_multiplier(&mut self, side: Side, eid: EntityId) -> u32 {
        let Some(m) = self.minion(eid) else { return 1 };
        let card = m.card;
        let dragon = m.is(Races::DRAGON);
        let attached = m.attached.clone();
        self.guard(crate::guard::Site::Battlecry, u32::from(card.0));
        let mut mult = self.battlecry_mult(side);
        let has_bc = std::iter::once(card)
            .chain(attached.iter().copied())
            .any(|c| script(c).is_some_and(|s| crate::script::Hook::Battlecry.in_script(s)));
        if has_bc
            && let Some(p) = self.player_ref(side)
            && p.trinket_effects().next().is_some()
        {
            if dragon {
                mult += p.trinket_count(crate::cardid!("BG36_MagicItem_215"));
            }
            let drum = crate::cardid!("BG32_MagicItem_416");
            let drums: Vec<CardId> = p
                .trinket_effects()
                .filter(|t| t.base() == drum && self.turn_data(side, *t) == 0)
                .collect();
            for drum in drums {
                self.add_turn_data(side, drum, 1);
                mult += 2;
            }
        }
        mult
    }

    /// Execute just one source, without selecting targets or consuming multipliers again.
    pub fn trigger_battlecry_part(
        &mut self,
        side: Side,
        eid: EntityId,
        card: CardId,
        target: EntityId,
        opt: u8,
        mult: u32,
    ) {
        self.with_deferred_triples(|ctx| {
            ctx.trigger_battlecry_part_inner(side, eid, card, target, opt, mult)
        });
    }

    fn trigger_battlecry_part_inner(
        &mut self,
        side: Side,
        eid: EntityId,
        card: CardId,
        target: EntityId,
        opt: u8,
        mult: u32,
    ) {
        let Some(s) = script(card) else { return };
        let Some(bc) = s.battlecry else { return };
        let golden = self
            .minion(eid)
            .filter(|m| m.card == card)
            .map_or_else(|| db().get(card).is_golden(), |m| m.golden);
        let times = if s.choose_one { 1 } else { mult };
        for _ in 0..times {
            let me = Me {
                side,
                eid,
                card,
                golden,
                opt,
                pos: 0,
                data: 0,
            };
            self.with_effect_actor(me, eid, |ctx| bc(ctx, me, target));
            if s.choose_one {
                continue;
            }
            self.bump_player_stat(side, |st| {
                st.battlecries_triggered += 1;
                st.battlecries_turn += 1;
            });
            self.emit(Event::BattlecryTriggered { side, eid });
        }
        self.resolve_deaths();
    }

    /// Trigger all Battlecries from an effect. Attached targeted sources automatically
    /// select their own legal targets. Playing from hand uses the explicit source queue.
    pub fn trigger_battlecry(&mut self, side: Side, eid: EntityId, target: EntityId, opt: u8) {
        self.with_deferred_triples(|ctx| ctx.trigger_battlecry_inner(side, eid, target, opt));
    }

    fn trigger_battlecry_inner(&mut self, side: Side, eid: EntityId, target: EntityId, opt: u8) {
        let Some(m) = self.minion(eid) else { return };
        let native = m.card;
        let cards: Vec<CardId> = std::iter::once(native)
            .chain(m.attached.iter().copied())
            .collect();
        let mult = self.battlecry_play_multiplier(side, eid);
        for card in cards {
            let Some(s) = script(card) else { continue };
            if s.battlecry.is_none() {
                continue;
            }
            let target = if card != native && s.battlecry_target != TargetSpec::None {
                let options = self.legal_targets(side, s.battlecry_target, eid);
                self.g.rng.pick(&options).copied().unwrap_or(0)
            } else {
                target
            };
            self.trigger_battlecry_part(side, eid, card, target, opt, mult);
        }
    }

    // ------------------------------------------------------------------ event dispatch

    /// Keep guard diagnostics even with logging disabled. Combat truncation is counted
    /// by the combat result path; a recruit context is counted only on its first cutoff.
    fn mark_truncated(&mut self) {
        if !self.truncated && !self.combat {
            self.g.truncated_recruit_contexts = self.g.truncated_recruit_contexts.saturating_add(1);
        }
        self.truncated = true;
    }

    /// Dispatch an event to listening scripts: event side first, then the other side; per
    /// side hero power, trinkets, board minions left to right (host then attached), then
    /// hand cards that listen in hand. The cross-source order is a simulator convention
    /// (the server's full order is unpublished).
    pub fn emit(&mut self, e: Event) {
        if self.depth >= self.g.cfg.max_effect_depth {
            self.mark_truncated();
            return;
        }
        if self.defer_hits && matches!(e, Event::Damaged { .. } | Event::ShieldLost { .. }) {
            self.deferred.push(e);
            return;
        }
        if self.combat {
            let c = &mut self.cstats;
            let counter = match &e {
                Event::Attacks { side, .. } => Some(&mut c[*side].attacks),
                Event::ShieldLost { side, .. } => Some(&mut c[*side].shields_lost),
                Event::Died { side, .. } => Some(&mut c[*side].deaths),
                Event::DeathrattleTriggered { side, .. } => Some(&mut c[*side].deathrattles),
                Event::Summoned { side, .. } => Some(&mut c[*side].summons),
                Event::Reborn { side, .. } => Some(&mut c[*side].reborns),
                _ => None,
            };
            if let Some(x) = counter {
                *x = x.saturating_add(1);
            }
        }
        let reg = crate::script::registry();
        if reg.any_listens & e.kind() == 0 {
            // No card in the whole content set listens to this event kind.
            return;
        }
        self.guard(crate::guard::Site::Event, e.kind());
        self.depth += 1;
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        let outer_seq = self.emit_seq;
        let bit = e.kind();
        let first = e.side();
        let summon = match &e {
            Event::Summoned { side, eid } if self.combat => Some((*side, *eid)),
            _ => None,
        };
        let mut multiply_gains: Option<Vec<((EntityId, CardId, bool, u8), (i32, i32, bool))>> =
            None;
        let mut listeners = Listeners::new();
        for s in [first, 1 - first] {
            listeners.clear();
            self.collect_listeners(reg, s, bit, &mut listeners);
            for (idx, &(eid, card, golden, where_)) in listeners.iter().enumerate() {
                if self.timewarp_suspended(s)
                    && (where_ == 1 || where_ == 2 || db().get(card).kind == CardKind::HeroPower)
                {
                    continue;
                }
                // Board listeners must still be on board.
                if where_ == 1 && !self.on_board(eid) {
                    continue;
                }
                let Some(sc) = script(card) else { continue };
                // BobsBuddy's multiply-summon phase: every listener computes its gain from the
                // summoned minion before any of them applies it (two Slammas make a Beast 3x,
                // not 4x), and the gains are then applied in listener order.
                if let Some((summon_side, summon_eid)) = summon
                    && s == summon_side
                    && sc.summon_multiply.is_some()
                {
                    if multiply_gains.is_none() {
                        let mut gains = Vec::new();
                        for &(eid2, card2, golden2, where2) in listeners.iter().skip(idx) {
                            if self.timewarp_suspended(s)
                                && (where2 == 1
                                    || where2 == 2
                                    || db().get(card2).kind == CardKind::HeroPower)
                            {
                                continue;
                            }
                            if where2 == 1 && !self.on_board(eid2) {
                                continue;
                            }
                            let Some(f) = script(card2).and_then(|sc2| sc2.summon_multiply) else {
                                continue;
                            };
                            let me2 = Me {
                                side: s,
                                eid: eid2,
                                card: card2,
                                golden: golden2,
                                opt: 0,
                                pos: 0,
                                data: 0,
                            };
                            if let Some(m) = self.minion(summon_eid).cloned() {
                                gains.push(((eid2, card2, golden2, where2), f(self, me2, &m)));
                            }
                        }
                        multiply_gains = Some(gains);
                    }
                    if eid != summon_eid
                        && let Some((atk, hp, heal)) = multiply_gains.as_ref().and_then(|g| {
                            g.iter()
                                .find(|x| x.0 == (eid, card, golden, where_))
                                .map(|x| x.1)
                        })
                    {
                        if heal
                            && let Some(m) = self.find_any_mut(summon_eid)
                            && m.hp < m.max_hp
                        {
                            m.hp = m.max_hp;
                        }
                        if atk != 0 || hp != 0 {
                            self.buff(summon_eid, atk, hp);
                        }
                    }
                    continue;
                }
                // A cast and a minion play are announced twice: "whenever" listeners hear
                // the first announcement, all others the second.
                let phase = if bit == crate::event::ev::SPELL_CAST {
                    self.spell_phase
                } else if bit & (crate::event::ev::PLAYED | crate::event::ev::CARD_PLAYED) != 0 {
                    self.play_phase
                } else {
                    0
                };
                if phase != 0 && crate::content::acts_whenever(bit, card) != (phase == 1) {
                    continue;
                }
                // where 3 = persistent player effect: fires once per stack.
                let (fx, times) = if where_ == 3 {
                    let stacks = self
                        .state_ref(s)
                        .and_then(|p| p.effects.iter().find(|x| x.card == card))
                        .map(|x| x.stacks)
                        .unwrap_or(0);
                    (sc.persistent_event, stacks.max(0) as u32)
                } else {
                    (sc.on_event, 1)
                };
                let Some(fx) = fx else { continue };
                let me = Me {
                    side: s,
                    eid,
                    card,
                    golden,
                    opt: 0,
                    pos: 0,
                    data: 0,
                };
                let blazer_player = self.owner[s].filter(|&player| {
                    where_ == 3 && card == crate::cardid!("BG34_865")
                        && self.g.recruit_trace.as_ref().is_some_and(|trace| trace.player == player)
                });
                let before = blazer_player.map(|player| self.g.players[player].shop.clone());
                for _ in 0..times {
                    self.emit_seq = seq;
                    self.with_effect_actor(me, me.eid, |ctx| fx(ctx, me, &e));
                }
                if let (Some(player), Some(mut before)) = (blazer_player, before)
                    && let Some(&(_, _, target)) = self.event_picks.iter().find(|pick| pick.0 == seq)
                    && let Some(minion) = self.g.players[player].shop.iter().find_map(|slot| {
                        slot.item.as_minion().filter(|minion| minion.eid == target)
                    })
                    && let Some(slot) = before.iter().position(|slot| {
                        slot.item.as_minion().is_some_and(|minion| minion.eid == target)
                    })
                {
                    let row = before.iter().map(|slot| {
                        slot.item.as_minion().map_or(slot.sid, |minion| minion.eid)
                    }).collect();
                    let offer = before.swap_remove(slot);
                    let (attack, health) = (minion.atk, minion.hp);
                    self.g.record_recruit(player, RecruitEvent::BlazerRefresh {
                        slot, offer, row, attack, health, stacks: times as i32,
                    });
                }
            }
        }
        self.emit_seq = outer_seq;
        self.depth -= 1;
        if self.depth == 0 && self.death_depth == 0 && self.saronite_defer == 0 {
            self.flush_saronite_pending(0);
            self.flush_saronite_pending(1);
        }
    }

    /// Append the listeners of `side` for event kind `bit` to `out` (see `Listener`). This
    /// runs for every event, so it only touches the registry's flat per-card tables and skips
    /// whole zones no card of the content set listens from.
    fn collect_listeners(
        &self,
        reg: &'static crate::script::Registry,
        side: Side,
        bit: u32,
        out: &mut Listeners,
    ) {
        let own = self.player_ref(side);
        let st = self.state_ref(side);
        if let Some(p) = st {
            if reg.any_persistent_listens & bit != 0 {
                for x in &p.effects {
                    if reg.persistent_listens(x.card) & bit != 0 {
                        out.push((0, x.card, false, 3));
                    }
                }
            }
        }
        if let Some(p) = own {
            if reg.any_player_listens & bit != 0 {
                for h in &p.powers {
                    if reg.listens(h.card) & bit != 0 {
                        out.push((0, h.card, false, 0));
                    }
                }
                for &t in &p.trinkets {
                    if reg.listens(t) & bit != 0 {
                        out.push((0, t, false, 0));
                    }
                }
            }
        }
        if let Some(p) = st {
            if reg.any_player_listens & bit != 0 {
                for &t in &p.rewards {
                    if reg.listens(t) & bit != 0 {
                        out.push((0, t, false, 0));
                    }
                }
                for &t in &p.secrets {
                    if reg.listens(t) & bit != 0 {
                        out.push((0, t, false, 0));
                    }
                }
                for q in &p.quests {
                    if reg.listens(q.card) & bit != 0 {
                        out.push((0, q.card, false, 0));
                    }
                }
            }
        }
        for m in &self.boards[side] {
            if reg.listens(m.card) & bit != 0 {
                out.push((m.eid, m.card, m.golden, 1));
            }
            for &a in &m.attached {
                if reg.listens(a) & bit != 0 {
                    out.push((m.eid, a, db().get(a).is_golden(), 1));
                }
            }
        }
        if reg.any_hand_listens & bit != 0
            && let Some(p) = st
        {
            for h in &p.hand {
                if let Item::Minion(m) = &h.item
                    && h.locked == 0
                    && reg.hand_listens(m.card) & bit != 0
                {
                    out.push((m.eid, m.card, m.golden, 2));
                }
            }
        }
    }

    /// Run a hook on every minion of `side` (host + attached) left to right.
    /// Run a hook on one board minion (its card, then attached cards).
    pub fn run_minion_hook(
        &mut self,
        side: Side,
        eid: EntityId,
        pick: fn(&Script) -> Option<crate::script::Fx>,
        times: u32,
        label: &str,
    ) {
        let Some(m) = self.minion(eid) else { return };
        let golden = m.golden;
        let cards: Vec<(CardId, bool, i32)> = std::iter::once((m.card, golden, 0))
            .chain(
                m.attached
                    .iter()
                    .enumerate()
                    .map(|(i, a)| (*a, db().get(*a).is_golden(), m.attachment_data_at(i))),
            )
            .collect();
        for (card, g, data) in cards {
            let Some(fx) = script(card).and_then(pick) else {
                continue;
            };
            for _ in 0..times {
                if !self.on_board(eid) {
                    return;
                }
                let me = Me {
                    side,
                    eid,
                    card,
                    golden: g,
                    opt: 0,
                    pos: 0,
                    data,
                };
                let who = self.who(side);
                let name = &db().get(card).name;
                self.g.log(|| format!("{who} {label}: {name}"));
                let prev_src = self.src.replace(me.card);
                fx(self, me);
                self.src = prev_src;
            }
        }
    }

    pub fn run_board_hook(
        &mut self,
        side: Side,
        pick: fn(&Script) -> Option<crate::script::Fx>,
        times: u32,
        label: &str,
    ) {
        let snapshot = self.board_hook_snapshot(side);
        self.run_board_hook_on(side, snapshot, pick, times, label);
    }

    /// The cards a board hook of `side` would run for now: each minion and its attachments,
    /// left to right.
    pub fn board_hook_snapshot(&self, side: Side) -> Vec<(EntityId, CardId, bool, i32)> {
        self.boards[side]
            .iter()
            .flat_map(|m| {
                std::iter::once((m.eid, m.card, m.golden, 0)).chain(
                    m.attached.iter().enumerate().map(move |(i, a)| {
                        (m.eid, *a, db().get(*a).is_golden(), m.attachment_data_at(i))
                    }),
                )
            })
            .collect()
    }

    /// `run_board_hook` for a snapshot taken earlier (`board_hook_snapshot`): a minion that
    /// came onto the board since is not in it.
    pub fn run_board_hook_on(
        &mut self,
        side: Side,
        snapshot: Vec<(EntityId, CardId, bool, i32)>,
        pick: fn(&Script) -> Option<crate::script::Fx>,
        times: u32,
        label: &str,
    ) {
        for (eid, card, golden, data) in snapshot {
            let Some(s) = script(card) else { continue };
            let Some(fx) = pick(s) else { continue };
            for _ in 0..times {
                if !self.on_board(eid) {
                    break;
                }
                let me = Me {
                    side,
                    eid,
                    card,
                    golden,
                    opt: 0,
                    pos: 0,
                    data,
                };
                let who = self.who(side);
                let name = &db().get(card).name;
                self.g.log(|| format!("{who} {label}: {name}"));
                self.with_effect_actor(me, me.eid, |ctx| fx(ctx, me));
            }
        }
    }

    /// Run a hook on the side owner's hero power and trinkets.
    pub fn run_player_hook(
        &mut self,
        side: Side,
        pick: fn(&Script) -> Option<crate::script::Fx>,
        label: &str,
    ) {
        self.run_player_hook_times(side, pick, 1, label);
    }

    /// Run a player-level hook `times` times per card (end-of-turn multipliers reach hero powers,
    /// trinkets, Rewards and effects too). Quests run once: their progress checks are not effects
    /// to repeat.
    pub fn run_player_hook_times(
        &mut self,
        side: Side,
        pick: fn(&Script) -> Option<crate::script::Fx>,
        times: u32,
        label: &str,
    ) {
        let Some(p) = self.player_ref(side) else {
            return;
        };
        let quests: Vec<CardId> = p.quests.iter().map(|q| q.card).collect();
        // Trinkets, then Rewards, then Hero Powers.
        let mut cards: Vec<CardId> = p.trinkets.to_vec();
        cards.extend(p.rewards.iter().copied());
        cards.extend(p.secrets.iter().copied());
        cards.extend(p.quests.iter().map(|q| q.card));
        cards.extend(p.power_cards());
        // Persistent effects run once per stack.
        for x in &p.effects {
            for _ in 0..x.stacks.max(0) {
                cards.push(x.card);
            }
        }
        for card in cards {
            let Some(s) = script(card) else { continue };
            let Some(fx) = pick(s) else { continue };
            let me = Me {
                side,
                eid: 0,
                card,
                golden: false,
                opt: 0,
                pos: 0,
                data: 0,
            };
            let who = self.who(side);
            let name = &db().get(card).name;
            self.g.log(|| format!("{who} {label}: {name}"));
            let n = if quests.contains(&card) { 1 } else { times };
            for _ in 0..n {
                self.with_effect_actor(me, me.eid, |ctx| fx(ctx, me));
            }
        }
    }

    pub(crate) fn with_effect_actor<R>(
        &mut self, me: Me, actor: EntityId, run: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.with_effect_target(me, actor, 0, false, run)
    }

    pub(crate) fn with_rally_effect<R>(&mut self, me: Me, run: impl FnOnce(&mut Self) -> R) -> R {
        self.with_effect_target(me, me.eid, 0, true, run)
    }

    fn with_effect_target<R>(
        &mut self, me: Me, actor: EntityId, target: EntityId, rally: bool, run: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let previous_card = self.src.replace(me.card);
        let origin = self.new_effect_origin(me.card, actor, me.side, target, rally);
        let previous_actor = std::mem::replace(&mut self.effect_actor, origin);
        let result = run(self);
        self.effect_actor = previous_actor;
        self.src = previous_card;
        result
    }

    pub(crate) fn new_effect_origin(
        &mut self, card: CardId, source: EntityId, side: Side, target: EntityId, rally: bool,
    ) -> Option<EffectOrigin> {
        let trace = self.g.recruit_trace.as_mut()?;
        trace.resolution += 1;
        Some(EffectOrigin {
            card,
            source,
            side,
            resolution: trace.resolution,
            target,
            rally,
            caster: 0,
            attack: self.current_attack,
            after_damage: self.attack_after_damage,
        })
    }

    pub(crate) fn has_effect_actor(&self) -> bool {
        self.effect_actor.is_some_and(|origin| Some(origin.card) == self.src)
    }

    pub(crate) fn record_hand_discard(&mut self, side: Side, entity: EntityId) {
        if !self.combat && let Some(player) = self.owner[side] {
            let source = self.effect_actor
                .filter(|origin| Some(origin.card) == self.src)
                .map(|origin| origin.source);
            self.g.record_recruit(player, RecruitEvent::HandDiscarded { entity, source });
        }
    }

    pub(crate) fn record_effect(&mut self, change: EffectChange) {
        let Some(origin) = self.effect_actor.filter(|origin| Some(origin.card) == self.src) else {
            return;
        };
        let step = EffectStep { origin, change };
        if self.combat {
            self.frame_effects.push(step);
        } else if let Some(player) = self.owner[origin.side] {
            self.g.record_recruit(player, RecruitEvent::Effect(step));
        }
    }
}

/// (Tentacle of C'Thun, Mishmash, Amalgam): the cards of the stat watchers, resolved once.
fn stat_watcher_ids() -> (CardId, CardId, CardId) {
    static IDS: std::sync::OnceLock<(CardId, CardId, CardId)> = std::sync::OnceLock::new();
    *IDS.get_or_init(|| {
        (
            db().id("TB_BaconShop_HERO_29_Buddy"),
            db().id("TB_BaconShop_HERO_33_Buddy"),
            db().id("TB_BaconShop_HP_033t"),
        )
    })
}

/// Card ids used by `apply_bonuses_to`, resolved once.
struct BonusIds {
    beetle: CardId,
    extortionist: CardId,
    malorne: CardId,
    golem: CardId,
    frostling: CardId,
    knight: CardId,
    paradox_t6: CardId,
    boom_monster: CardId,
    gnoll: CardId,
    smoking_gun: CardId,
    volatile_venom: CardId,
    haunted_obj: CardId,
    haunted_spell: CardId,
    /// Dark Gifts scaling with a counter: (card, atk per, hp per, counter kind).
    gifts: [(CardId, i32, i32, u8); 7],
    hammer: CardId,
    hammer_g: CardId,
    urn: CardId,
}

fn bonus_ids() -> &'static BonusIds {
    static IDS: std::sync::OnceLock<BonusIds> = std::sync::OnceLock::new();
    IDS.get_or_init(|| {
        let d = db();
        BonusIds {
            beetle: d.id("BG28_603t"),
            extortionist: d.id("BG36_524"),
            malorne: d.id("BG32_HERO_001_Buddy"),
            golem: d.id("BG35_342"),
            frostling: d.id("BG26_537"),
            knight: d.id("BG25_008"),
            paradox_t6: d.id("BG36_360t6"),
            boom_monster: d.id("BG31_176"),
            gnoll: d.id("BG25_013"),
            smoking_gun: d.id("BG24_Reward_125"),
            volatile_venom: d.id("BG24_Reward_364"),
            haunted_obj: d.id("BG33_112t"),
            haunted_spell: d.id("BG33_112"),
            gifts: [
                (d.id("BG36_MidGameEffect_000t28"), 3, 3, 0),
                (d.id("BG36_MidGameEffect_000t28t"), 2, 2, 0),
                (d.id("BG36_MidGameEffect_000t29"), 2, 2, 1),
                (d.id("BG36_MidGameEffect_000t29t"), 1, 1, 1),
                (d.id("BG36_MidGameEffect_000t30"), 3, 3, 2),
                (d.id("BG36_MidGameEffect_000t30t"), 2, 2, 2),
                (d.id("BG36_MidGameEffect_000t88"), 3, 2, 3),
            ],
            hammer: d.id("BG36_MagicItem_403"),
            hammer_g: d.id("BG36_MagicItem_403t"),
            urn: d.id("BG30_MagicItem_989t"),
        }
    })
}

/// Re-sync a minion's player-level "this game" bonuses (idempotent).
pub fn apply_bonuses(cfg: &RulesConfig, p: &Player, m: &mut Minion) {
    apply_bonuses_at(cfg, p, Place::Board, m);
}

/// `apply_bonuses` for a minion at `place`.
pub fn apply_bonuses_at(cfg: &RulesConfig, p: &Player, place: Place, m: &mut Minion) {
    apply_bonuses_to(
        cfg.volumizer_attached_grow,
        &p.stats,
        &p.trinkets,
        &p.powers,
        &p.rewards,
        &p.effects,
        p.health,
        place,
        m,
    );
}

/// `apply_bonuses` for a minion in `p`'s Tavern: the "this game" bonuses without the trinket
/// auras that only reach your own minions (Hammer of Twilight).
pub fn apply_tavern_bonuses(cfg: &RulesConfig, p: &Player, m: &mut Minion) {
    apply_bonuses_at(cfg, p, Place::Tavern, m);
}

/// Where a minion is, for the bonuses that depend on it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    Board,
    Hand,
    Tavern,
}

/// `apply_bonuses` from the parts of a player that matter (lets callers hold other fields of
/// the same player mutably). `attached_grow` is `RulesConfig::volumizer_attached_grow`;
/// `place` is where the minion is.
pub fn apply_bonuses_to(
    attached_grow: bool,
    st: &crate::state::PlayerStats,
    trinkets: &[CardId],
    powers: &[crate::state::HeroPowerState],
    rewards: &[CardId],
    effects: &[crate::state::PlayerEffect],
    health: i32,
    place: Place,
    m: &mut Minion,
) {
    let (atk, hp) = bonus_of(
        attached_grow,
        st,
        trinkets,
        powers,
        rewards,
        effects,
        health,
        place,
        m,
    );
    let (da, dh) = (
        atk.saturating_sub(m.pbonus_atk),
        hp.saturating_sub(m.pbonus_hp),
    );
    if da != 0 || dh != 0 {
        m.add_stats(da, dh);
        m.pbonus_atk = atk;
        m.pbonus_hp = hp;
    }
}

/// The player-level bonus a minion carries (Attack, Health): what `apply_bonuses_to` keeps
/// it at.
/// Hammer of Twilight's Attack on a player's minions in play and in hand (`bonus_of`).
pub fn hammer_attack(
    st: &crate::state::PlayerStats,
    trinkets: &[CardId],
    powers: &[crate::state::HeroPowerState],
) -> i32 {
    let ids = bonus_ids();
    let k = 1 + st.cards_discarded;
    crate::state::trinket_effects(trinkets, powers)
        .map(|t| t.base())
        .map(|t| {
            if t == ids.hammer {
                k
            } else if t == ids.hammer_g {
                2 * k
            } else {
                0
            }
        })
        .fold(0i32, |s, x| s.saturating_add(x))
}

fn bonus_of(
    attached_grow: bool,
    st: &crate::state::PlayerStats,
    trinkets: &[CardId],
    powers: &[crate::state::HeroPowerState],
    rewards: &[CardId],
    effects: &[crate::state::PlayerEffect],
    health: i32,
    place: Place,
    m: &Minion,
) -> (i32, i32) {
    if script(m.card).is_some_and(|s| s.has_flag(flag::NO_STAT_GAIN)) {
        return (0, 0);
    }
    let tavern = place == Place::Tavern;
    let ids = bonus_ids();
    let mut atk = 0i64;
    let mut hp = 0i64;
    if m.races.intersects(Races::UNDEAD) {
        atk += st.undead_atk as i64;
        hp += st.undead_hp as i64;
    }
    for (r, a, h) in &st.race_bonus {
        if m.races.intersects(Races(*r)) {
            atk += *a as i64;
            hp += *h as i64;
        }
    }
    // 37.2 服务器热修：本局召唤的其他星元自动机每只提供 +4/+2。
    // 手牌或酒馆中的星元自动机尚未被召唤，计入所有已召唤的自动机。
    if db().normal_of(m.card) == crate::cardid!("BG_TTN_401") {
        let summoned = i32::from(place == Place::Board);
        let others = (st.automatons_summoned.max(0) - summoned).max(0) as i64;
        let k = if m.golden { 2 } else { 1 };
        atk += 4 * k * others;
        hp += 2 * k * others;
    }
    // "Minions in the Tavern from Tier N and below have +a/+h this game" (BG35_152).
    if tavern && st.tavern_tier_max > 0 && m.tier <= st.tavern_tier_max {
        atk += st.tavern_tier_atk as i64;
        hp += st.tavern_tier_hp as i64;
    }
    if let Some(aura) = script(m.card).and_then(|s| s.aura) {
        let (a, h) = aura(st, m);
        atk += i64::from(a);
        hp += i64::from(h);
    }
    // Pain Promoter (37.2): +1/+2 for each damage your hero has taken this game, wherever it is.
    if db().normal_of(m.card) == crate::cardid!("BG37_007") {
        let sd = &db().get(m.card).script_data;
        let dmg = i64::from(st.damage_taken_total.max(0));
        if sd.len() >= 2 {
            atk += dmg * i64::from(sd[0]);
            hp += dmg * i64::from(sd[1]);
        }
    }
    let normal = db().normal_of(m.card);
    let g: i64 = if m.golden { 2 } else { 1 };
    // BobsBuddy's SumPassiveBonus: quest-reward passives count for every friendly minion in play
    // and in hand (not the Tavern), including mid-combat summons and Reborn.
    if !tavern {
        for r in rewards {
            let reward = db().normal_of(*r);
            if reward == ids.smoking_gun {
                atk += 4;
            } else if reward == ids.volatile_venom {
                atk += 7;
                hp += 7;
            }
        }
        // Haunted Carapace (BG33_112t objective): its captured objective record has no
        // ScriptData, so the card's own cast values (BG33_112) are the buff it grants.
        let sd = &db().get(ids.haunted_spell).script_data;
        if sd.len() >= 2 {
            for e in effects {
                if db().normal_of(e.card) == ids.haunted_obj && e.stacks > 0 {
                    let k = i64::from(e.stacks);
                    atk += k * i64::from(sd[0]);
                    hp += k * i64::from(sd[1]);
                }
            }
        }
    }
    if normal == crate::cardid!("BG36_372") && health <= 15 {
        atk += 30 * g;
        hp += 30 * g;
    }
    if normal == ids.beetle {
        atk += st.beetle_atk as i64;
        hp += st.beetle_hp as i64;
    } else if normal == ids.extortionist {
        // Maritime Extortionist: +7/+7 per Golden minion played this game.
        atk += 7 * g * (st.golden_played as i64);
        hp += 7 * g * (st.golden_played as i64);
    } else if normal == ids.malorne {
        // Malorne: +1/+1 (+2/+2) for every 3 Gold spent this game.
        let k = g * ((st.gold_spent_total as i64) / 3);
        atk += k;
        hp += k;
    } else if normal == ids.golem {
        // Falling Sky Golem: +4/+2 per Deathrattle triggered this game.
        atk += 4 * g * (st.deathrattles_triggered as i64);
        hp += 2 * g * (st.deathrattles_triggered as i64);
    } else if normal == ids.frostling {
        // Flourishing Frostling: +2/+1 (+4/+2) per Elemental played this game, plus
        // ElementalsGiveExtraAttack/Health per Elemental (BobsBuddy SelfAttackPassive).
        let n = st.elementals_played as i64;
        atk += (2 * g + st.elem_give_atk as i64) * n;
        hp += (g + st.elem_give_hp as i64) * n;
    } else if normal == ids.gnoll {
        // Rot Hide Gnoll: +1 Attack (+2) for each friendly minion that died this combat.
        atk += g * st.friendly_dead_combat.max(0) as i64;
    } else if normal == ids.knight {
        atk += 4 * g * (st.eternal_knight_deaths as i64) + 4 * (st.knight_bonus as i64);
        hp += 2 * g * (st.eternal_knight_deaths as i64) + 2 * (st.knight_bonus as i64);
    } else if normal == ids.paradox_t6 {
        atk += 4 * g * (st.battlecries_triggered as i64);
        hp += 4 * g * (st.battlecries_triggered as i64);
    } else if normal == ids.boom_monster {
        // Dr. Boom's Monster: +2/+2 (+4/+4) for each time you've Magnetized this game.
        atk += 2 * g * (st.magnetized as i64);
        hp += 2 * g * (st.magnetized as i64);
    }
    // Volumizers: the minion itself and, with `volumizer_attached_grow`, every Volumizer
    // magnetized to it (otherwise `magnetize_onto` adds the bonus of that moment for good).
    if (st.volumizer_atk as i64) != 0 || (st.volumizer_hp as i64) != 0 {
        let mut vols = i64::from(crate::content::is_volumizer(m.card));
        if attached_grow {
            vols += m
                .attached
                .iter()
                .filter(|a| crate::content::is_volumizer(**a))
                .count() as i64;
        }
        atk += vols * (st.volumizer_atk as i64);
        hp += vols * (st.volumizer_hp as i64);
    }
    for a in &m.attached {
        if let Some(&(_, pa, ph, kind)) = ids.gifts.iter().find(|x| x.0 == *a) {
            let n = match kind {
                0 => st.battlecries_triggered as i64,
                1 => st.deathrattles_triggered as i64,
                2 => st.tavern_spells_cast as i64,
                _ => st.cards_discarded as i64,
            };
            atk += pa as i64 * n;
            hp += ph as i64 * n;
        }
    }
    // Trinket auras: Hammer of Twilight (improved by each discarded card) on your minions in play
    // and in hand, not on those in the Tavern; Artisanal Urn (Undead +20 Attack) wherever they are.
    {
        let k = 1 + (st.cards_discarded as i64);
        for t in crate::state::trinket_effects(trinkets, powers).map(|t| t.base()) {
            if t == ids.hammer && !tavern {
                atk += k;
            } else if t == ids.hammer_g && !tavern {
                atk += 2 * k;
                hp += k;
            } else if t == ids.urn && m.races.intersects(Races::UNDEAD) {
                atk += 20;
            }
        }
    }
    (
        atk.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        hp.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
    )
}

impl Game {
    /// For a state built from what a game client shows: the stats of `p`'s minions already
    /// include their player-level bonuses. This records the bonuses as applied without adding
    /// them, so that the next re-sync adds only what changes (a state imported with zero records
    /// would gain every "this game" bonus a second time).
    pub fn adopt_bonuses(&mut self, p: PlayerId) {
        let grow = self.cfg.volumizer_attached_grow;
        let Player {
            stats,
            trinkets,
            powers,
            rewards,
            effects,
            board,
            hand,
            shop,
            health,
            ..
        } = &mut self.players[p];
        let minions = board
            .iter_mut()
            .map(|m| (m, Place::Board))
            .chain(
                hand.iter_mut()
                    .filter_map(|h| h.item.as_minion_mut().map(|m| (m, Place::Hand))),
            )
            .chain(
                shop.iter_mut()
                    .filter_map(|s| s.item.as_minion_mut().map(|m| (m, Place::Tavern))),
            );
        for (m, place) in minions {
            (m.pbonus_atk, m.pbonus_hp) = bonus_of(
                grow,
                stats,
                trinkets,
                powers,
                rewards.as_slice(),
                effects.as_slice(),
                *health,
                place,
                m,
            );
        }
    }

    /// The player whose warband `p` fought last: the last opponent, or the eliminated player whose
    /// final warband was the ghost -- a ghost is "your last opponent" too (Doppelganger's Locket,
    /// Time Thief, Tess still work after a ghost fight).
    pub fn last_fought(&self, p: PlayerId) -> Option<PlayerId> {
        self.players[p].last_opponent.or(if self.turn > 1 {
            self.ghost_player
        } else {
            None
        })
    }
}

/// Whether cards generated by `source` wait for space when the hand is full instead of being lost:
/// trinkets and Quest Rewards (official trinket rules 2026-04-06), and Xavius's Hero Power (client
/// tag 4701).
pub fn hand_protected(source: CardId) -> bool {
    let d = db().get(source);
    matches!(
        d.kind,
        CardKind::TrinketLesser | CardKind::TrinketGreater | CardKind::QuestReward
    ) || matches!(
        d.id.as_str(),
        "BG36_HERO_105p" | "BG24_HERO_100_Buddyt" | "BG24_HERO_100_Buddy_Gt"
    )
}

#[cfg(test)]
mod random_minion_tests {
    use super::*;
    use crate::config::RulesConfig;
    use crate::state::Pool;

    fn draw_a_count(combat: bool) -> usize {
        let mut g = Game::new(1, RulesConfig::default());
        let a = db().id("BG25_011");
        let b = db().id("BG25_013");
        g.universe = vec![a, b];
        g.pool = Pool::empty();
        g.pool.put(a, 3);
        g.pool.put(b, 1);
        let mut ctx = Ctx::new(&mut g, [Vec::new(), Vec::new()], [None, None], combat);
        let mut a_count = 0usize;
        for _ in 0..2000 {
            let card = ctx
                .random_minion(|d| d.cid == a || d.cid == b)
                .expect("matching card");
            if card == a {
                a_count += 1;
            }
        }
        a_count
    }

    #[test]
    fn combat_random_minion_is_uniform_over_cards() {
        let a_count = draw_a_count(true);
        assert!(
            (900..=1100).contains(&a_count),
            "combat draws should ignore pool copies (expected ~1000, got {a_count})"
        );
    }

    #[test]
    fn recruit_random_minion_is_weighted_by_pool_copies() {
        let a_count = draw_a_count(false);
        assert!(
            (1350..=1650).contains(&a_count),
            "recruit draws should weight the 3-copy card (expected ~1500, got {a_count})"
        );
    }

    #[test]
    fn combat_random_minion_includes_typeless_type_associated_pool_minions() {
        use crate::types::Races;
        let apprentice = db().id("BGS_012");
        let (seed, mut g) = (0..200)
            .map(|seed| (seed, Game::new(seed, RulesConfig::default())))
            .find(|(_, g)| !g.lobby_races.intersects(Races::MECH))
            .expect("a lobby without Mechs");
        assert!(!g.universe.contains(&apprentice));
        g.ensure_combat_universe();
        assert!(g.combat_universe.contains(&apprentice));
        let got = {
            let mut ctx = Ctx::new(&mut g, [Vec::new(), Vec::new()], [None, None], true);
            ctx.random_minion(|d| d.cid == apprentice)
        };
        assert_eq!(got, Some(apprentice));
        // Recruit generation keeps the official lobby gate (universe is unchanged).
        let mut g = Game::new(seed, RulesConfig::default());
        let recruit = {
            let mut ctx = Ctx::new(&mut g, [Vec::new(), Vec::new()], [None, None], false);
            ctx.random_minion(|d| d.cid == apprentice)
        };
        assert_eq!(recruit, None);
    }
}

#[cfg(test)]
mod ghost_spell_bonus_tests {
    use super::*;
    use crate::config::RulesConfig;

    #[test]
    fn ghost_side_reads_ghost_player_spell_bonus() {
        let mut g = Game::new(1, RulesConfig::default());
        let ghost = 1;
        g.players[ghost].stats.spell_atk = 2;
        g.players[ghost].stats.spell_hp = 5;
        let mut ctx = Ctx::new(&mut g, [Vec::new(), Vec::new()], [None, None], true);
        ctx.ghost_of[1] = Some(ghost);
        assert_eq!(ctx.spell_extra(0), (0, 0));
        assert_eq!(ctx.spell_extra(1), (2, 5));
    }
}

#[cfg(test)]
mod shadow_of_doubt_tests {
    use super::*;
    use crate::config::RulesConfig;
    use crate::cards::cid;
    use crate::state::DeityState;

    #[test]
    fn shadow_of_doubt_buffs_deity_by_five_five() {
        let mut g = Game::new(1, RulesConfig::default());
        let shadow = cid("BG36_109");
        let filler = cid("BG37_320");
        g.with_recruit(0, |c| {
            let shadow_minion = c.new_minion(0, shadow);
            c.boards[0].push(shadow_minion);
            c.g.players[0].deity = Some(DeityState {
                card: cid("BGFYM_009"),
                atk: 10,
                hp: 10,
                golden: false,
                reborn: false,
            });
            c.give_card(0, filler);
            let d = c.g.players[0].deity.as_ref().expect("deity");
            assert_eq!((d.atk, d.hp), (15, 15));
        });
    }
}

#[cfg(test)]
mod ghost_state_tests {
    use super::*;
    use crate::cards::cid;
    use crate::config::RulesConfig;
    use crate::state::DeityState;

    #[test]
    fn ghost_side_reads_rewards_hand_and_deity() {
        let mut g = Game::new(1, RulesConfig::default());
        let ghost = 1;
        g.players[ghost].rewards.push(cid("BG27_Reward_803"));
        g.players[ghost].deity = Some(DeityState {
            card: cid("BGFYM_009"),
            atk: 7,
            hp: 7,
            golden: false,
            reborn: false,
        });
        let hid = g
            .with_recruit(ghost, |c| c.give_card(0, cid("BG32_330")))
            .expect("hand card");
        let mut ctx = Ctx::new(&mut g, [Vec::new(), Vec::new()], [Some(0), None], true);
        ctx.ghost_of[1] = Some(ghost);
        assert!(ctx.player_ref(1).is_none());
        assert_eq!(ctx.deathrattle_mult(1), 2);
        assert_eq!(ctx.deathrattle_mult(0), 1);
        assert_eq!(ctx.hand_minions(1).len(), 1);
        assert!(ctx.state_ref(1).and_then(|p| p.deity.as_ref()).is_some());
        let copy = ctx
            .summon_from_hand(1, hid, 0)
            .expect("summoned from ghost hand");
        assert!(ctx.minion(copy).is_some());
        assert!(ctx.hand_minions(1).is_empty());
        assert_eq!(ctx.boards[1].len(), 1);
    }

    #[test]
    fn ghost_deity_frozen_awakens_without_aberration_deaths() {
        let mut g = Game::new(1, RulesConfig::default());
        for p in 0..2 {
            g.players[p].deity = Some(DeityState {
                card: cid("BGFYM_009"),
                atk: 7,
                hp: 7,
                golden: false,
                reborn: false,
            });
        }
        let mut ctx = Ctx::new(&mut g, [Vec::new(), Vec::new()], [Some(0), None], true);
        ctx.ghost_of[1] = Some(1);
        ctx.cs[0].aberration_deaths = 0;
        ctx.cs[1].aberration_deaths = 0;
        ctx.deity_after_attack_step(0);
        assert!(ctx.boards[0].is_empty());
        ctx.deity_after_attack_step(1);
        assert!(
            ctx.boards[1]
                .iter()
                .any(|m| db().normal_of(m.card) == cid("BGFYM_009"))
        );
    }

    #[test]
    fn ghost_deity_requires_aberration_deaths_after_returning_to_sleep() {
        let mut g = Game::new(1, RulesConfig::default());
        for p in 0..2 {
            g.players[p].deity = Some(DeityState {
                card: cid("BGFYM_009"),
                atk: 3,
                hp: 2,
                golden: false,
                reborn: false,
            });
        }
        let mut ctx = Ctx::new(&mut g, [Vec::new(), Vec::new()], [Some(0), None], true);
        ctx.ghost_of[1] = Some(1);
        ctx.deity_after_attack_step(1);
        let first = ctx.boards[1]
            .iter()
            .position(|m| db().normal_of(m.card) == cid("BGFYM_009"))
            .expect("frozen ghost deity awakened");
        let eid = ctx.boards[1][first].eid;
        ctx.boards[1].remove(first);
        ctx.cs[1].deity_eid = eid;
        ctx.deity_to_sleep(1);
        assert!(!ctx.cs[1].deity_awakened);
        assert!(ctx.cs[1].deity_reawaken);
        ctx.deity_after_attack_step(1);
        assert!(
            !ctx.boards[1]
                .iter()
                .any(|m| db().normal_of(m.card) == cid("BGFYM_009"))
        );
        ctx.cs[1].aberration_deaths = 2;
        ctx.deity_after_attack_step(1);
        assert!(
            !ctx.boards[1]
                .iter()
                .any(|m| db().normal_of(m.card) == cid("BGFYM_009"))
        );
        ctx.cs[1].aberration_deaths = 3;
        ctx.deity_after_attack_step(1);
        assert!(
            ctx.boards[1]
                .iter()
                .any(|m| db().normal_of(m.card) == cid("BGFYM_009"))
        );
    }
}
