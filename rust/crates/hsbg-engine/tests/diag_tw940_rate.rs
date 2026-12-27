mod common;
#[allow(unused_imports)]
use common::*;

fn hand_ids(g: &Game) -> Vec<String> {
    g.players[0]
        .hand
        .iter()
        .map(|h| db().get(h.item.card()).id.clone())
        .collect()
}

#[test]
fn diag_tw940_undead_rate() {
    let races = db().get(cid("BG30_124")).races;
    let (mut runs, mut same, mut short) = (0u32, 0u32, 0u32);
    let mut examples: Vec<String> = Vec::new();
    for seed in 1..=400u64 {
        let mut g = game(seed);
        if !g.lobby_races.iter().any(|r| r.0 == races.0) {
            continue;
        }
        set_board(&mut g, 0, &["BG30_124", "BG35_883"]);
        give(&mut g, 0, "BG34_Treasure_940");
        cast_on(&mut g, 0, 0);
        let hand = hand_ids(&g);
        runs += 1;
        if hand.len() != 6 {
            short += 1;
            continue;
        }
        if hand[0..3] == hand[3..6] {
            same += 1;
            if examples.len() < 5 {
                examples.push(format!("seed={seed} {hand:?}"));
            }
        }
    }
    println!("RATE runs={runs} identical={same} short={short} pct={:.2}", 100.0 * same as f64 / runs as f64);
    for e in &examples {
        println!("EXAMPLE {e}");
    }
}
