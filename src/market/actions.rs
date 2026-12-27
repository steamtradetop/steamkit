//! Steam 新版市场登录态 JSON API（`/market/actions`）与 SSR 绕行。
//!
//! 背景：旧接口 `/market/mylistings`、`/market/myhistory/render` 已被 Steam 改版下线，
//! 新版前端统一走：
//!   `GET https://steamcommunity.com/market/actions?q=<方法名>&qp=<参数JSON数组>`
//!   **不要**带 `x-valve-request-type: queryAction`（见 [`kit_query_action`] 注释：带上会被 429）
//!
//! 已验证方法：
//! - `QueryMyListings` qp=`[start, count, {"bGetAllData":true,"category":"active"}]`
//! - `QueryMyBuyOrders` qp=`[start, count, true]`
//! - `QueryMyHistory`  qp=`[start, count]`
//!
//! 分页：所有页统一 `[start, 50]`（start 为 50 的倍数）；count≠50 会返回 eResult=8 / HTTP 400。
//!
//! 响应两种格式并存（元素内部结构一致，仅外层不同）：
//! - 旧：`{rgListings|rgBuyOrders|rgEvents, bMore, cTotalListings|cTotalBuyOrders}`
//! - 新：`{rgItems, cTotal}`（无 bMore，靠已取条数 + cTotal 判断翻页）
//!
//! SSR 绕行：`/market/actions` 端点被 Steam 按出口 IP 惩罚（429 空体）时，同 IP 访问
//! 市场 SSR 页正常；从页内 `valve-ssr-data` 提取同构数据（每次只能拿第一页 50 条 + 总数）。
//!
//! 会话失效：Steam 对失效会话 302 → 登录页（200，且带 valve-ssr-data），必须在解析前
//! 拦掉，否则会误报「无匹配 query」，且上层的重登触发词都不命中。

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::KitError;

/// 每账号两次 actions 请求的最小间隔（15s ≈ 4 请求/分钟；实测 ~8+/分钟触发冷却）
const MIN_INTERVAL: Duration = Duration::from_secs(15);

/// 同账号限速表：key=steamid，value=上次请求时刻
static LAST_REQ: LazyLock<std::sync::Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// 限速等待：距同账号上次请求不足 MIN_INTERVAL 则睡到满足间隔。
/// 这是 Steam 侧的硬性约束（超频会被惩罚数分钟），不是业务策略，故固化在协议层。
pub async fn kit_pace(key: &str) {
    loop {
        let wait = {
            let mut map = LAST_REQ.lock().unwrap();
            let now = Instant::now();
            match map.get(key) {
                Some(t) if now.duration_since(*t) < MIN_INTERVAL => {
                    Some(MIN_INTERVAL - now.duration_since(*t))
                }
                _ => {
                    map.insert(key.to_string(), now);
                    None
                }
            }
        };
        match wait {
            Some(d) => tokio::time::sleep(d).await,
            None => break,
        }
    }
}

/// 金额字段转分：新版 API 里金额可能是字符串("340")或数字(30)。
pub fn kit_price_cents(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// 提取翻页数据，兼容新旧格式。返回 (items, total, more)。
/// `collected` = 本轮已累计条数（新格式无 bMore 时用「满 50 条且未取够 total」判断）。
pub fn kit_extract_page(data: &Value, collected: usize) -> (Vec<Value>, i64, bool) {
    let items = data
        .get("rgItems")
        .or_else(|| data.get("rgListings"))
        .or_else(|| data.get("rgBuyOrders"))
        .or_else(|| data.get("rgEvents"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let total = data
        .get("cTotal")
        .or_else(|| data.get("cTotalListings"))
        .or_else(|| data.get("cTotalBuyOrders"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let more = match data.get("bMore").and_then(|v| v.as_bool()) {
        Some(m) => m,
        None => items.len() == 50 && (total == 0 || (collected as i64) < total),
    };

    (items, total, more)
}

/// 限速键：三个扫描共享同一个 cookie 的限速。
pub fn kit_pace_key(cookie: &str) -> String {
    cookie
        .split("steamLoginSecure=")
        .nth(1)
        .and_then(|s| s.split('%').next())
        .unwrap_or(cookie)
        .to_string()
}

/// 调用 `/market/actions` 查询方法，返回 `data` 信封（已校验 eResult=1）。
///
/// 重试口径（对应 Steam 的惩罚机制）：
/// 1. 同账号两次请求间隔 ≥15s
/// 2. 429/503 冷却 60s 后只重试 1 次（IP 惩罚期间重试会续期，需克制）
/// 3. 网络错误重试 2 次（5s/10s）
/// 4. 404/403/401 会话错误不重试（交给上层重登录）
pub async fn kit_query_action(
    client: &reqwest::Client,
    cookie: &str,
    method: &str,
    qp: &[Value],
) -> Result<Value, KitError> {
    let qp_str = serde_json::to_string(qp)
        .map_err(|e| KitError::Protocol(format!("qp 序列化失败: {}", e)))?;
    let url = "https://steamcommunity.com/market/actions";
    let key = kit_pace_key(cookie);

    let mut last_err = String::new();
    for attempt in 0..3u32 {
        kit_pace(&key).await;

        let response = match client
            .get(url)
            .query(&[("q", method), ("qp", qp_str.as_str())])
            .header("Cookie", cookie)
            // 不带 `x-valve-request-type: queryAction`：实测带上它反而被 Steam 按出口惩罚成
            // 429 空体（同一 cookie / 同一 URL，去掉后立刻 200 且返回同样的
            // `{"data":{"eResult":1,"rgItems":[...],"cTotal":N}}`）。
            .header("Accept", "application/json, text/javascript, */*; q=0.01")
            .header("Accept-Language", "en-US,en;q=0.9")
            // 显式 identity 抑制 gzip feature 自动加的 accept-encoding，
            // 与 http1_only + UA 共同构成 WAF 放行组合
            .header("Accept-Encoding", "identity")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("请求失败: {}", e);
                if attempt >= 2 {
                    return Err(KitError::Network(last_err));
                }
                tokio::time::sleep(Duration::from_secs(5 * (attempt as u64 + 1))).await;
                continue;
            }
        };

        let status = response.status();
        if status.as_u16() == 429 || status.as_u16() == 503 {
            last_err = format!(
                "HTTP错误: {} (Steam侧限流/出口IP惩罚, 已重试{})",
                status, attempt
            );
            if attempt >= 1 {
                return Err(KitError::Network(last_err));
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
            continue;
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(300).collect();
            return Err(KitError::Network(format!(
                "HTTP错误: {} | body={}",
                status, snippet
            )));
        }

        let json: Value = match response.json().await {
            Ok(j) => j,
            Err(e) => {
                last_err = format!("解析JSON失败: {}", e);
                continue;
            }
        };

        let data = json.get("data").cloned().unwrap_or(Value::Null);
        if data.is_null() {
            return Err(KitError::Protocol("响应缺少 data 字段".into()));
        }
        let eresult = data.get("eResult").and_then(|v| v.as_i64()).unwrap_or(-1);
        if eresult != 1 {
            return Err(KitError::Protocol(format!(
                "eResult={} (非1, 会话或参数异常)",
                eresult
            )));
        }
        return Ok(data);
    }

    Err(KitError::Network(last_err))
}

/// SSR 绕行：访问市场 SSR 页，从 `valve-ssr-data` 里取出匹配 `key_first`（及可选 category /
/// bGetAllData / bCountOnly 过滤）的 `state.data`。返回结构可直接喂 [`kit_extract_page`]。
///
/// 注意：SSR loader 硬编码 `start=0,count=50`，URL 翻页参数全部被忽略——每次只有第一页。
#[allow(clippy::too_many_arguments)]
pub async fn kit_fetch_ssr_query(
    client: &reqwest::Client,
    cookie: &str,
    page: &str,
    key_first: &str,
    category: Option<&str>,
    want_get_all: Option<bool>,
    want_count_only: Option<bool>,
) -> Result<Value, KitError> {
    let url = format!("https://steamcommunity.com/market/{}", page);
    let response = client
        .get(&url)
        .header("Cookie", cookie)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Accept-Encoding", "identity")
        .send()
        .await
        .map_err(|e| KitError::Network(format!("SSR请求失败: {}", e)))?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(300).collect();
        return Err(KitError::Network(format!(
            "SSR HTTP错误: {} | body={}",
            status, snippet
        )));
    }

    // 会话死亡：302 → 登录页（200 且带 valve-ssr-data），必须在此拦掉
    if response.url().path().starts_with("/login") {
        return Err(KitError::Auth("Steam登录失效: 会话过期跳转登录页".into()));
    }

    let html = response
        .text()
        .await
        .map_err(|e| KitError::Network(format!("SSR读取响应失败: {}", e)))?;

    if html.contains("g_steamID = false") {
        return Err(KitError::Auth("Steam登录失效 (g_steamID = false)".into()));
    }

    let data = kit_extract_ssr_query_data(&html, key_first, category, want_get_all, want_count_only)?;
    Ok(data)
}

/// 从 SSR 页面 HTML 中提取匹配 query 的 `state/data`（纯函数，便于测试）。
pub fn kit_extract_ssr_query_data(
    html: &str,
    key_first: &str,
    category: Option<&str>,
    want_get_all: Option<bool>,
    want_count_only: Option<bool>,
) -> Result<Value, KitError> {
    let i = html
        .find("id=\"valve-ssr-data\"")
        .ok_or_else(|| KitError::Protocol("SSR解析失败: 页面无 valve-ssr-data".into()))?;
    let start = html
        .get(i..)
        .and_then(|s| s.find('>'))
        .map(|p| p + i + 1)
        .ok_or_else(|| KitError::Protocol("SSR解析失败: 截断".into()))?;
    let end = html[start..]
        .find("</script>")
        .map(|p| p + start)
        .ok_or_else(|| KitError::Protocol("SSR解析失败: 截断".into()))?;

    let ssr: Value = serde_json::from_str(&html[start..end])
        .map_err(|e| KitError::Protocol(format!("SSR解析失败: {}", e)))?;

    let qd_raw = ssr
        .pointer("/renderContext/queryData")
        .and_then(Value::as_str)
        .ok_or_else(|| KitError::Protocol("SSR解析失败: queryData 缺失".into()))?;
    let qd: Value = serde_json::from_str(qd_raw)
        .map_err(|e| KitError::Protocol(format!("SSR解析失败: {}", e)))?;

    let queries = qd
        .get("queries")
        .and_then(Value::as_array)
        .ok_or_else(|| KitError::Protocol("SSR解析失败: queries 缺失".into()))?;

    for q in queries {
        let qk = match q.get("queryKey").and_then(Value::as_array) {
            Some(a) => a,
            None => continue,
        };
        if qk.first().and_then(Value::as_str) != Some(key_first) {
            continue;
        }
        if let Some(cat) = category {
            let m = qk
                .get(1)
                .and_then(|v| v.get("category"))
                .and_then(Value::as_str);
            if m != Some(cat) {
                continue;
            }
        }
        if let Some(want) = want_get_all {
            let ga = qk
                .get(1)
                .and_then(|v| v.get("bGetAllData"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if want != ga {
                continue;
            }
        }
        if let Some(want) = want_count_only {
            let co = qk
                .get(1)
                .and_then(|v| v.get("bCountOnly"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if want != co {
                continue;
            }
        }

        let data = q.pointer("/state/data").cloned().unwrap_or(Value::Null);
        if data.is_null() {
            continue;
        }
        return Ok(data);
    }

    Err(KitError::Protocol(format!(
        "SSR解析失败: 无匹配 {} query",
        key_first
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn price_cents_handles_string_and_number() {
        assert_eq!(kit_price_cents(Some(&json!("340"))), 340);
        assert_eq!(kit_price_cents(Some(&json!(30))), 30);
        assert_eq!(kit_price_cents(None), 0);
        assert_eq!(kit_price_cents(Some(&json!("  "))), 0);
    }

    #[test]
    fn extract_page_old_format_with_bmore() {
        let data = json!({
            "rgListings": [ {"a":1}, {"a":2} ],
            "bMore": true,
            "cTotalListings": 120
        });
        let (items, total, more) = kit_extract_page(&data, 0);
        assert_eq!(items.len(), 2);
        assert_eq!(total, 120);
        assert!(more);
    }

    #[test]
    fn extract_page_new_format_infers_more() {
        let full: Vec<Value> = (0..50).map(|i| json!({"i": i})).collect();
        let data = json!({ "rgItems": full, "cTotal": 300 });
        let (items, total, more) = kit_extract_page(&data, 50);
        assert_eq!(items.len(), 50);
        assert_eq!(total, 300);
        assert!(more, "满 50 条且未取够总数应继续翻页");
    }

    #[test]
    fn extract_page_new_format_stops_when_collected_enough() {
        let full: Vec<Value> = (0..50).map(|i| json!({"i": i})).collect();
        let data = json!({ "rgItems": full, "cTotal": 50 });
        let (_, _, more) = kit_extract_page(&data, 50);
        assert!(!more);
    }

    #[test]
    fn ssr_extract_picks_matching_query() {
        let qd = json!({
            "queries": [
                { "queryKey": ["OtherThing", {}], "state": { "data": {"x": 1} } },
                { "queryKey": ["QueryMyListings", {"category": "active", "bGetAllData": true}],
                  "state": { "data": { "rgItems": [], "cTotal": 7 } } }
            ]
        })
        .to_string();
        let ssr = json!({ "renderContext": { "queryData": qd } }).to_string();
        let html = format!(
            "<html><script id=\"valve-ssr-data\" type=\"application/json\">{}</script></html>",
            ssr
        );

        let data = kit_extract_ssr_query_data(&html, "QueryMyListings", Some("active"), Some(true), None)
            .unwrap();
        assert_eq!(data.get("cTotal").and_then(Value::as_i64), Some(7));
    }

    #[test]
    fn ssr_extract_reports_missing_query() {
        let qd = json!({ "queries": [] }).to_string();
        let ssr = json!({ "renderContext": { "queryData": qd } }).to_string();
        let html = format!(
            "<html><script id=\"valve-ssr-data\" type=\"application/json\">{}</script></html>",
            ssr
        );
        assert!(matches!(
            kit_extract_ssr_query_data(&html, "QueryMyListings", None, None, None),
            Err(KitError::Protocol(_))
        ));
    }

    #[test]
    fn pace_key_uses_steamid_part() {
        assert_eq!(kit_pace_key("a=1; steamLoginSecure=7656119%7C%7Cabc"), "7656119");
        assert_eq!(kit_pace_key("nothing=here"), "nothing=here");
    }
}
