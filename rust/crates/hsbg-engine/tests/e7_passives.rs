//! E7: passive-attack counters and continuous side passives match installed BobsBuddy.
mod common;
use common::*;
use hsbg_engine::state::{PlayerEffect, QuestState};

#[test]
fn flourishing_frostling_includes_elemental_extra_stats() {
    let mut g = game(701);
    g.players[0].stats.elementals_played = 3;
    g.players[0].stats.elem_give_atk = 2;
    g.players[0].stats.elem_give_hp = 1;
    let base = db().get(cid("BG26_537"));
    let normal = minion(&mut g, 0, "BG26_537");
    // BobsBuddy: DoubleIfGolden(2 * C) + extraAtk * C, DoubleIfGolden(C) + extraHp * C.
    assert_eq!((normal.atk, normal.hp), (base.atk + 12, base.hp + 6));
    let golden_base = db().get(cid("BG26_537_G"));
    let golden = minion(&mut g, 0, "BG26_537_G");
    assert_eq!((golden.atk, golden.hp), (golden_base.atk + 18, golden_base.hp + 9));
    let mut c = combat_ctx(&mut g);
    let m = c.new_minion(0, cid("BG26_537"));
    assert_eq!(c.bb_passive_attack(0, &m), 12);
    let mut gm = m.clone();
    gm.golden = true;
    assert_eq!(c.bb_passive_attack(0, &gm), 18);
}

#[test]
fn smoking_gun_and_volatile_venom_are_continuous_auras() {
    let mut g = game(702);
    let base = db().get(cid("BG20_100"));
    g.players[0].rewards.push(cid("BG24_Reward_125"));
    let m = minion(&mut g, 0, "BG20_100");
    assert_eq!((m.atk, m.hp), (base.atk + 4, base.hp));
    // A mid-combat summon gets the reward passive too (BobsBuddy SumPassiveBonus).
    set_board(&mut g, 0, &["BG20_100"]);
    let mut c = combat_ctx(&mut g);
    let summoned = c.new_minion(0, cid("BG20_100"));
    assert_eq!((summoned.atk, summoned.hp), (base.atk + 4, base.hp));
    drop(c);

    let mut g = game(703);
    g.players[0].rewards.push(cid("BG24_Reward_364"));
    let m = minion(&mut g, 0, "BG20_100");
    assert_eq!((m.atk, m.hp), (base.atk + 7, base.hp + 7));
    set_board(&mut g, 0, &["BG20_100"]);
    let mut c = combat_ctx(&mut g);
    let summoned = c.new_minion(0, cid("BG20_100"));
    assert_eq!((summoned.atk, summoned.hp), (base.atk + 7, base.hp + 7));
}

#[test]
fn completed_reward_resyncs_existing_minions() {
    let mut g = game(704);
    let base = db().get(cid("BG20_100"));
    set_board(&mut g, 0, &["BG20_100"]);
    let quest = cid("BG24_Quest_112");
    g.players[0].quests.push(QuestState {
        card: quest,
        reward: cid("BG24_Reward_125"),
        progress: 0,
        goal: 1,
        data: 0,
        reward_data: 0,
    });
    g.with_recruit(0, |c| c.quest_progress(0, quest, 1));
    assert_eq!(stats(&g, 0)[0], (base.atk + 4, base.hp));
}

#[test]
fn haunted_carapace_objective_buffs_friendly_minions() {
    let mut g = game(705);
    let base = db().get(cid("BG20_100"));
    g.players[0].effects.push(PlayerEffect {
        card: cid("BG33_112t"),
        stacks: 1,
    });
    let m = minion(&mut g, 0, "BG20_100");
    assert_eq!((m.atk, m.hp), (base.atk + 3, base.hp + 1));
    let golden_base = db().get(cid("BG20_100_G"));
    let golden = minion(&mut g, 0, "BG20_100_G");
    assert_eq!((golden.atk, golden.hp), (golden_base.atk + 3, golden_base.hp + 1));
}

#[test]
fn abyssal_bruiser_is_a_player_counter_aura() {
    let mut g = game(706);
    let base = db().get(cid("BG35_921"));
    g.players[0].stats.tavern_spells_cast = 2;
    set_board(&mut g, 0, &["BG35_921"]);
    assert_eq!(stats(&g, 0)[0], (base.atk + 4, base.hp + 2));
    let mut c = combat_ctx(&mut g);
    let m = c.new_minion(0, cid("BG35_921"));
    assert_eq!((m.atk, m.hp), (base.atk + 4, base.hp + 2));
    assert_eq!(c.bb_passive_attack(0, &m), 4);
    let mut gm = m.clone();
    gm.golden = true;
    assert_eq!(c.bb_passive_attack(0, &gm), 8);
}

#[test]
fn rot_hide_gnoll_counts_dead_this_combat_for_summons_and_reborn() {
    let mut g = game(707);
    let base = db().get(cid("BG25_013"));
    set_board(&mut g, 0, &["BG_ICC_026t", "BG_ICC_026t"]);
    let mut c = combat_ctx(&mut g);
    let dead = c.boards[0][1].eid;
    c.destroy(dead);
    c.resolve_deaths();
    // One friendly minion died: a Gnoll summoned now carries +1 Attack.
    let m = c.new_minion(0, cid("BG25_013"));
    let gnoll = c.summon(0, 0, m).unwrap();
    let m = c.minion(gnoll).unwrap();
    assert_eq!((m.atk, m.hp), (base.atk + 1, base.hp));
    assert_eq!(c.bb_passive_attack(0, &m.clone()), 1);
    // Mid-combat deaths also grow a Gnoll already on the board, golden twice.
    drop(c);
    let mut g = game(708);
    set_board(&mut g, 0, &["BG25_013", "BG25_013_G", "BG_ICC_026t"]);
    let mut c = combat_ctx(&mut g);
    let dead = c.boards[0][2].eid;
    c.destroy(dead);
    c.resolve_deaths();
    assert_eq!(c.boards[0][0].atk, base.atk + 1);
    let gbase = db().get(cid("BG25_013_G"));
    assert_eq!(c.boards[0][1].atk, gbase.atk + 2);
}

#[test]
fn combat_dead_counter_resets_between_fights() {
    let mut g = game(709);
    set_board(&mut g, 0, &["BG_ICC_026t"]);
    set_board(&mut g, 1, &["BG_ICC_026t"]);
    let _ = g.simulate_combat(0, Some(1), None);
    assert_eq!(g.players[0].stats.friendly_dead_combat, 0);
    assert_eq!(g.players[1].stats.friendly_dead_combat, 0);
    g.players[0].board = vec![minion(&mut g, 0, "BG25_013")];
    let base = db().get(cid("BG25_013"));
    assert_eq!(stats(&g, 0)[0], (base.atk, base.hp));
}
