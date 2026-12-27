//! 37.2.2 单人模式的版本、牌池、赛季进程及兼容性回归。

mod common;

use common::*;
use hsbg_engine::cards::CardKind;
use hsbg_engine::types::Races;

#[test]
fn default_lobby_uses_timewarp_without_rotated_seasonal_actions() {
    let mut g = game(3722);
    assert!(g.cfg.timewarp_enabled);
    assert_eq!(g.cfg.timewarp_turns, [6, 9]);
    g.turn = 3;
    g.players[0].gold = 10;
    assert!(!g.can_dark_gift(0));
    assert!(g.apply(0, Action::DarkGift).is_err());
    assert_eq!((g.cfg.lesser_trinket_turn, g.cfg.greater_trinket_turn), (0, 0));
    for (turn, major) in [(6, false), (9, true)] {
        g.turn = turn - 1;
        g.start_turn();
        for p in &g.players {
            assert!(p.pending.iter().any(|choice| matches!(
                choice, Pending::Timewarp { major: visit, .. } if *visit == major
            )));
            assert!(!p.pending.iter().any(|choice| matches!(choice, Pending::Trinket { .. })));
        }
        for p in &mut g.players {
            p.pending.clear();
        }
    }
}

#[test]
fn card_table_has_patch_prices_pool_and_armor() {
    assert_eq!(hsbg_engine::server_rules_version(), "37.2.2");
    assert_eq!(hsbg_engine::game_version(), "37.2.0.258741");
    let card = |id| db().get(cid(id));
    assert!(card("BG35_881").pools.minion && card("BG36_181").pools.minion);
    assert!(card("BG35_911").pools.spell);
    assert_eq!(card("EBG_Spell_017").cost, 5);
    assert_eq!(card("BG37_Giant_816").cost, 2);
    assert_eq!(card("BG37_Giant_402").cost, 1);
    assert_eq!(card("TB_BaconShop_HERO_41").armor, 10);
    assert_eq!(card("BG31_HERO_801").armor, 20);
    assert_eq!(card("BG37_035").kind, CardKind::Minion);
    assert!(!card("BG34_HeroPowerSpell_016").pools.timewarp);
    assert!(!card("BG34_PreMadeChamp_091").pools.timewarp);
    assert!(card("BG34_PreMadeChamp_091").timewarped);
    assert!(!card("BG34_Giant_031").pools.timewarp);
    for id in ["BG34_Treasure_610", "BG37_Giant_882"] {
        assert!(!card(id).pools.timewarp, "{id} is absent from the HSReplay Minor pool");
        assert!(card(id).timewarped, "{id} stays available to existing game state");
    }
    assert_eq!(card("BG37_Giant_233").tw_types, Races::PIRATE);
    assert_eq!(card("BG37_Giant_402").tw_types, Races::DRAGON);
    for (id, weight) in [("BG34_Giant_801", 400), ("BG34_Treasure_902", 10), ("BG37_Giant_891", 50)] {
        assert_eq!(card(id).tw_weight, weight, "{id}");
    }
    assert!(!card("BG36_MagicItem_450").pools.trinket);
    assert!(card("BG32_MagicItem_803").pools.trinket);
}

#[test]
fn returning_timewarped_scroll_transforms_in_its_hand_slot() {
    let mut g = game(3722);
    let scroll = cid("BG34_Treasure_610");
    let hid = give(&mut g, 0, "BG34_Treasure_610");
    assert!(g.apply(0, Action::Play { hand: 0, pos: 0 }).is_err());
    g.start_turn();
    let held = &g.players[0].hand[0];
    let card = db().get(held.item.card());
    assert_eq!(held.hid, hid);
    assert_ne!(card.cid, scroll);
    assert!(card.pools.timewarp);
    assert_eq!((card.tier, card.cost), (3, 2));
    if let Some(minion) = held.item.as_minion() {
        assert_eq!(minion.eid, hid);
    }
}

#[test]
fn timewarp_offers_keep_their_shape_and_rotate_between_seeds() {
    let mut visits = [std::collections::HashSet::new(), std::collections::HashSet::new()];
    for seed in 0..32 {
        let mut g = game(seed);
        g.lobby_races = Races::BEAST.union(Races::PIRATE).union(Races::DRAGON)
            .union(Races::MECH).union(Races::DEMON);
        g.players[0].hero = None;
        g.with_recruit(0, |c| {
            for _ in 0..3 {
                let minion = c.new_minion(0, cid("BGS_078"));
                c.boards[0].push(minion);
            }
        });
        for (index, distinct) in visits.iter_mut().enumerate() {
            let major = index == 1;
            let offers = g.with_recruit(0, |c| hsbg_engine::content::timewarp::offer(c, 0, major));
            assert_eq!(offers.len(), 5, "seed {seed}, major {major}");
            assert_eq!(offers.iter().filter(|(_, price)| *price == 1).count(), 3);
            assert_eq!(offers.iter().filter(|(item, _)| item.as_minion().is_some()).count(), 3);
            let cards: Vec<_> = offers.iter().map(|(item, _)| db().get(item.card())).collect();
            assert!(cards.iter().any(|card| card.tw_types.intersects(Races::BEAST)));
            assert!(cards.iter().all(|card| card.tw_types.is_none() || card.tw_types.intersects(Races::BEAST)));
            distinct.insert(cards.iter().map(|card| card.cid).collect::<Vec<_>>());
        }
    }
    assert!(visits.iter().all(|visit| visit.len() > 16));
}

#[test]
fn major_timewarp_prices_respect_the_chronum_granted_at_entry() {
    let mut saw_three_cost = false;
    for seed in 0..512 {
        let mut g = game(seed);
        g.turn = 9;
        g.lobby_races = Races::DRAGON.union(Races::BEAST);
        set_board(&mut g, 0, &["BG24_500", "BG24_500", "BG24_500"]);
        for minion in &mut g.players[0].board {
            minion.races = Races::DRAGON;
        }
        g.set_last_warband(0, &[(cid("BGS_078"), 10, 10, 0); 6]);
        for saved in [0, 1] {
            let mut visit = g.clone();
            visit.players[0].chronum_saved = saved;
            visit.with_recruit(0, |c| hsbg_engine::content::timewarp::open(c, 0, true));
            let Some(Pending::Timewarp { major: true, chronum, options, .. }) = visit.players[0].pending.last() else {
                panic!("expected the Major Timewarp");
            };
            assert_eq!(*chronum, 2 + saved);
            assert_eq!(options.len(), 5);
            assert_eq!(options.iter().filter(|(_, price)| *price == 1).count(), 3);
            assert!(options.iter().all(|(_, price)| *price <= *chronum));
            assert_eq!(visit.players[0].chronum_saved, 0);
            if saved == 1 {
                saw_three_cost |= options.iter().any(|(_, price)| *price == 3);
            }
        }
    }
    assert!(saw_three_cost, "Investment must allow the rare three-Chronum offers");
}

#[test]
fn timewarp_fills_all_five_slots_in_mixed_warbands() {
    let tribes = Races::ALL.iter().collect::<Vec<_>>();
    for seed in 0..256u64 {
        let mut g = game(seed);
        let lobby = g.lobby_races;
        g.players[0].hero = None;
        g.turn = 6;
        g.with_recruit(0, |c| {
            let eligible: Vec<_> = tribes.iter().copied().filter(|t| lobby.intersects(*t)).collect();
            for i in 0..7 {
                let mut m = c.new_minion(0, cid("BGS_078"));
                m.races = if (seed + i) % 5 == 0 { Races::ALL } else { eligible[(seed + i / 2) as usize % eligible.len()] };
                c.boards[0].push(m);
            }
        });
        for major in [false, true] {
            let offers = g.with_recruit(0, |c| hsbg_engine::content::timewarp::offer(c, 0, major));
            assert_eq!(offers.len(), 5, "seed {seed}, major {major}");
        }
    }
}

#[test]
fn major_timewarp_counts_dual_types_and_requires_a_previous_warband_for_thieves() {
    use hsbg_engine::content::timewarp::{discover_cards, offer};

    let mut g = game(3722);
    g.lobby_races = Races::BEAST.union(Races::UNDEAD);
    g.turn = 9;
    set_board(&mut g, 0, &["BGS_078", "BGS_078", "BGS_078", "BGS_078", "BG25_001", "BG25_001", "BG25_001"]);

    let thief = cid("BG34_Treasure_966");
    let master_thief = cid("BG34_Treasure_902");
    let last_board = [(cid("BGS_078"), 10, 10, 0); 6];
    for size in [0, 5, 6] {
        g.set_last_warband(0, &last_board[..size]);
        for (price, card) in [(1, thief), (3, master_thief)] {
            let candidates = g.with_recruit(0, |c| discover_cards(c, 0, true, price, db().len(), false));
            assert_eq!(candidates.contains(&card), size >= 6);
        }
    }
    for _ in 0..128 {
        let offers = g.with_recruit(0, |c| offer(c, 0, true));
        assert_eq!(offers.len(), 5);
        assert!(offers.iter().filter(|(item, _)| db().get(item.card()).tw_types.intersects(Races::UNDEAD)).count() <= 1);
    }
}

#[test]
fn genn_does_not_offer_eternus_in_either_slot() {
    for seed in 0..64 {
        let mut g = game(seed);
        g.set_hero_power(0, 0, cid("BG35_HERO_001p"));
        g.turn = 3;
        g.start_turn();
        let offered: Vec<_> = g.players[0].pending.iter().filter_map(|choice| match choice {
            Pending::HeroPowerChoice { options, .. } => Some(options),
            _ => None,
        }).collect();
        assert_eq!(offered.len(), 2);
        assert!(offered.into_iter().all(|options| !options.contains(&cid("BG37_HERO_301p"))));
    }
}
