//! 市场挂单：上架与撤单（Steam 社区市场，纯协议动作）。
//!
//! 职责：
//! - 上架一件库存物品（`market/sellitem`），返回 listingid
//! - 撤销一个挂单（`market/removelisting/{id}`）
//!
//! 非职责（使用方自己做）：
//! - 定多少钱、要不要跟价、钱包上限怎么处理、失败重试几次
//! - 代理选择：构造时传入，`None` 表示直连
//!
//! 协议说明：Steam WAF 按 HTTP/2 指纹拦截普通客户端，必须 http1 + 浏览器 UA，
//! 这是协议要求，固化在客户端构造里。

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::login::KitLogger;
use crate::KitError;

pub mod actions;
pub mod history;
pub mod orders;

pub use orders::{KitBuyOrder, KitBuyOrderScan, KitSellOrder, KitSellOrderScan, KitWalletInfo};
pub use history::{KitMarketEvent, KitMarketHistoryScan};

const SELL_URL: &str = "https://steamcommunity.com/market/sellitem/";
const REMOVE_URL: &str = "https://steamcommunity.com/market/removelisting";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 各游戏的默认 contextid（与 Steam 社区市场一致）。
pub fn kit_context_id_for(appid: i64) -> &'static str {
    match appid {
        730 => "2",  // CS2
        440 => "2",  // TF2
        570 => "2",  // Dota2
        753 => "6",  // Steam 礼物卡等
        _ => "2",
    }
}

/// 市场操作客户端。只持有 HTTP 客户端与可选日志，不持有凭据。
pub struct KitMarketClient {
    client: reqwest::Client,
    logger: Option<Arc<dyn KitLogger>>,
}

impl KitMarketClient {
    pub fn new(proxy: Option<&str>, logger: Option<Arc<dyn KitLogger>>) -> Result<Self, KitError> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .danger_accept_invalid_certs(true)
            .http1_only()
            .cookie_store(false)
            .user_agent(USER_AGENT);
        builder = match proxy.map(str::trim).filter(|p| !p.is_empty()) {
            Some(url) => {
                let url = crate::kit_normalize_proxy(url);
                let p = reqwest::Proxy::all(&url)
                    .map_err(|e| KitError::Network(format!("invalid proxy '{}': {}", url, e)))?;
                builder.proxy(p)
            }
            None => builder.no_proxy(),
        };
        let client = builder
            .build()
            .map_err(|e| KitError::Network(format!("failed to build HTTP client: {}", e)))?;
        Ok(Self { client, logger })
    }

    /// 供本 crate 其他模块（history / orders）写日志用。
    pub(crate) fn log_line(&self, msg: &str) {
        self.log(msg);
    }

    fn log(&self, msg: &str) {
        if let Some(l) = &self.logger {
            l.log(msg);
        }
    }

    /// 上架一件物品。`price_fen` 为出售金额（分），与 Steam 页面「你收到」一致。
    /// 成功返回 listingid（Steam 偶尔不回该字段时返回空串，调用方可另行扫描确认）。
    pub async fn sell_item(
        &self,
        cookie: &str,
        sessionid: &str,
        steamid: &str,
        appid: i64,
        assetid: &str,
        price_fen: i64,
    ) -> Result<String, KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing cookie".into()));
        }
        if sessionid.trim().is_empty() {
            return Err(KitError::Auth("missing sessionid".into()));
        }
        if assetid.trim().is_empty() {
            return Err(KitError::Protocol("missing assetid".into()));
        }
        if price_fen <= 0 {
            return Err(KitError::Protocol(format!("price must be > 0, got {}", price_fen)));
        }

        let context_id = kit_context_id_for(appid);
        self.log(&format!(
            "sell_item appid={} contextid={} assetid={} price={}",
            appid, context_id, assetid, price_fen
        ));

        let appid_s = appid.to_string();
        let price_s = price_fen.to_string();
        let form = [
            ("sessionid", sessionid),
            ("appid", appid_s.as_str()),
            ("contextid", context_id),
            ("assetid", assetid),
            ("amount", "1"),
            ("price", price_s.as_str()),
        ];

        let resp = self
            .client
            .post(SELL_URL)
            .header("Cookie", cookie)
            .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            .header("Origin", "https://steamcommunity.com")
            .header(
                "Referer",
                format!("https://steamcommunity.com/profiles/{}/inventory", steamid),
            )
            .header("Accept", "*/*")
            .header("Accept-Language", "zh-CN,zh;q=0.9")
            .form(&form)
            .send()
            .await
            .map_err(|e| KitError::Network(format!("sell_item request failed: {}", e)))?;

        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| KitError::Network(format!("read sell_item body failed: {}", e)))?;
        self.log(&format!(
            "sell_item resp status={} body={}",
            status,
            text.chars().take(300).collect::<String>()
        ));

        kit_parse_sell_response(&text)
    }

    /// 撤销挂单。Steam 成功时返回 `[]`（或空体）。
    pub async fn cancel_listing(
        &self,
        cookie: &str,
        sessionid: &str,
        listingid: &str,
    ) -> Result<(), KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing cookie".into()));
        }
        if sessionid.trim().is_empty() {
            return Err(KitError::Auth("missing sessionid".into()));
        }
        if listingid.trim().is_empty() {
            return Err(KitError::Protocol("missing listingid".into()));
        }

        self.log(&format!("cancel_listing {}", listingid));
        let url = format!("{}/{}", REMOVE_URL, listingid);

        let resp = self
            .client
            .post(&url)
            .header("Cookie", cookie)
            .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            .header("Origin", "https://steamcommunity.com")
            .header("Referer", "https://steamcommunity.com/market/")
            .header("X-Requested-With", "XMLHttpRequest")
            .form(&[("sessionid", sessionid)])
            .send()
            .await
            .map_err(|e| KitError::Network(format!("cancel_listing request failed: {}", e)))?;

        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| KitError::Network(format!("read cancel_listing body failed: {}", e)))?;
        self.log(&format!("cancel_listing status={} body={}", status, text));

        if kit_cancel_succeeded(&text) {
            Ok(())
        } else if !status.is_success() {
            Err(KitError::Network(format!("cancel_listing HTTP {}: {}", status, text)))
        } else {
            Err(KitError::Rejected(format!(
                "cancel_listing rejected: {}",
                text.chars().take(200).collect::<String>()
            )))
        }
    }
}

/// 解析上架响应（纯函数，便于测试）。
pub fn kit_parse_sell_response(text: &str) -> Result<String, KitError> {
    if text.contains("maximum wallet balance") || text.contains("钱包余额上限") {
        return Err(KitError::Rejected("超出钱包余额上限".into()));
    }

    let v: Value = serde_json::from_str(text).map_err(|_| {
        KitError::Protocol(format!(
            "sell 响应非法: {}",
            text.chars().take(200).collect::<String>()
        ))
    })?;

    if v.get("success").and_then(Value::as_bool) == Some(true) {
        let listingid = v
            .get("listingid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return Ok(listingid);
    }

    let msg = v
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("未知错误")
        .to_string();
    Err(KitError::Rejected(msg))
}

/// 撤单成功的判定（纯函数）：Steam 返回 `[]` 或空体。
pub fn kit_cancel_succeeded(body: &str) -> bool {
    let t = body.trim();
    t.is_empty() || t == "[]"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_id_mapping() {
        assert_eq!(kit_context_id_for(730), "2");
        assert_eq!(kit_context_id_for(753), "6");
        assert_eq!(kit_context_id_for(9999), "2");
    }

    #[test]
    fn sell_success_with_listingid() {
        let out = kit_parse_sell_response(r#"{"success":true,"listingid":"123456789"}"#).unwrap();
        assert_eq!(out, "123456789");
    }

    #[test]
    fn sell_success_without_listingid() {
        let out = kit_parse_sell_response(r#"{"success": true}"#).unwrap();
        assert_eq!(out, "");
    }

    #[test]
    fn sell_wallet_limit_is_rejected() {
        let e = kit_parse_sell_response(r#"{"success":false,"message":"You cannot sell this item because it would exceed the maximum wallet balance"}"#);
        assert!(matches!(e, Err(KitError::Rejected(m)) if m.contains("钱包余额上限")));
    }

    #[test]
    fn sell_non_json_is_protocol_error() {
        assert!(matches!(kit_parse_sell_response("<html>"), Err(KitError::Protocol(_))));
    }

    #[test]
    fn cancel_success_shapes() {
        assert!(kit_cancel_succeeded("[]"));
        assert!(kit_cancel_succeeded("  "));
        assert!(!kit_cancel_succeeded(r#"{"success":false}"#));
    }
}
