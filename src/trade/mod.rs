//! 交易链路原子动作。
//!
//! 当前包含：
//! - [`confirmation`]：手机确认条目模型（交易单 / 市场挂单）
//! - [`steam_guard`]：SDA（shared_secret / identity_secret）算法 —— 验证码生成、
//!   拉取待确认列表、确认单条 / 批量确认、读确认详情
//!
//! 凭据一律由调用方通过 `KitSteamGuardAccount::new` 传入，本库不读取、不保存、不落库。
//! 何时确认、确认哪些、失败怎么办，属于使用方的决策层。

pub mod confirmation;
pub mod incoming;
pub mod offer;
pub mod steam_guard;

pub use confirmation::{KitConfirmation, KitConfirmationType};
pub use incoming::{KitIncomingOffer, KitOfferPageClient};
pub use offer::{kit_sessionid_from_cookie, KitOfferSendResult, KitTradeAsset, KitTradeOfferClient};
pub use steam_guard::{KitSessionData, KitSteamGuardAccount};
