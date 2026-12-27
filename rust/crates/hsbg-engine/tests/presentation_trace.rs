use hsbg_engine::cards::{cid, db};
use hsbg_engine::engine::{EffectChange, EffectOrigin, RecruitEvent, RecruitTrace};
use hsbg_engine::state::Minion;
use hsbg_engine::{Game, RulesConfig};

#[test]
fn acquisition_hints_use_merge_size_and_do_not_count_locked_hand_cards() {
    use hsbg_engine::engine::{acquisition_merge_hint, MergeHint};
    use hsbg_engine::state::Item;

    let mut game = Game::new(43, RulesConfig::default());
    let card = cid("BGS_115");
    let offered = Minion::new(9000, card);
    game.with_recruit(0, |ctx| {
        let held = ctx.new_minion(0, card);
        ctx.add_to_hand(0, Item::Minion(held));
        ctx.player(0).unwrap().hand[0].locked = 1;
    });
    assert_eq!(acquisition_merge_hint(&game.players[0], &game.cfg, &offered), None);
    game.players[0].hand[0].locked = 0;
    assert_eq!(acquisition_merge_hint(&game.players[0], &game.cfg, &offered), Some(MergeHint::Pair));
    game.cfg.triple_copies = 2;
    assert_eq!(acquisition_merge_hint(&game.players[0], &game.cfg, &offered), Some(MergeHint::Triple));
}

#[test]
fn combat_trace_attributes_a_deathrattle_summon_to_the_dying_card() {
    let mut game = Game::new(43, RulesConfig { record_log: true, ..Default::default() });
    game.recruit_trace = Some(RecruitTrace::new(0));
    let deathrattle = cid("BG25_010");
    let mut victim = Minion::new(9000, deathrattle);
    victim.set_stats(1, 1);
    game.players[0].board = vec![victim];
    let mut attacker = Minion::new(9001, cid("BG36_345"));
    attacker.set_stats(30, 30);
    game.players[1].board = vec![attacker];
    game.simulate_combat(0, Some(1), None);

    let (summoned, frame) = game.last_frames.iter().find_map(|frame| {
        frame.effects.iter().find_map(|step| match step.change {
            EffectChange::Summon { target, initial_stats: Some(stats) }
                if step.origin.card == deathrattle && step.origin.source == 9000 =>
            {
                assert!(stats.health > 0);
                Some((target, frame))
            }
            _ => None,
        })
    }).expect("the replay records the physical Deathrattle source");
    assert_ne!(summoned, 9000);
    let replacement = frame.boards[0].iter().find(|m| m.eid == summoned)
        .expect("the frame contains the actual recipient");
    assert_eq!(db().get(replacement.card).id, "BG25_010t");
    let restored: Game = serde_json::from_str(&serde_json::to_string(&game).unwrap()).unwrap();
    assert!(restored.recruit_trace.is_none());
}

#[test]
fn combat_trace_keeps_the_card_actually_added_by_the_damage_listener() {
    let mut game = Game::new(43, RulesConfig { record_log: true, ..Default::default() });
    game.recruit_trace = Some(RecruitTrace::new(0));
    let parrot = cid("BG36_763");
    let mut attacker = Minion::new(9000, parrot);
    attacker.set_stats(40, 100);
    let mut defender = Minion::new(9001, cid("BG36_345"));
    defender.set_stats(1, 50);
    game.players[0].board = vec![attacker];
    game.players[1].board = vec![defender];
    game.simulate_combat(0, Some(1), None);
    let created = game.last_frames.iter().flat_map(|frame| &frame.effects).find_map(|step| {
        match step.change {
            EffectChange::CombatHandCard { target }
                if step.origin.card == parrot && step.origin.source == 9000 => Some(target),
            _ => None,
        }
    }).expect("the damage listener records the hand gain");
    assert!(game.players[0].hand.iter().any(|h| h.hid == created && h.item.card() == cid("BG28_830")));
}

#[test]
fn combat_trace_marks_the_direct_rally_hand_gain() {
    let mut game = Game::new(43, RulesConfig { record_log: true, ..Default::default() });
    game.recruit_trace = Some(RecruitTrace::new(0));
    let calligrapher = cid("BG34_PreMadeChamp_091");
    let attacker = game.with_recruit(0, |ctx| {
        let mut caller = ctx.new_minion(0, calligrapher);
        caller.set_stats(1, 1);
        let attacker = ctx.summon(0, 0, caller).unwrap();
        ctx.summon_card(0, 1, cid("BG_BRM_006t"), 1);
        attacker
    });
    game.with_recruit(1, |ctx| {
        let mut defender = ctx.new_minion(0, cid("BG_BRM_006t"));
        defender.set_stats(30, 100);
        ctx.summon(0, 0, defender);
    });
    game.simulate_combat(0, Some(1), None);

    let origin = game.last_frames.iter().flat_map(|frame| &frame.effects)
        .find(|step| step.origin.card == calligrapher && step.origin.source == attacker
            && matches!(step.change, EffectChange::CombatHandCard { .. }))
        .unwrap_or_else(|| panic!("the Rally added no recorded card: {:?}", game.log)).origin;
    assert!(origin.rally);

    let mut serialized = serde_json::to_value(origin).unwrap();
    assert_eq!(serde_json::from_value::<EffectOrigin>(serialized.clone()).unwrap(), origin);
    serialized.as_object_mut().unwrap().remove("rally");
    serialized.as_object_mut().unwrap().remove("caster");
    assert_eq!(serde_json::from_value::<EffectOrigin>(serialized).unwrap(), EffectOrigin { rally: false, caster: 0, ..origin });
}

#[test]
fn recruit_trace_marks_rally_and_keeps_a_nested_deathrattle_separate() {
    let mut game = Game::new(43, RulesConfig::default());
    game.recruit_trace = Some(RecruitTrace::new(0));
    let calligrapher = cid("BG34_PreMadeChamp_091");
    game.players[0].board = vec![Minion::new(9000, cid("BGS_078")), Minion::new(9001, calligrapher)];
    game.with_recruit(0, |ctx| {
        ctx.trigger_rally(0, 9001, 0);
        ctx.trigger_rally(0, 9000, 0);
    });

    let triggers: Vec<_> = game.recruit_trace.as_ref().unwrap().events.iter().filter_map(|event| {
        match event {
            RecruitEvent::GeneratedHandCard { source: 9001, card, rally, .. } if *card == calligrapher => Some(*rally),
            _ => None,
        }
    }).collect();
    assert_eq!(triggers, [true, false]);
}
