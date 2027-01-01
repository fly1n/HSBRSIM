//! `content/upg372_tw3`（37.2 Timewarped 剩余缺口）的逐卡行为测试。
//!
//! 每张已实现的卡至少一条真实引擎路径；BLOCKED 的卡在模块里逐条写明原因，这里不测试。

mod common;
#[allow(unused_imports)]
use common::*;

use hsbg_engine::state::{Item, Pending};

const COIN: &str = "BG28_810"; // Tavern Coin: a Tavern spell
const GUARD: &str = "BG36_345"; // Suspicious Prisonguard: 3/3 typeless
const MECH: &str = "BG34_Giant_610t"; // 4/4 Magnetic Mech
const APPRENTICE: &str = "BG33_890t"; // 1/1 Murloc: casts its taught spell
const UNDERROT: &str = "BG36_116"; // Deathrattle: summon a 1/1 Tentacle; minions +1 Attack
const BAT: &str = "BG36_200"; // Rally: summon a 1/1 Beast

fn cast(g: &mut Game, id: &str) {
    give(g, 0, id);
    play_last(g, 0);
}

#[test]
fn goldrinns_chosen_casts_the_blessing_twice() {
    // "Deathrattle: Cast Goldrinn's Blessing twice."（金色：four times）
    // Goldrinn's Blessing（BG37_320）：你的野兽本局 +2/+2（无论在哪）。
    for (card, n) in [("BG34_Giant_362", 2), ("BG34_Giant_362_G", 4)] {
        let mut g = game(37_401);
        set_board(&mut g, 0, &[card]);
        let m = g.players[0].board[0].clone();
        g.with_recruit(0, |c| c.run_deathrattles(0, &m, 0));
        assert_eq!(
            g.players[0].stats.tavern_spells_cast, n,
            "{card}: Goldrinn's Blessing casts"
        );
        // 每次施放给野兽 +2/+2。
        let beast = g.with_recruit(0, |c| c.new_minion(0, cid("BG36_200t")));
        assert_eq!(
            (beast.atk, beast.max_hp),
            (1 + 2 * n as i32, 1 + 2 * n as i32),
            "{card}: Beast bonus"
        );
    }
}

#[test]
fn stash_of_the_scribe_gets_two_or_four_stat_spells() {
    // "At the end of your turn, get 2 random Tavern spells that give stats."
    for (card, n) in [("BG34_Giant_603", 2), ("BG34_Giant_603_G", 4)] {
        let mut g = game(37_402);
        g.players[0].tier = 6;
        set_board(&mut g, 0, &[card]);
        g.with_recruit(0, |c| {
            c.run_board_hook(0, |s| s.end_of_turn, 1, "end of turn");
        });
        let spells: Vec<_> = g.players[0]
            .hand
            .iter()
            .filter_map(|h| match h.item {
                Item::Spell { card, .. } => Some(db().get(card)),
                _ => None,
            })
            .collect();
        assert_eq!(spells.len(), n, "{card}");
        for d in spells {
            assert_eq!(
                d.kind,
                hsbg_engine::cards::CardKind::TavernSpell,
                "{card}: a Tavern spell"
            );
            // 先筛选增加属性的法术，再应用通用的随机生成限制。
            assert_ne!(d.id, "BG28_838", "{card}: Perfect Vision cannot be generated");
            assert!(
                d.text.contains('+') || d.text.contains("Set a minion's stats"),
                "{card}: gives stats: {}",
                d.id
            );
            assert!(d.tier <= 6, "{card}: up to your Tier");
        }
    }
}

#[test]
fn magnetron_magnetizes_a_satellite_to_all_mechs_after_two_tavern_spells() {
    // "After you cast 2 Tavern spells, Magnetize a 4/4 Satellite to all your Mechs. (2 left!)"
    for (card, k) in [("BG34_Giant_610", 4), ("BG34_Giant_610_G", 8)] {
        let mut g = game(37_403);
        g.players[0].gold = 20;
        set_board(&mut g, 0, &[card, MECH]);
        let before = stats(&g, 0);
        cast(&mut g, COIN);
        assert_eq!(g.players[0].board[0].counter, 1, "{card}: 1 left");
        assert_eq!(stats(&g, 0), before, "{card}: not yet");
        cast(&mut g, COIN);
        let after = stats(&g, 0);
        assert_eq!(after[0], (before[0].0 + k, before[0].1 + k), "{card}: itself");
        assert_eq!(
            after[1],
            (before[1].0 + k, before[1].1 + k),
            "{card}: the other Mech"
        );
        assert_eq!(g.players[0].board[0].counter, 0, "{card}: 2 left again");
        // shown: [2, 4, 4, 2-counter]
        let shown = g.with_recruit(0, |c| {
            let m = c.new_minion(0, cid(card));
            let sh = hsbg_engine::script::Shown {
                side: 0,
                card: cid(card),
                golden: db().get(cid(card)).is_golden(),
                minion: Some(&m),
                data: 0,
            };
            hsbg_engine::script::script(cid(card))
                .and_then(|s| s.shown)
                .map(|f| f(c, &sh))
        });
        assert_eq!(shown, Some(vec![2, 4, 4, 2]), "{card}");
    }
}

#[test]
fn magnanimoose_pool_summons_and_gets_the_stored_minions() {
    // The base card's Deathrattle is empty; BACON_FAKE_Magnanimoose_Enchantment carries
    // the summoned pool loaded from the hidden snapshot.
    for (card, pool_len) in [("BG34_Giant_619", 1), ("BG34_Giant_619_G", 2)] {
        let mut g = game(37_404);
        set_board(&mut g, 0, &[card]);
        let mut a = hsbg_engine::state::Minion::new(0, cid(GUARD));
        a.atk = 4;
        a.hp = 5;
        a.max_hp = 5;
        let mut b = hsbg_engine::state::Minion::new(0, cid(BAT));
        b.atk = 2;
        b.hp = 3;
        b.max_hp = 3;
        g.players[0].board[0].magnanimoose_pool = if pool_len == 2 {
            vec![a.clone(), b.clone()]
        } else {
            vec![a.clone()]
        };
        {
            let mut c = combat_ctx(&mut g);
            let e = c.boards[0][0].eid;
            c.destroy(e);
            c.resolve_deaths();
            let mine = &c.boards[0];
            assert_eq!(mine.len(), pool_len, "{card}: summoned {pool_len}");
            assert_eq!((mine[0].card, mine[0].atk, mine[0].hp), (a.card, 4, 5));
            if pool_len == 2 {
                assert_eq!((mine[1].card, mine[1].atk, mine[1].hp), (b.card, 2, 3));
            }
        }
        let hand: Vec<_> = g.players[0]
            .hand
            .iter()
            .filter_map(|h| h.item.as_minion())
            .collect();
        assert_eq!(hand.len(), pool_len, "{card}: got {pool_len}");
        assert_eq!((hand[0].card, hand[0].atk, hand[0].hp), (a.card, 4, 5));
        if pool_len == 2 {
            assert_eq!((hand[1].card, hand[1].atk, hand[1].hp), (b.card, 2, 3));
        }
    }
}

#[test]
fn hologram_buffs_all_after_a_friendly_shield_is_lost() {
    // "Divine Shield. After a friendly minion loses Divine Shield, give your minions +3/+3
    // permanently."（金色 +6/+6）
    for (card, k) in [("BG34_Giant_656", 3), ("BG34_Giant_656_G", 6)] {
        let mut g = game(37_405);
        set_board(&mut g, 0, &[card, GUARD]);
        let before = stats(&g, 0);
        {
            let mut c = combat_ctx(&mut g);
            let guard = c.boards[0][1].eid;
            c.emit(hsbg_engine::event::Event::ShieldLost {
                side: 0,
                eid: guard,
                amount: 1,
            });
        }
        let after = stats(&g, 0);
        for i in 0..2 {
            assert_eq!(
                after[i],
                (before[i].0 + k, before[i].1 + k),
                "{card}: minion {i}"
            );
        }
    }
}

#[test]
fn raptor_triggers_played_deathrattle_and_rally_minions() {
    // "Whenever you play a Deathrattle or Rally minion, trigger its Deathrattles and Rallies."
    for (raptor, n) in [("BG37_Giant_500", 1), ("BG37_Giant_500_G", 2)] {
        // A Deathrattle minion: its Deathrattle summons a 1/1 Tentacle.
        let mut g = game(37_406);
        g.players[0].gold = 20;
        set_board(&mut g, 0, &[raptor]);
        give(&mut g, 0, UNDERROT);
        play_last(&mut g, 0);
        let tentacles = g.players[0]
            .board
            .iter()
            .filter(|m| db().normal_of(m.card) == cid("BGFYM_002t"))
            .count();
        assert_eq!(tentacles, n, "{raptor}: Deathrattle triggered {n} time(s)");
        // A Rally minion: its Rally summons a 1/1 Beast.
        let mut g = game(37_406);
        g.players[0].gold = 20;
        set_board(&mut g, 0, &[raptor]);
        give(&mut g, 0, BAT);
        play_last(&mut g, 0);
        let beasts = g.players[0]
            .board
            .iter()
            .filter(|m| m.card == cid("BG36_200t"))
            .count();
        assert_eq!(beasts, n, "{raptor}: Rally triggered {n} time(s)");
    }
}

#[test]
fn tidecaller_discovers_a_spell_and_a_murloc_teaches_it() {
    // "Activate (2): Discover a Tavern spell and get a 1/1 Murloc to teach that spell."
    // The Discovered spell stays in hand; each pick is followed by its taught 1/1 Murloc,
    // and no Murloc is granted before its Discover choice is made.
    for (card, n) in [("BG37_Giant_805", 1), ("BG37_Giant_805_G", 2)] {
        let mut g = game(37_407);
        g.players[0].gold = 20;
        g.players[0].tier = 6;
        set_board(&mut g, 0, &[card]);
        g.apply(0, Action::Activate(0)).unwrap();
        assert_eq!(g.players[0].gold, 18, "{card}: pays (2)");
        for pick in 0..n {
            assert!(
                matches!(g.players[0].pending.last(), Some(Pending::Discover { .. })),
                "{card}: Discover #{pick} is open"
            );
            let before = g.players[0].hand.len();
            assert_eq!(
                before,
                pick * 2,
                "{card}: before pick #{pick} only the previous spell + Murloc pairs are in hand"
            );
            assert!(
                g.players[0]
                    .hand
                    .iter()
                    .all(|h| h.item.as_minion().is_none() || h.item.as_minion().is_some_and(|m| m.card == cid(APPRENTICE))),
                "{card}: the Murloc is awaited, not granted before the choice"
            );
            g.apply(0, Action::Choose(0)).unwrap();
            assert_eq!(g.players[0].hand.len(), before + 2, "{card}: spell then Murloc");
            let spell = match &g.players[0].hand[before].item {
                hsbg_engine::state::Item::Spell { card, .. } => *card,
                other => panic!("{card}: expected the Discovered spell in hand, got {other:?}"),
            };
            let m = g.players[0].hand[before + 1]
                .item
                .as_minion()
                .unwrap_or_else(|| panic!("{card}: expected the taught Murloc after the spell"));
            assert_eq!(m.card, cid(APPRENTICE), "{card}: 1/1 Murloc");
            assert_eq!((m.atk, m.max_hp), (1, 1), "{card}: 1/1");
            assert_eq!(
                m.counter,
                spell.0 as i32 + 1,
                "{card}: the Murloc is taught the Discovered spell"
            );
        }
        assert!(
            g.players[0].hand.iter().filter(|h| matches!(h.item, hsbg_engine::state::Item::Spell { .. })).count() == n,
            "{card}: every Discovered spell stays in hand"
        );
    }
}

#[test]
fn recyclebot_sells_a_satellite_with_the_bonus_keywords_and_stats() {
    // "When you sell this, get a Magnetic Satellite with this minion's Bonus Keywords and
    // stats."（金色：2 个）
    for (card, n) in [("BG37_Giant_170", 2), ("BG37_Giant_170_G", 2)] {
        let mut g = game(37_408);
        g.players[0].gold = 20;
        set_board(&mut g, 0, &[card]);
        {
            let m = &mut g.players[0].board[0];
            m.set_stats(7, 11);
            for k in [Kw::TAUNT, Kw::DIVINE_SHIELD, Kw::REBORN] {
                m.give(k);
            }
            m.give(Kw::STEALTH); // 37.2 起不是 Bonus Keyword
            m.give(Kw::POISONOUS); // 不是 Bonus Keyword
        }
        g.apply(0, Action::Sell(0)).unwrap();
        let sats: Vec<&hsbg_engine::state::Minion> = g.players[0]
            .hand
            .iter()
            .filter_map(|h| h.item.as_minion())
            .filter(|m| db().normal_of(m.card) == cid("BG34_Giant_610t"))
            .collect();
        assert_eq!(sats.len(), n, "{card}: {n} Satellite(s)");
        for m in sats {
            assert_eq!(m.golden, card.ends_with("_G"));
            assert_eq!((m.atk, m.max_hp), (7, 11), "{card}: the sold minion's stats");
            for k in [Kw::TAUNT, Kw::DIVINE_SHIELD, Kw::REBORN] {
                assert!(m.has(k), "{card}: keeps {k:?}");
            }
            assert!(!m.has(Kw::STEALTH), "{card}: Stealth is not a Bonus Keyword");
            assert!(!m.has(Kw::POISONOUS), "{card}: Poisonous is not a Bonus Keyword");
            assert!(m.has(Kw::MAGNETIC), "{card}: it is a Magnetic Satellite");
        }
    }
}
