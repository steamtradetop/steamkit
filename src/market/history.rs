//! history - 读取「我的市场历史」（成交流水）。
//!
//! Steam 在 2026-12 改版后下线了 `/market/myhistory/render`，登录态统一走
//! `GET /market/actions?q=QueryMyHistory&qp=[start,50]`（新前端 SSR 同构数据）。
//! 本模块把这件事包成一个原子动作：翻页取 `rgEvents`，只留带金额的成交事件。
//!
//! 事件口径（来自 Valve 新版数据结构）：
//! - `purchase.paid_amount`     → 我 **买入**，金额是买家支付（分）
//! - `purchase.received_amount` → 我 **卖出**，金额是卖家到手（分）
//! - 其余事件（上架 / 取消 / 无金额）跳过
//!
//! 限速由 [`crate::market::actions::kit_query_action`] 内部完成（同账号 ≥15s 间隔、
//! 429 冷却 60s 只重试一次）。首页 429 且无数据时回退 SSR 页（仅前 50 条）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::market::actions::{kit_extract_page, kit_fetch_ssr_query, kit_price_cents, kit_query_action};
use crate::market::KitMarketClient;
use crate::KitError;

/// 一条市场成交事件。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KitMarketEvent {
    /// `buy`（我买入）或 `sell`（我卖出）。
    pub kind: String,
    /// 分：买入为买家支付价，卖出为卖家到手价。
    pub price_fen: i64,
    pub market_hash_name: String,
    pub listingid: String,
    pub classid: String,
    pub instanceid: String,
    pub appid: i64,
    /// 事件时间（毫秒时间戳）。
    pub time_ms: i64,
}

/// 一次历史扫描结果。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KitMarketHistoryScan {
    pub events: Vec<KitMarketEvent>,
    /// 是否没能取全（429 惩罚 / SSR 只拿到前 50 条）。
    pub incomplete: bool,
    /// 实际翻了多少页。
    pub pages: usize,
}

impl KitMarketClient {
    /// 拉取我的市场历史（翻页到 `bMore=false`，最多 [`KitMarketClient::HISTORY_MAX_PAGES`] 页）。
    pub async fn fetch_history(&self, cookie: &str) -> Result<KitMarketHistoryScan, KitError> {
        self.fetch_history_limited(cookie, Self::HISTORY_MAX_PAGES).await
    }

    /// 最多翻 `max_pages` 页（每页 50 条）。
    pub async fn fetch_history_limited(
        &self,
        cookie: &str,
        max_pages: usize,
    ) -> Result<KitMarketHistoryScan, KitError> {
        let mut scan = KitMarketHistoryScan::default();
        let mut start: i64 = 0;
        let mut ssr_mode = false;

        for page in 0..max_pages.max(1) {
            scan.pages = page + 1;
            let qp = vec![Value::Number(start.into()), Value::Number(50.into())];
            let data = match kit_query_action(&self.client, cookie, "QueryMyHistory", &qp).await {
                Ok(d) => d,
                Err(e) => {
                    let msg = e.to_string();
                    let first_page_empty = page == 0 && scan.events.is_empty();
                    if msg.contains("429") && first_page_empty {
                        self.log_line("QueryMyHistory 429，回退 SSR history（仅前 50 条）");
                        ssr_mode = true;
                        scan.incomplete = true;
                        kit_fetch_ssr_query(&self.client, cookie, "history", "history", None, None, None)
                            .await?
                    } else {
                        return Err(e);
                    }
                }
            };

            let (events, _total, more) = kit_extract_page(&data, scan.events.len());
            if events.is_empty() {
                break;
            }
            let before = scan.events.len();
            for ev in &events {
                if let Some(m) = parse_event(ev) {
                    scan.events.push(m);
                }
            }
            self.log_line(&format!(
                "QueryMyHistory start={} 取到 {} 条，累计 {}(+{})",
                start,
                events.len(),
                scan.events.len(),
                scan.events.len() - before
            ));

            if ssr_mode || !more {
                break;
            }
            start += 50;
        }

        Ok(scan)
    }

    /// 历史翻页上限（100 页 × 50 条，防死循环）。
    pub const HISTORY_MAX_PAGES: usize = 100;

}

/// 解析一条历史事件；没有金额的事件返回 None。
pub fn parse_event(ev: &Value) -> Option<KitMarketEvent> {
    let purchase = ev.get("purchase").unwrap_or(&Value::Null);
    let (kind, price_fen) = if purchase.get("paid_amount").is_some() {
        ("buy", kit_price_cents(purchase.get("paid_amount")))
    } else if purchase.get("received_amount").is_some() {
        ("sell", kit_price_cents(purchase.get("received_amount")))
    } else {
        return None;
    };

    let listing = ev.get("listing").unwrap_or(&Value::Null);
    let asset = listing.get("asset").unwrap_or(&Value::Null);
    let description = ev.get("description").unwrap_or(&Value::Null);

    let classid = asset
        .get("classid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if classid.is_empty() {
        // 没有 classid 的事件无法归因到具体饰品，跳过（与私有实现同口径）。
        return None;
    }

    Some(KitMarketEvent {
        kind: kind.to_string(),
        price_fen,
        market_hash_name: description
            .get("market_hash_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        listingid: listing
            .get("listingid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        classid,
        instanceid: asset
            .get("instanceid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        appid: asset.get("appid").and_then(|v| v.as_i64()).unwrap_or(730),
        time_ms: ev
            .get("time_event")
            .and_then(|v| v.as_f64())
            .map(|f| f as i64)
            .unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sell_event_from_received_amount() {
        let ev: Value = serde_json::json!({
            "purchase": {"received_amount": "1234"},
            "listing": {"listingid": "4600000001", "asset": {"classid": "777", "instanceid": "0", "appid": 730}},
            "description": {"market_hash_name": "AK-47 | Redline (Field-Tested)"},
            "time_event": 1767000000000.0
        });
        let m = parse_event(&ev).expect("should parse");
        assert_eq!(m.kind, "sell");
        assert_eq!(m.price_fen, 1234);
        assert_eq!(m.listingid, "4600000001");
        assert_eq!(m.classid, "777");
        assert_eq!(m.appid, 730);
        assert_eq!(m.time_ms, 1767000000000);
    }

    #[test]
    fn parses_buy_event_from_paid_amount() {
        let ev: Value = serde_json::json!({
            "purchase": {"paid_amount": 2000},
            "listing": {"listingid": "1", "asset": {"classid": "1", "instanceid": "0", "appid": 730}},
            "description": {"market_hash_name": "x"}
        });
        let m = parse_event(&ev).expect("should parse");
        assert_eq!(m.kind, "buy");
        assert_eq!(m.price_fen, 2000);
    }

    #[test]
    fn skips_events_without_purchase() {
        let ev: Value = serde_json::json!({
            "listing": {"listingid": "1", "asset": {"classid": "1"}},
            "description": {"market_hash_name": "x"}
        });
        assert!(parse_event(&ev).is_none());
    }

    #[test]
    fn skips_events_without_classid() {
        let ev: Value = serde_json::json!({
            "purchase": {"received_amount": 100},
            "listing": {"listingid": "1", "asset": {}},
            "description": {"market_hash_name": "x"}
        });
        assert!(parse_event(&ev).is_none());
    }
}
