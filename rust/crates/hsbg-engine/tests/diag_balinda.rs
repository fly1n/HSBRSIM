mod common;
#[allow(unused_imports)]
use common::*;

use hsbg_engine::cards::CardDef;

fn lobby_minion(g: &Game, f: impl Fn(&CardDef) -> bool) -> &'static str {
    let c = g.universe.iter().find(|c| f(db().get(**c))).unwrap();
    db().get(*c).id.as_str()
}

fn hand_ids(g: &Game) -> Vec<String> {
    g.players[0]
        .hand
        .iter()
        .map(|h| db().get(h.item.card()).id.clone())
        .collect()
}

fn run(label: &str, seed: u64, spell: &str, balinda: &str, tier: u8) {
    let mut g = game(seed);
    let id = lobby_minion(&g, |d| {
        d.is_minion() && d.pools.minion && d.tier == 1 && !d.races.is_none() && d.races != Races::ALL
    });
    set_board(&mut g, 0, &[id, balinda]);
    g.players[0].tier = tier;
    give(&mut g, 0, spell);
    cast_on(&mut g, 0, 0);
    let hand = hand_ids(&g);
    let mut dup = false;
    for i in 0..hand.len() {
        for j in i + 1..hand.len() {
            if hand[i] == hand[j] {
                dup = true;
            }
        }
    }
    println!("{label} tier={tier} seed={seed} n={} dup={dup} hand={hand:?}", hand.len());
}

#[test]
fn diag_balinda_variants() {
    for seed in [12u64, 13, 14, 15] {
        for tier in [1u8, 6] {
            run("518+balinda", seed, "BG28_518", "BG35_883", tier);
            run("518+balindaG", seed, "BG28_518", "BG35_883_G", tier);
            run("tw940+balinda", seed, "BG34_Treasure_940", "BG35_883", tier);
        }
    }
}