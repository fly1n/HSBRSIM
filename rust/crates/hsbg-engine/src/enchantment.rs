//! 供日志和表现层读取的随从效果。状态仍由引擎各规则维护。

use serde::Serialize;

use crate::cards::CardId;
use crate::state::{BloodGemRecord, Minion, StatMod, SummonDr};
use crate::types::{EntityId, Kw};

#[derive(Debug, Serialize, PartialEq)]
pub struct Enchantment<'a> {
    pub target: EntityId,
    /// 已确认的客户端牌 ID。缺少映射的效果也保留。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub client_card_ids: Vec<&'a str>,
    pub effect: EnchantmentEffect<'a>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EnchantmentEffect<'a> {
    /// 诊断历史。设置数值或合并可能已覆盖这些修改，不能当作当前附魔重播。
    StatHistory { modification: &'a StatMod },
    PlayerBonus { atk: i32, hp: i32 },
    TavernAura { atk: i32, hp: i32 },
    UntilNextTurn { atk: i32, hp: i32, keywords: Kw },
    GrantedKeywords { keywords: Kw },
    /// 磁力、暗赠等附着脚本。这里的 card 是引擎脚本 ID。
    Attachment { card: CardId, data: i32 },
    Deathrattle { card: CardId, until_turn: Option<u32> },
    SummonDeathrattle { effect: &'a SummonDr },
    Rally { card: CardId },
    BloodGem { record: &'a BloodGemRecord },
}

impl Minion {
    /// 用当前宿主状态生成统一的效果视图，包含旧存档已有的效果。
    pub fn enchantments(&self) -> Vec<Enchantment<'_>> {
        use EnchantmentEffect::*;

        let mut rows = Vec::new();
        let mut add = |effect, client_card_ids| rows.push(Enchantment {
            target: self.eid,
            client_card_ids,
            effect,
        });
        for modification in &self.mods {
            if modification.expired {
                continue;
            }
            let ids = modification.client_card_id.as_deref().into_iter().collect();
            add(StatHistory { modification }, ids);
        }
        if self.pbonus_atk != 0 || self.pbonus_hp != 0 {
            add(PlayerBonus { atk: self.pbonus_atk, hp: self.pbonus_hp }, vec![]);
        }
        if self.tavern_held_atk != 0 || self.tavern_held_hp != 0 {
            add(TavernAura { atk: self.tavern_held_atk, hp: self.tavern_held_hp }, vec![]);
        }
        if self.temp_atk != 0 || self.temp_hp != 0 || self.temp_kw != Kw::NONE {
            add(UntilNextTurn {
                atk: self.temp_atk, hp: self.temp_hp, keywords: self.temp_kw,
            }, vec![]);
        }
        let keywords = Kw(self.bonus_kw.0 & self.kw.0 & !self.temp_kw.0);
        if keywords != Kw::NONE {
            add(GrantedKeywords { keywords }, vec![]);
        }
        for (index, &card) in self.attached.iter().enumerate() {
            add(Attachment { card, data: self.attachment_data_at(index) }, vec![]);
        }
        for &card in &self.gained_dr {
            add(Deathrattle { card, until_turn: None }, vec![]);
        }
        for &card in &self.temp_dr {
            add(Deathrattle { card, until_turn: Some(self.temp_dr_until) }, vec![]);
        }
        for effect in &self.summon_dr {
            add(SummonDeathrattle { effect }, vec![]);
        }
        for &card in &self.gained_rally {
            add(Rally { card }, vec![]);
        }
        for record in &self.blood_gems {
            add(BloodGem { record }, crate::state::BloodGemKind::STAT_ENCHANTMENT_IDS.to_vec());
        }
        rows
    }
}
