//! Automatic combat.
//!
//! Flow: snapshot both warbands -> first attacker = side with more minions, then the higher Tavern
//! Tier, then random -> Start of Combat (trinkets, Rewards and Quests, Hero Powers, Tavern-spell
//! effects, minions in hand, minions on the board) -> alternate attacks, each attacker chosen left
//! to right, target random among legal (Taunt first, Stealth excluded) -> deaths, Deathrattles,
//! Reborn, Avenge after every attack -> end when a side is empty or nobody can attack. Survivors'
//! tiers + winner tier = hero damage.

use crate::engine::{CombatRecord, Ctx, Game};
use crate::event::Event;
use crate::script::{Me, flag, script};
use crate::state::Minion;
use crate::types::{EntityId, Kw, PlayerId, Side};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CombatOutcome {
    /// 0 = side 0 won, 1 = side 1 won, 2 = tie.
    pub winner: u8,
    /// Uncapped damage the winner deals (tier + surviving minion tiers).
    pub damage: i32,
    /// The simulator's attack cutoff ended the fight (not an official result).
    pub truncated: bool,
    /// What each side did in the fight.
    pub stats: [CombatStats; 2],
}

/// Counters of one side in one combat (diagnostics: how a warband fights).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CombatStats {
    /// Attacks made.
    pub attacks: u16,
    /// Enemy minions destroyed by this side's Venomous / Poisonous hits.
    pub venom_kills: u16,
    /// Own Divine Shields lost (each one absorbed a hit).
    pub shields_lost: u16,
    /// Own minions that died.
    pub deaths: u16,
    /// Own Deathrattles triggered, minions summoned, Reborn triggers.
    pub deathrattles: u16,
    pub summons: u16,
    pub reborns: u16,
    /// The side's Deity awakened.
    pub deity_wakes: u16,
    /// Y'Shaarj's Deathrattle: the largest minion it summoned back (Attack + Health).
    pub returned_max: u32,
}

fn prepare(mut board: Vec<Minion>) -> Vec<Minion> {
    for m in board.iter_mut() {
        m.attacked = false;
        m.skipped = false;
        m.rotation_ptr = 0;
        m.summoned_attacker = 0;
        m.was_reborn = false;
        m.reborn_from = 0;
        m.attacks_made = 0;
        m.original = m.eid;
        m.copied_attacks_made = 0;
        m.avenge = 0;
        m.destroyed = false;
        m.killed_by = 0;
        m.attacks = 0;
        m.peak_atk = m.atk;
        m.peak_hp = m.hp;
        m.not_targetable_next = false;
    }
    board
}

impl Game {
    /// Simulate one combat. `b = None` means a ghost with the given board and tier.
    /// Persistent effects (hand cards, permanent buffs, counters) are applied to the real
    /// players; board changes stay in the combat copies.
    pub fn simulate_combat(
        &mut self,
        a: PlayerId,
        b: Option<PlayerId>,
        ghost: Option<(Vec<Minion>, u8)>,
    ) -> CombatOutcome {
        self.simulate_combat_mode(a, b, ghost, None)
    }

    /// Continue a visible snapshot immediately before the first normal attack.
    /// Start-of-Combat changes are already in the imported stats and must not run
    /// twice. `first` is the observed attack side, not a fresh random decision.
    /// Hidden opening-death/queued-effect memories are not reconstructed here.
    pub fn simulate_combat_after_start(
        &mut self,
        a: PlayerId,
        b: Option<PlayerId>,
        ghost: Option<(Vec<Minion>, u8)>,
        first: Side,
    ) -> CombatOutcome {
        assert!(first < 2, "combat side must be 0 or 1");
        self.simulate_combat_mode(a, b, ghost, Some(first))
    }

    fn simulate_combat_mode(
        &mut self,
        a: PlayerId,
        b: Option<PlayerId>,
        ghost: Option<(Vec<Minion>, u8)>,
        observed_first: Option<Side>,
    ) -> CombatOutcome {
        let board_a = prepare(self.players[a].board.clone());
        let (board_b, ghost_tier) = match (b, ghost) {
            (Some(pb), _) => (prepare(self.players[pb].board.clone()), 0),
            (None, Some((bd, t))) => (prepare(bd), t),
            (None, None) => (vec![], 1),
        };
        let mut ctx = Ctx::new(self, [board_a, board_b], [Some(a), b], true);
        ctx.frame();
        ctx.cs[0].tier = ctx.g.players[a].tier;
        ctx.cs[1].tier = match b {
            Some(pb) => ctx.g.players[pb].tier,
            None => ghost_tier,
        };
        if b.is_none() {
            ctx.ghost_of[1] = ctx.g.ghost_player.take();
        }
        ctx.first = match observed_first {
            Some(side) => side,
            None => first_attacker(&mut ctx),
        };
        if observed_first.is_some() {
            restore_visible_combat_memory(&mut ctx);
        }
        let out = run(&mut ctx, observed_first.is_none());
        ctx.reset_combat_dead_counters();
        ctx.g.players[a].summoned_last_combat = ctx.cs[0].summoned;
        if let Some(b) = b {
            ctx.g.players[b].summoned_last_combat = ctx.cs[1].summoned;
        }
        let frames = std::mem::take(&mut ctx.frames);
        let log = format!(
            "combat p{a} vs {:?}: winner {} dmg {}{}",
            b,
            out.winner,
            out.damage,
            if out.truncated { " (truncated)" } else { "" }
        );
        drop(ctx);
        self.last_frames = frames;
        self.log(|| log);
        out
    }

    /// Apply a combat result to heroes and record it.
    pub fn apply_combat_result(&mut self, a: PlayerId, b: Option<PlayerId>, out: CombatOutcome) {
        let alive = match self.turn_alive {
            0 => self.alive_count(),
            n => n,
        };
        let cap = self.cfg.damage_cap(self.turn, alive);
        let dmg = match cap {
            Some(c) => out.damage.min(c),
            None => out.damage,
        };
        for (side, p) in [(0, Some(a)), (1, b)] {
            if let Some(p) = p {
                let st = &mut self.players[p].stats;
                st.last_deity = out.stats[side].deity_wakes > 0;
                st.last_returned_max = out.stats[side].returned_max as i32;
            }
        }
        let set_result = |p: &mut crate::state::Player, won: bool, lost: bool| {
            p.stats.won_last = won;
            p.stats.lost_last = lost;
            p.stats.tied_last = !won && !lost;
            p.stats.last_damage = (won as i32 - lost as i32) * dmg;
            p.stats.streak = match (won, lost) {
                (true, _) => p.stats.streak.max(0) + 1,
                (_, true) => p.stats.streak.min(0) - 1,
                _ => 0,
            };
            if won {
                p.stats.combats_won += 1;
            }
            if lost {
                p.stats.combats_lost += 1;
            }
        };
        match out.winner {
            0 => {
                set_result(&mut self.players[a], true, false);
                if let Some(pb) = b {
                    set_result(&mut self.players[pb], false, true);
                    self.damage_hero_after_combat(pb, dmg);
                }
            }
            1 => {
                set_result(&mut self.players[a], false, true);
                if let Some(pb) = b {
                    set_result(&mut self.players[pb], true, false);
                }
                self.damage_hero_after_combat(a, dmg);
            }
            _ => {
                set_result(&mut self.players[a], false, false);
                if let Some(pb) = b {
                    set_result(&mut self.players[pb], false, false);
                }
            }
        }
        if self.cfg.experimental_mode {
            self.discount_buddy(a, out.winner == 1);
            if let Some(b) = b {
                self.discount_buddy(b, out.winner == 0);
            }
        }
        self.truncated_combats += out.truncated as u32;
        self.last_combats.push(CombatRecord {
            turn: self.turn,
            a,
            b,
            winner: out.winner,
            damage: if out.winner == 2 { 0 } else { dmg },
            truncated: out.truncated,
            frames: std::mem::take(&mut self.last_frames),
        });
    }

    /// The loser's minions are all dead at this point: only player-level effects (hero
    /// power, trinkets, quests...) can react, not the warband.
    fn damage_hero_after_combat(&mut self, p: PlayerId, dmg: i32) {
        let mut ctx = Ctx::new(self, [vec![], vec![]], [Some(p), None], false);
        ctx.hero_damage_ex(0, dmg, true);
    }
}

fn run(ctx: &mut Ctx, initialize: bool) -> CombatOutcome {
    ctx.reset_combat_dead_counters();
    ctx.init_combat_ride_auras();
    if initialize {
        ctx.in_start_of_combat = true;
        start_of_combat(ctx);
        ctx.in_start_of_combat = false;
        ctx.flush_waiting();
        after_start_of_combat(ctx);
        ctx.flush_waiting();
    }
    ctx.combat_started = true;
    ctx.frame();
    // BobsBuddy decides the first attacker from the board counts before Start of Combat,
    // but when a Start-of-Combat effect changes either board size it recalculates from the
    // post-effect counts. Recompute after Start of Combat so summons from hand/powers/trinkets
    // that change the board size pick the attacker the same way.
    let mut side = if initialize { first_attacker(ctx) } else { ctx.first };
    let mut attacks = 0u32;
    let mut truncated = false;
    // Consecutive attack turns in which nothing attacked.
    let mut stalls = 0u32;
    loop {
        if ctx.boards[0].is_empty() || ctx.boards[1].is_empty() {
            break;
        }
        // A safety limit already cut death resolution short: the boards may hold minions
        // that can neither attack nor be attacked, so stop here (the result is a truncated
        // tie either way) instead of spinning.
        if ctx.truncated {
            break;
        }
        ctx.sync_ride_aura();
        let can0 = ctx.boards[0].iter().any(|m| m.alive() && m.atk > 0);
        let can1 = ctx.boards[1].iter().any(|m| m.alive() && m.atk > 0);
        if !can0 && !can1 {
            break;
        }
        if attacks >= ctx.g.cfg.max_combat_attacks {
            truncated = true;
            break;
        }
        if let Some(att) = next_attacker(ctx, side)
            && attack_turn(ctx, side, att) > 0
        {
            attacks += 1;
            stalls = 0;
            ctx.frame();
        } else {
            stalls += 1;
        }
        // A full cycle without an attack (an attacker exists but nothing can be attacked,
        // e.g. an injected board holding a minion at 0 Health): nothing can change any more.
        if stalls >= 2 {
            // Stealth-only warbands can't be attacked: when that is why nobody attacked, the tie is
            // the rule's result, not a cutoff.
            let hidden = |s: usize| {
                ctx.boards[s]
                    .iter()
                    .all(|m| !m.alive() || m.has(Kw::STEALTH))
            };
            let armed = |s: usize| ctx.boards[s].iter().any(|m| m.alive() && m.atk > 0);
            let by_rule = (0..2).all(|s| !armed(s) || hidden(1 - s));
            truncated = !by_rule;
            break;
        }
        side = 1 - side;
    }
    // A safety limit cutting resolution short makes the result unreliable.
    truncated |= ctx.truncated;
    let alive = [!ctx.boards[0].is_empty(), !ctx.boards[1].is_empty()];
    let (winner, damage) = if truncated || alive[0] == alive[1] {
        (2, 0)
    } else {
        let w = if alive[0] { 0 } else { 1 };
        let dmg = ctx.tier(w) as i32 + ctx.boards[w].iter().map(|m| m.tier as i32).sum::<i32>();
        (w as u8, dmg)
    };
    CombatOutcome {
        winner,
        damage,
        truncated,
        stats: ctx.cstats,
    }
}

/// BobsBuddy `IOnAfterStartOfCombat`: after the whole Start of Combat phase has resolved,
/// each side runs the hook on its player-level entities (Quest Rewards, Trinkets, Hero Powers)
/// and then on the minions that were on the board when this stage began. Non-minion hooks
/// normally run for the second side first; board minions run for the first-attacker side first.
fn after_start_of_combat(ctx: &mut Ctx) {
    let first = ctx.first;
    let second = 1 - first;
    // BobsBuddy records the board minions before this stage starts: one summoned by a
    // player-level hook (Ozumat's Tentacle) does not run its own after-start hook.
    let snap_first = ctx.board_hook_snapshot(first);
    let snap_second = ctx.board_hook_snapshot(second);
    for s in [second, first] {
        let cards: Vec<crate::cards::CardId> = match ctx.owner[s] {
            Some(pid) => {
                let p = &ctx.g.players[pid];
                let mut v = p.rewards.clone();
                v.extend(p.trinkets.iter().copied());
                v.extend(p.power_cards());
                v
            }
            None => ctx
                .state_ref(s)
                .map(|p| {
                    let mut v = p.rewards.clone();
                    v.extend(p.quests.iter().map(|q| q.card));
                    v
                })
                .unwrap_or_default(),
        };
        for card in cards {
            run_after_start_card(ctx, s, card);
        }
        ctx.resolve_deaths();
    }
    ctx.run_board_hook_on(first, snap_first, |sc| sc.after_start_of_combat, 1, "After Start of Combat");
    ctx.resolve_deaths();
    ctx.run_board_hook_on(second, snap_second, |sc| sc.after_start_of_combat, 1, "After Start of Combat");
    ctx.resolve_deaths();
}

fn run_after_start_card(ctx: &mut Ctx, side: Side, card: crate::cards::CardId) {
    let Some(fx) = script(card).and_then(|sc| sc.after_start_of_combat) else {
        return;
    };
    let me = me0(side, card);
    let who = ctx.who(side);
    let name = &crate::cards::db().get(card).name;
    ctx.g.log(|| format!("{who} After Start of Combat: {name}"));
    ctx.with_effect_actor(me, 0, |ctx| fx(ctx, me));
}

/// BobsBuddy `IOnAfterAttackStepOnceYouHaveSpace`: after each attack step's deaths resolve,
/// starting with the attacker's side, then the opposing side.
fn after_attack_step(ctx: &mut Ctx, attacker_side: Side) {
    // BobsBuddy clears NotTargetableByNextAttack at the start of the AfterAttackStep scope;
    // OnAfterAttackStepOnceYouHaveSpace then marks a tentacle summoned since the last step.
    for s in 0..2 {
        for m in ctx.boards[s].iter_mut() {
            m.not_targetable_next = false;
        }
    }
    // BobsBuddy runs `IOnAfterAttackStep` on every attack step, including during Start of
    // Combat; `IOnAfterAttackStepOnceYouHaveSpace` hooks only run once Start of Combat has
    // resolved (`state.IsStartOfCombatResolved`, engine `combat_started`).
    for s in [attacker_side, 1 - attacker_side] {
        let snap = ctx.board_hook_snapshot(s);
        ctx.run_board_hook_on(s, snap, |sc| sc.on_after_attack_step, 1, "After Attack Step");
    }
    if ctx.combat_started {
        for s in [attacker_side, 1 - attacker_side] {
            let snap = ctx.board_hook_snapshot(s);
            ctx.run_board_hook_on(s, snap, |sc| sc.after_attack_step, 1, "After Attack Step");
        }
        for s in [attacker_side, 1 - attacker_side] {
            ctx.deity_after_attack_step(s);
        }
        // BobsBuddy's `IOnAfterAttackStepOnceYouHaveSpace` hooks run once the attack step is
        // over (not during a remaining Windfury attack); cards behind `when_space` are served here.
        if !ctx.in_windfury_attack {
            ctx.flush_waiting();
        }
        for s in 0..2 {
            let pending = std::mem::take(&mut ctx.cs[s].pending_untargetable);
            for e in pending {
                if let Some(m) = ctx.boards[s].iter_mut().find(|m| m.eid == e) {
                    m.not_targetable_next = true;
                }
            }
        }
    }
}

/// Only memory implied directly by the still-visible board can be restored.
/// Do not rerun buffs or invent minions that died during the opening effects.
fn restore_visible_combat_memory(ctx: &mut Ctx) {
    let bird = crate::cardid!("BG26_805");
    for side in 0..2 {
        ctx.cs[side].combat_atk_aura = ctx.boards[side]
            .iter()
            .filter(|m| crate::cards::db().normal_of(m.card) == bird)
            .map(|m| if m.golden { 2 } else { 1 })
            .sum();
        if let Some(deity) = ctx.state_ref(side).and_then(|p| p.deity.as_ref()) {
            let normal = crate::cards::db().normal_of(deity.card);
            if let Some(m) = ctx.boards[side]
                .iter()
                .find(|m| crate::cards::db().normal_of(m.card) == normal)
            {
                ctx.cs[side].deity_awakened = true;
                ctx.cs[side].deity_eid = m.eid;
            }
        }
    }
}

/// More minions attacks first; on a tie, random (hearthstone.wiki.gg, Battlegrounds, Combat Phase).
/// The Tavern Tier does not break the tie: 37.2.0.258741 game logs show the lower tier attacking
/// first (FORK.md, 2026-12-16).
fn first_attacker(ctx: &mut Ctx) -> Side {
    let (a, b) = (ctx.boards[0].len(), ctx.boards[1].len());
    // BobsBuddy: with exactly one Illidan hero power, if Illidan's side is not smaller
    // the first attacker is a coin flip (even if the other side has fewer minions).
    let has = |ctx: &Ctx, s: usize| -> bool {
        ctx.player_ref(s).is_some_and(|p| {
            p.power_cards().any(|c| crate::cards::db().get(c).id == "TB_BaconShop_HP_069")
        })
    };
    let (h0, h1) = (has(ctx, 0), has(ctx, 1));
    if h0 != h1 {
        let (illi, other) = if h0 { (a, b) } else { (b, a) };
        if illi >= other {
            return ctx.g.rng.below(2);
        }
        return usize::from(h0);
    }
    if a != b {
        usize::from(b > a)
    } else {
        ctx.g.rng.below(2)
    }
}

/// BobsBuddy GetOrderedHeroPowers: order both sides' Hero Powers for Start of Combat.
fn ordered_hero_powers(
    ctx: &Ctx,
    first: Side,
) -> Vec<(Side, crate::cards::CardId)> {
    const BEFORE_ILLIDAN: &[&str] = &[
        "BG25_HERO_103p", "BG23_HERO_201p", "BG22_HERO_001p_t1", "BG22_HERO_001p_t2",
        "BG22_HERO_001p_t3", "BG20_HERO_282p", "TB_BaconShop_HP_103", "TB_BaconShop_HP_086",
        "TB_BaconShop_HP_037a", "TB_BaconShop_HP_061", "BG22_HERO_002p", "BG22_HERO_003p",
        "BGDUO_HERO_101p",
    ];
    const BEFORE_BRUKAN_LIGHTNING: &[&str] = &[
        "BG25_HERO_103p", "BG23_HERO_201p", "BG22_HERO_001p_t1", "BG22_HERO_001p_t2",
        "BG22_HERO_001p_t3", "BG20_HERO_282p", "TB_BaconShop_HP_103", "TB_BaconShop_HP_086",
        "TB_BaconShop_HP_037a", "TB_BaconShop_HP_069",
    ];
    const BEFORE_TAVISH: &[&str] = &[
        "BG25_HERO_103p", "BG23_HERO_201p", "BG22_HERO_001p_t1", "BG22_HERO_001p_t2",
        "BG22_HERO_001p_t3", "BG20_HERO_282p", "TB_BaconShop_HP_103", "TB_BaconShop_HP_086",
        "TB_BaconShop_HP_037a", "TB_BaconShop_HP_061",
    ];
    let is = |card: crate::cards::CardId, id: &str| crate::cards::db().get(card).id == id;
    let sides = [first, 1 - first];
    let mut lists: [Vec<crate::cards::CardId>; 2] = sides.map(|s| {
        ctx.player_ref(s)
            .map(|p| p.power_cards().collect())
            .unwrap_or_default()
    });
    let special = lists.iter().flatten().any(|&c| {
        ["TB_BaconShop_HP_069", "BG22_HERO_001p_t4", "BG22_HERO_000p_Alt"]
            .iter()
            .any(|id| is(c, id))
    });
    let mut out = Vec::new();
    if !special {
        for (i, s) in sides.into_iter().enumerate() {
            out.extend(lists[i].iter().map(|&c| (s, c)));
        }
        return out;
    }
    fn take(
        out: &mut Vec<(Side, crate::cards::CardId)>,
        side: Side,
        list: &mut Vec<crate::cards::CardId>,
        keep: impl Fn(crate::cards::CardId) -> bool,
    ) {
        let mut i = 0;
        while i < list.len() {
            if keep(list[i]) {
                out.push((side, list.remove(i)));
            } else {
                i += 1;
            }
        }
    }
    let has_tavish = lists
        .iter()
        .flatten()
        .any(|&c| is(c, "BG22_HERO_000p_Alt"));
    if has_tavish {
        for i in 0..2 {
            let s = sides[i];
            take(&mut out, s, &mut lists[i], |c| {
                BEFORE_TAVISH.iter().any(|id| is(c, id))
            });
        }
    }
    for i in 0..2 {
        let s = sides[i];
        take(&mut out, s, &mut lists[i], |c| {
            BEFORE_ILLIDAN.iter().any(|id| is(c, id))
        });
    }
    for i in 0..2 {
        let s = sides[i];
        take(&mut out, s, &mut lists[i], |c| is(c, "TB_BaconShop_HP_069"));
    }
    for i in 0..2 {
        let s = sides[i];
        let first_side = i == 0;
        take(&mut out, s, &mut lists[i], |c| {
            BEFORE_BRUKAN_LIGHTNING.iter().any(|id| is(c, id))
                || (first_side && is(c, "BG22_HERO_000p_Alt"))
        });
    }
    for i in 0..2 {
        let s = sides[i];
        take(&mut out, s, &mut lists[i], |c| is(c, "BG22_HERO_001p_t4"));
    }
    for i in 0..2 {
        let s = sides[i];
        out.extend(lists[i].iter().map(|&c| (s, c)));
    }
    out
}

/// Start of Combat, stage by stage (see the order below); the side that attacks first resolves
/// first within each stage.
fn start_of_combat(ctx: &mut Ctx) {
    let first = ctx.first;
    let order = [first, 1 - first];
    // Order (official 30.6 notes): Trinkets, Quest Rewards and Quests first, then Hero Powers,
    // Tavern-spell effects, minions in hand, minions on the board. Within each group the first
    // attacker's side goes first.
    for s in order {
        let trinkets: Vec<_> = match ctx.owner[s] {
            Some(pid) => {
                let p = &ctx.g.players[pid];
                p.trinkets
                    .iter()
                    .chain(&p.rewards)
                    .copied()
                    .chain(p.quests.iter().map(|q| q.card))
                    .collect()
            }
            None => ctx
                .state_ref(s)
                .map(|p| {
                    p.rewards
                        .iter()
                        .copied()
                        .chain(p.quests.iter().map(|q| q.card))
                        .collect()
                })
                .unwrap_or_default(),
        };
        for t in trinkets {
            if let Some(fx) = script(t).and_then(|sc| sc.start_of_combat) {
                let who = ctx.who(s);
                let name = &crate::cards::db().get(t).name;
                ctx.g.log(|| format!("{who} Start of Combat: {name}"));
                let prev_src = ctx.src.replace(t);
                fx(ctx, me0(s, t));
                ctx.src = prev_src;
                ctx.resolve_deaths();
            }
        }
    }
    // BobsBuddy resolves Hero Powers in priority categories rather than pure board order
    // (GetOrderedHeroPowers): some powers (Al'Akir, Deathwing, Drek'Thar, Vanndar, ...) run
    // before Illidan's immediate attacks, and Bru'kan's Lightning runs last among Bru'kan
    // choices. Within each category the first-attacker side goes first and each side keeps its
    // stored Power order.
    for (s, hp) in ordered_hero_powers(ctx, first) {
        let Some(fx) = script(hp).and_then(|sc| sc.start_of_combat) else {
            continue;
        };
        let who = ctx.who(s);
        let name = &crate::cards::db().get(hp).name;
        ctx.g.log(|| format!("{who} Start of Combat: {name}"));
        let me = me0(s, hp);
        ctx.with_effect_actor(me, 0, |ctx| fx(ctx, me));
        ctx.resolve_deaths();
    }
    // Player effects with Start of Combat ("Start of Combat:" Tavern spells). NEXT_COMBAT
    // effects run once per stack and are used up; others run once with `data` = stacks.
    for s in order {
        let Some(p) = ctx.owner[s] else {
            let Some(effects) = ctx.state_ref(s).map(|p| {
                p.effects
                    .iter()
                    .map(|x| (x.card, x.stacks))
                    .collect::<Vec<_>>()
            }) else {
                continue;
            };
            for (card, stacks) in effects {
                let Some(sc) = script(card) else { continue };
                let Some(fx) = sc.start_of_combat else {
                    continue;
                };
                let once = sc.has_flag(flag::NEXT_COMBAT);
                if once
                    && let Some(g) = ctx.ghost_of[s].filter(|_| ctx.combat)
                {
                    ctx.g.players[g].effects.retain(|x| x.card != card);
                }
                for _ in 0..if once { stacks.max(0) } else { 1 } {
                    let mut me = me0(s, card);
                    me.data = stacks;
                    let prev_src = ctx.src.replace(card);
                    fx(ctx, me);
                    ctx.src = prev_src;
                    ctx.resolve_deaths();
                }
            }
            continue;
        };
        let effects: Vec<(crate::cards::CardId, i32)> = ctx.g.players[p]
            .effects
            .iter()
            .map(|x| (x.card, x.stacks))
            .collect();
        for (card, stacks) in effects {
            let Some(sc) = script(card) else { continue };
            let Some(fx) = sc.start_of_combat else {
                continue;
            };
            let once = sc.has_flag(flag::NEXT_COMBAT);
            if once {
                ctx.g.players[p].effects.retain(|x| x.card != card);
            }
            for _ in 0..if once { stacks.max(0) } else { 1 } {
                let mut me = me0(s, card);
                me.data = stacks;
                let prev_src = ctx.src.replace(card);
                fx(ctx, me);
                ctx.src = prev_src;
                ctx.resolve_deaths();
            }
        }
    }
    // Cards in hand with "Start of Combat: if this is in your hand..." (left to right).
    for s in order {
        let hand: Vec<(crate::types::EntityId, crate::cards::CardId, bool)> = ctx
            .state_ref(s)
            .map(|p| {
                p.hand
                    .iter()
                    // A locked or held card takes part in nothing.
                    .filter(|h| h.locked == 0)
                    .filter_map(|h| h.item.as_minion().map(|m| (h.hid, m.card, m.golden)))
                    .filter(|(_, c, _)| {
                        script(*c).is_some_and(|sc| sc.hand_start_of_combat.is_some())
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (hid, card, golden) in hand {
            // A card summoned from hand "for this combat only" is not in hand any more.
            if ctx.cs[s].from_hand.contains(&hid) {
                continue;
            }
            let fx = script(card).and_then(|sc| sc.hand_start_of_combat).unwrap();
            let who = ctx.who(s);
            let name = &crate::cards::db().get(card).name;
            ctx.g
                .log(|| format!("{who} Start of Combat (in hand): {name}"));
            let me = Me {
                side: s,
                eid: hid,
                card,
                golden,
                opt: 0,
                pos: 0,
                data: 0,
            };
            ctx.with_effect_actor(me, me.eid, |ctx| fx(ctx, me));
            ctx.resolve_deaths();
        }
    }
    // The minions on the board when their stage begins. One that an earlier stage summoned (Evil
    // Twin's copy) is among them and runs its own Start of Combat; one summoned during this stage
    // is not.
    // Both sides' minions are taken before either side's stage runs: a minion that comes
    // onto the second side's board during the first side's stage (a Reborn after Start of
    // Combat damage) is "summoned during the minions' stage" too, whichever side it is on.
    let stage = order.map(|s| ctx.board_hook_snapshot(s));
    for (s, minions) in order.into_iter().zip(stage) {
        ctx.run_board_hook_on(s, minions, |sc| sc.start_of_combat, 1, "Start of Combat");
        ctx.resolve_deaths();
    }
}

fn me0(side: Side, card: crate::cards::CardId) -> Me {
    Me {
        side,
        eid: 0,
        card,
        golden: false,
        opt: 0,
        pos: 0,
        data: 0,
    }
}

/// BobsBuddy GetNextAttacker (without the invalid-entry loop): the leftmost minion with
/// HasNotAttacked, or a SkipAttack summon that the OriginalMinion or rotation-pointer rule
/// lets into this cycle. None means OneRound wraps the rotation.
fn scan_next_attacker(ctx: &Ctx, side: Side) -> Option<EntityId> {
    let la = ctx.cs[side].last_attacker;
    // GetNextAttacker early null: the last attacker died with a rotation pointer while its
    // summoner stood to its left and none of its summons is still waiting to attack.
    if la != 0 && !ctx.boards[side].iter().any(|m| m.eid == la && m.alive()) {
        if let Some(d) = ctx.dead_record(side, la) {
            if d.rotation_ptr != 0
                && d.summoned_attacker != 0
                && d.left_neighbor == d.summoned_attacker
                && !ctx
                    .boards[side]
                    .iter()
                    .any(|m| m.summoned_attacker == la && m.alive() && !m.attacked && !m.skipped)
            {
                return None;
            }
        }
    }
    let n = ctx.boards[side].len();
    for i in 0..n {
        let (eid, alive, atk, attacked, skipped, ptr, original, copied, summoner, reborn_from) = {
            let m = &ctx.boards[side][i];
            (
                m.eid,
                m.alive(),
                m.atk,
                m.attacked,
                m.skipped,
                m.rotation_ptr,
                m.original,
                m.copied_attacks_made,
                m.summoned_attacker,
                m.reborn_from,
            )
        };
        if !attacked && !skipped {
            return Some(eid);
        }
        if !skipped || !alive || atk <= 0 {
            continue;
        }
        // OriginalMinion rule: a skipped copy whose original attacked since the copy appeared.
        let orig = if original != 0 { original } else { eid };
        if orig != eid {
            let (orig_on_board, orig_attacks, orig_died_first) = {
                if let Some(o) = ctx.boards[side].iter().find(|x| x.eid == orig && x.alive()) {
                    (true, Some(o.attacks_made), false)
                } else if let Some(d) = ctx.dead_record(side, orig) {
                    (false, Some(d.attacks_made), d.died_after_first_windfury)
                } else {
                    (false, None, false)
                }
            };
            if (summoner != 0 || orig_on_board)
                && orig_attacks.is_some_and(|a| a > copied)
                && !orig_died_first
            {
                return Some(eid);
            }
        }
        if ptr != 0 {
            let ptr_alive = ctx.boards[side].iter().find(|x| x.eid == ptr && x.alive());
            let ptr_attacked = if let Some(p) = ptr_alive {
                p.attacked
            } else {
                ctx.dead_record(side, ptr)
                    .is_some_and(|d| d.attacked && !d.died_after_first_windfury)
            };
            let ptr_off = ptr_alive.is_none();
            let prev_la = i > 0
                && la != 0
                && ctx.boards[side][i - 1].eid == la
                && ctx.boards[side][i - 1].alive();
            let cur_minion = if reborn_from != 0 { reborn_from } else { eid };
            let cur_summoner = if reborn_from != 0 {
                ctx.dead_record(side, reborn_from)
                    .map(|d| d.summoned_attacker)
                    .unwrap_or(0)
            } else {
                summoner
            };
            let c2 = if ptr_off && la != 0 {
                let la_alive = ctx.boards[side].iter().any(|x| x.eid == la && x.alive());
                !la_alive
                    && la != ptr
                    && la != cur_summoner
                    && ctx
                        .dead_record(side, la)
                        .is_some_and(|d| d.right_neighbor == cur_minion)
            } else {
                false
            };
            let d4 = i > 0
                && la != 0
                && ctx.boards[side][i - 1].eid == la
                && ctx.boards[side][i - 1].eid == summoner
                && ctx.boards[side][i - 1].alive();
            if ptr_attacked || (ptr_off && (prev_la || c2)) || d4 {
                return Some(eid);
            }
        }
    }
    None
}

/// BobsBuddy OneRound attacker choice: skip invalid entries with the same status updates
/// (0-Attack living minions count as having attacked, dead/other invalid become SkipAttack),
/// and wrap the rotation when GetNextAttacker finds nobody.
fn next_attacker(ctx: &mut Ctx, side: Side) -> Option<EntityId> {
    loop {
        let Some(eid) = scan_next_attacker(ctx, side) else {
            break;
        };
        let st = ctx
            .boards[side]
            .iter()
            .find(|m| m.eid == eid)
            .map(|m| (m.alive(), m.atk));
        match st {
            Some((true, atk)) if atk > 0 => return Some(eid),
            Some((true, _)) => {
                if let Some(m) = ctx.boards[side].iter_mut().find(|m| m.eid == eid) {
                    m.attacked = true;
                    m.skipped = false;
                    m.attacks_made = m.attacks_made.saturating_add(1);
                }
            }
            _ => {
                if let Some(m) = ctx.boards[side].iter_mut().find(|m| m.eid == eid) {
                    m.skipped = true;
                    m.attacked = false;
                }
            }
        }
    }
    let b = &mut ctx.boards[side];
    for m in b.iter_mut() {
        m.attacked = false;
        m.skipped = false;
    }
    b.iter().find(|m| m.atk > 0 && m.alive()).map(|m| m.eid)
}

fn has_taunt(m: &Minion) -> bool {
    m.has(Kw::TAUNT)
        || (m.has(Kw::DIVINE_SHIELD)
            && script(m.card).is_some_and(|s| s.has_flag(flag::TAUNT_WHILE_SHIELDED)))
}

/// Random legal target on `side`: Taunt minions first; Stealth minions can't be attacked. If only
/// Stealth minions remain there is no target and the attacker doesn't attack; a combat where nobody
/// can attack any more ends as a tie (`run`'s stall guard).
pub fn pick_target(ctx: &mut Ctx, side: Side) -> Option<EntityId> {
    let b = &ctx.boards[side];
    // Count first, then draw one index and take the k-th candidate: no allocation, and the
    // same random draw as picking from a collected list.
    let visible = |m: &Minion| m.alive() && !m.has(Kw::STEALTH) && !m.not_targetable_next;
    let n_taunt = b.iter().filter(|m| visible(m) && has_taunt(m)).count();
    let n_visible = b.iter().filter(|m| visible(m)).count();
    let (n, f): (usize, fn(&Minion) -> bool) = if n_taunt > 0 {
        (n_taunt, |m| {
            m.alive() && !m.has(Kw::STEALTH) && !m.not_targetable_next && has_taunt(m)
        })
    } else if n_visible > 0 {
        (n_visible, |m| m.alive() && !m.has(Kw::STEALTH) && !m.not_targetable_next)
    } else {
        return None;
    };
    let k = ctx.g.rng.below(n);
    ctx.boards[side]
        .iter()
        .filter(|m| f(m))
        .nth(k)
        .map(|m| m.eid)
}

fn attack_count(m: &Minion) -> u32 {
    if m.has(Kw::MEGA_WINDFURY) {
        4
    } else if m.has(Kw::WINDFURY) {
        2
    } else {
        1
    }
}

/// One attacker's turn: 1 attack, 2 with Windfury, 4 with Mega-Windfury (Windfury gained during the
/// turn adds its attacks; losing it doesn't remove any; each attack picks a new target). Returns
/// the number of attacks made.
fn attack_turn(ctx: &mut Ctx, side: Side, attacker: EntityId) -> u32 {
    let Some(n) = ctx.minion(attacker).map(attack_count) else {
        return 0;
    };
    ctx.cs[side].last_attacker = attacker;
    // BobsBuddy OneRound records SideLastAttacker and AttackWithMinion counts the attack
    // before the hits resolve, but the attacker's attack status becomes HasAttacked only
    // after AttackWithMinion returns: summons and triggers during its own attack still see
    // its previous status (HasNotAttacked or SkipAttack).
    if let Some(m) = ctx.minion_mut(attacker) {
        m.attacks_made = m.attacks_made.saturating_add(1);
    }
    let made = attack_loop(ctx, side, attacker, n);
    if let Some(m) = ctx.minion_mut(attacker) {
        m.attacked = true;
        m.skipped = false;
    } else if let Some(d) = ctx.cs[side].dead.iter_mut().rev().find(|d| d.eid == attacker) {
        d.attacked = true;
        d.skipped = false;
    }
    made
}

/// BobsBuddy AttackWithMinion: run an attacker's hits, including Windfury. Normal turns mark
/// the minion as attacked afterwards; "attack immediately" effects run the same hits without
/// consuming its place in the regular attack rotation.
fn attack_loop(ctx: &mut Ctx, side: Side, attacker: EntityId, mut n: u32) -> u32 {
    let mut k = 0;
    let mut made = 0;
    // BobsBuddy OneRound keeps GameState.ActiveSide on the attacking side while
    // AttackWithMinion (including its deaths and triggers) resolves.
    let prev_active = ctx.active_side;
    if ctx.active_side.is_none() {
        ctx.active_side = Some(side);
    }
    ctx.attack_scopes.push((attacker, Vec::new()));
    while k < n {
        k += 1;
        if !ctx.minion(attacker).is_some_and(|m| m.alive() && m.atk > 0) {
            break;
        }
        // BobsBuddy reads the attack count at the top of each Windfury loop; the flag set
        // after the previous hit is still in force while this hit resolves.
        let num2 = ctx.minion(attacker).map(attack_count).unwrap_or(1);
        let Some(target) = pick_target(ctx, 1 - side) else {
            break;
        };
        do_attack(ctx, side, attacker, target);
        made += 1;
        // BobsBuddy AttackWithMinion: a Windfury attacker that dies on its second+ hit to a
        // minion summoned during this attack is flagged DiedAfterFirstWindfuryHit before the
        // hit's deaths resolve.
        if k > 1 {
            let killed = ctx
                .minion(attacker)
                .filter(|m| !m.alive())
                .map(|m| m.killed_by)
                .unwrap_or(0);
            if killed != 0 && ctx.summoned_during_attack_of(attacker, killed) {
                ctx.died_after_first_pending.push(attacker);
                if let Some(d) = ctx.cs[side].dead.iter_mut().rev().find(|d| d.eid == attacker) {
                    d.died_after_first_windfury = true;
                }
            }
        }
        // BobsBuddy sets `InWindfuryAttack = attacker.IsAlive() && num < num2` right after
        // the hit lands and before that hit's deaths and triggers resolve.
        ctx.in_windfury_attack = ctx.minion(attacker).is_some_and(|m| m.alive()) && k < num2;
        ctx.resolve_deaths();
        after_attack_step(ctx, side);
        if ctx.boards[1 - side].is_empty() {
            break;
        }
        if let Some(m) = ctx.minion(attacker) {
            n = n.max(attack_count(m));
        }
    }
    ctx.in_windfury_attack = false;
    ctx.active_side = prev_active;
    ctx.attack_scopes.pop();
    made
}

/// "Attack immediately" (Start of Combat effects): BobsBuddy AttackWithMinion outside the
/// regular rotation, so Windfury hits all resolve now and the attack step runs, without marking
/// the minion as attacked.
pub fn attack_now(ctx: &mut Ctx, side: Side, attacker: EntityId) {
    let Some(card) = ctx
        .minion(attacker)
        .filter(|m| m.alive() && m.atk > 0)
        .map(|m| m.card)
    else {
        return;
    };
    ctx.guard(crate::guard::Site::AttackNow, u32::from(card.0));
    let Some(n) = ctx.minion(attacker).map(attack_count) else {
        return;
    };
    if let Some(m) = ctx.minion_mut(attacker) {
        m.attacks_made = m.attacks_made.saturating_add(1);
    }
    attack_loop(ctx, side, attacker, n);
}

/// Resolve one attack: Stealth drops, Rally and "whenever attacks" triggers fire, then both
/// minions deal damage simultaneously (Cleave also hits the defender's neighbours).
pub fn do_attack(ctx: &mut Ctx, side: Side, attacker: EntityId, defender: EntityId) {
    let card = ctx
        .minion(attacker)
        .map_or(u32::MAX, |m| u32::from(m.card.0));
    ctx.guard(crate::guard::Site::Attack, card);
    ctx.cs[side].attacks_made += 1;

    if let Some(m) = ctx.minion_mut(attacker) {
        m.remove(Kw::STEALTH);
    }
    {
        let a = ctx.minion(attacker).map(|m| m.name()).unwrap_or("?");
        let d = ctx.minion(defender).map(|m| m.name()).unwrap_or("?");
        let who = ctx.who(side);
        ctx.g.log(|| format!("{who}'s {a} attacks {d}"));
        if ctx.g.cfg.record_log {
            ctx.frame_attacks.push((attacker, defender));
        }
    }
    // Everything that resolves before the hit lands (the attacker's own Rally and the
    // spectators' "whenever a friendly minion attacks" triggers) belongs to this attack:
    // retail puts it at the head of this attack's ATTACK block, right after PROPOSED_ATTACKER /
    // PROPOSED_DEFENDER and before the attacker raises its hand. The ordinal is the attack's
    // 1-based index inside the frame being recorded, which is what the renderer walks.
    let ordinal = ctx.frame_attacks.len() as u32;
    let previous_attack = std::mem::replace(&mut ctx.current_attack, ordinal);
    let previous_phase =
        std::mem::replace(&mut ctx.attack_after_damage, false);
    // BobsBuddy resolves "whenever a friendly minion attacks" (IOnFriendlyMinionIsAttacking)
    // before the attacker's own Rally, so watchers such as Bloodsnout Warlord play their
    // Blood Gems with the gem bonus the attack started with.
    ctx.emit(Event::Attacks {
        side,
        attacker,
        defender,
    });
    run_rally(ctx, side, attacker, defender);
    let (Some(a), Some(d)) = (ctx.minion(attacker), ctx.minion(defender)) else {
        ctx.current_attack = previous_attack;
        ctx.attack_after_damage = previous_phase;
        return;
    };
    if !a.alive() || !d.alive() {
        ctx.current_attack = previous_attack;
        ctx.attack_after_damage = previous_phase;
        return;
    }
    let atk_a = a.atk;
    let atk_d = d.atk;
    // Resilient (37.2): a minion takes half the damage of an attack against it, rounded up.
    // The damage it deals while attacking is not reduced; Cleave splash is "attacked" too.
    let attacked_damage = |ctx: &Ctx, target: EntityId| -> i32 {
        if ctx
            .minion(target)
            .is_some_and(|m| m.has(crate::types::Kw::RESILIENT))
        {
            (atk_a + 1) / 2
        } else {
            atk_a
        }
    };
    let defender_damage = attacked_damage(ctx, defender);
    // Wildfire Elemental: excess damage when it kills the defender (golden: both neighbours).
    // The excess is measured from the damage the hit actually dealt (after Resilient, which
    // can stop the kill outright), and the splash itself is an attack on each neighbour, so
    // a Resilient neighbour takes half of it.
    static WILDFIRE: std::sync::OnceLock<crate::cards::CardId> = std::sync::OnceLock::new();
    let wf = *WILDFIRE.get_or_init(|| crate::cards::db().id("BGS_126"));
    let wildfire = (crate::cards::db().normal_of(a.card) == wf)
        .then(|| (a.card, a.golden, defender_damage, d.hp, ctx.neighbors(defender)));
    let cleave = a.has(Kw::CLEAVE);
    let immune_attacking = a.has(Kw::IMMUNE_ATTACKING);
    let splash = if cleave {
        ctx.neighbors(defender)
    } else {
        vec![]
    };
    // The exchange deals all its damage first, then the damage triggers fire; Cleave carries
    // Venomous to the first target that is not shielded, then later targets take normal damage.
    // The attack ordinal stays live through the damage
    // phase: retail keeps the venom kill, the resilient / splash triggers and the Wildfire
    // splash inside the same ATTACK block, after the damage writes (TASK 4, seq 1975).
    ctx.attack_after_damage = true;
    ctx.defer_hits = true;
    let venom = ctx.minion(attacker).is_some_and(|m| m.has(Kw::VENOMOUS));
    ctx.keep_venom = cleave && venom;
    ctx.venom_spent = false;
    ctx.damage(attacker, defender, defender_damage);
    for n in splash {
        let dmg = attacked_damage(ctx, n);
        ctx.damage(attacker, n, dmg);
    }
    if ctx.keep_venom {
        ctx.keep_venom = false;
        if ctx.venom_spent
            && let Some(m) = ctx.minion_mut(attacker)
        {
            m.remove(Kw::VENOMOUS);
        }
        ctx.venom_spent = false;
    }
    if !immune_attacking {
        ctx.damage(defender, attacker, atk_d);
    }
    ctx.defer_hits = false;
    ctx.flush_deferred();
    ctx.emit(Event::AttackDone { side, attacker });
    // After-attack hooks of the host and of its attached cards (a Putricide's Creation is
    // its base card plus the part, so the base's "after this attacks" fires from there).
    let after_cards: Vec<(crate::cards::CardId, bool)> = match ctx.minion(attacker) {
        Some(m) => {
            let host = m.card;
            let g = m.golden;
            std::iter::once(m.card)
                .chain(m.attached.iter().copied())
                .filter(|c| script(*c).is_some_and(|s| s.after_attack.is_some()))
                .map(|c| (c, if c == host { g } else { crate::cards::db().get(c).is_golden() }))
                .collect()
        }
        None => Vec::new(),
    };
    for (card, golden) in after_cards {
        if !ctx.on_board(attacker) {
            break;
        }
        let Some(fx) = script(card).and_then(|s| s.after_attack) else {
            continue;
        };
        let me = Me {
            side,
            eid: attacker,
            card,
            golden,
            opt: 0,
            pos: 0,
            data: 0,
        };
        let prev_src = ctx.src.replace(me.card);
        fx(ctx, me);
        ctx.src = prev_src;
    }
    if let Some((card, golden, hit, pre_hp, mut adj)) = wildfire
        && hit > pre_hp
        && ctx.minion(defender).is_some_and(|m| !m.alive())
    {
        let excess = hit - pre_hp;
        if !golden && adj.len() > 1 {
            let i = ctx.g.rng.below(adj.len());
            adj = vec![adj[i]];
        }
        let origin = ctx.new_effect_origin(card, attacker, side, defender, false);
        for n in adj {
            let splash = if ctx.minion(n).is_some_and(|m| m.has(Kw::RESILIENT)) {
                (excess + 1) / 2
            } else {
                excess
            };
            ctx.damage_with_origin(attacker, n, splash, origin);
        }
    }
    ctx.current_attack = previous_attack;
    ctx.attack_after_damage = previous_phase;
}

pub fn run_rally(ctx: &mut Ctx, side: Side, attacker: EntityId, defender: EntityId) {
    let Some(m) = ctx.minion(attacker) else {
        return;
    };
    let host = m.card;
    let golden = m.golden;
    let cards: Vec<_> = std::iter::once(m.card)
        .chain(m.attached.iter().copied())
        .chain(m.gained_rally.iter().copied())
        .collect();
    for c in cards {
        let Some(fx) = script(c).and_then(|s| s.rally) else {
            continue;
        };
        if !ctx.on_board(attacker) {
            break;
        }
        let g = if c == host {
            golden
        } else {
            crate::cards::db().get(c).is_golden()
        };
        let me = Me {
            side,
            eid: attacker,
            card: c,
            golden: g,
            opt: 0,
            pos: 0,
            data: 0,
        };
        for _ in 0..ctx.rally_mult(side) {
            ctx.with_rally_effect(me, |ctx| fx(ctx, me, defender));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Action;
    use crate::cards::{cid, db};
    use crate::config::RulesConfig;
    use crate::state::DeityState;

    fn test_game(seed: u64) -> Game {
        let cfg = RulesConfig {
            aberration_forced: true,
            ..RulesConfig::default()
        };
        let mut g = Game::new(seed, cfg);
        for p in 0..8 {
            g.apply(p, Action::Choose(0)).unwrap();
        }
        for p in 0..8 {
            g.players[p].hero = Some(cid("TB_BaconShop_HERO_34"));
            g.players[p].pending.clear();
            g.players[p].hand.clear();
            g.players[p].stats = Default::default();
            g.players[p].effects.clear();
            g.players[p].quests.clear();
            g.players[p].counters.clear();
            g.players[p].max_gold_bonus = 0;
            g.players[p].skipping = false;
            g.players[p].board.clear();
            g.players[p].powers.clear();
            g.players[p].set_hero_power(0, cid("TB_BaconShop_HP_035"));
        }
        g.cfg.triple_copies = 99;
        g
    }

    #[test]
    fn normal_attack_sets_has_attacked_only_after_attack_with_minion_returns() {
        let mut g = test_game(61);
        g.players[0].deity = Some(DeityState {
            card: cid("BGFYM_011"),
            atk: 5,
            hp: 5,
            golden: false,
            reborn: false,
        });
        let mut attacker = g.with_recruit(0, |c| c.new_minion(0, cid("BG_ICC_026t")));
        attacker.add_stats(50, 50);
        let mut foe = g.with_recruit(1, |c| c.new_minion(0, cid("BG_ICC_026t")));
        foe.set_stats(1, 1);
        let a = attacker.eid;
        let mut c = Ctx::new(&mut g, [vec![attacker], vec![foe]], [Some(0), Some(1)], true);
        c.combat_started = true;
        c.cs[0].aberration_deaths = 4;
        c.cs[0].deity_waiting = true;
        assert_eq!(attack_turn(&mut c, 0, a), 1);
        let deity = c
            .boards[0]
            .iter()
            .find(|m| db().normal_of(m.card) == cid("BGFYM_011"))
            .expect("the Deity awakens at the after-attack step");
        // BobsBuddy's TrySummonMinion still sees the attacker as HasNotAttacked while its
        // AttackWithMinion is resolving, so the Deity is inserted past it as SkipAttack with
        // a RotationPointerMinion to that attacker.
        assert!(deity.skipped);
        assert_eq!(deity.rotation_ptr, a);
        assert!(c.minion(a).is_some_and(|m| m.attacked));
    }

    #[test]
    fn ghost_hand_start_of_combat_summons_copy() {
        let mut g = test_game(62);
        g.with_recruit(1, |c| c.give_card(0, cid("BG32_330")))
            .expect("ghost hand card");
        let mut c = Ctx::new(&mut g, [Vec::new(), Vec::new()], [Some(0), None], true);
        c.ghost_of[1] = Some(1);
        c.combat_started = true;
        start_of_combat(&mut c);
        assert!(
            c.boards[1]
                .iter()
                .any(|m| db().normal_of(m.card) == cid("BG32_330"))
        );
    }
}
