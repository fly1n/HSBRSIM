//! Deathrattle scripts for hidden-snapshot symbolic tokens and the legacy cards that
//! supply those Deathrattles.

use super::*;

/// Position for a summon made by a Deathrattle: right of the host while it is still on
/// the board, otherwise the slot where it died.
fn summon_pos(c: &mut Ctx, me: Me) -> usize {
    if me.pos == 0 && c.on_board(me.eid) {
        c.pos_right_of(me.eid)
    } else {
        me.pos
    }
}

/// The card whose Deathrattle script a gained effect should run, preserving golden.
fn dr_card(me: Me) -> CardId {
    if me.golden {
        db().golden_of(me.card)
    } else {
        db().normal_of(me.card)
    }
}

/// Summon a token and, in combat, make it attack immediately.
fn summon_and_attack(c: &mut Ctx, me: Me, token: &str, golden: bool) {
    let card = if golden {
        db().golden_of(cid(token))
    } else {
        cid(token)
    };
    let pos = summon_pos(c, me);
    let ids = c.summon_card(me.side, pos, card, 1);
    if c.combat {
        for e in ids {
            crate::combat::attack_now(c, me.side, e);
        }
    }
}

/// Give the target the Surf n' Surf Deathrattle (Crab) until next turn, or permanently
/// when the Spellcraft source is permanent.
fn give_crab_mount(c: &mut Ctx, me: Me, target: EntityId) {
    if super::sc_permanent(c, me.side, target) {
        if let Some(m) = c.minion_mut(target) {
            m.gained_dr.push(me.card);
        }
    } else {
        c.give_temp_deathrattle(target, me.card);
    }
}

pub fn scripts() -> Vec<(&'static str, Script)> {
    vec![
        // Replicating Menace: Deathrattle: summon three 1/1 (2/2) Microbots.
        (
            "BG_BOT_312",
            Script {
                deathrattle: Some(|c, me| summon_n(c, me, MICROBOT, 3, me.golden)),
                ..E
            },
        ),
        // Scallywag: Deathrattle: summon a 1/1 (2/2) Sky Pirate that attacks immediately.
        (
            "BGS_061",
            Script {
                deathrattle: Some(|c, me| summon_and_attack(c, me, "BGS_061t", me.golden)),
                ..E
            },
        ),
        // Sky Pirate Flagbearer: Start of Combat: your other Pirates get
        // "Deathrattle: summon a Scallywag" (golden: Golden Scallywag).
        (
            "BG30_119",
            Script {
                start_of_combat: Some(|c, me| {
                    let dr = dr_card(me);
                    for e in c.friendly_where(me.side, |m| {
                        m.eid != me.eid && m.is(Races::PIRATE)
                    }) {
                        if let Some(m) = c.minion_mut(e) {
                            m.gained_dr.push(dr);
                        }
                    }
                }),
                deathrattle: Some(|c, me| summon_n(c, me, "BGS_061", 1, me.golden)),
                ..E
            },
        ),
        // Leapfrogger: Deathrattle: give a friendly Beast +1/+1 (and this Deathrattle).
        (
            "BG21_000",
            Script {
                deathrattle: Some(|c, me| {
                    let Some(t) = c.random_friendly(me.side, |m| m.is(Races::BEAST)) else {
                        return;
                    };
                    let k = me.g();
                    c.buff(t, k, k);
                    let dr = dr_card(me);
                    if let Some(m) = c.minion_mut(t) {
                        m.gained_dr.push(dr);
                    }
                }),
                ..E
            },
        ),
        // Crab Mount: Spellcraft: give a minion "Deathrattle: summon a 3/2 Crab" until
        // next turn; the hidden token form runs only its Deathrattle.
        (
            "BG27_004t",
            Script {
                spell: Some(|c, me, t| {
                    if t != 0 && c.minion(t).is_some_and(|m| m.alive()) {
                        give_crab_mount(c, me, t);
                    }
                }),
                spell_target: TargetSpec::Friendly,
                deathrattle: Some(|c, me| summon_n(c, me, "BG27_004t2", 1, false)),
                ..E
            },
        ),
        (
            "BG27_004_Gt",
            Script {
                spell: Some(|c, me, t| {
                    if t != 0 && c.minion(t).is_some_and(|m| m.alive()) {
                        give_crab_mount(c, me, t);
                    }
                }),
                spell_target: TargetSpec::Friendly,
                deathrattle: Some(|c, me| summon_n(c, me, "BG27_004t2", 1, true)),
                ..E
            },
        ),
        // Rusty Trident: Start of Combat: your Nagas get "Deathrattle: get a random
        // Spellcraft spell"; the hidden token form runs only its Deathrattle.
        (
            "BG30_MagicItem_917",
            Script {
                start_of_combat: Some(|c, me| {
                    if me.eid != 0 {
                        return;
                    }
                    for e in c.friendly_where(me.side, |m| m.is(Races::NAGA)) {
                        if let Some(m) = c.minion_mut(e) {
                            m.attached.push(me.card);
                        }
                    }
                }),
                deathrattle: Some(|c, me| give_random_spellcraft(c, me.side, 1)),
                ..E
            },
        ),
    ]
}
