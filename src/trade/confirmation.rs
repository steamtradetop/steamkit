//! KitConfirmation - Steam 确认项
//!
//! 表示一个待确认的 Steam 操作（市场上架、交易报价等）

use serde::{Deserialize, Serialize};

/// 确认项类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KitConfirmationType {
    /// 交易报价
    Trade = 1,
    /// 市场上架
    MarketListing = 2,
    /// 未知类型
    Unknown = 0,
}

impl From<i32> for KitConfirmationType {
    fn from(value: i32) -> Self {
        match value {
            1 => KitConfirmationType::Trade,
            2 => KitConfirmationType::MarketListing,
            _ => KitConfirmationType::Unknown,
        }
    }
}

/// Steam 确认项
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KitConfirmation {
    /// 确认项 ID
    pub id: String,
    /// 确认项密钥
    pub key: String,
    /// 确认项类型
    pub conf_type: KitConfirmationType,
    /// 创建时间
    pub creation_time: i64,
    /// 取消操作（0=取消，1=确认）
    pub cancel: String,
    /// 确认操作（0=取消，1=确认）
    pub accept: String,
    /// 图标 URL
    pub icon: Option<String>,
    /// 多物品交易
    pub multi: Option<String>,
    /// 发送者
    pub sender: Option<String>,
    /// 发送者 ID
    pub sender_id: Option<String>,
}

impl KitConfirmation {
    /// 创建新的确认项
    pub fn new(id: String, key: String, conf_type: KitConfirmationType) -> Self {
        Self {
            id,
            key,
            conf_type,
            creation_time: 0,
            cancel: "0".to_string(),
            accept: "1".to_string(),
            icon: None,
            multi: None,
            sender: None,
            sender_id: None,
        }
    }

    /// 是否是交易报价
    pub fn is_trade(&self) -> bool {
        self.conf_type == KitConfirmationType::Trade
    }

    /// 是否是市场上架
    pub fn is_market_listing(&self) -> bool {
        self.conf_type == KitConfirmationType::MarketListing
    }
}
