//! 随机结果 pin（`Game::pins` / `Game::recorded_pins`）回归测试。
//!
//! 覆盖离线回放的四个消费点与录制侧：
//! 1. 回合开始后每个座位的 Tavern 刷新都已记录成 Refill pin；
//! 2. Refill pin 命中时按录出的卡补货（按 pre 指纹匹配，不命中回退普通随机）；
//! 3. Discover pin 命中时按录出的卡报价（recruit 阶段），不命中/战斗中不消费；
//! 4. Pairing pin 命中时复用原局配对（座位不全活时回退）；
//! 5. Warband pin 在战斗前替换该座战的 board（全新 eid，不与本周碰撞）；
//! 6. PinRecord 可 serde 往返（trace 文件格式）。

mod common;

use common::{cid, game, minion};
use hsbg_engine::cards::db;
use hsbg_engine::engine::Phase;
use hsbg_engine::pins::{PinKind, PinRecord, RosterSeat};
use hsbg_engine::state::Pending;
use hsbg_engine::{Game, RulesConfig};

/// The card ids currently in seat `p`'s Tavern, in slot order.
fn shop_cards(g: &Game, p: usize) -> Vec<u32> {
    // "Always Golden" minions draw as their golden card (Aureate Laureate): compare
    // through the normal form, which is what a pin records... and draws from.
    g.players[p]
        .shop
        .iter()
        .map(|s| {
            let c = s.item.card();
            let normal = db().normal_of(c);
            (if normal != c { normal } else { c }).0
        })
        .collect()
}

/// `n` distinct tier-1 minion cards that are actually in the pool right now.
fn pool_tier1(g: &Game, n: usize) -> Vec<hsbg_engine::cards::CardId> {
    g.universe
        .iter()
        .copied()
        .filter(|c| db().get(*c).tier == 1 && g.pool.get(*c) > 0)
        .take(n)
        .collect()
}

/// One tier-1 Tavern spell this lobby can offer.
fn spell_tier1(g: &Game) -> hsbg_engine::cards::CardId {
    *g.spell_universe
        .iter()
        .find(|c| db().get(**c).tier == 1)
        .expect("the lobby offers tier-1 spells")
}

#[test]
fn every_turn_start_refill_is_recorded_per_seat() {
    let mut g = game(1);
    let pins = g.take_recorded_pins();
    let refills: Vec<&PinRecord> = pins
        .iter()
        .filter(|p| p.kind == PinKind::Refill)
        .collect();
    assert_eq!(refills.len(), 8, "one refill pin per living seat");
    let mut seats: Vec<usize> = refills.iter().filter_map(|p| p.player).collect();
    seats.sort();
    assert_eq!(seats, (0..8).collect::<Vec<_>>());
    for p in &refills {
        assert!(!p.out_minions.is_empty(), "seat {:?} drew minions", p.player);
    }
    // The recorded outcome matches what the seat actually has in its Tavern.
    let human = refills.iter().find(|p| p.player == Some(0)).unwrap();
    assert_eq!(human.out_minions.len() + human.out_spells.len(), shop_cards(&g, 0).len());
}

#[test]
fn refill_pin_replays_the_recorded_shop_when_it_matches() {
    let mut g = game(7);
    let pre = g.players[0]
        .shop
        .iter()
        .map(|s| s.item.card())
        .collect::<Vec<_>>();
    // The Tavern at tier 1 holds 3 minions and 1 spell; pin exactly that composition,
    // like the recorded game would have drawn.
    let want = pool_tier1(&g, 3);
    let want_spell = spell_tier1(&g);
    g.set_pins(vec![PinRecord {
        kind: PinKind::Refill,
        player: Some(0),
        pre,
        out_minions: want.iter().copied().collect(),
        out_spells: vec![want_spell],
        ..PinRecord::default()
    }]);
    g.with_recruit(0, |c| c.player_refresh_shop(0));
    let now = shop_cards(&g, 0);
    let mut want_ids: Vec<u32> = want.iter().map(|c| c.0).collect();
    want_ids.push(want_spell.0);
    assert_eq!(now, want_ids, "the Tavern refilled exactly as pinned");
    assert!(g.pins.iter().all(|p| p.consumed));
}

#[test]
fn refill_pin_applies_in_order_even_when_the_line_deviated() {
    let mut g = game(7);
    let want = pool_tier1(&g, 3);
    let want_spell = spell_tier1(&g);
    let pinned = vec![PinRecord {
        kind: PinKind::Refill,
        player: Some(0),
        pre: vec![pool_tier1(&g, 1)[0]], // a one-card Tavern exists nowhere: a deviated line
        out_minions: want.iter().copied().collect(),
        out_spells: vec![want_spell],
        ..PinRecord::default()
    }];
    g.set_pins(pinned.clone());
    g.with_recruit(0, |c| c.player_refresh_shop(0));
    let mut want_ids: Vec<u32> = want.iter().map(|c| c.0).collect();
    want_ids.push(want_spell.0);
    assert_eq!(
        shop_cards(&g, 0),
        want_ids,
        "the k-th refill of the turn replays the k-th recorded outcome"
    );
    assert!(g.pins[0].consumed, "the pin was used");
}

#[test]
fn consecutive_refills_consume_their_pins_in_order() {
    let mut g = game(7);
    let first = pool_tier1(&g, 3);
    let first_spell = spell_tier1(&g);
    // The second pin's outcome comes from a later part of the pool.
    let rest: Vec<hsbg_engine::cards::CardId> = g
        .universe
        .iter()
        .copied()
        .filter(|c| db().get(*c).tier == 1 && g.pool.get(*c) > 0)
        .skip(3)
        .take(3)
        .collect();
    let second_spell = spell_tier1(&g);
    g.set_pins(vec![
        PinRecord {
            kind: PinKind::Refill,
            player: Some(0),
            out_minions: first.iter().copied().collect(),
            out_spells: vec![first_spell],
            ..PinRecord::default()
        },
        PinRecord {
            kind: PinKind::Refill,
            player: Some(0),
            out_minions: rest.iter().copied().collect(),
            out_spells: vec![second_spell],
            ..PinRecord::default()
        },
    ]);
    g.with_recruit(0, |c| c.player_refresh_shop(0));
    let mut want_first: Vec<u32> = first.iter().map(|c| c.0).collect();
    want_first.push(first_spell.0);
    assert_eq!(shop_cards(&g, 0), want_first, "first refill: the first pin");
    g.with_recruit(0, |c| c.player_refresh_shop(0));
    let mut want_second: Vec<u32> = rest.iter().map(|c| c.0).collect();
    want_second.push(second_spell.0);
    assert_eq!(shop_cards(&g, 0), want_second, "second refill: the second pin");
    assert!(g.pins.iter().all(|p| p.consumed));
}

#[test]
fn discover_pin_replays_the_recorded_offer() {
    let mut g = game(9);
    let source = cid("TB_BaconShop_HP_035");
    let want = pool_tier1(&g, 3);
    g.set_pins(vec![PinRecord {
        kind: PinKind::Discover,
        player: Some(0),
        source: Some(source),
        out_minions: want.iter().copied().collect(),
        ..PinRecord::default()
    }]);
    g.with_recruit(0, |c| c.discover_minion(0, source, 3, |_| true));
    let Pending::Discover { options, .. } = &g.players[0].pending[0] else {
        panic!("no discover pending");
    };
    let offered: Vec<u32> = options.iter().map(|i| i.card().0).collect();
    assert_eq!(offered, want.iter().map(|c| c.0).collect::<Vec<_>>());
    // The offer itself was recorded for the next replay hop.
    let pins = g.take_recorded_pins();
    assert!(pins
        .iter()
        .any(|p| p.kind == PinKind::Discover && p.source == Some(source)));
}

#[test]
fn discover_pin_with_another_source_is_ignored() {
    let mut g = game(9);
    let source = cid("TB_BaconShop_HP_035");
    let want = pool_tier1(&g, 3);
    g.set_pins(vec![PinRecord {
        kind: PinKind::Discover,
        player: Some(0),
        source: Some(cid("BG26_174")), // someone else's discover
        out_minions: want.iter().copied().collect(),
        ..PinRecord::default()
    }]);
    g.with_recruit(0, |c| c.discover_minion(0, source, 3, |_| true));
    let Pending::Discover { options, .. } = &g.players[0].pending[0] else {
        panic!("no discover pending");
    };
    let offered: Vec<u32> = options.iter().map(|i| i.card().0).collect();
    assert_ne!(offered, want.iter().map(|c| c.0).collect::<Vec<_>>());
    assert!(!g.pins[0].consumed);
}

#[test]
fn pairing_pin_reuses_the_recorded_matchup() {
    let mut g = game(11);
    let pin = PinRecord {
        kind: PinKind::Pairing,
        pairs: vec![(0, Some(3)), (1, Some(2)), (4, Some(5)), (6, Some(7))],
        ..PinRecord::default()
    };
    g.set_pins(vec![pin.clone()]);
    g.decide_pairs();
    assert_eq!(g.players[0].next_opponent, Some(3));
    assert_eq!(g.players[3].next_opponent, Some(0));
    // The round's pairing is recorded either way.
    assert!(g
        .take_recorded_pins()
        .iter()
        .any(|p| p.kind == PinKind::Pairing && p.pairs.contains(&(0, Some(3)))));
}

#[test]
fn pairing_pin_with_a_dead_seat_falls_back() {
    let mut g = game(11);
    g.players[3].alive = false;
    let pin = PinRecord {
        kind: PinKind::Pairing,
        pairs: vec![(0, Some(3)), (1, Some(2)), (4, Some(5)), (6, Some(7))],
        ..PinRecord::default()
    };
    g.set_pins(vec![pin]);
    g.decide_pairs();
    assert_ne!(g.players[0].next_opponent, Some(3), "dead seats cannot be pinned");
}

#[test]
fn warband_pin_replaces_the_board_for_combat() {
    let mut g = game(13);
    let ids: Vec<String> = pool_tier1(&g, 2)
        .iter()
        .map(|c| db().get(*c).id.clone())
        .collect();
    let warband = vec![
        minion(&mut g, 1, &ids[0]),
        minion(&mut g, 1, &ids[1]),
    ];
    let pin_eids: Vec<u32> = warband.iter().map(|m| m.eid).collect();
    g.set_pins(vec![PinRecord {
        kind: PinKind::Warband,
        player: Some(1),
        warband,
        ..PinRecord::default()
    }]);
    g.combat_round();
    let board: Vec<u32> = g.players[1].board.iter().map(|m| m.card.0).collect();
    let want: Vec<u32> = pool_tier1(&g, 2).iter().map(|c| c.0).collect();
    assert_eq!(board, want);
    // Fresh eids: the pinned minions must not collide with anything allocated this turn.
    for m in &g.players[1].board {
        assert!(
            !pin_eids.contains(&m.eid),
            "combat board re-allocated eids (got {})",
            m.eid
        );
    }
}

#[test]
fn pin_record_survives_a_serde_roundtrip() {
    let mut g = game(17);
    let pins = g.take_recorded_pins();
    assert!(!pins.is_empty());
    let json = serde_json::to_string(&pins).unwrap();
    let back: Vec<PinRecord> = serde_json::from_str(&json).unwrap();
    assert_eq!(pins, back);
    // And a game state carrying pins round-trips too.
    g.set_pins(back);
    let state = serde_json::to_string(&g).unwrap();
    let mut restored: Game = serde_json::from_str(&state).unwrap();
    assert_eq!(restored.pins.len(), g.pins.len());
    assert_eq!(restored.take_recorded_pins(), Vec::<PinRecord>::new());
}

#[test]
fn empty_pins_change_nothing() {
    let mut a = game(23);
    let mut b = game(23);
    b.set_pins(vec![]);
    assert_eq!(a.players[0].shop.len(), b.players[0].shop.len());
    for i in 0..a.players[0].shop.len() {
        assert_eq!(
            a.players[0].shop[i].item.card().0,
            b.players[0].shop[i].item.card().0,
            "same seed, no pins: identical Tavern"
        );
    }
    // End the turn on both: the combats agree too.
    a.apply(0, hsbg_engine::actions::Action::EndTurn).unwrap();
    b.apply(0, hsbg_engine::actions::Action::EndTurn).unwrap();
    assert_eq!(
        a.players[0].health, b.players[0].health,
        "same seed, no pins: identical combat damage"
    );
}

#[test]
fn next_turn_roster_pin_prevents_premature_game_over() {
    let mut g = game(37);
    for p in 2..8 {
        g.players[p].alive = false;
    }
    g.players[0].health = 1;
    g.players[0].armor = 0;
    g.players[0].board.clear();
    g.players[1].health = 20;
    let warband = vec![minion(&mut g, 1, "BG31_815")];
    let roster: Vec<RosterSeat> = (0..8)
        .map(|seat| match seat {
            0 => RosterSeat {
                seat,
                health: 12,
                armor: 1,
                tier: 2,
                alive: true,
                ..RosterSeat::default()
            },
            1 => RosterSeat {
                seat,
                health: 20,
                armor: 0,
                tier: 2,
                alive: true,
                ..RosterSeat::default()
            },
            _ => RosterSeat {
                seat,
                health: 0,
                armor: 0,
                tier: 1,
                alive: false,
                placement: (10 - seat) as u8,
                ..RosterSeat::default()
            },
        })
        .collect();
    let turn = g.turn;
    g.set_pins(vec![
        PinRecord {
            kind: PinKind::Warband,
            turn,
            player: Some(1),
            warband,
            ..PinRecord::default()
        },
        PinRecord {
            kind: PinKind::Roster,
            turn: turn + 1,
            roster: roster.clone(),
            ..PinRecord::default()
        },
    ]);
    // Empty board vs a pinned minion is a lethal loss at 1 Health; the recorded next
    // turn still has both players alive, so the match must continue from that roster.
    g.combat_round();
    assert_eq!(g.phase, Phase::Recruit, "recorded next turn keeps the match running");
    assert_eq!(g.turn, turn + 1);
    assert!(g.players[0].alive);
    assert_eq!(g.players[0].health, 12);
    assert_eq!(g.players[0].armor, 1);
    assert_eq!(g.players[1].health, 20);

    // The stamped final lobby after the last recorded turn is not a played turn: it must
    // not prevent the game over.
    let mut done = game(37);
    for p in 2..8 {
        done.players[p].alive = false;
    }
    done.players[0].health = 1;
    done.players[0].armor = 0;
    done.players[0].board.clear();
    done.players[1].health = 20;
    let warband = vec![minion(&mut done, 1, "BG31_815")];
    let turn = done.turn;
    done.set_pins(vec![
        PinRecord {
            kind: PinKind::Warband,
            turn,
            player: Some(1),
            warband,
            ..PinRecord::default()
        },
        PinRecord {
            kind: PinKind::Roster,
            turn: turn + 1,
            roster,
            final_state: true,
            ..PinRecord::default()
        },
    ]);
    done.combat_round();
    assert_eq!(done.phase, Phase::GameOver);
    assert_eq!(done.turn, turn);
}

/// A recruit-phase game pinned to Patchwerk heroes with a small deterministic pool.
#[allow(dead_code)]
fn seeded_cfg() -> RulesConfig {
    RulesConfig {
        ..RulesConfig::default()
    }
}

#[test]
fn phase_stays_recruit_after_pinned_refill() {
    let mut g = game(29);
    let want = pool_tier1(&g, 3);
    let want_spell = spell_tier1(&g);
    let pre = g.players[0]
        .shop
        .iter()
        .map(|s| s.item.card())
        .collect::<Vec<_>>();
    g.set_pins(vec![PinRecord {
        kind: PinKind::Refill,
        player: Some(0),
        pre,
        out_minions: want.iter().copied().collect(),
        out_spells: vec![want_spell],
        ..PinRecord::default()
    }]);
    g.with_recruit(0, |c| c.refresh_shop(0));
    assert_eq!(g.phase, Phase::Recruit);
    let now = shop_cards(&g, 0);
    let mut want_ids: Vec<u32> = want.iter().map(|c| c.0).collect();
    want_ids.push(want_spell.0);
    assert_eq!(now, want_ids);
}

#[test]
fn pins_only_apply_in_their_recorded_turn() {
    let mut g = game(31);
    let want = pool_tier1(&g, 3);
    let want_spell = spell_tier1(&g);
    let mut want_ids: Vec<u32> = want.iter().map(|c| c.0).collect();
    want_ids.push(want_spell.0);
    let future = g.turn + 1;
    g.set_pins(vec![PinRecord {
        kind: PinKind::Refill,
        turn: future,
        player: Some(0),
        out_minions: want.iter().copied().collect(),
        out_spells: vec![want_spell],
        ..PinRecord::default()
    }]);
    g.with_recruit(0, |c| c.player_refresh_shop(0));
    assert!(!g.pins[0].consumed, "a future turn pin is not used early");
    assert_ne!(shop_cards(&g, 0), want_ids, "turn 1 drew its own Tavern");
    g.turn = future;
    g.with_recruit(0, |c| c.player_refresh_shop(0));
    assert!(g.pins[0].consumed, "the pin is consumed in its own turn");
    assert_eq!(shop_cards(&g, 0), want_ids, "the recorded Tavern came back");
}

#[test]
fn pins_left_behind_by_an_earlier_turn_are_ignored() {
    let mut g = game(37);
    let want = pool_tier1(&g, 3);
    let want_spell = spell_tier1(&g);
    let mut want_ids: Vec<u32> = want.iter().map(|c| c.0).collect();
    want_ids.push(want_spell.0);
    g.set_pins(vec![PinRecord {
        kind: PinKind::Refill,
        turn: g.turn,
        player: Some(0),
        out_minions: want.iter().copied().collect(),
        out_spells: vec![want_spell],
        ..PinRecord::default()
    }]);
    g.turn += 1;
    g.with_recruit(0, |c| c.player_refresh_shop(0));
    assert!(!g.pins[0].consumed, "an earlier turn pin is not touched later");
    assert_ne!(shop_cards(&g, 0), want_ids, "the later turn drew its own Tavern");
}

#[test]
fn refill_pin_is_matched_by_refill_trigger() {
    let mut g = game(41);
    let want = pool_tier1(&g, 3);
    let want_spell = spell_tier1(&g);
    let mut want_ids: Vec<u32> = want.iter().map(|c| c.0).collect();
    want_ids.push(want_spell.0);
    g.set_pins(vec![PinRecord {
        kind: PinKind::Refill,
        player: Some(0),
        out_minions: want.iter().copied().collect(),
        out_spells: vec![want_spell],
        trigger: hsbg_engine::pins::RefillTrigger::Button,
        tier: g.players[0].tier,
        ..PinRecord::default()
    }]);
    g.with_recruit(0, |c| c.refresh_shop(0));
    assert!(!g.pins[0].consumed, "an effect refresh does not take the button pin");
    g.with_recruit(0, |c| c.player_refresh_shop(0));
    assert!(g.pins[0].consumed);
    assert_eq!(shop_cards(&g, 0), want_ids);
}

#[test]
fn refill_pin_with_another_tavern_tier_falls_back() {
    let mut g = game(43);
    let want = pool_tier1(&g, 3);
    let want_spell = spell_tier1(&g);
    let mut want_ids: Vec<u32> = want.iter().map(|c| c.0).collect();
    want_ids.push(want_spell.0);
    g.set_pins(vec![PinRecord {
        kind: PinKind::Refill,
        player: Some(0),
        out_minions: want.iter().copied().collect(),
        out_spells: vec![want_spell],
        trigger: hsbg_engine::pins::RefillTrigger::Button,
        tier: g.players[0].tier + 2,
        ..PinRecord::default()
    }]);
    g.with_recruit(0, |c| c.player_refresh_shop(0));
    assert!(g.pins[0].consumed, "the pin is consumed to keep the order");
    assert_ne!(shop_cards(&g, 0), want_ids, "a different tier draws fresh");
}

#[test]
fn random_minion_pin_replays_when_the_condition_fits() {
    let mut g = game(47);
    let source = cid("TB_BaconShop_HP_035");
    let card = pool_tier1(&g, 1)[0];
    g.set_pins(vec![PinRecord {
        kind: PinKind::Random,
        source: Some(source),
        out_minions: vec![card],
        ..PinRecord::default()
    }]);
    let got = g.with_recruit(0, |c| {
        c.src = Some(source);
        c.random_minion(|d| d.tier == 1)
    });
    assert_eq!(got, Some(card));
    assert!(g.pins[0].consumed);
}

#[test]
fn random_minion_pin_with_another_condition_draws_fresh() {
    let mut g = game(53);
    let source = cid("TB_BaconShop_HP_035");
    let excluded = pool_tier1(&g, 1)[0];
    g.set_pins(vec![PinRecord {
        kind: PinKind::Random,
        source: Some(source),
        out_minions: vec![excluded],
        ..PinRecord::default()
    }]);
    let got = g.with_recruit(0, |c| {
        c.src = Some(source);
        c.random_minion(|d| d.cid != excluded)
    });
    assert!(g.pins[0].consumed);
    assert!(got.is_some() && got != Some(excluded), "the card fails the new condition");
}

#[test]
fn random_spell_pin_replays_when_the_condition_fits() {
    let mut g = game(59);
    let source = cid("TB_BaconShop_HP_035");
    let spell = spell_tier1(&g);
    g.set_pins(vec![PinRecord {
        kind: PinKind::Random,
        source: Some(source),
        out_spells: vec![spell],
        ..PinRecord::default()
    }]);
    let got = g.with_recruit(0, |c| {
        c.src = Some(source);
        c.random_spell(|d| d.tier == 1)
    });
    assert_eq!(got, Some(spell));
    assert!(g.pins[0].consumed);
}

#[test]
fn timewarp_pin_replays_the_recorded_visit() {
    let mut g = game(61);
    g.turn = 6;
    let offer = |g: &mut Game| -> Vec<u32> {
        g.with_recruit(0, |c| hsbg_engine::content::timewarp::offer(c, 0, false))
            .iter()
            .map(|(item, _)| item.card().0)
            .collect()
    };
    let first = offer(&mut g);
    assert!(!first.is_empty(), "the Timewarp offers cards");
    let pins: Vec<PinRecord> = g
        .take_recorded_pins()
        .into_iter()
        .filter(|p| p.kind == PinKind::Timewarp)
        .collect();
    assert_eq!(pins.len(), 1, "the offer was recorded");
    g.set_pins(pins);
    let second = offer(&mut g);
    assert_eq!(second, first, "the recorded visit comes back");
    assert!(g.pins[0].consumed);
}


#[test]
fn trinket_pin_replays_the_recorded_offer() {
    let mut g = game(67);
    g.turn = 5;
    let kind = hsbg_engine::cards::CardKind::TrinketLesser;
    let first = g.trinket_offer(0, kind);
    assert!(!first.is_empty(), "a Lesser Trinket offer is generated");
    let pins: Vec<PinRecord> = g
        .take_recorded_pins()
        .into_iter()
        .filter(|p| p.kind == PinKind::Trinket)
        .collect();
    assert_eq!(pins.len(), 1, "the offer was recorded");
    assert_eq!(pins[0].turn, 5);
    g.set_pins(pins);
    let second = g.trinket_offer(0, kind);
    assert_eq!(second, first, "the recorded Trinket offer came back");
    assert!(g.pins[0].consumed);
}
