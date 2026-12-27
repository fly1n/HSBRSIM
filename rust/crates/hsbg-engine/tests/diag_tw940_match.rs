mod common;
#[allow(unused_imports)]
use common::*;

fn desc(id: &str) -> String {
    let d = db().get(cid(id));
    format!("{} tier={} races={} poolminion={} name={}", d.id, d.tier, d.races.0, d.pools.minion, d.name)
}

#[test]
fn diag_match_candidates() {
    let races = db().get(cid("BG30_124")).races;
    println!("TARGET {}", desc("BG30_124"));
    for r in ["BG34_690", "BG37_876", "BG36_640"] {
        println!("RESULT {}", desc(r));
    }
    for seed in [1u64, 2, 3, 42] {
        let g = game(seed);
        let lobby: Vec<u16> = g.lobby_races.iter().map(|r| r.0).collect();
        println!("--- seed {seed} lobby={lobby:?} universe={}", g.universe.len());
        for tier in 4..=6u8 {
            let mut cands: Vec<String> = Vec::new();
            let mut total = 0u32;
            for &c in &g.universe {
                let d = db().get(c);
                if d.is_minion() && d.races.intersects(races) && d.tier == tier {
                    cands.push(format!("{}({})", d.id, g.pool.get(c)));
                    total += g.pool.get(c) as u32;
                }
            }
            println!("tier {tier} n={} copies={total} {cands:?}", cands.len());
        }
    }
}
