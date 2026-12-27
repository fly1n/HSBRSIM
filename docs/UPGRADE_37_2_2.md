# 37.2.2 状态与核对

> 2026-12-17 整理。引擎的**服务端规则**已是 37.2.2；本文记录证据、与官方数据的逐字段核对，以及还没跟上的地方。
> 37.2.0 的升级过程见 [UPGRADE_37_2_0.md](UPGRADE_37_2_0.md)，37.2.2 的规则实现台账见
> [rust/FORK.md](../rust/FORK.md) 的「37.2.2 单人规则（含 37.2.1 热修）」。

## 1. 引擎现在报什么版本

| 项 | 值 | 含义 |
|---|---|---|
| `server_rules_version()` / `combat_rules_version()` | **37.2.2** | `data/cards.json` 的 `meta.server_patch`；服务端规则（含 37.2.1 热修） |
| `game_version()` | **37.2.0.258741** | `meta.client_version`；牌表来源与下标顺序，37.2.2 没有换表 |
| 卡表规模 | 4293 卡，`N_CARDS=4294` | mapped 4005 + compat 288 |
| 观测 | layout v2：3317 floats + 124 cards；特权观测 4559 + 231（`PRIV_VERSION=2`） | 37.2 起 RESILIENT 为第 13 个关键词位 |

## 2. 官方 37.2.2 对应哪个 build

- HearthstoneJSON 只按 build 号发布。[amalgadon 的补丁对照页](https://www.amalgadon.com/patch-notes/258741-to-260263)
  写明「Patch 37.2.2 … compared against patch 37.2（258741 to 260263）」，所以 **build 260263 = 37.2.2**、
  **258741 = 37.2.0**（引擎牌表的来源）。260747 是 260263 之后的小更新：卡牌 id 集合完全相同，只有
  `BE_EVENT_106` 的费用 4→5 一处差异，附魔 id 两者等价。
- 官方补丁说明：[37.2.2 Patch Notes](https://hearthstone.blizzard.com/en-us/news/24323167)。

## 3. 引擎牌表 vs 官方 37.2.2（build 260263）

核对方法：把 `rust/crates/hsbg-engine/data/cards.json` 的 4293 张卡与 HearthstoneJSON build 260263 的
`enUS/cards.json` 逐字段比对（脚本在 LocalBattleground 仓库：`tools/engine_3722_audit.py`，
原始卡表 `server/target/hsjson-260263-cards.json`）。

| 字段 | 差异数 |
|---|---:|
| 卡是否存在 | 0（4293 张全部存在） |
| dbfId | 0 |
| 名字 | 0 |
| 攻击力 / 生命值（随从） | 0 / 0 |
| 酒馆等级（`techLevel`） | 0 |
| 文本 | 17 |

17 处文本差异里，**7 处只是写法**（复数 `|4 (turn, turns)`、`0 0` 与 `0`、关键词写进文本、
`@ ( left!)@ (Ready!)` 脚本占位），**10 张卡是内容或措辞差异**，分 5 组：

| 卡 | 引擎 | 官方 37.2.2 |
|---|---|---|
| `BG30_124` / `_G` | 「+6/+6 if it does not fit」（金色 +12/+12） | 「+9/+9」（金色 +18/+18） |
| `BG37_Giant_170` / `_G` | 「get a Magnetic Satellite」（金色 2 个） | 「get 2 Magnetic Satellites」（金色 2 个金色） |
| `BGDUO_700` / `_G` | 「After you discard a card」 | 「After you discard a non-Timewarped card」 |
| `TLC_817t` / `t2` | 「Cast 4 Holy / Shadow spells」 | 「Cast 6」 |
| `BG37_035` / `_G` | 「Play 2 Blood Gems on another ally. Improves with …」 | 「This plays 2 Blood Gems on another minion. (Improved by each different Bonus Keyword in your warband!)」 |

前四组是数值或规则差异，第五组只是措辞。卡牌数据由项目所有者维护，这里只登记，不擅自改表。

## 4. 本机客户端与版本声明

- 安装版客户端认识 `BG37_230e`（build 258741 没有、260263 有），也就是**客户端本身已经是 37.2.2 或更新**。
- 引擎的 `game_version()` 与 powerlog 里发的 `BuildNumber=258741` 仍是牌表来源的 build，与客户端实际 build 不同；
  这只影响版本声明与日志，不影响牌表下标与规则。
- 要不要把 `GAME_VERSION` / `meta.client_version` 改成 37.2.2 对应的 260263，属于**待裁决**：改了会连带影响
  `cards.rs` / `lib.rs` 里的版本断言、powerlog 的 BuildNumber，以及 `hsbg/az/train/common.py` 的 `DATA_VERSION`
  与 `version_lock.py` 的 `RUNTIME_BASELINE`（见 [DATA.md](DATA.md) §5）。

## 5. 表现层用的 37.2.2 附魔表

- 本地表现层（LocalBattleground）从 build 260263 烘焙了全量附魔卡（6,802 个 id），并在开局向安装版客户端
  逐个确认（客户端认识 6,800 个，不认识 `TB_BaconShop_3ofKindChecke` 与 `TB_BaconShop_8P_PlayerE`）。
  这份表只用于 buff 列表显示，不进引擎。
