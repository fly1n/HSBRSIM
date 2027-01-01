//! Hidden-state dynamic handler engine tests: trinket buffs, Back to Back, Soul Fermenter.

mod common;
#[allow(unused_imports)]
use common::*;

const GUARD: &str = "BG36_345";
const MURLOC: &str = "BG33_890t";
const BAT: &str = "BG36_200";

fn start_trinkets(c: &mut Ctx) {
    c.run_player_hook(0, |s| s.start_of_combat, "Start of Combat");
}

#[test]
fn dramaloc_sticker_uses_hidden_trinket_attack() {
    let mut g = game(51_001);
    set_board(&mut g, 0, &[MURLOC]);
    give(&mut g, 0, GUARD);
    g.players[0].hand[0].item.as_minion_mut().unwrap().atk = 20;
    g.players[0].trinkets = vec![cid("BG35_MagicItem_754")];
    g.players[0].trinket_buffs = vec![(
        cid("BG35_MagicItem_754"),
        "BG35_MagicItem_754e".into(),
        7,
        0,
    )];
    {
        let mut c = combat_ctx(&mut g);
        start_trinkets(&mut c);
        assert_eq!(
            (c.boards[0][0].atk, c.boards[0][0].hp),
            (8, 1),
            "stored trinket Attack overrides hand"
        );
    }

    // A stored zero does not fall back to the hand's highest Attack.
    let mut g = game(51_002);
    set_board(&mut g, 0, &[MURLOC]);
    give(&mut g, 0, GUARD);
    g.players[0].hand[0].item.as_minion_mut().unwrap().atk = 20;
    g.players[0].trinkets = vec![cid("BG35_MagicItem_754")];
    g.players[0].trinket_buffs = vec![(
        cid("BG35_MagicItem_754"),
        "BG35_MagicItem_754e".into(),
        0,
        0,
    )];
    {
        let mut c = combat_ctx(&mut g);
        start_trinkets(&mut c);
        assert_eq!(
            (c.boards[0][0].atk, c.boards[0][0].hp),
            (1, 1),
            "zero stored Attack gives nothing"
        );
    }
}

#[test]
fn back_to_back_accumulates_cumulative_stats() {
    let mut g = game(51_003);
    set_board(&mut g, 0, &[GUARD]);
    g.players[0].stats.spell_atk = 1;
    g.players[0].stats.spell_hp = 2;
    {
        let mut c = combat_ctx(&mut g);
        let t = c.boards[0][0].eid;
        c.cast_spell(0, cid("BG35_952"), 0, t, 0);
        assert_eq!(c.boards[0][0].atk, 3 + 5);
        assert_eq!(c.boards[0][0].hp, 3 + 6);
        c.cast_spell(0, cid("BG35_952"), 0, t, 0);
        assert_eq!(c.boards[0][0].atk, 3 + 5 + 10);
        assert_eq!(c.boards[0][0].hp, 3 + 6 + 12);
        assert_eq!(c.g.players[0].stats.back_to_back_atk, 10);
        assert_eq!(c.g.players[0].stats.back_to_back_hp, 12);
    }

    // No target: random alive minion from either side (here only the enemy exists).
    let mut g = game(51_004);
    set_board(&mut g, 1, &[GUARD]);
    {
        let mut c = combat_ctx(&mut g);
        c.cast_spell(0, cid("BG35_952"), 0, 0, 0);
        assert_eq!(c.boards[1][0].atk, 3 + 4);
        assert_eq!(c.boards[1][0].hp, 3 + 4);
        assert_eq!(c.g.players[0].stats.back_to_back_atk, 4);
    }
}

#[test]
fn soul_fermenter_resummons_hidden_extra_saved_and_ticks_avenge() {
    let mut g = game(51_005);
    set_board(&mut g, 0, &[GUARD, MURLOC, BAT, GUARD]);
    let mut extra = Minion::new(0, cid(BAT));
    extra.atk = 6;
    extra.hp = 7;
    extra.max_hp = 7;
    let mut avenge = Minion::new(0, cid("BG34_405"));
    avenge.atk = 2;
    avenge.hp = 4;
    avenge.max_hp = 4;
    g.players[0].trinkets = vec![cid("BG35_MagicItem_732")];
    g.players[0].trinket_saved = vec![(
        cid("BG35_MagicItem_732"),
        vec![extra.clone(), avenge.clone()],
    )];
    {
        let mut c = combat_ctx(&mut g);
        start_trinkets(&mut c);
        assert_eq!(c.boards[0].len(), 1, "only the 4th minion stays");
        c.combat_started = true;
        let last = c.boards[0][0].eid;
        c.destroy(last);
        c.resolve_deaths();
        let cards: Vec<CardId> = c.boards[0].iter().map(|m| m.card).collect();
        assert_eq!(cards.len(), 5, "2 extra + 3 saved");
        assert_eq!(cards[0], extra.card);
        assert_eq!(cards[1], avenge.card);
        assert_eq!((c.boards[0][0].atk, c.boards[0][0].hp), (6, 7));
        assert_eq!(c.boards[0][1].avenge, 1, "resummoned minion ticks its Avenge once");
    }
    assert!(g.players[0].trinket_saved.is_empty(), "hidden extra saved consumed");
}

#[test]
fn soul_fermenter_reborn_skips_minions_left_of_resummoned() {
    let mut g = game(51_006);
    set_board(&mut g, 0, &[GUARD, MURLOC, BAT, GUARD]);
    let left = Minion::new(0, cid(BAT));
    let mut reborn = Minion::new(0, cid(GUARD));
    reborn.give(Kw::REBORN);
    g.players[0].trinkets = vec![cid("BG35_MagicItem_732")];
    g.players[0].trinket_saved = vec![(
        cid("BG35_MagicItem_732"),
        vec![left.clone(), reborn],
    )];
    {
        let mut c = combat_ctx(&mut g);
        start_trinkets(&mut c);
        c.combat_started = true;
        let last = c.boards[0][0].eid;
        c.destroy(last);
        c.resolve_deaths();
        assert_eq!(c.boards[0].len(), 5);
        let reborn_eid = c.boards[0][1].eid;
        c.destroy(reborn_eid);
        c.resolve_deaths();
        assert_eq!(c.boards[0][0].card, left.card);
        assert!(c.boards[0][0].skipped, "minion left of the Reborn body skips its attack");
        assert!(!c.boards[0][4].skipped, "minions right of the Reborn body keep their attack");
        let body = c.boards[0].iter().find(|m| m.was_reborn).expect("the Reborn body");
        assert!(!body.skipped, "the Reborn body itself does not skip");
    }
}

#[test]
fn soul_fermenter_waits_for_own_summoning_deathrattle() {
    let mut g = game(51_007);
    set_board(&mut g, 0, &[GUARD, MURLOC, BAT, "BGS_061"]);
    g.players[0].trinkets = vec![cid("BG35_MagicItem_732")];
    {
        let mut c = combat_ctx(&mut g);
        start_trinkets(&mut c);
        assert_eq!(c.boards[0].len(), 1, "only the Scallywag stays");
        c.combat_started = true;
        let last = c.boards[0][0].eid;
        c.destroy(last);
        c.resolve_deaths();
        assert_eq!(
            c.boards[0].len(),
            1,
            "only the token is on the board; saved minions wait"
        );
        assert_ne!(c.boards[0][0].card, cid(GUARD));
        assert_ne!(c.boards[0][0].card, cid(MURLOC));
        assert_ne!(c.boards[0][0].card, cid(BAT));
        let token = c.boards[0][0].eid;
        c.destroy(token);
        c.resolve_deaths();
        let cards: Vec<CardId> = c.boards[0].iter().map(|m| m.card).collect();
        assert_eq!(cards, vec![cid(GUARD), cid(MURLOC), cid(BAT)]);
    }
}

#[test]
fn soul_fermenter_waits_for_other_dying_summoner() {
    let mut g = game(51_008);
    set_board(&mut g, 0, &[GUARD, MURLOC, BAT, GUARD, "BGS_061"]);
    g.players[0].trinkets = vec![cid("BG35_MagicItem_732")];
    {
        let mut c = combat_ctx(&mut g);
        start_trinkets(&mut c);
        assert_eq!(c.boards[0].len(), 2, "the Guard and Scallywag stay");
        c.combat_started = true;
        let first = c.boards[0][0].eid;
        let second = c.boards[0][1].eid;
        c.destroy(first);
        c.destroy(second);
        c.resolve_deaths();
        assert_eq!(
            c.boards[0].len(),
            1,
            "the later Scallywag Deathrattle blocks the resummon"
        );
        assert_ne!(c.boards[0][0].card, cid(GUARD));
        assert_ne!(c.boards[0][0].card, cid(MURLOC));
        assert_ne!(c.boards[0][0].card, cid(BAT));
    }
}


#[test]
fn back_to_back_starts_from_hidden_cumulative_stats() {
    let mut g = game(51_009);
    set_board(&mut g, 0, &[GUARD]);
    g.players[0].stats.back_to_back_atk = 6;
    g.players[0].stats.back_to_back_hp = 8;
    g.players[0].stats.spell_atk = 1;
    g.players[0].stats.spell_hp = 2;
    {
        let mut c = combat_ctx(&mut g);
        let t = c.boards[0][0].eid;
        c.cast_spell(0, cid("BG35_952"), 0, t, 0);
        assert_eq!(c.boards[0][0].atk, 3 + 6 + 4 + 1);
        assert_eq!(c.boards[0][0].hp, 3 + 8 + 4 + 2);
        assert_eq!(c.g.players[0].stats.back_to_back_atk, 11);
        assert_eq!(c.g.players[0].stats.back_to_back_hp, 14);
    }
}

#[test]
fn malorne_reads_hidden_gold_spent_total() {
    let mut g = game(51_010);
    set_board(&mut g, 0, &["BG32_HERO_001_Buddy"]);
    g.players[0].stats.gold_spent_total = 12;
    let mut fresh = Minion::new(0, cid("BG32_HERO_001_Buddy"));
    hsbg_engine::engine::apply_bonuses(&g.cfg, &g.players[0], &mut fresh);
    assert_eq!(
        (fresh.atk, fresh.hp),
        (5, 5),
        "Malorne gains +1/+1 per 3 Gold spent"
    );
    {
        let c = combat_ctx(&mut g);
        assert_eq!(c.bb_passive_attack(0, &c.boards[0][0]), 4);
    }
}
