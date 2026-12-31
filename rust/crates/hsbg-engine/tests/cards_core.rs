//! Card rules: single cards and their interactions.
mod common;
use common::*;

fn game(seed: u64) -> Game {
    let mut g = common::game(seed);
    g.cfg.experimental_mode = true;
    g
}

#[test]
fn stats_saturate_at_signed_int_max_and_temp_expiry_restores_real_gain() {
    let mut g = game(4100);
    set_board(&mut g, 0, &["BG21_015"]);
    let eid = g.players[0].board[0].eid;
    g.players[0].board[0].set_stats(i32::MAX - 5, i32::MAX - 5);
    g.with_recruit(0, |c| c.buff_temp(eid, 20, 20));
    let m = &g.players[0].board[0];
    assert_eq!((m.atk, m.max_hp), (i32::MAX, i32::MAX));
    assert_eq!((m.temp_atk, m.temp_hp), (5, 5));
    g.start_turn();
    assert_eq!(stats(&g, 0), vec![(i32::MAX - 5, i32::MAX - 5)]);
}

#[test]
fn set_stats_keeps_player_aura_and_no_stat_gain_covers_shared_paths() {
    let mut g = game(4101);
    set_board(&mut g, 0, &["BG36_372"]);
    g.players[0].health = 10;
    g.with_recruit(0, |c| {
        let eid = c.boards[0][0].eid;
        c.set_stats(eid, 2, 2);
        assert_eq!((c.boards[0][0].atk, c.boards[0][0].max_hp), (32, 32));
    });
    let fish = db()
        .iter()
        .find(|d| {
            !d.is_golden()
                && hsbg_engine::script::script(d.cid)
                    .is_some_and(|s| s.has_flag(hsbg_engine::script::flag::NO_STAT_GAIN))
        })
        .unwrap()
        .cid;
    g.with_recruit(0, |c| {
        let mut m = c.new_minion(0, fish);
        let before = (m.atk, m.max_hp);
        m.add_stats(10, 10);
        m.set_stats(20, 20);
        assert_eq!((m.atk, m.max_hp), before);
        let eid = m.eid;
        c.boards[0] = vec![m];
        c.set_stats(eid, 40, 40);
        c.buff_temp(eid, 20, 20);
        c.buff_perm(0, eid, 20, 20);
        assert_eq!((c.boards[0][0].atk, c.boards[0][0].max_hp), before);
    });
}

#[test]
fn gold_tarecgosa_keeps_temp_and_explicit_permanent_stats_exactly_twice() {
    let mut g = game(4102);
    let card = db().golden_of(cid("BG21_015"));
    let m = g.with_recruit(0, |c| c.new_minion(0, card));
    let eid = m.eid;
    let before = (m.atk, m.max_hp);
    g.players[0].board = vec![m.clone()];
    let mut c = Ctx::new(&mut g, [vec![m], vec![]], [Some(0), None], true);
    c.buff_temp(eid, 3, 5);
    c.buff_perm(0, eid, 7, 11);
    let persistent = &c.g.players[0].board[0];
    assert_eq!(
        (persistent.atk, persistent.max_hp),
        (before.0 + 20, before.1 + 32)
    );
    // The fighting minion has the doubled gains at once (Training Certificate on a golden Tarecgosa
    // tripled it before the first attack); the warband keeps the same.
    assert_eq!(
        (c.boards[0][0].atk, c.boards[0][0].max_hp),
        (before.0 + 20, before.1 + 32)
    );
    assert_eq!((persistent.temp_atk, persistent.temp_hp), (0, 0));
    assert!(persistent.mods.is_empty());
}

#[test]
fn moira_takes_maximum_while_titus_adds_extra_triggers() {
    let mut g = game(4103);
    set_board(&mut g, 0, &["BG27_518", "BG27_518"]);
    g.with_recruit(0, |c| assert_eq!(c.deathrattle_mult(0), 2));
    let gold = db().golden_of(cid("BG27_518"));
    let m = g.with_recruit(0, |c| c.new_minion(0, gold));
    g.players[0].board.push(m);
    g.with_recruit(0, |c| {
        assert_eq!(c.deathrattle_mult(0), 3);
        let titus = c.new_minion(0, cid("BG25_354"));
        c.boards[0].push(titus);
        assert_eq!(c.deathrattle_mult(0), 4);
    });
}

#[test]
fn bobblehead_excludes_first_two_tiers_even_in_tier_one_tavern() {
    let mut g = game(4104);
    g.players[0].tier = 1;
    g.players[0].trinkets = vec![cid("BG30_MagicItem_998")];
    g.with_recruit(0, |c| {
        c.refresh_shop(0);
        let minions: Vec<_> = c
            .player_ref(0)
            .unwrap()
            .shop
            .iter()
            .filter_map(|s| s.item.as_minion())
            .collect();
        assert!(!minions.is_empty());
        assert!(minions.iter().all(|m| m.tier == 3));
    });
}

#[test]
fn reborn_awakened_deity_remains_connected_to_permanent_growth() {
    let mut g = game(4105);
    let mut m = minion(&mut g, 0, "BGFYM_011");
    m.give(Kw::REBORN);
    let old = m.eid;
    let mut c = Ctx::new(&mut g, [vec![m], vec![]], [Some(0), None], true);
    c.cs[0].deity_eid = old;
    c.boards[0][0].destroyed = true;
    c.resolve_deaths();
    assert_eq!(c.boards[0].len(), 1);
    let eid = c.boards[0][0].eid;
    assert_ne!(old, eid);
    assert_eq!(c.cs[0].deity_eid, eid);
    let before = (c.boards[0][0].atk, c.boards[0][0].max_hp);
    hsbg_engine::content::buff_deity(&mut c, 0, 2, 1);
    assert_eq!(
        (c.boards[0][0].atk, c.boards[0][0].max_hp),
        (before.0 + 2, before.1 + 1)
    );
}

#[test]
fn triple_keeps_each_attachment_state_instead_of_highest_stage() {
    let mut g = game(4106);
    g.cfg.triple_copies = 3;
    let gift = cid("BG36_MidGameEffect_000t51");
    g.with_recruit(0, |c| {
        for stage in [0, 1, 2] {
            let mut m = c.new_minion(0, cid("BG21_015"));
            m.attach(gift, stage);
            c.add_to_hand(0, Item::Minion(m));
        }
    });
    let gold = g.players[0]
        .hand
        .iter()
        .find_map(|h| h.item.as_minion())
        .unwrap();
    assert!(gold.golden);
    assert_eq!(gold.attachment_data, vec![0, 1, 2]);
}

#[test]
fn timewarp_purchase_pauses_board_even_when_it_automatically_closes_the_visit() {
    for (price, another_card) in [(1, true), (2, false)] {
        let mut g = game(4200 + price as u64);
        set_board(&mut g, 0, &["BG34_Giant_327", "BG34_Giant_327"]);
        let before = stats(&g, 0);
        let card = g.with_recruit(0, |c| Item::Minion(c.new_minion(0, cid("BG21_015"))));
        let mut options = vec![(card, price)];
        if another_card {
            options.push((Item::spell(cid("BG28_810")), 1));
        }
        g.players[0].pending.push(Pending::Timewarp {
            options,
            chronum: 2,
            chronum_spent: 0,
            major: true,
        });
        g.apply(0, Action::Choose(0)).unwrap();
        assert_eq!(stats(&g, 0), before);
        assert!(
            g.players[0]
                .hand
                .iter()
                .any(|h| h.item.card() == cid("BG21_015"))
        );
    }
}

#[test]
fn navigator_requires_an_eligible_target_using_its_printed_tier_limit() {
    let mut g = game(4300);
    let pirate = db()
        .iter()
        .find(|d| {
            d.kind == hsbg_engine::cards::CardKind::Minion
                && d.normal.is_none()
                && d.golden.is_some()
                && d.tier == 4
                && d.races.intersects(Races::PIRATE)
        })
        .unwrap()
        .cid;
    let m = g.with_recruit(0, |c| c.new_minion(0, pirate));
    let eid = m.eid;
    g.players[0].board = vec![m];
    // The card says Tier 4 or below, independently of the owner's Tavern Tier.
    g.players[0].tier = 1;
    give(&mut g, 0, "BG32_231");
    play_last(&mut g, 0);
    assert!(
        matches!(g.players[0].pending.last(), Some(Pending::Target { options, .. }) if options == &vec![eid])
    );
    assert!(!g.legal_mask(0)[hsbg_engine::actions::A_CANCEL]);
    assert!(g.apply(0, Action::Cancel).is_err());
    assert_eq!(g.players[0].stats.battlecries_triggered, 0);
    g.apply(0, Action::Choose(0)).unwrap();
    assert!(g.players[0].board[0].golden);
    assert_eq!(g.players[0].stats.battlecries_triggered, 1);

    let mut empty = game(4301);
    give(&mut empty, 0, "BG32_231");
    play_last(&mut empty, 0);
    assert!(empty.players[0].pending.is_empty());
    assert_eq!(empty.players[0].stats.battlecries_triggered, 1);
}

#[test]
fn temporary_gains_clipped_by_the_golden_stat_cap_do_not_erase_permanent_stats() {
    let mut g = game(4400);
    g.cfg.triple_copies = 3;
    g.with_recruit(0, |c| {
        for _ in 0..3 {
            let mut m = c.new_minion(0, cid("BG21_015"));
            m.set_stats(1_200_000_000, 1_200_000_000);
            m.add_stats(10, 10);
            m.temp_atk = 10;
            m.temp_hp = 10;
            c.add_to_hand(0, Item::Minion(m));
        }
    });
    let m = g.players[0].hand[0].item.as_minion().unwrap();
    assert_eq!((m.atk, m.max_hp), (i32::MAX, i32::MAX));
    assert_eq!((m.temp_atk, m.temp_hp), (0, 0));
    g.start_turn();
    let m = g.players[0].hand[0].item.as_minion().unwrap();
    assert_eq!((m.atk, m.max_hp), (i32::MAX, i32::MAX));
}

#[test]
fn death_memory_uses_stats_at_death_not_historical_peak() {
    let mut g = game(4500);
    let mut doomed = minion(&mut g, 0, "BG36_098"); // Zoatroid, an Aberration
    doomed.set_stats(5, 100);
    doomed.set_stats(5, 1); // peak 5/100, dies with maximum stats 5/1
    let shaarj = minion(&mut g, 0, "BGFYM_011"); // Y'Shaarj
    let (doomed_eid, shaarj_eid) = (doomed.eid, shaarj.eid);
    let mut c = Ctx::new(&mut g, [vec![doomed, shaarj], vec![]], [Some(0), Some(1)], true);
    c.destroy(doomed_eid);
    c.resolve_deaths();
    c.destroy(shaarj_eid);
    c.resolve_deaths();
    let returned: Vec<_> = c.boards[0]
        .iter()
        .filter(|m| m.card == cid("BG36_098"))
        .map(|m| (m.atk, m.max_hp))
        .collect();
    assert_eq!(returned, vec![(5, 1)], "Y'Shaarj brings back death stats, not peak");
}

#[test]
fn shadowy_construct_gains_stats_at_death_not_historical_peak() {
    let mut g = game(4501);
    let mut doomed = minion(&mut g, 0, "BG21_015");
    doomed.set_stats(3, 80);
    doomed.set_stats(3, 2); // peak 3/80, dies with maximum stats 3/2
    let buddy = minion(&mut g, 0, "BG25_HERO_103_Buddy"); // Shadowy Construct 4/4
    let (doomed_eid, buddy_eid) = (doomed.eid, buddy.eid);
    let mut c = Ctx::new(&mut g, [vec![doomed, buddy], vec![]], [Some(0), Some(1)], true);
    c.destroy(doomed_eid);
    c.resolve_deaths();
    let m = c.boards[0].iter().find(|m| m.eid == buddy_eid).unwrap();
    assert_eq!((m.atk, m.max_hp), (7, 6), "gains death maximum stats, not peak");
}

#[test]
fn deity_sigil_summon_uses_bobsbuddy_skip_attack_and_rotation_pointer() {
    // A Deity awoken past the first HasNotAttacked minion is SkipAttack, with the rotation
    // pointer BobsBuddy assigns to the minion it was placed past.
    let mut g = game(4600);
    set_board(&mut g, 0, &["BG21_015", "BG21_015"]);
    let boards = [g.players[0].board.clone(), vec![]];
    let mut c = Ctx::new(&mut g, boards, [Some(0), Some(1)], true);
    c.combat_started = true;
    let first = c.boards[0][0].eid;
    c.cs[0].last_attacker = first;
    c.cs[0].deity_summon = true;
    let m = c.new_minion(0, cid("BGFYM_011"));
    let eid = c.summon(0, 2, m).unwrap();
    let m = c.minion(eid).unwrap();
    assert!(m.skipped);
    assert!(!m.attacked);
    assert_eq!(m.rotation_ptr, first);

    // Landing exactly on the first HasNotAttacked slot after the last attacker also waits,
    // pointing at the minion it displaced.
    let mut g = game(4601);
    set_board(&mut g, 0, &["BG21_015", "BG21_015"]);
    let boards = [g.players[0].board.clone(), vec![]];
    let mut c = Ctx::new(&mut g, boards, [Some(0), Some(1)], true);
    c.combat_started = true;
    let first = c.boards[0][0].eid;
    let second = c.boards[0][1].eid;
    c.boards[0][0].attacked = true;
    c.cs[0].last_attacker = first;
    c.cs[0].deity_summon = true;
    let m = c.new_minion(0, cid("BGFYM_011"));
    let eid = c.summon(0, 1, m).unwrap();
    let m = c.minion(eid).unwrap();
    assert!(m.skipped);
    assert!(!m.attacked);
    assert_eq!(m.rotation_ptr, second);
}

#[test]
fn yshaarj_uses_dead_record_last_known_position_for_its_summon_slot() {
    // Y'Shaarj reads the live dead-record LastKnownPosition (not the death position passed
    // in), so summons that shifted the record place the returned Aberrations accordingly.
    let mut g = game(4602);
    let titus = minion(&mut g, 0, "BG25_354");
    let x = minion(&mut g, 0, "BG21_015");
    let dummy = minion(&mut g, 0, "BG36_098");
    let dummy_eid = dummy.eid;
    let mut c = Ctx::new(&mut g, [vec![dummy, titus, x], vec![]], [Some(0), Some(1)], true);
    c.combat_started = true;
    c.destroy(dummy_eid);
    c.resolve_deaths();
    let template = c.cs[0].dead[0].clone();
    let mut d1 = template.clone();
    d1.eid = 9001;
    d1.card = cid("BG36_113");
    d1.atk = 5;
    d1.max_hp = 5;
    d1.peak_atk = 5;
    d1.peak_hp = 5;
    d1.races = Races::ABERRATION;
    let mut d2 = template.clone();
    d2.eid = 9002;
    d2.card = cid("BG37_514");
    d2.atk = 7;
    d2.max_hp = 7;
    d2.peak_atk = 7;
    d2.peak_hp = 7;
    d2.races = Races::ABERRATION;
    let yshaarj = c.new_minion(0, cid("BGFYM_011"));
    let mut yrec = template;
    yrec.eid = yshaarj.eid;
    yrec.card = yshaarj.card;
    yrec.atk = 1;
    yrec.max_hp = 1;
    yrec.peak_atk = 1;
    yrec.peak_hp = 1;
    yrec.races = yshaarj.races;
    yrec.lkp = 3;
    c.cs[0].dead = vec![d1, d2, yrec];
    c.run_deathrattles(0, &yshaarj, 1);
    let ids: Vec<CardId> = c.boards[0].iter().map(|m| m.card).collect();
    assert_eq!(
        ids,
        vec![
            cid("BG25_354"),
            cid("BG21_015"),
            cid("BG36_113"),
            cid("BG37_514"),
            cid("BG36_113"),
            cid("BG37_514"),
        ]
    );
}

#[test]
fn deity_sigil_waits_for_pending_reborn_after_last_minion_dies_then_retries() {
    // The last friendly Aberration is killed by a living enemy minion while the other side is
    // active and this side has no last attacker: BobsBuddy's DeitySigil skips TryAwaken until
    // its pending Reborn resolves, then OnAfterAttackStepOnceYouHaveSpace awakens it.
    let mut g = game(4603);
    set_board(&mut g, 0, &["BG37_512"]);
    set_board(&mut g, 1, &["BG21_015"]);
    g.players[0].deity = Some(hsbg_engine::state::DeityState {
        card: cid("BGFYM_011"),
        atk: 5,
        hp: 5,
        golden: false,
        reborn: false,
    });
    let boards = [g.players[0].board.clone(), g.players[1].board.clone()];
    let mut c = Ctx::new(&mut g, boards, [Some(0), Some(1)], true);
    c.combat_started = true;
    c.active_side = Some(1);
    c.cs[0].aberration_deaths = 3;
    let died = c.boards[0][0].eid;
    let killer = c.boards[1][0].eid;
    c.boards[0][0].killed_by = killer;
    c.destroy(died);
    c.resolve_deaths();
    assert!(!c.cs[0].deity_awakened);
    assert_eq!(c.boards[0].len(), 1);
    assert_eq!(c.boards[0][0].reborn_from, died);
    c.deity_after_attack_step(0);
    assert!(c.cs[0].deity_awakened);
    assert!(c.boards[0].iter().any(|m| m.card == cid("BGFYM_011")));
}

#[test]
fn deity_sigil_held_for_space_waits_for_pending_reborn_before_awakening() {
    // An awakening already held for board space also waits for the dead Aberration's Reborn
    // instead of taking the slot the Reborn body needs.
    let mut g = game(4604);
    set_board(&mut g, 0, &["BG37_512"]);
    g.players[0].deity = Some(hsbg_engine::state::DeityState {
        card: cid("BGFYM_011"),
        atk: 5,
        hp: 5,
        golden: false,
        reborn: false,
    });
    let boards = [g.players[0].board.clone(), vec![]];
    let mut c = Ctx::new(&mut g, boards, [Some(0), Some(1)], true);
    c.combat_started = true;
    c.active_side = Some(0);
    c.cs[0].aberration_deaths = 3;
    c.cs[0].deity_waiting = true;
    let died = c.boards[0][0].eid;
    c.destroy(died);
    c.resolve_deaths();
    assert!(!c.cs[0].deity_awakened);
    assert_eq!(c.boards[0].len(), 1);
    assert_eq!(c.boards[0][0].reborn_from, died);
    c.deity_after_attack_step(0);
    assert!(c.cs[0].deity_awakened);
    assert_eq!(c.boards[0].len(), 2);
    assert!(c.boards[0].iter().any(|m| m.card == cid("BGFYM_011")));
}


#[test]
fn deity_does_not_retry_awakening_at_an_attack_step_before_start_of_combat_resolves() {
    let mut g = game(4607);
    set_board(&mut g, 0, &["BG_ICC_026t"]);
    set_board(&mut g, 1, &["BG_ICC_026t"]);
    g.players[0].board[0].add_stats(10, 100);
    g.players[0].deity = Some(hsbg_engine::state::DeityState {
        card: cid("BGFYM_011"),
        atk: 5,
        hp: 5,
        golden: false,
        reborn: false,
    });
    let mut c = combat_ctx(&mut g);
    c.cs[0].aberration_deaths = 4;
    c.cs[0].deity_waiting = true;
    assert!(!c.combat_started);
    let attacker = c.boards[0][0].eid;
    hsbg_engine::combat::attack_now(&mut c, 0, attacker);
    assert!(!c.cs[0].deity_awakened);
    assert!(!c.boards[0].iter().any(|m| m.card == cid("BGFYM_011")));
}

#[test]
fn deflecto_bot_does_not_trigger_on_itself_but_buffs_on_another_mech_summon() {
    let mut g = game(4605);
    set_board(&mut g, 0, &["BGS_071"]);
    let existing = g.players[0].board[0].eid;
    let base = g.players[0].board[0].atk;
    let boards = [g.players[0].board.clone(), vec![]];
    let mut c = Ctx::new(&mut g, boards, [Some(0), Some(1)], true);
    c.combat_started = true;
    let m = c.new_minion(0, cid("BGS_071"));
    let base_new = m.atk;
    let eid = c.summon(0, 1, m).unwrap();
    // The already-present DeflectoBot gains stats when another Mech is summoned; the new
    // DeflectoBot must not trigger on its own summon.
    assert_eq!(c.minion(existing).unwrap().atk, base + 2);
    assert_eq!(c.minion(eid).unwrap().atk, base_new);
}

#[test]
fn death_batch_resolves_originals_before_combat_created_minions() {
    // BobsBuddy ResolveDeathsForSide records the original board minions first (in board
    // order) and then minions created during combat (in board order). A combat-created
    // Aberration sitting left of an original one must therefore die after it, so Y'Shaarj
    // brings them back in that order.
    let mut g = game(4606);
    let original = minion(&mut g, 0, "BG36_098"); // Zoatroid, an Aberration
    let original_eid = original.eid;
    let shaarj = minion(&mut g, 0, "BGFYM_011");
    let shaarj_eid = shaarj.eid;
    let mut c = Ctx::new(&mut g, [vec![original, shaarj], vec![]], [Some(0), Some(1)], true);
    c.combat_started = true;
    assert!(!c.boards[0][0].created_in_combat);
    let created = c.new_minion(0, cid("BG36_110")); // another plain Aberration
    let created_eid = c.summon(0, 0, created).unwrap();
    assert!(c.minion(created_eid).unwrap().created_in_combat);
    c.destroy(original_eid);
    c.destroy(created_eid);
    c.resolve_deaths();
    let dead: Vec<CardId> = c.cs[0].dead.iter().map(|d| d.card).collect();
    assert_eq!(dead, vec![cid("BG36_098"), cid("BG36_110")]);
    c.destroy(shaarj_eid);
    c.resolve_deaths();
    let ids: Vec<CardId> = c.boards[0].iter().map(|m| m.card).collect();
    assert_eq!(ids, vec![cid("BG36_098"), cid("BG36_110")]);
}
