//! 库存扫描：从 Steam Community 拉取物品清单（纯协议动作）。
//!
//! 职责：
//! - 构造并发送库存请求（分 appid × contextid，含 CS2 上架中库存 context 16）
//! - 解析 Steam 两种响应格式（`assets`/`descriptions` 新格式、`rgInventory`/`rgDescriptions` 旧格式）
//! - 输出与平台无关的结构化条目
//!
//! 非职责（使用方自己做）：
//! - 保存到哪里、和上次快照怎么比对、价格怎么回填、哪些物品允许上架
//! - 代理选择策略：本模块只接受一个已经决定好的代理地址；`None` 表示直连
//!
//! 协议细节说明：Steam WAF 会按 HTTP/2 指纹拦截普通 HTTP 客户端，必须使用
//! http1 + 浏览器 UA 才能拿到库存，这是协议要求而非账号策略，故固化在本模块。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::login::KitLogger;
use crate::KitError;

/// CS2（原 CS:GO）
pub const KIT_CS2_APPID: i64 = 730;
/// 普通库存
pub const KIT_CONTEXT_NORMAL: i64 = 2;
/// 上架中库存（Steam 改版后挂单物品在这里）
pub const KIT_CONTEXT_SELLING: i64 = 16;
/// 默认扫描的 context 组合
pub const KIT_CONTEXT_IDS: [i64; 2] = [KIT_CONTEXT_NORMAL, KIT_CONTEXT_SELLING];

const INVENTORY_BASE: &str = "https://steamcommunity.com/profiles";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 一件库存物品（同一 assetid 为一个条目，堆叠走 `amount`）。
#[derive(Debug, Clone, Default)]
pub struct KitInventoryEntry {
    pub assetid: String,
    pub classid: String,
    pub instanceid: String,
    pub appid: i64,
    pub contextid: i64,
    /// 堆叠数量，Steam 返回字符串，保持原样
    pub amount: String,
    /// market_hash_name
    pub hashname: String,
    /// 中文名（name 字段）
    pub cname: String,
    pub tradable: i64,
    pub marketable: i64,
    /// 中文名（`name` 字段）之外的原始类型，如 `Rifle`；空表示响应未提供
    pub item_type: String,
    /// 图标文件名片段（`icon_url`），拼 `https://community.cloudflare.steamstatic.com/economy/image/` 使用
    pub icon_url: String,
    /// 磨损外观（tags 里 category=Exterior）
    pub exterior: Option<String>,
    /// 特殊状态，如 "不可交易"（存在 fraudwarnings 时）
    pub state: Option<String>,
    /// 是否来自上架中库存（contextid=16）
    pub selling: bool,
}

impl KitInventoryEntry {
    /// 转成扁平 JSON（字段口径与既有系统一致：`gameid` 即 appid）。
    pub fn to_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("assetid".into(), Value::String(self.assetid.clone()));
        m.insert("classid".into(), Value::String(self.classid.clone()));
        m.insert("instanceid".into(), Value::String(self.instanceid.clone()));
        m.insert("gameid".into(), Value::Number(self.appid.into()));
        m.insert("contextid".into(), Value::Number(self.contextid.into()));
        m.insert("amount".into(), Value::String(self.amount.clone()));
        m.insert("hashname".into(), Value::String(self.hashname.clone()));
        m.insert("cname".into(), Value::String(self.cname.clone()));
        m.insert("tradable".into(), Value::Number(self.tradable.into()));
        m.insert("marketable".into(), Value::Number(self.marketable.into()));
        if !self.item_type.is_empty() {
            m.insert("type".into(), Value::String(self.item_type.clone()));
        }
        if !self.icon_url.is_empty() {
            m.insert("icon_url".into(), Value::String(self.icon_url.clone()));
        }
        if let Some(x) = &self.exterior {
            m.insert("exterior".into(), Value::String(x.clone()));
        }
        if let Some(s) = &self.state {
            m.insert("state".into(), Value::String(s.clone()));
        }
        if self.selling {
            m.insert("selling".into(), Value::Bool(true));
        }
        Value::Object(m)
    }
}

/// 一次完整扫描的结果：成功的条目 + 逐项失败原因。
#[derive(Debug, Default)]
pub struct KitInventoryScan {
    pub items: Vec<KitInventoryEntry>,
    pub errors: Vec<String>,
}

/// 从 gameid 字符串解析游戏 ID 列表（如 `~440~753~` → `[730, 440, 753]`）。
/// CS2 永远排第一位。
pub fn kit_parse_game_ids(gameid_str: &str) -> Vec<i64> {
    let mut ids = vec![KIT_CS2_APPID];
    for part in gameid_str.split('~') {
        if let Ok(id) = part.trim().parse::<i64>() {
            if id > 0 && id != KIT_CS2_APPID && !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

fn jstr(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn ji64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => *b as i64,
        _ => 0,
    }
}

/// 建立 `classid_instanceid` → 描述 的索引。
/// 兼容 object（旧）与 array（新 API descriptions 为数组）两种形态。
fn desc_lookup(node: Option<&Value>) -> HashMap<String, &Value> {
    let mut map = HashMap::new();
    if let Some(v) = node {
        if let Some(obj) = v.as_object() {
            for (k, d) in obj {
                map.insert(k.clone(), d);
            }
        } else if let Some(arr) = v.as_array() {
            for d in arr {
                let classid = jstr(d.get("classid"));
                let instanceid = {
                    let s = jstr(d.get("instanceid"));
                    if s.is_empty() {
                        "0".to_string()
                    } else {
                        s
                    }
                };
                map.insert(format!("{}_{}", classid, instanceid), d);
            }
        }
    }
    map
}

fn build_entry(
    assetid: &str,
    classid: &str,
    instanceid: &str,
    amount: String,
    appid: i64,
    contextid: i64,
    desc: Option<&Value>,
) -> KitInventoryEntry {
    let mut e = KitInventoryEntry {
        assetid: assetid.to_string(),
        classid: classid.to_string(),
        instanceid: instanceid.to_string(),
        appid,
        contextid,
        amount,
        selling: contextid == KIT_CONTEXT_SELLING,
        ..Default::default()
    };
    if let Some(d) = desc {
        e.hashname = jstr(d.get("market_hash_name"));
        e.cname = jstr(d.get("name"));
        e.tradable = ji64(d.get("tradable"));
        e.marketable = ji64(d.get("marketable"));
        e.item_type = jstr(d.get("type"));
        e.icon_url = jstr(d.get("icon_url"));

        if let Some(tags) = d.get("tags").and_then(Value::as_array) {
            for tag in tags {
                if jstr(tag.get("category")) == "Exterior" {
                    let ext = tag
                        .get("localized_tag_name")
                        .and_then(Value::as_str)
                        .or_else(|| tag.get("name").and_then(Value::as_str))
                        .unwrap_or("");
                    e.exterior = Some(ext.to_string());
                    break;
                }
            }
        }

        if d
            .get("fraudwarnings")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            .unwrap_or(false)
        {
            e.state = Some("不可交易".to_string());
        }
    }
    e
}

/// 解析库存响应体（不依赖网络，便于测试）。
pub fn kit_parse_inventory_body(body: &Value, appid: i64, contextid: i64) -> Vec<KitInventoryEntry> {
    let mut items = Vec::new();

    // 格式1：assets 数组 + descriptions
    if let Some(assets) = body.get("assets").and_then(Value::as_array) {
        let descs = desc_lookup(body.get("descriptions"));
        for asset in assets {
            let assetid = jstr(asset.get("assetid"));
            let classid = jstr(asset.get("classid"));
            let instanceid = {
                let s = jstr(asset.get("instanceid"));
                if s.is_empty() {
                    "0".to_string()
                } else {
                    s
                }
            };
            let amount = {
                let s = jstr(asset.get("amount"));
                if s.is_empty() {
                    "1".to_string()
                } else {
                    s
                }
            };
            let key = format!("{}_{}", classid, instanceid);
            let desc = descs.get(&key).copied();
            items.push(build_entry(&assetid, &classid, &instanceid, amount, appid, contextid, desc));
        }
        return items;
    }

    // 格式2：rgInventory 对象 + rgDescriptions
    if let Some(rg_inventory) = body.get("rgInventory").and_then(Value::as_object) {
        let descs = desc_lookup(body.get("rgDescriptions"));
        for (assetid, asset_data) in rg_inventory {
            let classid = asset_data.get("classid").and_then(Value::as_str).unwrap_or("");
            let instanceid = {
                let s = asset_data.get("instanceid").and_then(Value::as_str).unwrap_or("0");
                if s.is_empty() {
                    "0"
                } else {
                    s
                }
            };
            let amount = {
                let s = asset_data.get("amount").and_then(Value::as_str).unwrap_or("1");
                if s.is_empty() {
                    "1".to_string()
                } else {
                    s.to_string()
                }
            };
            let key = format!("{}_{}", classid, instanceid);
            let desc = descs.get(&key).copied();
            items.push(build_entry(assetid, classid, instanceid, amount, appid, contextid, desc));
        }
    }

    items
}

/// 库存扫描器。只持有 HTTP 客户端与可选日志，不持有任何账号凭据；
/// 每次调用由使用方传入 steamid 与 cookie。
pub struct KitInventoryScanner {
    client: reqwest::Client,
    logger: Option<Arc<dyn KitLogger>>,
}

impl KitInventoryScanner {
    /// `proxy = None` 表示直连（与既有生产口径一致：直连出口恒定干净）；
    /// 需要走代理时传完整代理 URL（http/https/socks5）。
    pub fn new(proxy: Option<&str>, logger: Option<Arc<dyn KitLogger>>) -> Result<Self, KitError> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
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

    /// 拉取单个 appid + contextid 的库存。
    pub async fn fetch_by_context(
        &self,
        steamid: &str,
        cookie: &str,
        appid: i64,
        contextid: i64,
    ) -> Result<Vec<KitInventoryEntry>, KitError> {
        let url = format!(
            "{}/{}/inventory/json/{}/{}?l=schinese&count=5000",
            INVENTORY_BASE, steamid, appid, contextid
        );
        self.log(&format!("inventory request appid={} contextid={}", appid, contextid));

        let resp = self
            .client
            .get(&url)
            .header("Cookie", cookie)
            .header("Accept", "*/*")
            .header("Accept-Language", "zh-CN,zh;q=0.9")
            .header(
                "Referer",
                format!("https://steamcommunity.com/profiles/{}/inventory", steamid),
            )
            .header("X-Requested-With", "XMLHttpRequest")
            .send()
            .await
            .map_err(|e| KitError::Network(format!("inventory request failed: {}", e)))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(KitError::Network(format!("inventory HTTP {}", status)));
        }
        let text = resp
            .text()
            .await
            .map_err(|e| KitError::Network(format!("read inventory body failed: {}", e)))?;

        let body: Value = serde_json::from_str(&text).map_err(|_| {
            KitError::Protocol("Steam 未返回库存 JSON（Cookie 失效或库存私密）".to_string())
        })?;

        let success = body
            .get("success")
            .and_then(|v| v.as_i64())
            .or_else(|| {
                body.get("success")
                    .and_then(Value::as_bool)
                    .map(|b| if b { 1 } else { 0 })
            })
            .unwrap_or(0);
        if success == 0 {
            let msg = body
                .get("Error")
                .and_then(Value::as_str)
                .or_else(|| body.get("error").and_then(Value::as_str))
                .unwrap_or("未知错误");
            return Err(KitError::Auth(format!("Steam 返回错误: {}", msg)));
        }

        let items = kit_parse_inventory_body(&body, appid, contextid);
        self.log(&format!(
            "inventory parsed appid={} contextid={} items={}",
            appid,
            contextid,
            items.len()
        ));
        Ok(items)
    }

    /// 全量扫描：`gameid` 形如 `~440~753~`，CS2 必扫；每个 appid 扫 context 2 与 16。
    /// 单个组合失败不中断，原因收集在 `errors`。
    pub async fn fetch_all(&self, steamid: &str, cookie: &str, gameid: &str) -> KitInventoryScan {
        let mut scan = KitInventoryScan::default();
        let app_ids = kit_parse_game_ids(gameid);
        self.log(&format!("inventory scan appids={:?}", app_ids));

        for appid in app_ids {
            for contextid in KIT_CONTEXT_IDS {
                match self.fetch_by_context(steamid, cookie, appid, contextid).await {
                    Ok(mut items) => {
                        self.log(&format!(
                            "appid={} contextid={}: {} items",
                            appid,
                            contextid,
                            items.len()
                        ));
                        scan.items.append(&mut items);
                    }
                    Err(e) => {
                        let msg = format!("appid={} contextid={}: {}", appid, contextid, e);
                        self.log(&msg);
                        scan.errors.push(msg);
                    }
                }
            }
        }

        self.log(&format!(
            "inventory scan done items={} errors={}",
            scan.items.len(),
            scan.errors.len()
        ));
        scan
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_game_ids_puts_cs2_first() {
        assert_eq!(kit_parse_game_ids("~440~753~"), vec![730, 440, 753]);
        assert_eq!(kit_parse_game_ids(""), vec![730]);
        // 去重且 CS2 只出现一次
        assert_eq!(kit_parse_game_ids("~730~730~440~"), vec![730, 440]);
    }

    #[test]
    fn parse_assets_format() {
        let body = json!({
            "success": 1,
            "assets": [
                { "assetid": "111", "classid": "22", "instanceid": "0", "amount": "2" }
            ],
            "descriptions": {
                "22_0": {
                    "name": "反恐精英",
                    "market_hash_name": "AK-47 | 红线 (略有磨损)",
                    "tradable": 1,
                    "marketable": 1,
                    "tags": [ { "category": "Exterior", "localized_tag_name": "略有磨损" } ],
                    "fraudwarnings": []
                }
            }
        });
        let items = kit_parse_inventory_body(&body, 730, 2);
        assert_eq!(items.len(), 1);
        let it = &items[0];
        assert_eq!(it.assetid, "111");
        assert_eq!(it.amount, "2");
        assert_eq!(it.hashname, "AK-47 | 红线 (略有磨损)");
        assert_eq!(it.exterior.as_deref(), Some("略有磨损"));
        assert!(it.tradable == 1 && !it.selling);
    }

    #[test]
    fn parse_rg_inventory_format_and_selling_flag() {
        let body = json!({
            "success": true,
            "rgInventory": {
                "999": { "classid": "33", "instanceid": "2", "amount": "1" }
            },
            "rgDescriptions": {
                "33_2": { "name": "Case", "market_hash_name": "Case", "tradable": 0, "marketable": 1 }
            }
        });
        let items = kit_parse_inventory_body(&body, 730, 16);
        assert_eq!(items.len(), 1);
        let it = &items[0];
        assert_eq!(it.assetid, "999");
        assert!(it.selling, "context 16 should be marked selling");
        assert_eq!(it.tradable, 0);
        let j = it.to_json();
        assert_eq!(j.get("gameid").and_then(Value::as_i64), Some(730));
        assert_eq!(j.get("contextid").and_then(Value::as_i64), Some(16));
        assert_eq!(j.get("selling").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn descriptions_as_array_is_supported() {
        let body = json!({
            "success": 1,
            "assets": [ { "assetid": "1", "classid": "5", "instanceid": "6", "amount": "1" } ],
            "descriptions": [ { "classid": "5", "instanceid": "6", "market_hash_name": "X" } ]
        });
        let items = kit_parse_inventory_body(&body, 730, 2);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].hashname, "X");
    }

    #[test]
    fn empty_body_yields_no_items() {
        let items = kit_parse_inventory_body(&json!({ "success": 1 }), 730, 2);
        assert!(items.is_empty());
    }
}
