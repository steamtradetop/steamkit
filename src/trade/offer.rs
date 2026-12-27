//! 交易报价：发送 / 接受 / 好友请求接受（Steam 社区，纯协议动作）。
//!
//! 发给谁、给几件、什么条件下才发，属于使用方的决策层；
//! 本模块只负责把一次已经决定好的动作按 Steam 协议执行，并解析结果。
//!
//! 凭据（cookie / sessionid）每次调用传入，本模块不持有。

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::login::KitLogger;
use crate::KitError;

const SEND_URL: &str = "https://steamcommunity.com/tradeoffer/new/send";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 报价中的一件物品。
#[derive(Debug, Clone)]
pub struct KitTradeAsset {
    pub appid: i64,
    /// Steam 里 contextid 以字符串形式出现在 JSON 中（如 "2"）
    pub contextid: String,
    pub assetid: String,
    pub amount: i64,
}

impl KitTradeAsset {
    pub fn new(appid: i64, contextid: impl Into<String>, assetid: impl Into<String>, amount: i64) -> Self {
        Self {
            appid,
            contextid: contextid.into(),
            assetid: assetid.into(),
            amount,
        }
    }
}

/// 发送结果：成功时尽量给出 tradeofferid，Steam 偶尔返回 HTML 时为空。
#[derive(Debug, Clone, Default)]
pub struct KitOfferSendResult {
    pub tradeofferid: Option<String>,
    /// 原始响应（截断），便于上层审计
    pub raw: String,
}

/// 从 cookie 串里取 `sessionid`。
/// 优先 `sessionid=` 键；旧代码曾用 `steamLoginSecure` 兜底，这里保留同样的兜底以避免行为差异。
pub fn kit_sessionid_from_cookie(cookie: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix("sessionid=") {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
        if let Some(v) = part.strip_prefix("steamLoginSecure=") {
            let v = v.trim();
            if !v.is_empty() {
                fallback = Some(v.to_string());
            }
        }
    }
    fallback
}

/// 构造 `json_tradeoffer` 字段的 JSON 串（我方给 `assets`，对方为空）。
pub fn kit_build_offer_json(give: &[KitTradeAsset]) -> String {
    let me_assets: Vec<Value> = give
        .iter()
        .map(|a| {
            serde_json::json!({
                "appid": a.appid,
                "contextid": a.contextid,
                "amount": a.amount,
                "assetid": a.assetid,
            })
        })
        .collect();

    serde_json::json!({
        "newversion": true,
        "version": 2,
        "me": {
            "assets": me_assets,
            "currency": [],
            "ready": false
        },
        "them": {
            "assets": [],
            "currency": [],
            "ready": false
        }
    })
    .to_string()
}

/// 报价客户端。只持有 HTTP 客户端与可选日志，不持有凭据。
pub struct KitTradeOfferClient {
    client: reqwest::Client,
    logger: Option<Arc<dyn KitLogger>>,
}

impl KitTradeOfferClient {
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

    fn log(&self, msg: &str) {
        if let Some(l) = &self.logger {
            l.log(msg);
        }
    }

    /// 发起一次交易报价（我方给出 `give` 中的物品）。
    pub async fn send_offer(
        &self,
        cookie: &str,
        sessionid: &str,
        partner_steamid: &str,
        give: &[KitTradeAsset],
        message: &str,
    ) -> Result<KitOfferSendResult, KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing cookie".into()));
        }
        if sessionid.trim().is_empty() {
            return Err(KitError::Auth("missing sessionid".into()));
        }
        if partner_steamid.trim().is_empty() {
            return Err(KitError::Protocol("missing partner steamid".into()));
        }
        if give.is_empty() {
            return Err(KitError::Protocol("nothing to give".into()));
        }

        let json_offer = kit_build_offer_json(give);
        self.log(&format!(
            "send_offer partner={} items={}",
            partner_steamid,
            give.len()
        ));

        let form = [
            ("sessionid", sessionid),
            ("serverid", "1"),
            ("partner", partner_steamid),
            ("tradeoffermessage", message),
            ("json_tradeoffer", json_offer.as_str()),
            ("captcha", ""),
            ("trade_offer_create_params", "{}"),
        ];

        let resp = self
            .client
            .post(SEND_URL)
            .header("Cookie", cookie)
            .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            .header("Origin", "https://steamcommunity.com")
            .header(
                "Referer",
                format!("https://steamcommunity.com/tradeoffer/?partner={}", partner_steamid),
            )
            .form(&form)
            .send()
            .await
            .map_err(|e| KitError::Network(format!("send_offer request failed: {}", e)))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| KitError::Network(format!("read send_offer body failed: {}", e)))?;
        self.log(&format!(
            "send_offer resp status={} body={}",
            status,
            body.chars().take(300).collect::<String>()
        ));

        if !status.is_success() {
            return Err(KitError::Network(format!("send_offer HTTP {}", status)));
        }

        let raw = body.chars().take(2000).collect::<String>();
        let tradeofferid = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| {
                v.get("tradeofferid")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string())
            })
            .filter(|s| !s.is_empty());

        Ok(KitOfferSendResult { tradeofferid, raw })
    }

    /// 接受一个待接收的报价。
    pub async fn accept_offer(
        &self,
        cookie: &str,
        sessionid: &str,
        tradeofferid: &str,
        partner_steamid: &str,
    ) -> Result<(), KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing cookie".into()));
        }
        if sessionid.trim().is_empty() {
            return Err(KitError::Auth("missing sessionid".into()));
        }
        if tradeofferid.trim().is_empty() {
            return Err(KitError::Protocol("missing tradeofferid".into()));
        }

        let url = format!(
            "https://steamcommunity.com/tradeoffer/{}/accept",
            tradeofferid
        );
        self.log(&format!("accept_offer {}", tradeofferid));

        let form = [
            ("sessionid", sessionid),
            ("serverid", "1"),
            ("tradeofferid", tradeofferid),
            ("partner", partner_steamid),
            ("captcha", ""),
        ];

        let resp = self
            .client
            .post(&url)
            .header("Cookie", cookie)
            .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            .header("Origin", "https://steamcommunity.com")
            .header(
                "Referer",
                format!("https://steamcommunity.com/tradeoffer/{}", tradeofferid),
            )
            .form(&form)
            .send()
            .await
            .map_err(|e| KitError::Network(format!("accept_offer request failed: {}", e)))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        self.log(&format!("accept_offer status={} body={}", status, body.chars().take(200).collect::<String>()));

        if status.is_success() {
            Ok(())
        } else {
            Err(KitError::Network(format!("accept_offer HTTP {}", status)))
        }
    }

    /// 接受好友请求（发货前对方可能先加好友）。
    pub async fn accept_friend_request(
        &self,
        cookie: &str,
        sessionid: &str,
        steamid: &str,
        other_steamid: &str,
    ) -> Result<(), KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing cookie".into()));
        }
        if sessionid.trim().is_empty() {
            return Err(KitError::Auth("missing sessionid".into()));
        }
        if steamid.trim().is_empty() {
            return Err(KitError::Protocol("missing self steamid".into()));
        }
        if other_steamid.trim().is_empty() {
            return Err(KitError::Protocol("missing other steamid".into()));
        }

        let url = format!(
            "https://steamcommunity.com/profiles/{}/friends/action",
            steamid
        );
        self.log(&format!("accept_friend_request {}", other_steamid));

        let form = [
            ("sessionid", sessionid),
            ("steamid", steamid),
            ("ajax", "1"),
            ("action", "accept"),
            ("steamids[]", other_steamid),
        ];

        let resp = self
            .client
            .post(&url)
            .header("Cookie", cookie)
            .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            .header("Origin", "https://steamcommunity.com")
            .header(
                "Referer",
                format!("https://steamcommunity.com/profiles/{}/friends", steamid),
            )
            .form(&form)
            .send()
            .await
            .map_err(|e| KitError::Network(format!("accept_friend_request failed: {}", e)))?;

        let status = resp.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(KitError::Network(format!(
                "accept_friend_request HTTP {}",
                status.as_u16()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessionid_prefers_sessionid_key() {
        let c = "steamLoginSecure=7656119%7C%7Cabc; sessionid=deadbeef; other=1";
        assert_eq!(kit_sessionid_from_cookie(c).as_deref(), Some("deadbeef"));
    }

    #[test]
    fn sessionid_falls_back_to_login_secure() {
        let c = "steamLoginSecure=7656119%7C%7Cabc; other=1";
        assert_eq!(kit_sessionid_from_cookie(c).as_deref(), Some("7656119%7C%7Cabc"));
    }

    #[test]
    fn sessionid_absent() {
        assert_eq!(kit_sessionid_from_cookie("a=1; b=2"), None);
    }

    #[test]
    fn offer_json_shape() {
        let assets = vec![KitTradeAsset::new(730, "2", "12345", 1)];
        let s = kit_build_offer_json(&assets);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["newversion"].as_bool(), Some(true));
        assert_eq!(v["version"].as_i64(), Some(2));
        assert_eq!(v["me"]["assets"][0]["assetid"].as_str(), Some("12345"));
        assert_eq!(v["me"]["assets"][0]["contextid"].as_str(), Some("2"));
        assert_eq!(v["them"]["assets"].as_array().map(|a| a.len()), Some(0));
    }
}
