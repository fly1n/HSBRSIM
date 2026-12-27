# Local fork — 37.2.2 engine work

This is a fork of [Gallo13th/HSBRSIM](https://github.com/Gallo13th/HSBRSIM) with local work layered on branch `local-37.2.2` (based on upstream `master` at `2bbe81d`).

The branch updates the Rust engine for patch 37.2.2 and the local Battlegrounds client:

- `rust/crates/hsbg-engine` — rules, card content (`content/*`, `data/cards.json`), presentation and VFX routes, pins/enchantment support, new `rules_3722`, `pins`, `presentation_trace` tests, plus HDT log-parity fixes used by `LocalBattleground`.
- `rust/crates/hsbg-engine-py` — Python binding updates.
- `docs/` — `UPGRADE_37_2_2.md` and updated engine/data/verification notes.

Build/test from the repository root with the pinned toolchain, for example:

```powershell
cargo test --release --offline --locked --manifest-path rust/crates/hsbg-engine/Cargo.toml
```

The local server that consumes this engine lives in the sibling `LocalBattleground` repository (`server/Cargo.toml` references `../../HSBRSIM/rust/crates/hsbg-engine`).
