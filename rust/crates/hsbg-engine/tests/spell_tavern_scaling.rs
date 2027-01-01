//! Regression tests for HIDDEN_STATE_GAPS E2: Ensorcelled Fungus, Spellbound Soul and
//! Photobomber (BobsBuddy parity for "Tavern spells cast this game" scaling).

mod common;
use common::*;
use hsbg_engine::script::{Shown, script};
use hsbg_engine::state::ShopSlot;

#[test]
fn tavern_spell_auras_apply_on_board_in_hand_and_tavern() {
    let mut g = game(7101);
    g.players[0].gold = 99;
    // Board: golden Ensorcelled Fungus (4/8), normal Spellbound Soul (6/2).
    set_board(&mut g, 0, &["BG28_555_G", "BG34_110"]);
    // Hand: normal Ensorcelled Fungus (2/4), golden Spellbound Soul (12/4).
    give(&mut g, 0, "BG28_555");
    give(&mut g, 0, "BG34_110_G");
    // Tavern offer: normal Spellbound Soul (6/2).
    let offer = g.with_recruit(0, |c| c.new_minion(0, cid("BG34_110")));
    g.players[0].shop = vec![ShopSlot::new(offer.eid, Item::Minion(offer))];

    let hand_stats = |g: &Game| -> Vec<(i32, i32)> {
        g.players[0]
            .hand
            .iter()
            .filter_map(|h| h.item.as_minion().map(|m| (m.atk, m.hp)))
            .collect()
    };
    let shop_stats = |g: &Game| -> (i32, i32) {
        let m = g.players[0].shop[0].item.as_minion().unwrap();
        (m.atk, m.hp)
    };
    assert_eq!(stats(&g, 0), vec![(4, 8), (6, 2)]);
    assert_eq!(hand_stats(&g), vec![(2, 4), (12, 4)]);
    assert_eq!(shop_stats(&g), (6, 2));

    // Each Tavern spell adds +2/+2 (+4/+4 golden) to the Fungus and +2/+1 (+4/+2)
    // to the Soul wherever the instance is, through the real cast counter resync.
    for (casts, board, hand, shop) in [
        (1, vec![(8, 12), (8, 3)], vec![(4, 6), (16, 6)], (8, 3)),
        (2, vec![(12, 16), (10, 4)], vec![(6, 8), (20, 8)], (10, 4)),
    ] {
        give(&mut g, 0, "BG28_810");
        play_last(&mut g, 0);
        assert_eq!(g.players[0].stats.tavern_spells_cast, casts);
        assert_eq!(stats(&g, 0), board, "board after {casts} Tavern spell cast(s)");
        assert_eq!(hand_stats(&g), hand, "hand after {casts} Tavern spell cast(s)");
        assert_eq!(shop_stats(&g), shop, "Tavern after {casts} Tavern spell cast(s)");
    }
}

#[test]
fn photobomber_deathrattle_deals_improved_damage_to_the_highest_health_enemy() {
    let mut g = game(7102);
    g.players[0].stats.tavern_spells_cast = 1; // 2 * (1 + 1) = 4 damage
    set_board(&mut g, 0, &["BG34_780"]);
    set_board(&mut g, 1, &["BG_ICC_026t", "BG_ICC_026t"]);
    g.players[1].board[0].set_stats(1, 10);
    g.players[1].board[1].set_stats(1, 5);
    let e = g.players[0].board[0].eid;
    let mut c = combat_ctx(&mut g);
    c.destroy(e);
    c.resolve_deaths();
    assert_eq!(c.boards[1][0].hp, 6, "highest-Health enemy took 4");
    assert_eq!(c.boards[1][1].hp, 5, "lower-Health enemy untouched");
}

#[test]
fn golden_photobomber_hits_twice_and_repicks_the_highest_health_enemy() {
    let mut g = game(7103);
    g.players[0].stats.tavern_spells_cast = 1; // 4 damage per hit
    set_board(&mut g, 0, &["BG34_780_G"]);
    set_board(&mut g, 1, &["BG_ICC_026t", "BG_ICC_026t"]);
    g.players[1].board[0].set_stats(1, 10);
    g.players[1].board[1].set_stats(1, 7);
    let e = g.players[0].board[0].eid;
    let mut c = combat_ctx(&mut g);
    c.destroy(e);
    c.resolve_deaths();
    assert_eq!(c.boards[1][0].hp, 6, "first hit takes the 10-Health enemy");
    assert_eq!(c.boards[1][1].hp, 3, "second hit moves to the 7-Health enemy");
}

#[test]
fn photobomber_shown_number_tracks_the_tavern_spell_improvement() {
    for (card, golden) in [("BG34_780", false), ("BG34_780_G", true)] {
        let mut g = game(7104);
        g.players[0].stats.tavern_spells_cast = 3;
        let c = g.with_recruit(0, |c| {
            let m = c.new_minion(0, cid(card));
            let sh = Shown {
                side: 0,
                card: cid(card),
                golden,
                minion: Some(&m),
                data: 0,
            };
            script(cid(card)).unwrap().shown.unwrap()(c, &sh)
        });
        assert_eq!(c, vec![8], "{card}: 2 * (1 + 3)");
    }
}
