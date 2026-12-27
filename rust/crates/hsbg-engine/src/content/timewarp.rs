//! The Timewarped Tavern (34.2 system; official 34.2 notes and the Developer Insight of
//! 2025-12-01, forum topic 154893).
//!
//! A visit is a `Pending::Timewarp`: five cards bought with Chronum instead of Gold. It is
//! opened at the start of a turn, before the normal recruit phase: by the global system on
//! turns 6 (Minor) and 9 (Major) when `RulesConfig::timewarp_enabled`, and by Morchie
//! (turn 5, Minor) and Murozond (turn 8, Major) through their hero powers.
//!
//! Offer rules implemented: 3 minions + 2 non-minions; three cards costing 1 and two costing 2 or
//! more; the Minor Timewarp includes a second Hero Power while the player has only one; typed cards
//! (`CardDef::tw_types`) need their type in the lobby and the player "in" it (2 minions for Minor,
//! 3 for Major); the most common eligible type in the warband gets a guaranteed minion when possible;
//! at most one card of each other type; the card conditions listed in the Developer Insight.
//! Unspent Chronum is lost; only Timewarped Investment (offered in the Minor Timewarp of the global
//! system) carries one Chronum over to the Major Timewarp.

use super::*;
use crate::cards::{CardDef, CardKind};
use crate::pins::{PinKind, PinRecord};
use crate::state::Pending;

/// Timewarped Investment ("gain 1 extra Chronum at your next Timewarp").
const INVESTMENT: &str = "BG34_Treasure_300";

/// Scheduled visits from the game rules and the player's equipped hero powers.
pub fn scheduled_turns(game: &Game, p: PlayerId) -> impl Iterator<Item = u32> + Clone + '_ {
    let player = &game.players[p];
    game.cfg.timewarp_turns.into_iter().filter(|&turn| game.cfg.timewarp_enabled && turn != 0)
        .chain([
            ("BG37_HERO_301p", 1), // Eternus
            ("BG34_HERO_004p", 5), // Morchie
            ("BG34_HERO_000p", 8), // Murozond
        ].into_iter().filter_map(move |(power, turn)| player.has_power_id(cid(power)).then_some(turn)))
}

/// Timewarp "Power of X" spells (a second Hero Power; Minor Timewarp only).
fn is_power(d: &CardDef) -> bool {
    d.id.starts_with("BG34_HeroPowerSpell_") || d.id.starts_with("BG37_HeroPowerSpell_")
}

/// Card-specific offer conditions (Developer Insight).
fn card_ok(c: &Ctx, side: Side, d: &CardDef) -> bool {
    let Some(pl) = c.player_ref(side) else {
        return false;
    };
    let board = &c.boards[side];
    let hero = pl.hero.map(|h| db().get(h).id.as_str()).unwrap_or("");
    let has = |f: fn(&Minion) -> bool| board.iter().any(f);
    let has_any_power = |ids: &[&str]| {
        pl.power_cards().any(|power| ids.contains(&db().get(power).id.as_str()))
    };
    const COPY_POWERS: [&str; 4] = [
        "BG26_HERO_104p", "TB_BaconShop_HP_046", "BG31_HERO_005p", "BG23_HERO_306p",
    ];
    let trainer_or_skipper_banned =
        has_any_power(&COPY_POWERS) || has_any_power(&["BG37_HERO_301p", "BG34_HERO_004p"]);
    match d.id.as_str() {
        // 37.2.2 按装备的技能限制，包括额外技能。
        "BG37_Giant_891" | "BG34_Giant_072" => !trainer_or_skipper_banned,
        "BG37_Giant_402" => !has_any_power(&COPY_POWERS)
            && !has_any_power(&[
                "TB_BaconShop_HP_008", "TB_BaconShop_HP_054", "TB_BaconShop_HP_056",
                "TB_BaconShop_HP_066", "TB_BaconShop_HP_014",
            ]),
        "BG34_HeroPowerSpell_017" => !c.g.lobby_races.intersects(Races::ABERRATION),
        // Timewarped Lei: the hero needs a Buddy.
        "BG34_Giant_602" => c.owner[side]
            .and_then(|p| super::buddies_c::power_buddy(c, p))
            .is_some(),
        // Timewarped Saurolisk: not for N'Zoth.
        "BG34_Giant_202" => hero != "TB_BaconShop_HERO_93",
        // Timewarped Murk-Eye: needs a Battlecry minion.
        "BG34_Giant_318" => has(|m| crate::script::minion_has(m, crate::script::Hook::Battlecry)),
        // Jungle King and Tamuzo require a friendly summon in the previous combat.
        "BG34_PreMadeChamp_004" | "BG34_Giant_595" => pl.summoned_last_combat,
        // Both versions Discover from the previous match's warband in this mode.
        "BG34_Treasure_902" | "BG34_Treasure_966" => pl.last_warband.len() >= 6,
        // Cards about "a friendly minion of each type" / "minions of different types": the
        // player must be "in" menagerie, three minions of different types (Developer
        // Insight; the cards carry no tag for it, so they are listed here).
        "BG34_Giant_679" | "BG34_Giant_205" | "BG34_Giant_684" => {
            let races: Vec<Races> = board
                .iter()
                .map(|m| m.races)
                .collect();
            distinct_types_of(&races) >= 3
        }
        _ => true,
    }
}

/// The cards a visit could offer this player, and the player's most common minion type
/// (warband, ties random, `Races::NONE` without any eligible type).
fn eligible(c: &mut Ctx, side: Side, major: bool) -> (Vec<&'static CardDef>, Races) {
    let Some(p) = c.owner[side] else {
        return (vec![], Races::NONE);
    };
    let tier = if major { 5 } else { 3 };
    let need = c.g.cfg.timewarp_type_min[usize::from(major)];
    let lobby = c.g.lobby_races;
    let all = c.g.cfg.content == crate::config::ContentMode::AllVanilla;
    // All-type minions in the warband count for each type in the lobby.
    let races: Vec<Races> = c.boards[side]
        .iter()
        .map(|m| m.races)
        .collect();
    let counts: Vec<(Races, usize)> = Races::ALL
        .iter()
        .map(|t| (t, races.iter().filter(|r| r.intersects(t)).count()))
        .collect();
    let mut in_types = counts
        .iter()
        .filter(|x| x.1 >= need)
        .fold(Races::NONE, |a, x| a.union(x.0));
    // Heroes tied to a type can always be offered its cards.
    if let Some(h) = c.g.players[p].hero {
        in_types = in_types.union(db().get(h).assoc);
    }
    // The guaranteed slot uses the most common type that clears the visit threshold.
    let qualified = |x: &&(Races, usize)| x.0.intersects(lobby) && x.1 >= need;
    let top = counts
        .iter()
        .filter(qualified)
        .map(|x| x.1)
        .max();
    let tied: Vec<Races> = counts
        .iter()
        .filter(qualified)
        .filter(|x| Some(x.1) == top)
        .map(|x| x.0)
        .collect();
    let most = c.g.rng.pick(&tied).copied().unwrap_or(Races::NONE);
    let warband = c.boards[side].len();
    let powers = c.g.players[p].powers.len();
    let owned: Vec<CardId> = c.g.players[p].power_cards().collect();

    let cands: Vec<&CardDef> = db()
        .iter()
        .filter(|d| d.pools.timewarp && d.normal.is_none() && d.tier == tier)
        .filter(|d| all || script(d.cid).is_some())
        .filter(|d| {
            // One and the same type must be in the lobby and one the player is in.
            d.tw_types.is_none() || d.tw_types.intersects(Races(lobby.0 & in_types.0))
        })
        .filter(|d| warband >= d.tw_min_minions as usize)
        .filter(|d| {
            if !is_power(d) {
                return true;
            }
            // A second Hero Power: only while the player has one, and not their own.
            let name = d.text.split('\'').nth(1).unwrap_or_default();
            let in_lobby = hero_power_pool(c.g);
            powers < 2
                && hero_power_named(name)
                    .is_some_and(|hp| !owned.contains(&hp) && in_lobby.contains(&hp))
        })
        // Timewarped Investment saves a Chronum for the Major Timewarp: only with the global
        // system, in the Minor one.
        .filter(|d| d.id != INVESTMENT || (c.g.cfg.timewarp_enabled && !major))
        .filter(|d| card_ok(c, side, d))
        .collect();
    (cands, most)
}

/// Minions for a Discover from the Timewarp ("Discover a 2-Cost minion from the Minor Timewarp",
/// Timeworn Candelabra): `n` different minions costing `cost` Chronum, chosen by the visit's own
/// rules -- only cards this player could be offered there, two of them tied to the most common type
/// when there are such cards, at most one of each other type. No source describes this Discover
/// itself; the simulator follows the visit's rules.
pub fn discover_minions(c: &mut Ctx, side: Side, major: bool, cost: i32, n: usize) -> Vec<CardId> {
    discover_cards(c, side, major, cost, n, true)
}

/// As `discover_minions`, for "Discover a 1-Cost card from the Major Timewarp" (Timewarped
/// Beanstalk): spells too unless `minions_only`. Second Hero Powers are never Discovered.
pub fn discover_cards(
    c: &mut Ctx,
    side: Side,
    major: bool,
    cost: i32,
    n: usize,
    minions_only: bool,
) -> Vec<CardId> {
    let (cands, most) = eligible(c, side, major);
    let cands: Vec<&CardDef> = cands
        .into_iter()
        .filter(|d| d.cost == cost && !is_power(d))
        .filter(|d| d.kind == CardKind::Minion || !minions_only)
        .collect();
    let mut picked: Vec<&CardDef> = vec![];
    let mut used = Races::NONE;
    while picked.len() < n {
        let lead = picked.len() < 2 && !most.is_none();
        let pool = |strict: bool| -> Vec<(CardId, u64)> {
            cands
                .iter()
                .filter(|d| !picked.iter().any(|x| x.cid == d.cid))
                .filter(|d| !strict || d.tw_types.intersects(most))
                .filter(|d| !d.tw_types.intersects(used))
                .map(|d| (d.cid, d.tw_weight as u64))
                .collect()
        };
        let mut ws = if lead { pool(true) } else { vec![] };
        if ws.is_empty() {
            ws = pool(false);
        }
        let Some(&cid) = c.weighted_distinct(ws, 1).first() else {
            break;
        };
        let d = db().get(cid);
        used = used.union(Races(d.tw_types.0 & !most.0));
        picked.push(d);
    }
    picked.into_iter().map(|d| d.cid).collect()
}

/// Build the offer: (card, Chronum cost), arranged by cost.
pub fn offer(c: &mut Ctx, side: Side, major: bool) -> Vec<(Item, i32)> {
    let Some(player) = c.owner[side] else {
        return vec![];
    };
    let chronum = visit_chronum(c.g, player);
    // Replay pin: the recorded visit is offered again while every recorded card is still
    // a valid card of this visit's pool (same visit size, tier and lobby types) and
    // affordable. The player's current warband is not part of the check: a replay keeps
    // the recorded luck of the visit even when the preceding turn was played differently.
    // The pin is consumed either way so later visits keep their place; a changed lobby,
    // visit kind or Chronum falls back to a fresh offer.
    let pinned: Option<Vec<CardId>> = if !c.combat {
        let d = db();
        let tier = if major { 5 } else { 3 };
        let lobby = c.g.lobby_races;
        let all = c.g.cfg.content == crate::config::ContentMode::AllVanilla;
        let valid = |card: CardId| {
            card.0 < d.len() as u32 && {
                let def = d.get(card);
                def.pools.timewarp
                    && def.normal.is_none()
                    && def.tier == tier
                    && (all || script(def.cid).is_some())
                    && (def.tw_types.is_none() || def.tw_types.intersects(lobby))
                    && def.cost <= chronum
            }
        };
        c.g.take_pin(PinKind::Timewarp, |p| {
            p.player == Some(player) && p.major == major
        })
        .map(|p| {
            let mut cards = p.out_minions;
            cards.extend(p.out_spells);
            cards
        })
        .filter(|cards| {
            !cards.is_empty() && cards.len() <= 5 && cards.iter().all(|&card| valid(card))
        })
    } else {
        None
    };
    let (cands, most) = eligible(c, side, major);
    // Shop prices must fit the currency granted at entry, including Investment.
    // Explicit Discover effects use eligible() independently of shop currency.
    let cands: Vec<_> = cands.into_iter().filter(|card| card.cost <= chronum).collect();
    let options: Vec<(Item, i32)> = if let Some(mut cards) = pinned {
        cards.sort_by_key(|c| (db().get(*c).cost, *c));
        cards
            .into_iter()
            .map(|card| {
                let d = db().get(card);
                let item = if d.kind == CardKind::Minion {
                    Item::Minion(c.new_minion(side, card))
                } else {
                    Item::spell(card)
                };
                (item, d.cost)
            })
            .collect()
    } else {
    // Buckets: (minion?, costs 1?).
    let bucket = |d: &CardDef| (d.kind == CardKind::Minion, d.cost <= 1);
    let weight = |d: &CardDef| -> u64 { d.tw_weight as u64 };
    let draw = |c: &mut Ctx, pool: Vec<&'static CardDef>| -> Option<&'static CardDef> {
        let ws: Vec<(CardId, u64)> = pool.iter().map(|d| (d.cid, weight(d))).collect();
        c.weighted_distinct(ws, 1).first().map(|x| db().get(*x))
    };
    let lead = draw(c, cands.iter().copied()
        .filter(|d| d.kind == CardKind::Minion && d.tw_types.intersects(most))
        .collect());
    // (cheap minions, cheap non-minions): 3 minions + 2 non-minions, 3 cheap + 2 dear.
    let mut shapes = [(3usize, 0usize), (2, 1), (1, 2)];
    c.g.rng.shuffle(&mut shapes);
    let mut best: Vec<&CardDef> = vec![];
    let needs_power = !major && cands.iter().any(|d| is_power(d));
    for (m1, s1) in shapes {
        if m1 == 3 && lead.is_some_and(|d| !bucket(d).1) {
            continue;
        }
        let mut room = [[2 - s1, s1], [3 - m1, m1]]; // [minion?][cheap?]
        let mut picked: Vec<&CardDef> = vec![];
        let mut used = Races::NONE;
        let take = |d: &'static CardDef,
                    room: &mut [[usize; 2]; 2],
                    picked: &mut Vec<&CardDef>,
                    used: &mut Races| {
            let (m, cheap) = bucket(d);
            room[usize::from(m)][usize::from(cheap)] -= 1;
            *used = used.union(Races(d.tw_types.0 & !most.0));
            picked.push(d);
        };
        let fits = |d: &CardDef, room: &[[usize; 2]; 2], picked: &[&CardDef], used: Races| {
            let (m, cheap) = bucket(d);
            room[usize::from(m)][usize::from(cheap)] > 0
                && !picked.iter().any(|x| x.cid == d.cid)
                && (!is_starcraft(d) || !picked.iter().any(|x| is_starcraft(x)))
                // At most one card of a type that isn't the most common one.
                && !d.tw_types.intersects(used)
        };
        // 1. Reserve a minion of the most common eligible type, if possible.
        if let Some(d) = lead {
            take(d, &mut room, &mut picked, &mut used);
        }
        // 2. The second Hero Power of the Minor Timewarp.
        if needs_power {
            let pool: Vec<&CardDef> = cands
                .iter()
                .copied()
                .filter(|d| is_power(d) && fits(d, &room, &picked, used))
                .collect();
            let Some(d) = draw(c, pool) else { continue };
            take(d, &mut room, &mut picked, &mut used);
        }
        // 3. The rest (no further Hero Power).
        loop {
            let pool: Vec<&CardDef> = cands
                .iter()
                .copied()
                .filter(|d| !is_power(d) && fits(d, &room, &picked, used))
                .collect();
            let Some(d) = draw(c, pool) else { break };
            take(d, &mut room, &mut picked, &mut used);
        }
        if picked.len() > best.len() {
            best = picked;
        }
        if best.len() == 5 {
            break;
        }
    }
    // (When no shape can be filled completely, the fullest one is offered.)
    best.sort_by_key(|d| (d.cost, d.cid));
    best.into_iter()
        .map(|d| {
            let item = if d.kind == CardKind::Minion {
                Item::Minion(c.new_minion(side, d.cid))
            } else {
                Item::spell(d.cid)
            };
            (item, d.cost)
        })
        .collect()
    };
    if !c.combat {
        let mut out_minions = vec![];
        let mut out_spells = vec![];
        for (item, _) in &options {
            match item {
                Item::Minion(_) => out_minions.push(item.card()),
                Item::Spell { .. } => out_spells.push(item.card()),
            }
        }
        c.g.record_pin(PinRecord {
            kind: PinKind::Timewarp,
            player: Some(player),
            major,
            out_minions,
            out_spells,
            ..PinRecord::default()
        });
    }
    options
}

/// Chronum available at the start of a new visit, before consuming any saved bonus.
fn visit_chronum(game: &Game, player: PlayerId) -> i32 {
    let pl = &game.players[player];
    let grant = game.cfg.timewarp_chronum;
    let available = if game.cfg.experimental_mode {
        pl.chronum_balance + if pl.chronum_granted_turn == game.turn { 0 } else { grant }
    } else {
        grant
    };
    available + pl.chronum_saved
}

/// Visit the Timewarped Tavern: the choice opens on top of the player's pending stack.
pub fn open(c: &mut Ctx, side: Side, major: bool) {
    let Some(p) = c.owner[side] else { return };
    let chronum = visit_chronum(c.g, p);
    let options = offer(c, side, major);
    if options.is_empty() {
        return;
    }
    let visits = c.g.players[p].timewarp_visits;
    let previous = if visits == 0 {
        scheduled_turns(c.g, p).filter(|&turn| turn < c.g.turn).count() as u32
    } else {
        visits
    };
    c.g.players[p].timewarp_visits = previous + 1;
    c.g.players[p].chronum_saved = 0;
    if c.g.cfg.experimental_mode {
        let pl = &mut c.g.players[p];
        pl.chronum_granted_turn = c.g.turn;
        pl.chronum_balance = chronum;
    }
    let kind = if major { "Major" } else { "Minor" };
    c.g.log(|| format!("p{p} visits the {kind} Timewarp with {chronum} Chronum"));
    c.g.players[p].pending.push(Pending::Timewarp {
        options,
        chronum,
        chronum_spent: 0,
        major,
    });
}

/// A card bought in the Timewarped Tavern. "Casts When Bought" spells are cast; anything
/// else goes to the hand, waiting for space if it is full (the real hand limit grows
/// temporarily). The hand, board and Hero Power "do not function" there: no buy triggers.
pub fn bought(c: &mut Ctx, side: Side, item: Item) -> Option<EntityId> {
    // The purchase itself stays inside the visit even if the final choice popped its menu.
    let old = std::mem::replace(&mut c.timewarp_purchase[side], true);
    let hand = bought_inner(c, side, item);
    // Also consume direct stat writes before the final purchase resumes reactions.
    c.mishmash_sync(side);
    c.timewarp_purchase[side] = old;
    hand
}

fn bought_inner(c: &mut Ctx, side: Side, item: Item) -> Option<EntityId> {
    let p = c.owner[side]?;
    let card = item.card();
    let name = &db().get(card).name;
    c.g.log(|| format!("p{p} takes {name} from the Timewarp"));
    if !matches!(item, Item::Minion(_))
        && script(card).is_some_and(|s| s.has_flag(flag::CAST_ON_BUY))
    {
        c.cast_spell(side, card, 0, 0, 0);
        return None;
    }
    if c.g.cfg.experimental_mode || c.g.cfg.timewarp_hand_overflow {
        c.add_timewarp_purchase(side, item)
    } else if c.g.players[p].hand.len() >= c.g.cfg.hand_size {
        c.g.players[p].hand_queue.push(item);
        None
    } else {
        c.add_to_hand(side, item)
    }
}

/// The StarCraft-themed cards in this season's offer pool.
fn is_starcraft(d: &CardDef) -> bool {
    matches!(d.id.as_str(), "BG34_Giant_597" | "BG34_Giant_598")
}
