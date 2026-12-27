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

fn run(label: &str, seed: u64, mode: u8) {
    let mut g = game(seed);
    let id = lobby_minion(&g, |d| {
        d.is_minion() && d.pools.minion && d.tier == 1 && !d.races.is_none() && d.races != Races::ALL
    });
    let races = db().get(cid(id)).races;
    set_board(&mut g, 0, &[id, "BG35_883"]);
    if mode == 1 {
        for &c in &g.universe.clone() {
            let d = db().get(c);
            if d.races.intersects(races) && (4..=6).contains(&d.tier) {
                g.pool.counts[c.0 as usize] = 0;
            }
        }
        for tier in 4..=6u8 {
            let pick = g.universe.iter().copied().find(|c| {
                let d = db().get(*c);
                d.races.intersects(races) && d.tier == tier
            });
            if let Some(c) = pick {
                g.pool.put(c, 3);
            }
        }
    } else if mode == 2 {
        for &c in &g.universe.clone() {
            g.pool.counts[c.0 as usize] = 0;
        }
    }
    give(&mut g, 0, "BG34_Treasure_940");
    cast_on(&mut g, 0, 0);
    let hand = hand_ids(&g);
    let same = hand.len() == 6 && hand[0..3] == hand[3..6];
    println!("{label} seed={seed} n={} halves_identical={same} hand={hand:?}", hand.len());
}

#[test]
fn diag_tw940_pool() {
    for seed in [12u64, 13, 14] {
        run("pool-intact", seed, 0);
        run("pool-one-left", seed, 1);
        run("pool-empty", seed, 2);
    }
}