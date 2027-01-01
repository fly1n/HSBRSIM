mod common;
use common::*;
use hsbg_engine::script::{Me, script};

fn card_ids(c: &Ctx, side: usize) -> Vec<String> {
    c.boards[side]
        .iter()
        .map(|m| db().get(m.card).id.clone())
        .collect()
}

#[test]
fn hidden_deathrattle_token_cards_have_scripts() {
    let ids = [
        "BG_BOT_312",
        "TB_BaconUps_032",
        "BGS_061",
        "TB_BaconUps_141",
        "BG30_119",
        "BG30_119_G",
        "BG21_000",
        "BG21_000_G",
        "BG27_004t",
        "BG27_004_Gt",
        "BG30_MagicItem_917",
        "BG21_HERO_030p",
        "BG22_HERO_001p_t1",
        "BG22_HERO_001p_t2",
        "BG22_HERO_001p_t3",
        "BG22_HERO_001p_t4",
        "BG22_HERO_001p_t1_s",
        "BG30_MagicItem_411",
        "BG30_MagicItem_952",
        "BG32_172",
        "BG32_172_G",
        "BG37_Giant_900",
        "BG37_Giant_900_G",
    ];
    for id in ids {
        let s = script(cid(id)).unwrap_or_else(|| panic!("missing script for {id}"));
        assert!(s.deathrattle.is_some(), "{id} has no deathrattle");
    }
    assert!(script(cid("BG30_119")).unwrap().start_of_combat.is_some());
    assert!(script(cid("BG30_MagicItem_917")).unwrap().start_of_combat.is_some());
    assert!(script(cid("BG27_004t")).unwrap().spell.is_some());
    assert!(script(cid("BG27_004_Gt")).unwrap().spell.is_some());
    assert!(script(cid("BG30_119")).unwrap().spell.is_none());
}

#[test]
fn replicating_menace_tokens_summon_three_microbots() {
    for (id, token, a, h, golden) in [
        ("BG_BOT_312", "BG_BOT_312t", 1, 1, false),
        ("TB_BaconUps_032", "TB_BaconUps_032t", 2, 2, true),
    ] {
        let mut g = game(11);
        set_board(&mut g, 0, &[id]);
        set_board(&mut g, 1, &["BG30_119"]);
        let e = g.players[0].board[0].eid;
        let mut c = combat_ctx(&mut g);
        c.destroy(e);
        c.resolve_deaths();
        assert_eq!(c.boards[0].len(), 3, "{id} summons three");
        for m in &c.boards[0] {
            assert_eq!(db().get(m.card).id, token);
            assert_eq!((m.atk, m.hp, m.golden), (a, h, golden));
        }
    }
}

#[test]
fn scallywag_summoned_sky_pirate_attacks_immediately() {
    for (id, dmg) in [("BGS_061", 1), ("TB_BaconUps_141", 2)] {
        let mut g = game(12);
        set_board(&mut g, 0, &[id]);
        set_board(&mut g, 1, &["BG30_119"]);
        let e = g.players[0].board[0].eid;
        let mut c = combat_ctx(&mut g);
        let before = c.boards[1][0].hp;
        c.destroy(e);
        c.resolve_deaths();
        assert_eq!(c.boards[1][0].hp, before - dmg, "{id} Sky Pirate attacked");
        assert!(c.boards[0].is_empty(), "{id} Sky Pirate traded with the 5/5");
    }
}

#[test]
fn flagbearer_grants_deathrattle_to_other_pirates_only() {
    for (flag, want_dr, want_scally, golden_scally) in [
        ("BG30_119", "BG30_119", "BGS_061", false),
        ("BG30_119_G", "BG30_119_G", "TB_BaconUps_141", true),
    ] {
        let mut g = game(13);
        set_board(&mut g, 0, &[flag, "BGS_061t", "BG21_000"]);
        set_board(&mut g, 1, &["BG30_119"]);
        let mut c = combat_ctx(&mut g);
        c.run_board_hook(0, |s| s.start_of_combat, 1, "soc");
        assert!(c.boards[0][0].gained_dr.is_empty(), "self excluded");
        assert_eq!(c.boards[0][1].gained_dr, vec![cid(want_dr)]);
        assert!(c.boards[0][2].gained_dr.is_empty(), "non-Pirate excluded");
        let e = c.boards[0][1].eid;
        c.destroy(e);
        c.resolve_deaths();
        let found = c.boards[0]
            .iter()
            .any(|m| db().get(m.card).id == want_scally && m.golden == golden_scally);
        assert!(found, "expected {want_scally} (golden={golden_scally}), got {:?}", card_ids(&c, 0));
    }
}

#[test]
fn leapfrogger_buffs_and_copies_deathrattle() {
    let mut g = game(14);
    set_board(&mut g, 0, &["BG21_000", "BG21_000", "BG21_000"]);
    set_board(&mut g, 1, &["BG30_119"]);
    let eids: Vec<_> = g.players[0].board.iter().map(|m| m.eid).collect();
    let mut c = combat_ctx(&mut g);
    c.destroy(eids[0]);
    c.resolve_deaths();
    assert_eq!(c.boards[0].len(), 2);
    let mut buffed = Vec::new();
    for m in &c.boards[0] {
        if m.gained_dr.is_empty() {
            assert_eq!((m.atk, m.hp), (3, 3));
        } else {
            buffed.push((m.eid, (m.atk, m.hp), m.gained_dr.clone()));
        }
    }
    assert_eq!(buffed.len(), 1, "one friendly Beast gets the Deathrattle");
    let (target, st, dr) = buffed.pop().unwrap();
    assert_eq!(st, (4, 4));
    assert_eq!(dr, vec![cid("BG21_000")]);
    c.destroy(target);
    c.resolve_deaths();
    assert_eq!(c.boards[0].len(), 1);
    let last = &c.boards[0][0];
    assert_eq!((last.atk, last.hp), (5, 5));
    assert_eq!(
        last.gained_dr,
        vec![cid("BG21_000"), cid("BG21_000")]
    );
}

#[test]
fn golden_leapfrogger_buffs_two_and_copies_golden_deathrattle() {
    let mut g = game(15);
    set_board(&mut g, 0, &["BG21_000_G", "BG21_000"]);
    set_board(&mut g, 1, &["BG30_119"]);
    let e = g.players[0].board[0].eid;
    let mut c = combat_ctx(&mut g);
    c.destroy(e);
    c.resolve_deaths();
    let m = &c.boards[0][0];
    assert_eq!((m.atk, m.hp), (5, 5));
    assert_eq!(m.gained_dr, vec![cid("BG21_000_G")]);
}

#[test]
fn crab_mount_spell_gives_temporary_deathrattle_and_summons_crab() {
    for (spell_id, want_card, a, h, golden) in [
        ("BG27_004t", "BG27_004t2", 3, 2, false),
        ("BG27_004_Gt", "BG27_004_Gt2", 6, 4, true),
    ] {
        let mut g = game(16);
        set_board(&mut g, 0, &["BGS_061t"]);
        set_board(&mut g, 1, &["BG30_119"]);
        g.players[0].gold = 20;
        give(&mut g, 0, spell_id);
        cast_on(&mut g, 0, 0);
        let m = &g.players[0].board[0];
        assert!(m.gained_dr.is_empty(), "temporary, not permanent");
        assert_eq!(m.temp_dr, vec![cid(spell_id)]);
        assert_eq!(m.temp_dr_until, 2);
        let e = m.eid;
        let mut c = combat_ctx(&mut g);
        c.destroy(e);
        c.resolve_deaths();
        assert_eq!(c.boards[0].len(), 1);
        let got = &c.boards[0][0];
        assert_eq!(db().get(got.card).id, want_card);
        assert_eq!((got.atk, got.hp, got.golden), (a, h, golden));
    }
}

#[test]
fn hidden_crab_tokens_summon_crabs_directly() {
    for (token, want_card, a, h, golden) in [
        ("BG27_004t", "BG27_004t2", 3, 2, false),
        ("BG27_004_Gt", "BG27_004_Gt2", 6, 4, true),
    ] {
        let mut g = game(17);
        set_board(&mut g, 0, &["BGS_061t"]);
        set_board(&mut g, 1, &["BG30_119"]);
        g.players[0].board[0].gained_dr.push(cid(token));
        let e = g.players[0].board[0].eid;
        let mut c = combat_ctx(&mut g);
        c.destroy(e);
        c.resolve_deaths();
        assert_eq!(c.boards[0].len(), 1);
        let got = &c.boards[0][0];
        assert_eq!(db().get(got.card).id, want_card);
        assert_eq!((got.atk, got.hp, got.golden), (a, h, golden));
    }
}

#[test]
fn rusty_trident_grants_spellcraft_deathrattle_to_nagas() {
    let mut g = game(18);
    g.players[0].hand.clear();
    g.with_recruit(0, |c| {
        hsbg_engine::content::grant_trinket(c, 0, cid("BG30_MagicItem_917"))
    });
    set_board(&mut g, 0, &["BG23_000", "BGS_061t"]);
    let (naga, other) = (g.players[0].board[0].eid, g.players[0].board[1].eid);
    let mut c = combat_ctx(&mut g);
    c.run_player_hook(0, |s| s.start_of_combat, "soc");
    assert!(c
        .minion(naga)
        .unwrap()
        .attached
        .contains(&cid("BG30_MagicItem_917")));
    assert!(c.minion(other).unwrap().attached.is_empty());
    let before = c.player_ref(0).unwrap().stats.deathrattles_triggered;
    c.destroy(naga);
    c.resolve_deaths();
    assert_eq!(
        c.player_ref(0).unwrap().stats.deathrattles_triggered,
        before + 1,
        "the Naga's Spellcraft Deathrattle ran"
    );
}

#[test]
fn sneed_hero_power_deathrattle_summons_random_tier_below_minion() {
    for (host_tier, want_tier) in [(1u8, 1u8), (2, 1), (4, 3)] {
        let mut g = game(19);
        set_board(&mut g, 0, &["BG27_004t2"]);
        set_board(&mut g, 1, &["BG30_119"]);
        g.players[0].board[0].tier = host_tier;
        let e = g.players[0].board[0].eid;
        let mut c = combat_ctx(&mut g);
        let dr = script(cid("BG21_HERO_030p"))
            .unwrap()
            .deathrattle
            .unwrap();
        let me = Me {
            side: 0,
            eid: e,
            card: cid("BG21_HERO_030p"),
            golden: false,
            opt: 0,
            pos: 0,
            data: 0,
        };
        dr(&mut c, me);
        assert_eq!(c.boards[0].len(), 2, "summoned right of the host");
        let summoned = &c.boards[0][1];
        assert_eq!(db().get(summoned.card).tier, want_tier, "host tier {host_tier}");
        assert_ne!(summoned.card, cid("BG26_350"));
    }
}

#[test]
fn brukan_deathrattle_tokens_invoke_elements() {
    // Earth: 4 random friendly minions gain the Earth Invocation Deathrattle.
    let mut g = game(20);
    set_board(
        &mut g,
        0,
        &["BGS_061t", "BGS_061t", "BGS_061t", "BGS_061t", "BGS_061t"],
    );
    set_board(&mut g, 1, &["BG30_119"]);
    let host = g.players[0].board[0].eid;
    g.players[0].board[0].gained_dr.push(cid("BG22_HERO_001p_t1"));
    let mut c = combat_ctx(&mut g);
    c.destroy(host);
    c.resolve_deaths();
    assert_eq!(c.boards[0].len(), 4);
    for m in &c.boards[0] {
        assert_eq!(m.gained_dr, vec![cid("BG22_HERO_001p_t1_s")]);
    }
    let e = c.boards[0][0].eid;
    c.destroy(e);
    c.resolve_deaths();
    assert!(
        c.boards[0]
            .iter()
            .any(|m| db().get(m.card).id == "BG22_HERO_001p_t1et"),
        "Earth Invocation summons a Stone Elemental"
    );

    // Fire: double the left-most minion's Attack.
    let mut g = game(21);
    set_board(&mut g, 0, &["BGS_061t", "BGS_061t", "BG27_004t2"]);
    set_board(&mut g, 1, &["BG30_119"]);
    let host = g.players[0].board[0].eid;
    g.players[0].board[0].gained_dr.push(cid("BG22_HERO_001p_t2"));
    let mut c = combat_ctx(&mut g);
    c.destroy(host);
    c.resolve_deaths();
    assert_eq!(c.boards[0][0].atk, 2, "left-most 1/1 doubled");

    // Water: right-most minion gets Divine Shield and Taunt.
    let mut g = game(22);
    set_board(&mut g, 0, &["BGS_061t", "BGS_061t", "BG27_004t2"]);
    set_board(&mut g, 1, &["BG30_119"]);
    let host = g.players[0].board[0].eid;
    g.players[0].board[0].gained_dr.push(cid("BG22_HERO_001p_t3"));
    let mut c = combat_ctx(&mut g);
    c.destroy(host);
    c.resolve_deaths();
    let right = c.boards[0].last().unwrap();
    assert_eq!(db().get(right.card).id, "BG27_004t2");
    assert!(right.has(Kw::DIVINE_SHIELD));
    assert!(right.has(Kw::TAUNT));

    // Lightning: 1 damage to 5 random enemies.
    let mut g = game(23);
    set_board(&mut g, 0, &["BGS_061t", "BG27_004t2"]);
    set_board(
        &mut g,
        1,
        &["BG30_119", "BG30_119", "BG30_119", "BG30_119", "BG30_119"],
    );
    let host = g.players[0].board[0].eid;
    g.players[0].board[0].gained_dr.push(cid("BG22_HERO_001p_t4"));
    let mut c = combat_ctx(&mut g);
    c.destroy(host);
    c.resolve_deaths();
    assert_eq!(c.boards[1].len(), 5);
    for m in &c.boards[1] {
        assert_eq!(m.hp, 4, "each of the five enemies took 1 damage");
    }
}
