//! incoming - 列出「收到的交易报价」（网页解析）。
//!
//! 为什么走网页而不是 `IEconService/GetTradeOffers`：后者要 Web API key，
//! 单账号开源版不该逼用户去申请一个 key 才能看自己收到什么报价。
//! 登录 Cookie 就够用，代价是要处理 Steam 页面侧的四个实战坑：
//!
//! 1. `http1_only` + 桌面 Chrome UA：HTTP/2 指纹会被 WAF 拦成 429 空体；
//! 2. 必须**禁止自动重定向**：资格检查要手动握手，而 reqwest 默认不保存 Set-Cookie；
//! 3. `302 -> /id/{vanity}/tradeoffers` 是自定义 URL 的规范化跳转，**不是未登录**，
//!    要 follow 一次；follow 后仍 302 到 login 才是真的 session 失效；
//! 4. `302 -> /market/eligibilitycheck/` 要取回 `webTradeEligibility` cookie 再回程。
//!
//! 解析刻意不区分「我们出不出去东西、付不付钱」：开源版是给人看自己收到什么，
//! 只认 `ShowTradeOffer('123')`，中英文页面都成立。

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::login::KitLogger;
use crate::KitError;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// 一次最多解析多少条报价（防止页面异常时无限循环/请求爆炸）。
const MAX_OFFERS: usize = 20;

/// 收到的一条交易报价。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KitIncomingOffer {
    /// 交易报价号（纯数字）。
    pub tradeofferid: String,
    /// 对方 steamid64；取不到时为空串（报价仍可用报价号处理）。
    pub partner_steamid: String,
}

/// 报价页面客户端：与 `KitTradeOfferClient` 分开，因为这里必须禁自动重定向。
pub struct KitOfferPageClient {
    client: reqwest::Client,
    logger: Option<std::sync::Arc<dyn KitLogger>>,
}

impl KitOfferPageClient {
    pub fn new(
        proxy: Option<&str>,
        logger: Option<std::sync::Arc<dyn KitLogger>>,
    ) -> Result<Self, KitError> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .danger_accept_invalid_certs(true)
            .http1_only()
            .cookie_store(false)
            .user_agent(USER_AGENT)
            // 关键：手动处理 302，才能完成资格检查握手。
            .redirect(reqwest::redirect::Policy::none());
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

    /// 资格检查握手：取 `webTradeEligibility` 并拼进 cookie 串。
    async fn eligibility_handshake(
        &self,
        ec_url: &str,
        cookie: &str,
    ) -> Result<String, KitError> {
        let resp = self
            .client
            .get(ec_url)
            .header("Cookie", cookie)
            .header("User-Agent", USER_AGENT)
            .send()
            .await
            .map_err(|e| KitError::Network(format!("eligibility: {}", e)))?;
        let status = resp.status().as_u16();
        for v in resp.headers().get_all(reqwest::header::SET_COOKIE) {
            if let Ok(s) = v.to_str() {
                if let Some(kv) = s.split(';').next() {
                    if kv.starts_with("webTradeEligibility=") {
                        return Ok(format!("{}; {}", cookie, kv));
                    }
                }
            }
        }
        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if status == 302 && !loc.is_empty() {
            if loc.contains("login") {
                return Err(KitError::Auth(format!("eligibility 后转 login: {}", loc)));
            }
            if !loc.contains("eligibilitycheck") {
                // 302 回目标页且没吐 cookie：资格大概率已通过，直接放行。
                return Ok(cookie.to_string());
            }
        }
        Err(KitError::Auth(format!(
            "eligibility 未返回 webTradeEligibility (status={} loc={})",
            status, loc
        )))
    }

    async fn get_text(&self, url: &str, cookie: &str) -> Result<String, KitError> {
        let resp = self
            .client
            .get(url)
            .header("Cookie", cookie)
            .header("User-Agent", USER_AGENT)
            .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
            .send()
            .await
            .map_err(|e| KitError::Network(format!("fetch {}: {}", url, e)))?;
        let text = resp
            .text()
            .await
            .map_err(|e| KitError::Network(format!("body {}: {}", url, e)))?;
        Ok(text)
    }

    /// 拉取收到的报价列表（含对方 steamid，最多 [`MAX_OFFERS`] 条）。
    pub async fn fetch_incoming(
        &self,
        cookie: &str,
        steamid: &str,
    ) -> Result<Vec<KitIncomingOffer>, KitError> {
        let steamid = steamid.trim();
        if steamid.is_empty() {
            return Err(KitError::Auth("steamid 为空，无法定位报价页".to_string()));
        }
        let mut cur_cookie = cookie.to_string();
        let url = format!("https://steamcommunity.com/profiles/{}/tradeoffers", steamid);
        let page = self
            .fetch_page_following_eligibility(&url, &mut cur_cookie)
            .await?;

        let ids = extract_offer_ids(&page);
        self.log(&format!("incoming offers: {} ids", ids.len()));
        let mut out = Vec::new();
        for id in ids.into_iter().take(MAX_OFFERS) {
            let partner = self.fetch_partner(&cur_cookie, &id).await.unwrap_or_default();
            out.push(KitIncomingOffer {
                tradeofferid: id,
                partner_steamid: partner,
            });
        }
        Ok(out)
    }

    /// 取页并处理 302：vanity 规范化 follow 一次；资格检查握手后重试。
    async fn fetch_page_following_eligibility(
        &self,
        url: &str,
        cookie: &mut String,
    ) -> Result<String, KitError> {
        for _ in 0..4 {
            let resp = self
                .client
                .get(url)
                .header("Cookie", cookie.as_str())
                .header("User-Agent", USER_AGENT)
                .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
                .send()
                .await
                .map_err(|e| KitError::Network(format!("fetch {}: {}", url, e)))?;
            let status = resp.status().as_u16();
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            if status == 302 {
                let abs = if loc.starts_with("http") {
                    loc.clone()
                } else {
                    format!("https://steamcommunity.com{}", loc)
                };
                if loc.contains("eligibilitycheck") {
                    *cookie = self.eligibility_handshake(&abs, cookie).await?;
                    continue; // 带新 cookie 重试原目标页
                }
                if loc.contains("login") {
                    return Err(KitError::Auth(format!("302 -> login（session 失效）: {}", loc)));
                }
                // vanity 规范化：跟一次
                let r2 = self
                    .client
                    .get(&abs)
                    .header("Cookie", cookie.as_str())
                    .header("User-Agent", USER_AGENT)
                    .send()
                    .await
                    .map_err(|e| KitError::Network(format!("follow {}: {}", abs, e)))?;
                if r2.status().as_u16() == 302 {
                    let loc2 = r2
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    if loc2.contains("eligibilitycheck") {
                        let abs2 = if loc2.starts_with("http") {
                            loc2.clone()
                        } else {
                            format!("https://steamcommunity.com{}", loc2)
                        };
                        *cookie = self.eligibility_handshake(&abs2, cookie).await?;
                        continue;
                    }
                    return Err(KitError::Auth(format!("follow 后仍 302 -> {}", loc2)));
                }
                return r2
                    .text()
                    .await
                    .map_err(|e| KitError::Network(format!("body: {}", e)));
            }
            return resp
                .text()
                .await
                .map_err(|e| KitError::Network(format!("body: {}", e)));
        }
        Err(KitError::Protocol(
            "报价页重定向层数过多（vanity / 资格检查循环）".to_string(),
        ))
    }

    /// 从一条报价详情页里取对方 steamid64。
    pub async fn fetch_partner(
        &self,
        cookie: &str,
        tradeofferid: &str,
    ) -> Result<String, KitError> {
        let id = tradeofferid.trim();
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            return Err(KitError::Protocol("tradeofferid 必须是数字".to_string()));
        }
        let url = format!("https://steamcommunity.com/tradeoffer/{}/", id);
        let page = self.get_text(&url, cookie).await?;
        if page.contains("不再有效") || page.contains("no longer valid") {
            return Err(KitError::Protocol("TRADE_EXPIRED".to_string()));
        }
        if let Some(p) = extract_partner_from_page(&page) {
            return Ok(p);
        }
        Err(KitError::Protocol(format!(
            "partner 未找到（页面 {} 字节）",
            page.len()
        )))
    }
}

/// 从页面里抽 `ShowTradeOffer('123')` 的报价号（按出现顺序去重）。
pub fn extract_offer_ids(page: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = page;
    loop {
        let idx = match rest.find("ShowTradeOffer") {
            Some(i) => i,
            None => break,
        };
        rest = &rest[idx + "ShowTradeOffer".len()..];
        // 跳过括号与空白，找第一个引号
        let q1 = match rest.find('\'') {
            Some(i) => i,
            None => break,
        };
        let after = &rest[q1 + 1..];
        let q2 = match after.find('\'') {
            Some(i) => i,
            None => break,
        };
        let candidate = &after[..q2];
        if !candidate.is_empty() && candidate.chars().all(|c| c.is_ascii_digit()) {
            let id = candidate.to_string();
            if !out.contains(&id) {
                out.push(id);
            }
        }
        // 从引号后继续，避免同一处死循环
        rest = &after[q2..];
    }
    out
}

/// 从报价详情页抽对方 steamid64：`/profiles/{id}` 或 `ReportTradeScam('{id}')`。
pub fn extract_partner_from_page(page: &str) -> Option<String> {
    // 方式一：/profiles/7656119xxxx
    if let Some(pos) = page.find("/profiles/") {
        let after = &page[pos + "/profiles/".len()..];
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 17 {
            return Some(digits);
        }
    }
    // 方式二：ReportTradeScam('7656119xxxx')
    if let Some(pos) = page.find("ReportTradeScam") {
        let after = &page[pos..];
        if let Some(q1) = after.find('\'') {
            let tail = &after[q1 + 1..];
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.len() == 17 {
                return Some(digits);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_offer_ids_in_order_without_duplicates() {
        let page = r##"
            <a href="#" onclick="ShowTradeOffer('4601234567'); return false;">x</a>
            <a href="#" onclick="ShowTradeOffer('4601234568'); return false;">y</a>
            <a href="#" onclick="ShowTradeOffer('4601234567'); return false;">z</a>
            <a onclick="ShowTradeOffer('abc')">bad</a>
        "##;
        assert_eq!(
            extract_offer_ids(page),
            vec!["4601234567".to_string(), "4601234568".to_string()]
        );
    }

    #[test]
    fn extracts_offer_ids_from_chinese_page() {
        // 中文内容曾让按字节步进的实现 panic，这里确保多字节安全。
        let page = "交换您的物品 ShowTradeOffer('4609999999') 谢谢";
        assert_eq!(extract_offer_ids(page), vec!["4609999999".to_string()]);
    }

    #[test]
    fn partner_from_profiles_link() {
        let page = r##"<a href="https://steamcommunity.com/profiles/76561198012345678">x</a>"##;
        assert_eq!(
            extract_partner_from_page(page),
            Some("76561198012345678".to_string())
        );
    }

    #[test]
    fn partner_from_report_trade_scam() {
        let page = "javascript:ReportTradeScam( '76561198099999999' )";
        assert_eq!(
            extract_partner_from_page(page),
            Some("76561198099999999".to_string())
        );
    }

    #[test]
    fn partner_absent_returns_none() {
        assert_eq!(extract_partner_from_page("<html>nothing</html>"), None);
    }
}
