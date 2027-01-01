//! Game state data: minion instances, hand/shop items, players, pool, pending choices.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::cards::{CardId, CardKind, db};
use crate::types::{EntityId, Kw, PlayerId, Races};

/// One recorded change to a minion's stats (only kept while `cfg.record_log`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StatMod {
    /// Card whose effect caused it (None = system: triple merge, tavern bonus...).
    pub src: Option<CardId>,
    pub kind: ModKind,
    pub atk: i32,
    pub hp: i32,
    /// 已确认的客户端附魔牌 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_card_id: Option<String>,
    /// 关键词附魔行授予的关键词（纯数值行为 NONE）。
    #[serde(default)]
    pub keywords: Kw,
    /// 「直到下回合」授予：拥有者下回合开始时过期。
    #[serde(default)]
    pub temp: bool,
    /// 已过期：行留在表里以稳定顺序，渲染侧不再发出实体。
    #[serde(default)]
    pub expired: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ModKind {
    /// +atk/+hp.
    Add,
    /// Stats set to atk/hp.
    Set,
    /// Stats carried over from the copies merged by a triple.
    Merge,
    /// Tavern-wide "minions in the Tavern have +X/+Y" when the minion appeared.
    Tavern,
    /// Magnetized minion's stats.
    Magnetic,
}

/// 零售抓包验证过的来源专属关键词附魔：(来源卡 ID, 授予的关键词, 客户端附魔 ID)。
/// 每一行都来自五份抓包里「同一个 POWER block 内，关键词 tag 置 1 且该附魔挂到同一随从」
/// 的配对；文本同时带数值的附魔（如 BG28_503e「+0/+0 and Taunt」）不在此列，它们由数值行发出。
const KEYWORD_SOURCE_ENCHANTMENTS: &[(&str, Kw, &str)] = &[
    ("BG37_890", Kw::DIVINE_SHIELD, "BG37_890e"),
    ("BG37_891", Kw::TAUNT, "BG37_891e"),
    ("BG37_892", Kw::REBORN, "BG37_892e"),
    ("BG37_893", Kw::WINDFURY, "BG37_893e"),
    ("BG37_512", Kw::REBORN, "BG37_512e2"),
    ("TB_BaconShop_HP_024", Kw::REBORN, "TB_BaconShop_HP_024e2"),
    ("BG37_182", Kw::DIVINE_SHIELD, "BG33_325e"),
    ("BG28_520", Kw::TAUNT, "BG28_520e2"),
    ("BG28_309", Kw::REBORN, "BG28_309e"),
    (
        "TB_BaconShop_HP_086",
        Kw(Kw::WINDFURY.0 | Kw::DIVINE_SHIELD.0 | Kw::TAUNT.0),
        "TB_BaconShop_HERO_76_Buddy_e",
    ),
    ("TB_BaconShop_HP_010", Kw::DIVINE_SHIELD, "BG_OG_221e"),
    ("BG35_814", Kw::DIVINE_SHIELD, "BG35_814e"),
    ("BG35_814_G", Kw::DIVINE_SHIELD, "BG35_814e"),
];

/// 「直到下回合」的通用关键词附魔（BG37_312e 家族）。零售对任何来源的临时授予都挂这一条，
/// 与来源自己的附魔并存（BG37_890 的 block 里 BG37_890e 与 BG37_312e6 各 15 条）。
const KEYWORD_TEMP_ENCHANTMENTS: &[(Kw, &str)] = &[
    (Kw::WINDFURY, "BG37_312e"),
    (Kw::REBORN, "BG37_312e2"),
    (Kw::TAUNT, "BG37_312e3"),
    (Kw::RESILIENT, "BG37_312e4"),
    (Kw::VENOMOUS, "BG37_312e5"),
    (Kw::DIVINE_SHIELD, "BG37_312e6"),
];

fn push_keyword_row(rows: &mut Vec<(&'static str, Kw)>, id: &'static str, kw: Kw) {
    if kw == Kw::NONE {
        return;
    }
    if let Some(row) = rows.iter_mut().find(|(existing, _)| *existing == id) {
        row.1 = row.1.union(kw);
    } else {
        rows.push((id, kw));
    }
}

/// 一次关键词授予要挂的附魔行：(客户端附魔 ID, 该附魔覆盖的关键词)。
/// 同一次授予里映射到同一张附魔的关键词合并成一行（Blessing of Air 三个关键词一个实体）。
pub fn keyword_enchantment_rows(
    src: Option<CardId>, granted: Kw, temp: bool,
) -> Vec<(&'static str, Kw)> {
    let mut rows: Vec<(&'static str, Kw)> = Vec::new();
    if let Some(src) = src {
        let id = db().get(src).id.as_str();
        for (card, mask, enchantment) in KEYWORD_SOURCE_ENCHANTMENTS {
            if *card == id {
                push_keyword_row(&mut rows, enchantment, Kw(mask.0 & granted.0));
            }
        }
    }
    if temp {
        for (bit, enchantment) in KEYWORD_TEMP_ENCHANTMENTS {
            if granted.has(*bit) {
                push_keyword_row(&mut rows, enchantment, *bit);
            }
        }
    }
    rows
}
/// 血宝石的牌面变体。网络展示 ID 独立于引擎牌表索引。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BloodGemKind {
    Basic,
    Taunt,
    Reborn,
    DivineShield,
}

impl BloodGemKind {
    /// 生成型血宝石的客户端法术 ID。
    pub fn spell_card_id(self) -> &'static str {
        match self {
            Self::Basic => "BG20_GEM_No_Impact",
            Self::Taunt => "BG20_GEM_Taunt",
            Self::Reborn => "BG20_GEM_Reborn",
            Self::DivineShield => "BG20_GEM_DivineShield",
        }
    }

    /// 零售流中用于血宝石数值的附魔 ID。
    pub const STAT_ENCHANTMENT_IDS: [&'static str; 2] = ["BG20_GEMe", "BG20_GEMe2"];

    /// 变体提供关键词时使用的附魔 ID。调用者仍需判断是否真的获得了关键词。
    pub fn keyword_enchantment_id(self) -> Option<&'static str> {
        match self {
            Self::Basic => None,
            Self::Taunt => Some("BG20_GEM_Taunte"),
            Self::Reborn => Some("BG20_GEM_Reborne"),
            Self::DivineShield => Some("BG20_GEM_DivineShielde"),
        }
    }
}

/// 一次血宝石增益的来源和数值。宿主随从的 eid 即当前目标。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BloodGemRecord {
    pub kind: BloodGemKind,
    pub source: Option<CardId>,
    pub original_target: EntityId,
    pub atk: i32,
    pub hp: i32,
}

/// A custom "Deathrattle: summon `n` copies of `card`" (no enchantment card id needed).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SummonDr {
    pub card: CardId,
    pub n: u8,
    /// Stats/keywords the summoned bodies copy from the destroyed instance (0/NONE = printed).
    pub atk: i32,
    pub hp: i32,
    pub kw: Kw,
    /// Temporary ("until next turn") expires at this turn; 0 = permanent.
    pub until: u32,
}

/// Fading Reflection (BG37_Giant_825e / BG37_Giant_825_Ge): a full minion snapshot that
/// is summoned when the host dies. until = owner turn at whose start it expires (0 = permanent).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ReflectedDr {
    pub template: Box<Minion>,
    pub copies: u8,
    pub until: u32,
    #[serde(default)]
    pub captured_in_combat: bool,
    /// Attached-script slot this enchantment sits before (attached.len() when added).
    #[serde(default)]
    pub attachment_before: u16,
}

/// The Magnetic minion attached to a host (`Minion.AttachedModularEntity` in BobsBuddy).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModularEntity {
    pub card: CardId,
    /// Permanent Attack/Health the modular entity contributes when reattached.
    pub atk: i32,
    pub hp: i32,
    pub kw: Kw,
}

/// A minion instance (on a board, in a hand, or in the tavern).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Minion {
    pub eid: EntityId,
    pub card: CardId,
    pub atk: i32,
    pub hp: i32,
    pub max_hp: i32,
    pub kw: Kw,
    /// Permanently granted keywords, including grants matching the printed keyword.
    #[serde(default)]
    pub bonus_kw: Kw,
    /// Keywords this instance has ever had true (BobsBuddy's Div/Venomous/StealthWasEverTrue),
    /// used by Reborn behaviors that preserve Bonus Keywords.
    #[serde(default)]
    pub ever_kw: Kw,
    /// Remaining hits the Divine Shield absorbs (meaningful while `kw` has DIVINE_SHIELD).
    pub shield_hits: u8,
    /// Hits a fresh Divine Shield grants (3 for Dark Paradox tier 5 / Toreth's Blessing).
    pub shield_max: u8,
    pub races: Races,
    pub tier: u8,
    pub golden: bool,
    /// Scripts attached to this minion: magnetized cards, Dark Gifts, granted effects.
    pub attached: Vec<CardId>,
    /// Per-attachment effect state, aligned with `attached`.
    #[serde(default)]
    pub attachment_data: Vec<i32>,
    /// Number of shared-pool copies this instance represents (returned on sell/elimination).
    pub pool_copies: u8,
    /// Original pool species for heterogeneous triples (Elemental of Surprise). Empty
    /// means all `pool_copies` belong to this minion's normal card. Not enchantments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pool_parts: Vec<(CardId, u8)>,
    /// Playing this (golden) minion from hand grants a Triple Reward.
    pub triple_reward: bool,
    /// Generic per-instance script counter ("improve this", countdowns).
    pub counter: i32,
    /// Mission progress (37.2): qualifying events seen so far.
    #[serde(default)]
    pub mission_progress: i32,
    /// Mission completed once; a triple resets it (`Minion::reset_mission` / `merge_golden`).
    #[serde(default)]
    pub mission_done: bool,
    /// State of this minion's Dark Gift (Steady Growth stage, Affinity / Replication turns).
    #[serde(default)]
    pub gift_data: i32,
    /// A minion's lifetime "first played or Magnetized" reward has been claimed.
    #[serde(default)]
    pub first_play_reward_used: bool,
    /// Accumulated player-level "this game, wherever they are" bonuses already baked in.
    pub pbonus_atk: i32,
    pub pbonus_hp: i32,
    /// Portion of `atk` coming from dynamic friendly auras (Ride-or-Die).
    #[serde(default)]
    pub aura_atk: i32,
    /// Magnetic minion attached to this one, kept through Reborn (BobsBuddy's
    /// `AttachedModularEntity`).
    #[serde(default)]
    pub modular: Option<ModularEntity>,
    /// Buffs that expire at the start of the owner's next turn.
    pub temp_atk: i32,
    pub temp_hp: i32,
    /// Portion granted while in the Tavern. Acquisition fixes these stats; temporary
    /// enchantments brought into the Tavern keep their original expiry.
    #[serde(default)]
    pub tavern_temp_atk: i32,
    #[serde(default)]
    pub tavern_temp_hp: i32,
    /// Actual held-trinket aura baked into this Tavern entity, after saturation.
    #[serde(default)]
    pub tavern_held_atk: i32,
    #[serde(default)]
    pub tavern_held_hp: i32,
    pub temp_kw: Kw,
    /// Activate uses this turn.
    pub activations: u8,
    // ---- combat transient -------------------------------------------------------------
    pub destroyed: bool,
    pub attacked: bool,
    /// BobsBuddy AttackStatus.SkipAttack: this summon waits in the rotation without
    /// consuming this cycle's attack slot (see combat::next_attacker).
    #[serde(default)]
    pub skipped: bool,
    /// BobsBuddy RotationPointerMinion: the minion whose attack lets this skipped summon
    /// enter the same cycle's rotation (0 = none).
    #[serde(default)]
    pub rotation_ptr: EntityId,
    /// BobsBuddy LastFriendlyAttackerAtSummon: this side's last attacker when summoned.
    #[serde(default)]
    pub summoned_attacker: EntityId,
    /// BobsBuddy WasReborn / RebornFrom (dead-slot attack-status rule).
    #[serde(default)]
    pub was_reborn: bool,
    #[serde(default)]
    pub reborn_from: EntityId,
    /// BobsBuddy AttacksMade: attacks this minion has made this combat.
    #[serde(default)]
    pub attacks_made: u32,
    /// BobsBuddy OriginalMinion eid (0 = this minion itself).
    #[serde(default)]
    pub original: EntityId,
    #[serde(default)]
    pub copied_attacks_made: u32,
    pub killed_by: EntityId,
    pub peak_atk: i32,
    pub peak_hp: i32,
    /// Summoned "for this combat only" from the hand (keeps the hand card).
    pub combat_only: bool,
    /// BobsBuddy CreatedDuringCombat: summoned during combat. A death batch resolves and
    /// records original board minions first, then combat-created minions.
    #[serde(default)]
    pub created_in_combat: bool,
    /// BobsBuddy `NotTargetableByNextAttack`: skipped by the next attack's target choice, then cleared.
    #[serde(default)]
    pub not_targetable_next: bool,
    /// Blood Gems played on this minion and the stats they gave (for steal/transfer effects).
    #[serde(default)]
    pub gems: u16,
    #[serde(default)]
    pub gem_atk: i32,
    #[serde(default)]
    pub gem_hp: i32,
    /// 仅在 record_log 开启时追踪。旧存档可只有上方的汇总值。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blood_gems: Vec<BloodGemRecord>,
    /// Avenge progress (friendly deaths seen this combat).
    pub avenge: u16,
    /// Attacks made during the current attack turn (Windfury).
    pub attacks: u8,
    /// Dies if played on this turn number (Tomb Turning); 0 = no.
    #[serde(default)]
    pub doomed_turn: u32,
    /// "Every N turns" effects of this minion: the turns counted so far and the last turn
    /// counted (`Ctx::minion_turn_cycle`).
    #[serde(default)]
    pub cycle: u32,
    #[serde(default)]
    pub cycle_turn: u32,
    /// Deathrattles gained from other cards (Fish of N'Zoth); only their Deathrattle runs.
    #[serde(default)]
    pub gained_dr: Vec<CardId>,
    /// Temporary Deathrattles ("copy its Deathrattle until next turn"), combined with
    /// `temp_dr_until` (the owner's turn at whose start they end; 0 = none).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub temp_dr: Vec<CardId>,
    #[serde(default)]
    pub temp_dr_until: u32,
    /// Custom "Deathrattle: summon N copies of card" attached without an enchantment id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summon_dr: Vec<SummonDr>,
    /// Fading Reflection deathrattles (full minion copies) from 825e/825_Ge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fading_reflections: Vec<ReflectedDr>,
    /// Timewarped Magnanimoose: minions the attached enchantment summons and copies to hand.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub magnanimoose_pool: Vec<Minion>,
    /// Rally abilities copied from other minions (BG34_Giant_601 Stoneshell).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gained_rally: Vec<CardId>,
    /// Stat change history for debugging / the UI (empty unless logging).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mods: Vec<StatMod>,
}

impl Minion {
    pub fn new(eid: EntityId, card: CardId) -> Minion {
        let d = db().get(card);
        debug_assert!(d.kind == CardKind::Minion, "{} is not a minion", d.id);
        let ds = d.kw.has(Kw::DIVINE_SHIELD);
        Minion {
            eid,
            card,
            atk: d.atk,
            hp: d.hp,
            max_hp: d.hp,
            kw: d.kw,
            bonus_kw: Kw::NONE,
            ever_kw: Kw(d.kw.0 & Kw::EVER_TRACKED.0),
            shield_hits: if ds { 1 } else { 0 },
            shield_max: 1,
            races: d.races,
            tier: d.tier,
            golden: d.is_golden(),
            attached: Vec::new(),
            attachment_data: Vec::new(),
            pool_copies: 0,
            pool_parts: Vec::new(),
            triple_reward: d.is_golden(),
            counter: 0,
            mission_progress: 0,
            mission_done: false,
            gift_data: 0,
            first_play_reward_used: false,
            pbonus_atk: 0,
            pbonus_hp: 0,
            aura_atk: 0,
            modular: None,
            temp_atk: 0,
            temp_hp: 0,
            tavern_temp_atk: 0,
            tavern_temp_hp: 0,
            tavern_held_atk: 0,
            tavern_held_hp: 0,
            temp_kw: Kw::NONE,
            activations: 0,
            destroyed: false,
            attacked: false,
            skipped: false,
            rotation_ptr: 0,
            summoned_attacker: 0,
            was_reborn: false,
            reborn_from: 0,
            attacks_made: 0,
            original: eid,
            copied_attacks_made: 0,
            killed_by: 0,
            peak_atk: d.atk,
            peak_hp: d.hp,
            combat_only: false,
            created_in_combat: false,
            not_targetable_next: false,
            gems: 0,
            gem_atk: 0,
            gem_hp: 0,
            blood_gems: vec![],
            avenge: 0,
            attacks: 0,
            doomed_turn: 0,
            cycle: 0,
            cycle_turn: 0,
            gained_dr: Vec::new(),
            temp_dr: Vec::new(),
            temp_dr_until: 0,
            summon_dr: Vec::new(),
            fading_reflections: Vec::new(),
            magnanimoose_pool: Vec::new(),
            gained_rally: Vec::new(),
            mods: Vec::new(),
        }
    }

    /// A triple of a Mission minion can complete its Mission again: a finished one starts over,
    /// unfinished partial progress is kept (the caller sets `mission_progress` before calling).
    pub fn reset_mission(&mut self) {
        if self.mission_done {
            self.mission_done = false;
            self.mission_progress = 0;
        }
    }

    pub fn attachment_data_at(&self, index: usize) -> i32 {
        self.attachment_data
            .get(index)
            .copied()
            .unwrap_or(self.gift_data)
    }

    pub fn attach(&mut self, card: CardId, data: i32) {
        while self.attachment_data.len() < self.attached.len() {
            self.attachment_data.push(self.gift_data);
        }
        self.attached.push(card);
        self.attachment_data.push(data);
    }

    pub fn extend_attachments_from(&mut self, other: &Minion) {
        for (i, &card) in other.attached.iter().enumerate() {
            self.attach(card, other.attachment_data_at(i));
        }
    }

    pub fn def(&self) -> &'static crate::cards::CardDef {
        db().get(self.card)
    }
    pub fn name(&self) -> &'static str {
        &db().get(self.card).name
    }
    pub fn normal_card(&self) -> CardId {
        db().normal_of(self.card)
    }

    pub fn visit_pool_parts(&self, mut f: impl FnMut(CardId, u16)) {
        if self.pool_copies == 0 {
            return;
        }
        if self.pool_parts.is_empty() {
            f(self.normal_card(), self.pool_copies as u16);
        } else {
            for &(card, n) in &self.pool_parts {
                f(card, n as u16);
            }
        }
    }
    pub fn pool_entries(&self) -> Vec<(CardId, u16)> {
        let mut entries = vec![];
        self.visit_pool_parts(|c, n| entries.push((c, n)));
        entries
    }
    pub fn has(&self, k: Kw) -> bool {
        self.kw.has(k)
    }
    pub fn is(&self, r: Races) -> bool {
        self.races.intersects(r)
    }
    pub fn alive(&self) -> bool {
        self.hp > 0 && !self.destroyed
    }
    pub fn is_card(&self, id: &str) -> bool {
        let c = db().get(self.card);
        c.id == id || c.normal.map(|n| db().get(n).id == id).unwrap_or(false)
    }
    /// Same as `is_card` with a resolved (normal-form) id: no string comparison.
    #[inline]
    pub fn is_card_id(&self, normal: CardId) -> bool {
        self.card == normal || db().get(self.card).normal == Some(normal)
    }

    /// Add stats (health also raises max health). Tracks peaks for death memory.
    pub fn add_stats(&mut self, atk: i32, hp: i32) {
        if crate::script::script(self.card)
            .is_some_and(|s| s.has_flag(crate::script::flag::NO_STAT_GAIN))
        {
            return;
        }
        // Saturating: runaway doubling effects must not wrap around.
        self.atk = self.atk.saturating_add(atk).max(0);
        self.max_hp = self.max_hp.saturating_add(hp);
        self.hp = self.hp.saturating_add(hp);
        if self.max_hp < 1 {
            self.max_hp = 1;
        }
        self.peak_atk = self.peak_atk.max(self.atk);
        self.peak_hp = self.peak_hp.max(self.hp);
    }

    pub(crate) fn add_temp_stats(&mut self, atk: i32, hp: i32, in_tavern: bool) {
        let (old_a, old_h) = (self.atk, self.max_hp);
        self.add_stats(atk, hp);
        let (a, h) = (
            self.atk.saturating_sub(old_a),
            self.max_hp.saturating_sub(old_h),
        );
        self.temp_atk = self.temp_atk.saturating_add(a);
        self.temp_hp = self.temp_hp.saturating_add(h);
        if in_tavern {
            self.tavern_temp_atk = self.tavern_temp_atk.saturating_add(a);
            self.tavern_temp_hp = self.tavern_temp_hp.saturating_add(h);
        }
    }

    /// Permanent gains take priority over removable held auras at the stat cap.
    pub(crate) fn add_stats_under_tavern_held(&mut self, atk: i32, hp: i32, bonus: i32) {
        if bonus > 0 {
            self.sync_tavern_held(0);
        }
        self.add_stats(atk, hp);
        if bonus > 0 {
            self.sync_tavern_held(bonus);
        }
    }

    pub(crate) fn sync_tavern_held(&mut self, bonus: i32) {
        self.add_stats(-self.tavern_held_atk, -self.tavern_held_hp);
        let (a, h) = (self.atk, self.max_hp);
        self.add_stats(bonus, bonus);
        self.tavern_held_atk = self.atk.saturating_sub(a);
        self.tavern_held_hp = self.max_hp.saturating_sub(h);
    }

    pub(crate) fn keep_tavern_buffs(&mut self) {
        self.tavern_held_atk = 0;
        self.tavern_held_hp = 0;
        self.temp_atk = self.temp_atk.saturating_sub(self.tavern_temp_atk);
        self.temp_hp = self.temp_hp.saturating_sub(self.tavern_temp_hp);
        self.tavern_temp_atk = 0;
        self.tavern_temp_hp = 0;
    }

    pub fn set_stats(&mut self, atk: i32, hp: i32) {
        if crate::script::script(self.card)
            .is_some_and(|s| s.has_flag(crate::script::flag::NO_STAT_GAIN))
        {
            return;
        }
        self.atk = atk.max(0).saturating_add(self.aura_atk);
        self.hp = hp;
        self.max_hp = hp;
        self.peak_atk = self.peak_atk.max(self.atk);
        self.peak_hp = self.peak_hp.max(self.hp);
    }

    /// Fixed stats ("a 3/3 copy", "set its stats to 2") under the player's continuous bonuses
    /// already on the minion (`pbonus_*`: Eternal Knight, the Undead army...), which stay marked as
    /// applied. Raw `set_stats` stays for exact snapshots (copies, Robust Evolution...).
    pub fn set_base_stats(&mut self, atk: i32, hp: i32) {
        self.set_stats(
            atk.saturating_add(self.pbonus_atk),
            hp.saturating_add(self.pbonus_hp),
        );
    }

    /// Give keywords for good. One the minion only had "until next turn" stays with it: it
    /// is no longer temporary (`Ctx::give_kw_temp` keeps its own marks).
    pub fn give(&mut self, k: Kw) {
        if k.has(Kw::DIVINE_SHIELD) && !self.kw.has(Kw::DIVINE_SHIELD) {
            self.shield_hits = self.shield_max.max(1);
        }
        self.ever_kw.set(Kw(k.0 & Kw::EVER_TRACKED.0));
        self.kw.set(k);
        self.bonus_kw.set(k);
        self.temp_kw.clear(k);
    }

    pub fn remove(&mut self, k: Kw) {
        // Remember keywords that were true before they are lost (shield popped, Venomous
        // consumed, Stealth broken): Reborn's Bonus Keyword behavior restores them.
        self.ever_kw.set(Kw(self.kw.0 & Kw::EVER_TRACKED.0));
        self.kw.clear(k);
        self.bonus_kw.clear(k);
        self.temp_kw.clear(k);
        if k.has(Kw::DIVINE_SHIELD) {
            self.shield_hits = 0;
        }
    }

    /// Record a stat change (merging consecutive adds from the same source).
    pub fn record(&mut self, src: Option<CardId>, kind: ModKind, atk: i32, hp: i32) {
        self.record_with_client_id(src, kind, atk, hp, None);
    }

    pub(crate) fn record_with_client_id(
        &mut self, src: Option<CardId>, kind: ModKind, atk: i32, hp: i32,
        client_card_id: Option<&str>,
    ) {
        if kind == ModKind::Add
            && let Some(last) = self.mods.last_mut()
            && last.kind == ModKind::Add
            && last.src == src
            && last.client_card_id.as_deref() == client_card_id
        {
            last.atk = last.atk.saturating_add(atk);
            last.hp = last.hp.saturating_add(hp);
            return;
        }
        self.mods.push(StatMod {
            src, kind, atk, hp, client_card_id: client_card_id.map(str::to_owned),
            keywords: Kw::NONE, temp: false, expired: false,
        });
    }

    /// 记录一条关键词附魔行。零售每次授予都挂一个新实体，所以这里不与数值行合并。
    pub fn record_keyword(
        &mut self, src: Option<CardId>, client_card_id: &str, kw: Kw, temp: bool,
    ) {
        self.mods.push(StatMod {
            src,
            kind: ModKind::Add,
            atk: 0,
            hp: 0,
            client_card_id: Some(client_card_id.to_owned()),
            keywords: kw,
            temp,
            expired: false,
        });
    }

    /// 把本回合到期的临时关键词附魔行标记为过期（行保留，顺序不变）。
    pub fn expire_keyword_rows(&mut self, temp_kw: Kw) {
        for row in self.mods.iter_mut() {
            if row.temp && !row.expired && row.keywords.0 & temp_kw.0 != 0 {
                row.expired = true;
            }
        }
    }

    pub fn has_attached(&self, id: &str) -> bool {
        self.attached.iter().any(|c| db().get(*c).id == id)
    }
}

/// A card in hand, in the tavern, or offered by a Discover.
/// Keep minions inline: boxing every hand/shop item would add an allocation to ordinary
/// draws and clones just to shrink the spell variant.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Item {
    Minion(Minion),
    /// A spell with an optional numeric parameter (Triple Reward tier, Lockbox turns...).
    Spell {
        card: CardId,
        data: i32,
    },
}

impl Item {
    pub fn card(&self) -> CardId {
        match self {
            Item::Minion(m) => m.card,
            Item::Spell { card, .. } => *card,
        }
    }
    pub fn as_minion(&self) -> Option<&Minion> {
        match self {
            Item::Minion(m) => Some(m),
            _ => None,
        }
    }
    pub fn as_minion_mut(&mut self) -> Option<&mut Minion> {
        match self {
            Item::Minion(m) => Some(m),
            _ => None,
        }
    }
    pub fn spell(card: CardId) -> Item {
        Item::Spell { card, data: 0 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct HandCard {
    pub hid: EntityId,
    pub item: Item,
    /// Turns until this card can be played (0 = playable).
    pub locked: u8,
    /// Paired card: when one is played the other is discarded (Kith'ix, Willbreaker).
    pub link: EntityId,
    /// Linked group (golden Wandering Willbreaker / Faceless Operative: 4 cards, play 2, the rest
    /// are discarded): group id (0 = none) and plays left.
    #[serde(default)]
    pub group: EntityId,
    #[serde(default)]
    pub group_left: u8,
    /// Removed from hand at the end of the turn (Spellcraft spells).
    #[serde(default)]
    pub temporary: bool,
    /// Spellcraft spell: the minion that gave it (0 = none).
    #[serde(default)]
    pub src: EntityId,
    /// Choose One card with both effects combined (Fandral's Fortune).
    #[serde(default)]
    pub combined: bool,
    /// Locked until the effect that gave it lets go, not for a number of turns: Thorim's Tier 7
    /// minion (60 Gold spent), Faelin's three (their Tavern Tier reached). The card is in the hand
    /// from the start like any locked card; `locked` stays 1 while it is held.
    #[serde(default)]
    pub held: bool,
    /// What lets a held card go belongs to the card, not to the Hero Power that gave it, so it also
    /// unlocks after that power is replaced: the Gold the player still has to spend before it
    /// unlocks (Thorim: 60 at the pick), or 0 for a card that unlocks when the Tavern reaches its
    /// Tier (Faelin).
    #[serde(default)]
    pub held_gold: i32,
}

/// The most Secrets a player can have in play (a rule of the game; the observation has a
/// slot for each, `obs::N_SECRETS`).
pub const MAX_SECRETS: usize = 5;

/// What a card waiting in `Player::hand_queue` keeps until it reaches the hand (its link and its
/// Dark Gifts).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct QueueMark {
    /// The hand id reserved for the card (a linked partner names it).
    #[serde(default)]
    pub hid: EntityId,
    /// Its linked partner (`HandCard::link`).
    #[serde(default)]
    pub link: EntityId,
    /// Dark Gifts picked with it whose "when attached" effect is still to run.
    #[serde(default)]
    pub gifts: Vec<CardId>,
    /// A temporary card (a trinket's Spellcraft spell, `Ctx::give_temp_spell`): it leaves at
    /// the end of the turn while it waits, and is temporary in the hand (`HandCard::temporary`,
    /// with `src`).
    #[serde(default)]
    pub temporary: bool,
    #[serde(default)]
    pub src: EntityId,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ShopSlot {
    pub sid: EntityId,
    pub item: Item,
    /// Frozen: kept at the next turn start (the Freeze button freezes the Tavern's current
    /// contents only; later additions are not frozen).
    #[serde(default)]
    pub frozen: bool,
    /// Buy price override for this card (Chillmere Mosaic: "They cost (1)").
    #[serde(default)]
    pub price: Option<i32>,
    /// Kept from last turn by a Freeze: not a new card of the turn-start refill (effects
    /// that act on the cards a Refresh brought in skip it).
    #[serde(default)]
    pub kept: bool,
    /// Put there by the default Refresh fill. These have the lowest priority for the Tavern's 7
    /// slots: a card an effect adds (an extra offer, Fodder...) takes the place of one of them when
    /// the Tavern is full.
    #[serde(default)]
    pub filled: bool,
}

impl ShopSlot {
    pub fn new(sid: EntityId, item: Item) -> ShopSlot {
        ShopSlot {
            sid,
            item,
            frozen: false,
            price: None,
            kept: false,
            filled: false,
        }
    }
}

/// Per-player counters for "this game" effects and triggers.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PlayerStats {
    /// You buffed a Tavern minion this game (trinket offer conditions).
    #[serde(default)]
    pub tavern_buffed: bool,
    /// Ballers sold this game (Baller Portrait offer condition).
    #[serde(default)]
    pub ballers_sold: i32,
    pub spells_cast: i32,
    pub tavern_spells_cast: i32,
    pub battlecries_triggered: i32,
    pub deathrattles_triggered: i32,
    pub elementals_played: i32,
    pub cards_played: i32,
    pub cards_discarded: i32,
    pub golden_played: i32,
    pub minions_bought: i32,
    pub cards_bought: i32,
    pub minions_sold: i32,
    pub gold_spent_total: i32,
    pub gold_spent_turn: i32,
    pub refreshes: i32,
    // "this game" type bonuses (applied to instances as `pbonus_*`)
    pub undead_atk: i32,
    /// Health your Undead have this game: only Butchering cast with a Tavern-spell bonus gives any
    /// (the bonus's Health part).
    #[serde(default)]
    pub undead_hp: i32,
    pub beetle_atk: i32,
    pub beetle_hp: i32,
    pub eternal_knight_deaths: i32,
    /// Eternal Portrait (greater): +4/+2 for Eternal Knights per friendly Undead death.
    #[serde(default)]
    pub knight_bonus: i32,
    /// Extra stats Blood Gems give on top of the base +1/+1.
    pub gem_atk: i32,
    pub gem_hp: i32,
    #[serde(default)]
    pub elementals_played_turn: i32,
    #[serde(default)]
    pub battlecries_turn: i32,
    /// Spellcraft spells cast this turn / this game.
    #[serde(default)]
    pub spellcraft_cast_turn: i32,
    #[serde(default)]
    pub spellcraft_cast: i32,
    /// "Your Volumizers have +X this game (wherever they are)", incl. magnetized ones.
    #[serde(default)]
    pub volumizer_atk: i32,
    #[serde(default)]
    pub volumizer_hp: i32,
    /// Magnetizations this game, from hand or by effects (Dr. Boom's Monster).
    #[serde(default)]
    pub magnetized: i32,
    /// "Your Elementals give an extra +N/+N this game" (Timewarped Swirler).
    #[serde(default)]
    pub elem_give_atk: i32,
    #[serde(default)]
    pub elem_give_hp: i32,
    /// Extra stats Tavern spells give.
    pub spell_atk: i32,
    pub spell_hp: i32,
    /// Damage your hero has taken this game (armor included, rewound damage too).
    #[serde(default)]
    pub damage_taken_total: i32,
    /// Friendly minions that died in the current combat (Rot Hide Gnoll's passive). Combat-only
    /// scratch reset at combat start/end; not part of hidden stats.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub friendly_dead_combat: i32,
    /// "Your <type> have +a/+h this game (wherever they are)": (Races.0, atk, hp); stacks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub race_bonus: Vec<(u16, i32, i32)>,
    /// Minions bought this turn (BG37_HERO_300p Strategic Edge).
    #[serde(default)]
    pub minions_bought_turn: i32,
    /// Ancestral Automatons summoned this game (BG_TTN_401 "each other ... you've summoned").
    #[serde(default)]
    pub automatons_summoned: i32,
    /// Discarded Growing Oozes. Each improves the next discard effect by +2/+1.
    #[serde(default)]
    pub growing_ooze_bonus: i32,
    /// "The next N Tavern spells cost (amount) less this turn" (BG34_Giant_008 Seer).
    #[serde(default)]
    pub spell_discount_uses: i32,
    #[serde(default)]
    pub spell_discount_amount: i32,
    /// "Minions in the Tavern from Tier N and below have +a/+h this game" (BG35_152):
    /// (max tier, +atk, +hp); applies only to Tavern instances.
    #[serde(default)]
    pub tavern_tier_max: u8,
    #[serde(default)]
    pub tavern_tier_atk: i32,
    #[serde(default)]
    pub tavern_tier_hp: i32,
    /// Stats for minions in the Tavern (all / Elementals).
    pub tavern_atk: i32,
    /// Current held Trinket aura, separate from permanent Tavern growth.
    #[serde(default)]
    pub tavern_trinket_bonus: i32,
    pub tavern_hp: i32,
    pub tavern_elemental_atk: i32,
    pub tavern_elemental_hp: i32,
    /// "Minions of <type> in the Tavern have +a/+h this game": (types mask, a, h).
    #[serde(default)]
    pub tavern_race: Vec<(u16, i32, i32)>,
    /// The card whose effect last grew tavern_atk/tavern_hp. The client resolves the icon of
    /// BG_ShopBuff_Ench from it (retail chains to BG28_886 / BG34_Treasure_917 / ...).
    #[serde(default)]
    pub tavern_src: Option<CardId>,
    /// The same for the Elemental bucket (BG_ShopBuff_Elemental_Ench; retail: BG31_815).
    #[serde(default)]
    pub tavern_elemental_src: Option<CardId>,
    /// The same per tavern_race entry, in push order (BG_ShopBuff_MultiRace_Ench).
    #[serde(default)]
    pub tavern_race_src: Vec<Option<CardId>>,
    /// "Improve your future X" counters.
    pub baller_bonus: i32,
    pub lobster_bonus: i32,
    pub last_spell_cast: Option<CardId>,
    /// Instance parameter of the last Tavern spell (e.g. Bloodbinder's Blood Gem).
    #[serde(default)]
    pub last_spell_cast_data: i32,
    pub combats_won: i32,
    pub combats_lost: i32,
    pub won_last: bool,
    pub lost_last: bool,
    pub tied_last: bool,
    /// The last combat: damage dealt to the opponent's hero (> 0: won) or taken (< 0: lost),
    /// after the cap; 0 for a tie. The leaderboard shows everybody's recent results.
    #[serde(default)]
    pub last_damage: i32,
    /// Combats won in a row (> 0) or lost in a row (< 0); a tie starts over at 0.
    #[serde(default)]
    pub streak: i32,
    /// The last combat (diagnostics): the Deity awakened; the largest minion Y'Shaarj
    /// summoned back (Attack + Health, 0 = none).
    #[serde(default)]
    pub last_deity: bool,
    #[serde(default)]
    pub last_returned_max: i32,
    pub damage_taken_outside_combat: i32,
    pub spell_discount_next: i32,
    /// Spells cast this turn (reset at turn start).
    pub spells_cast_turn: i32,
    /// Tavern spells you cast this turn (Inductive Gyroblade).
    #[serde(default)]
    pub tavern_spells_cast_turn: i32,
    /// Cards played this turn (reset at turn start).
    pub cards_played_turn: i32,
    pub minions_played_turn: i32,
    /// Back to Back (BG35_952) cumulative Attack granted to its casts this game.
    #[serde(default)]
    pub back_to_back_atk: i32,
    /// Back to Back (BG35_952) cumulative Health granted to its casts this game.
    #[serde(default)]
    pub back_to_back_hp: i32,
}

fn is_zero(v: &i32) -> bool {
    *v == 0
}

impl PlayerStats {
    pub fn growing_ooze_buff(&self) -> (i32, i32) {
        let health = self.growing_ooze_bonus.max(0).saturating_add(1);
        (health.saturating_mul(2), health)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DeityState {
    pub card: CardId,
    pub atk: i32,
    pub hp: i32,
    pub golden: bool,
    pub reborn: bool,
}

/// A persistent "this game" effect owned by a player (e.g. "After the Tavern is Refreshed this
/// game..."). Its behaviour is the source card's `Script::persistent_event`; each stack fires once.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PlayerEffect {
    pub card: CardId,
    pub stacks: i32,
}

/// Something scheduled for the start of a later turn.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Scheduled {
    pub turns_left: u32,
    pub script: CardId,
    pub target: EntityId,
    pub a: i32,
    pub b: i32,
    /// Only fires if the owner won the combat in between.
    pub if_won: bool,
}

/// A decision the player must make before doing anything else.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Pending {
    HeroSelect {
        options: Vec<CardId>,
    },
    /// Pick one item to add to hand.
    Discover {
        source: CardId,
        options: Vec<Item>,
    },
    /// Pick a Choose One mode (0/1) for `cont`.
    ChooseOne {
        card: CardId,
        cont: Continuation,
    },
    /// Pick a target entity for `cont`.
    Target {
        options: Vec<EntityId>,
        cont: Continuation,
    },
    /// Pick one of several Hero Powers for power slot `slot` (a slot past the last one adds
    /// a new Hero Power).
    HeroPowerChoice {
        options: Vec<CardId>,
        #[serde(default)]
        slot: u8,
    },
    /// Trinket offer: must pick one and pay its cost before anything else. `free`: no cost;
    /// `replace`: the pick replaces that trinket (such offers can't be declined either).
    Trinket {
        options: Vec<CardId>,
        #[serde(default)]
        free: bool,
        #[serde(default)]
        replace: Option<CardId>,
    },
    /// Choose a Quest (with its paired Reward). `types` holds, per option, the minion types
    /// drawn for it when it was offered (`content::draw_quest_types`): of the Quest and of
    /// the Reward, 0 = none.
    Quest {
        options: Vec<(CardId, CardId)>,
        #[serde(default)]
        types: Vec<(u16, u16)>,
        /// 有专用揭示动画时使用的来源卡。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reveal_source: Option<CardId>,
    },
    /// The Timewarped Tavern: `options` are (card, Chronum cost); choosing one buys it and
    /// the visit goes on while something is affordable. The index past the last option
    /// leaves the Tavern.
    Timewarp {
        options: Vec<(Item, i32)>,
        chronum: i32,
        #[serde(default)]
        chronum_spent: i32,
        major: bool,
    },
}

impl Pending {
    pub fn len(&self) -> usize {
        match self {
            Pending::HeroSelect { options } => options.len(),
            Pending::Discover { options, .. } => options.len(),
            Pending::ChooseOne { .. } => 2,
            Pending::Target { options, .. } => options.len(),
            Pending::HeroPowerChoice { options, .. } => options.len(),
            Pending::Trinket { options, .. } => options.len(),
            Pending::Quest { options, .. } => options.len(),
            Pending::Timewarp { options, .. } => options.len() + 1,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// A paid Tavern offer that uses pivot discounts, including hero-power purchases.
    pub fn paid_trinket_offer(&self) -> bool {
        matches!(
            self,
            Pending::Trinket {
                free: false,
                replace,
                ..
            } if crate::engine::Game::trinket_offer_uses_pivots(*replace)
        )
    }
    /// Whether the player may back out of this choice (nothing has been paid or moved yet).
    pub fn cancellable(&self) -> bool {
        match self {
            Pending::ChooseOne { cont, .. } | Pending::Target { cont, .. } => cont.cancellable(),
            // A replacing trinket (Mystery Cube, Trip Vouchers) can't be declined.
            _ => false,
        }
    }
}

/// What to do once a pending target/mode is chosen.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Continuation {
    /// A played minion's Battlecry (the minion is already on the board).
    Battlecry {
        eid: EntityId,
        opt: u8,
        #[serde(default)]
        played: Option<crate::event::PlayInfo>,
    },
    /// One Battlecry source of a played composite minion. Targets are chosen one source
    /// at a time; the multiplier is fixed once for the whole play.
    AttachedBattlecry {
        eid: EntityId,
        card: CardId,
        remaining: Vec<CardId>,
        mult: u32,
        #[serde(default)]
        opt: u8,
        #[serde(default)]
        played: Option<crate::event::PlayInfo>,
    },
    /// Cast a spell that is no longer in hand (already paid).
    Spell { card: CardId, data: i32, opt: u8 },
    /// Play the spell still in hand with id `hid`: pay, remove and cast once the target is
    /// known (cancellable until then).
    HandSpell { hid: EntityId, opt: u8 },
    /// Use the hero power in `slot`: pays and counts the use when executed (cancellable
    /// until then).
    HeroPower {
        opt: u8,
        #[serde(default)]
        slot: u8,
    },
    /// Activate a minion: pays and counts the use when executed (cancellable until then).
    Activate { eid: EntityId },
    /// Second target of an effect already paid for (Vol'jin, Mutanus): runs `card`'s
    /// `followup` script with `first` / `data`.
    Followup {
        card: CardId,
        first: EntityId,
        data: i32,
    },
}

impl Continuation {
    pub fn cancellable(&self) -> bool {
        !matches!(
            self,
            Continuation::Battlecry { .. }
                | Continuation::AttachedBattlecry { .. }
                | Continuation::Spell { .. }
                | Continuation::Followup { .. }
        )
    }
}

/// An active Quest: complete `goal` progress to get `reward`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct QuestState {
    pub card: CardId,
    pub reward: CardId,
    pub progress: i32,
    pub goal: i32,
    /// Quest parameter (Unlikely Duo: the two minion types).
    #[serde(default)]
    pub data: i32,
    /// The minion type shown on the Reward when the pair was offered (Scepter of Guidance,
    /// The Friends Along the Way); 0 = none.
    #[serde(default)]
    pub reward_data: i32,
}

/// One Hero Power with its own use counts and progress counter.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct HeroPowerState {
    pub card: CardId,
    #[serde(default)]
    pub uses_turn: u32,
    #[serde(default)]
    pub uses_game: u32,
    /// Script progress counter ("(3 left!)", improvements...).
    #[serde(default)]
    pub counter: i32,
    /// Cost adjustment (discounts, "costs (1) more after each use").
    #[serde(default)]
    pub cost_mod: i32,
    /// Turns before it can be used again (Snake Eyes).
    #[serde(default)]
    pub cooldown: u8,
    /// Cards remembered by the power (Kurtrus: minions bought).
    #[serde(default)]
    pub memory: Vec<CardId>,
    /// Numbers remembered by the power (Tavish: Attack of loaded minions).
    #[serde(default)]
    pub values: Vec<i32>,
    /// Improvement level ("Improve this").
    #[serde(default)]
    pub level: i32,
}

impl HeroPowerState {
    pub fn new(card: CardId) -> Self {
        HeroPowerState {
            card,
            uses_turn: 0,
            uses_game: 0,
            counter: 0,
            cost_mod: 0,
            cooldown: 0,
            memory: Vec::new(),
            values: Vec::new(),
            level: 0,
        }
    }
}

/// What a player has seen of another player's warband: the one the other took into the last
/// combat between the two. The game shows no warband a player did not fight (the leaderboard
/// has an opponent's Health, Tavern Tier, Trinkets, main minion type and recent results).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Scouted {
    pub board: Arc<Vec<Minion>>,
    /// Turn of that combat (0 = the two have not met).
    pub turn: u32,
}

/// (minion, Attack, maximum Health) as last looked at (`Ctx::mishmash_sync`).
pub type SeenStats = Vec<(EntityId, i32, i32)>;

/// 上一局对战结束时的战队条目（跨局状态）。
///
/// 引擎本身不产生「上一局」语义；由模拟环境在开局前通过 `Game.set_last_warband` 注入
/// （训练默认空）。Timewarped Thief / Master Thief 用它实现「从上一局战队中发现」。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastWarbandEntry {
    pub card: CardId,
    pub atk: i32,
    pub hp: i32,
    /// 关键词位（`Kw::0`；只保留随从实例上真实带有的关键词）。
    pub kw: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Player {
    pub id: PlayerId,
    pub hero: Option<CardId>,
    /// 阿卡莎女王是否已完成转化，用于客户端显示与存档恢复。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub azshara_evolved: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    /// Legacy snapshots recorded only a single spent draft reroll.
    pub draft_reroll_used: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub draft_rerolls_by_slot: Vec<u16>,
    /// Hero Powers: the hero's own first, then any extra ones (Genn, Reinvigorating Light...).
    #[serde(default)]
    pub powers: Vec<HeroPowerState>,
    pub health: i32,
    /// 英雄生命值上限。旧存档由英雄牌面与已装备技能推断。
    #[serde(default)]
    pub max_health: i32,
    pub armor: i32,
    pub alive: bool,
    /// Final placement (1..=8), 0 while alive.
    pub placement: u8,
    pub tier: u8,
    pub gold: i32,
    pub max_gold_bonus: i32,
    pub gold_next_turn: i32,
    pub upgrade_cost: i32,
    pub board: Vec<Minion>,
    pub hand: Vec<HandCard>,
    pub shop: Vec<ShopSlot>,
    pub free_refreshes: i32,
    pub trinkets: Vec<CardId>,
    /// Hidden trinket enchantments: (trinket card, enchantment id, Script1, Script2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trinket_buffs: Vec<(CardId, String, i32, i32)>,
    /// Hidden Soul Fermenter extra saved minions per trinket card.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trinket_saved: Vec<(CardId, Vec<Minion>)>,
    pub dark_gift_uses: u32,
    pub dark_gift_used_turn: bool,
    pub deity: Option<DeityState>,
    pub stats: PlayerStats,
    pub pending: Vec<Pending>,
    pub scheduled: Vec<Scheduled>,
    /// Persistent "this game" effects (see `PlayerEffect`).
    #[serde(default)]
    pub effects: Vec<PlayerEffect>,
    /// Fodders to add to the next Refreshes: `fodder_queue[i]` for the i-th next one.
    #[serde(default)]
    pub fodder_queue: Vec<u8>,
    /// "Golden until next turn" minions to revert at the next turn start: (eid, card, atk,
    /// hp) = the original card and the stats the golden form added.
    #[serde(default)]
    pub revert_golden: Vec<(EntityId, CardId, i32, i32)>,
    /// Minions owed to a combat "when you have space" until actually summoned (Tavish's Lock
    /// and Load): (source card, minion, attacks a random enemy when summoned).
    #[serde(default)]
    pub owed: Vec<(CardId, Minion, bool)>,
    /// Cards from protected sources (Trinkets, Quest Rewards) waiting for hand space (official
    /// trinket rules 2026-04-06).
    #[serde(default)]
    pub hand_queue: Vec<Item>,
    /// Per-hand-spell extra stats (Squirky): (hand id, +atk, +hp) consumed by the cast.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hand_spell_bonus: Vec<(EntityId, i32, i32)>,
    /// "The next Battlecry minion you buy costs (1) less" stacks (Future Fighter).
    #[serde(default)]
    pub next_battlecry_discount: i32,
    /// Dawn of the Infinite: bought cards stay locked until this much Gold has been spent
    /// (0 = no lock).
    #[serde(default)]
    pub buy_lock_until_gold: i32,
    /// What each waiting card keeps for when it reaches the hand, in step with
    /// `hand_queue` (a list of another length is stale and ignored).
    #[serde(default)]
    pub hand_queue_marks: Vec<QueueMark>,
    /// Extra Chronum for the next Timewarp visit (Timewarped Investment).
    #[serde(default)]
    pub chronum_saved: i32,
    /// Timewarped Tavern visits already opened during the match.
    #[serde(default)]
    pub timewarp_visits: u32,
    /// Spendable until this recruit turn ends, including after leaving Timewarp.
    #[serde(default)]
    pub chronum_balance: i32,
    #[serde(default)]
    pub chronum_granted_turn: u32,
    #[serde(default)]
    pub buddy_button: Option<crate::experimental::BuddyButton>,
    /// Only direct Timewarp purchases may extend the hand.
    #[serde(default)]
    pub timewarp_hand_limit: usize,
    /// Improvement levels of non-minion cards ("improve this" on Rewards...).
    #[serde(default)]
    pub levels: Vec<(CardId, i32)>,
    /// Secrets in play (Akazamzarak): one-shot combat triggers, removed when they fire.
    #[serde(default)]
    pub secrets: Vec<CardId>,
    /// Tier 7 is unlocked for this player (Norgannon's Reward).
    #[serde(default)]
    pub tier7: bool,
    /// Active Quests; completed ones become `rewards`.
    #[serde(default)]
    pub quests: Vec<QuestState>,
    /// Quest Rewards owned (passive effects, dispatched like trinkets).
    #[serde(default)]
    pub rewards: Vec<CardId>,
    /// Progress counters of cards that are not minions (trinkets, hero powers...).
    #[serde(default)]
    pub counters: Vec<(CardId, i32)>,
    /// Active provenance of Cube-generated lesser trinkets.
    #[serde(default)]
    pub cube_sources: Vec<CardId>,
    /// Targets of unresolved transforming Discovers, in pending-menu stack order.
    #[serde(default)]
    pub discover_targets: Vec<(CardId, EntityId)>,
    /// The minions wearing hats of Asher the Haberdasher, one entry per +1/+1 hat: a hat
    /// passes to a friendly minion when its wearer is sold (`Ctx::pass_hats`).
    #[serde(default)]
    pub hats: Vec<EntityId>,
    /// A triple check was held back by an open target / Choose One menu
    /// (`Ctx::check_triples`): it runs when the menu is answered or cancelled.
    #[serde(default)]
    pub triples_held: bool,
    pub ended_turn: bool,
    pub last_opponent: Option<PlayerId>,
    /// Whether a minion successfully joined this player's side in their latest combat.
    #[serde(default)]
    pub summoned_last_combat: bool,
    /// Opponents of the most recent combats, newest last (None = the ghost); matchmaking avoids
    /// them.
    #[serde(default)]
    pub recent_opponents: Vec<Option<PlayerId>>,
    /// Opponent for this turn's combat, known during recruit (None with `next_is_ghost`).
    #[serde(default)]
    pub next_opponent: Option<PlayerId>,
    #[serde(default)]
    pub next_is_ghost: bool,
    /// 上一局对战结束时的战队快照（跨局状态，由环境按座位注入；默认空）。
    #[serde(default)]
    pub last_warband: Vec<LastWarbandEntry>,
    /// Board at the end of the last recruit phase (ghost snapshot / scouting).
    pub last_board: Vec<Minion>,
    /// The warband this player took into the most recent *completed* combat round.
    /// `last_board` already holds this turn's finished board during the recruit phase. Only
    /// the player it fought has seen it: observations go through `Game::known_board`.
    #[serde(default)]
    pub seen_board: Vec<Minion>,
    /// What this player has seen of the others, by player id (`Game::known_board`).
    #[serde(default)]
    pub scouted: Vec<Scouted>,
    /// Diagnostics only: this seat is shown every warband of the last completed round (more than
    /// the game shows).
    #[serde(default)]
    pub sees_all_boards: bool,
    pub actions_this_turn: u32,
    /// Presses of the Freeze button this turn (`RulesConfig::freeze_presses_per_turn`).
    #[serde(default)]
    pub freezes_this_turn: u32,
    /// This seat is exempt from `RulesConfig::turn_action_caps` (e.g. a person's seat in a
    /// game whose other seats are capped). Set by the host (`DebugCmd::ActionCap`); without
    /// a cap table nobody is capped anyway.
    #[serde(default)]
    pub uncapped: bool,
    /// This turn is skipped (Faelin / A. F. Kay): no Gold, only Freeze and End Turn.
    #[serde(default)]
    pub skipping: bool,
    /// Per-turn progress of non-minion cards ("the first Pirate you buy each turn..."),
    /// cleared at the start of each turn.
    #[serde(default)]
    pub turn_data: Vec<(CardId, i32)>,
    /// Health half of the current-turn Tavern bonus; attack is turn_data[BG32_873].
    #[serde(default)]
    pub tavern_turn_health: i32,
    /// Turn of the Greater Trinket offer when moved (Ornate Clock; 0 = rules default), and
    /// whether it happened.
    #[serde(default)]
    pub greater_turn: u32,
    #[serde(default)]
    pub greater_offered: bool,
    /// The next trinket offer is Lesser (Mysterious Orb).
    #[serde(default)]
    pub next_trinket_lesser: bool,
    /// The discounted "pivot" options of the current regular trinket offer: of the top-most paid
    /// offer when two are open at once.
    #[serde(default)]
    pub trinket_pivots: Vec<CardId>,
    /// The discounts of the paid trinket offers that wait under the top-most one (a Reward's offer
    /// opened on a trinket turn): each offer keeps its own and gets them back when the offer above
    /// it is settled.
    #[serde(default)]
    pub trinket_pivot_stack: Vec<Vec<CardId>>,
    /// Mishmash bookkeeping in the Tavern (`Ctx::mishmash_sync`): the Attack and maximum
    /// Health each Amalgam on the board had when a Mishmash last looked. `None` while no
    /// Mishmash is watching.
    #[serde(default)]
    pub mishmash_seen: Option<SeenStats>,
    /// Log lines of this player's start-of-turn effects (only when logging; for the UI).
    #[serde(default)]
    pub turn_events: Vec<String>,
}

impl Player {
    pub fn hero_health_limit(&self) -> i32 {
        if self.max_health > 0 {
            return self.max_health;
        }
        let printed = self.hero.map_or(30, |hero| db().get(hero).hp).max(30);
        if self.has_power_id(crate::cardid!("TB_BaconShop_HP_035")) {
            printed.max(60)
        } else {
            printed.max(self.health)
        }
    }
    pub fn normalize_timewarp_hand_limit(&mut self, base: usize) {
        self.timewarp_hand_limit = if self.hand.len() > base {
            self.hand.len()
        } else {
            0
        };
    }

    /// The marks of the waiting cards, one per card (rebuilt empty when something else
    /// changed the queue without them).
    pub fn queue_marks(&mut self) -> &mut Vec<QueueMark> {
        if self.hand_queue_marks.len() != self.hand_queue.len() {
            self.hand_queue_marks = vec![QueueMark::default(); self.hand_queue.len()];
        }
        &mut self.hand_queue_marks
    }

    /// Take waiting card `i` out of the queue with its mark.
    pub fn queue_take(&mut self, i: usize) -> (Item, QueueMark) {
        let mark = self.queue_marks().remove(i);
        (self.hand_queue.remove(i), mark)
    }

    /// End of the turn: temporary cards (Spellcraft spells) leave the hand, and the queue
    /// of cards waiting for hand space; this is not a discard.
    pub fn drop_temporary_cards(&mut self) {
        self.hand.retain(|h| !h.temporary);
        let mut i = 0;
        while i < self.hand_queue.len() {
            if self.queue_marks()[i].temporary {
                self.queue_take(i);
            } else {
                i += 1;
            }
        }
    }

    pub fn new(id: PlayerId) -> Player {
        Player {
            id,
            hero: None,
            azshara_evolved: false,
            draft_reroll_used: false,
            draft_rerolls_by_slot: Vec::new(),
            powers: Vec::new(),
            health: 30,
            max_health: 30,
            armor: 0,
            alive: true,
            placement: 0,
            tier: 1,
            gold: 0,
            max_gold_bonus: 0,
            gold_next_turn: 0,
            upgrade_cost: 0,
            board: Vec::new(),
            hand: Vec::new(),
            shop: Vec::new(),
            free_refreshes: 0,
            trinkets: Vec::new(),
            trinket_buffs: Vec::new(),
            trinket_saved: Vec::new(),
            dark_gift_uses: 0,
            dark_gift_used_turn: false,
            deity: None,
            stats: PlayerStats::default(),
            pending: Vec::new(),
            scheduled: Vec::new(),
            effects: Vec::new(),
            fodder_queue: Vec::new(),
            counters: Vec::new(),
            cube_sources: Vec::new(),
            discover_targets: Vec::new(),
            hats: Vec::new(),
            quests: Vec::new(),
            rewards: Vec::new(),
            tier7: false,
            revert_golden: Vec::new(),
            secrets: Vec::new(),
            levels: Vec::new(),
            owed: Vec::new(),
            hand_queue: Vec::new(),
            hand_queue_marks: Vec::new(),
            hand_spell_bonus: Vec::new(),
            next_battlecry_discount: 0,
            buy_lock_until_gold: 0,
            chronum_saved: 0,
            timewarp_visits: 0,
            chronum_balance: 0,
            chronum_granted_turn: 0,
            buddy_button: None,
            timewarp_hand_limit: 0,
            triples_held: false,
            ended_turn: false,
            last_opponent: None,
            summoned_last_combat: false,
            recent_opponents: Vec::new(),
            next_opponent: None,
            next_is_ghost: false,
            last_warband: Vec::new(),
            last_board: Vec::new(),
            seen_board: Vec::new(),
            scouted: Vec::new(),
            sees_all_boards: false,
            uncapped: false,
            actions_this_turn: 0,
            freezes_this_turn: 0,
            skipping: false,
            turn_data: Vec::new(),
            tavern_turn_health: 0,
            greater_turn: 0,
            greater_offered: false,
            next_trinket_lesser: false,
            trinket_pivots: Vec::new(),
            trinket_pivot_stack: Vec::new(),
            mishmash_seen: None,
            turn_events: Vec::new(),
        }
    }

    /// The primary (hero's own) Hero Power.
    pub fn hero_power(&self) -> Option<CardId> {
        self.powers.first().map(|h| h.card)
    }
    pub fn power_cards(&self) -> impl Iterator<Item = CardId> + '_ {
        self.powers.iter().map(|h| h.card)
    }
    pub fn has_power(&self, id: &str) -> bool {
        self.powers.iter().any(|h| db().get(h.card).id == id)
    }
    /// State of the Hero Power `card` (first match).
    pub fn power_of(&self, card: CardId) -> Option<&HeroPowerState> {
        self.powers.iter().find(|h| h.card == card)
    }

    pub fn draft_reroll_count(&self) -> u32 {
        self.draft_rerolls_by_slot.iter().map(|&count| u32::from(count)).sum::<u32>()
            + u32::from(self.draft_reroll_used)
    }
    pub fn power_of_mut(&mut self, card: CardId) -> Option<&mut HeroPowerState> {
        self.powers.iter_mut().find(|h| h.card == card)
    }
    /// Put `card` in power slot `slot` with fresh counters (a slot past the end appends).
    pub fn set_hero_power(&mut self, slot: usize, card: CardId) {
        let st = HeroPowerState::new(card);
        if slot < self.powers.len() {
            self.powers[slot] = st;
        } else {
            self.powers.push(st);
        }
    }
    /// Record a combat opponent (None = the ghost) for matchmaking (keeps the last 2).
    pub fn note_opponent(&mut self, o: Option<PlayerId>) {
        self.recent_opponents.push(o);
        if self.recent_opponents.len() > 2 {
            self.recent_opponents.remove(0);
        }
    }
    pub fn hero_is(&self, id: &str) -> bool {
        self.hero.map(|h| db().get(h).id == id).unwrap_or(false)
    }
    /// Any Tavern card is frozen.
    pub fn is_frozen(&self) -> bool {
        self.shop.iter().any(|s| s.frozen)
    }
    /// Freeze (or unfreeze) everything currently in the Tavern.
    pub fn set_frozen(&mut self, on: bool) {
        for s in self.shop.iter_mut() {
            s.frozen = on;
        }
    }
    pub fn has_reward(&self, id: &str) -> bool {
        self.rewards.iter().any(|t| db().get(*t).id == id)
    }
    pub fn has_trinket(&self, id: &str) -> bool {
        self.trinket_effects().any(|t| db().get(t).id == id)
    }
    /// Effects in the Hero Power slots (Kiri's Eclipse) are still Trinkets. Pure
    /// display and hook-order code keeps the two physical locations separate.
    pub fn trinket_effects(&self) -> impl Iterator<Item = CardId> + Clone + '_ {
        trinket_effects(&self.trinkets, &self.powers)
    }
    /// Resolved-id variants for hot paths (`cardid!`).
    #[inline]
    pub fn has_trinket_id(&self, t: CardId) -> bool {
        // (`base`: Souvenir Stand's copy counts as the trinket.)
        self.trinket_effects().any(|x| x.base() == t.base())
    }
    #[inline]
    pub fn trinket_count(&self, t: CardId) -> u32 {
        self.trinket_effects()
            .filter(|x| x.base() == t.base())
            .count() as u32
    }
    #[inline]
    pub fn has_reward_id(&self, t: CardId) -> bool {
        self.rewards.contains(&t)
    }
    #[inline]
    pub fn has_power_id(&self, hp: CardId) -> bool {
        self.powers.iter().any(|h| h.card == hp)
    }
    pub fn count_minions_on_board(&self, id: &str) -> (usize, usize) {
        let mut n = 0;
        let mut g = 0;
        for m in &self.board {
            if m.is_card(id) {
                if m.golden { g += 1 } else { n += 1 }
            }
        }
        (n, g)
    }
}

/// Shared finite minion pool: remaining copies per card (indexed by CardId).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Pool {
    pub counts: Vec<u16>,
}

impl Pool {
    pub fn empty() -> Pool {
        Pool {
            counts: vec![0; db().len()],
        }
    }
    pub fn get(&self, c: CardId) -> u16 {
        self.counts[c.0 as usize]
    }
    pub fn take(&mut self, c: CardId) -> bool {
        let n = &mut self.counts[c.0 as usize];
        if *n > 0 {
            *n -= 1;
            true
        } else {
            false
        }
    }
    pub fn put(&mut self, c: CardId, copies: u16) {
        self.counts[c.0 as usize] += copies;
    }
    pub fn return_minion(&mut self, m: &Minion) {
        m.visit_pool_parts(|c, n| self.put(c, n));
    }
}

/// Borrow the active trinket sources without allocating or borrowing unrelated state.
pub fn trinket_effects<'a>(
    trinkets: &'a [CardId],
    powers: &'a [HeroPowerState],
) -> impl Iterator<Item = CardId> + Clone + 'a {
    trinkets.iter().copied().chain(
        powers
            .iter()
            .map(|p| p.card)
            .filter(|c| db().get(*c).kind.is_trinket()),
    )
}
