//! BUFF 平台原子动作：在售/求购读取、改价、上架、撤单。
//!
//! 形态说明（实测结论，非偏好）：
//! - **读**：web 形态——原始 cookie + 桌面 UA + Referer，`GET api/market/...`
//! - **写**：APP 形态——Cookie 只发 `session=xxx; game=csgo`（混入 web 全套 cookie 会被判异常
//!   「页面已过期」），校验靠全套 device headers + 拼了 device-id 的 UA，不带 csrf
//!
//! 非职责：谁上架、定多少钱、何时撤、cookie 怎么保存与刷新 —— 全部留给使用方。
//! 本模块只收 cookie 与参数，返回结果；响应里的 `Set-Cookie` 一并返回给调用方决定是否落库。
//!
//! 代理：由构造参数决定（`None` = 直连）。账号级代理绑定属于使用方的策略，不在本库。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::login::KitLogger;
use crate::KitError;

const BUFF_BASE: &str = "https://buff.163.com";
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36";
/// 取不到账号 Device-Id 时的兜底（抓包真机 id），保证 headers 形态完整
const FALLBACK_DEVICE_ID: &str = "55aeef62-a9ad-4e60-9199-39579cf21385";
const FALLBACK_DEVICE_ID_WEAK: &str = "5b259e48a30e9f17";

/// Steam gameid → BUFF game 名称。
pub fn kit_gameid_to_buff_game(gameid: i64) -> &'static str {
    match gameid {
        730 => "csgo",
        440 => "tf2",
        570 => "dota2",
        753 => "steam",
        _ => "csgo",
    }
}

/// 从 cookie 串里取某个字段。
pub fn kit_extract_cookie_field(cookie: &str, field_name: &str) -> Option<String> {
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(eq) = part.find('=') {
            let name = part[..eq].trim();
            let value = part[eq + 1..].trim();
            if name == field_name {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// 构造 APP 形态的 cookie 与 headers。
/// Device-Id 取该号 cookie 里的值（一号一设备，分散风控），取不到用兜底真机 id。
pub fn kit_build_app_cookie_and_headers(cookiebuff: &str) -> (String, Vec<(String, String)>) {
    let session = kit_extract_cookie_field(cookiebuff, "session").unwrap_or_default();
    let device_id = kit_extract_cookie_field(cookiebuff, "Device-Id")
        .unwrap_or_else(|| FALLBACK_DEVICE_ID.to_string());
    let cookie = format!("session={}; game=csgo", session);
    let ua = format!(
        "Android/3600/3.5.0.0/{}/28/Xiaomi/MI 6/sagit/{}",
        FALLBACK_DEVICE_ID_WEAK, device_id
    );
    let headers = vec![
        ("User-Agent".to_string(), ua),
        ("app-version".to_string(), "3600".to_string()),
        ("app-version-code".to_string(), "3.5.0.0".to_string()),
        ("brand".to_string(), "Xiaomi".to_string()),
        ("device-id".to_string(), device_id),
        ("device-id-weak".to_string(), FALLBACK_DEVICE_ID_WEAK.to_string()),
        ("manufacturer".to_string(), "Xiaomi".to_string()),
        ("model".to_string(), "MI 6".to_string()),
        ("system-type".to_string(), "Android".to_string()),
        ("system-version".to_string(), "28".to_string()),
        ("locale".to_string(), "zh_CN".to_string()),
        ("locale-supported".to_string(), "zh-Hans".to_string()),
    ];
    (cookie, headers)
}

/// BUFF 平台费后收入（元，向下取到分）：`floor(price * 0.975 * 100) / 100`。
pub fn kit_income_yuan(price_yuan: f64) -> f64 {
    (price_yuan * 0.975 * 100.0).floor() / 100.0
}

/// 一次读单结果。
#[derive(Debug, Clone, Default)]
pub struct KitBuffOrders {
    /// 原始 items 数组（BUFF 字段随版本变化，交给上层按需取）
    pub items: Vec<Value>,
    pub total: i64,
    /// 响应头里带回来的 Set-Cookie（上层决定是否更新本地 cookie）
    pub set_cookies: HashMap<String, String>,
}

/// 上架所需的一件物品信息。
#[derive(Debug, Clone, Default)]
pub struct KitBuffSellAsset {
    pub assetid: String,
    pub classid: String,
    pub instanceid: String,
    pub goods_id: i64,
    pub market_hash_name: String,
}

/// 求购预览结果：create 必须带上这里拿到的 `pay_method` 与 `passback_params`。
#[derive(Debug, Clone, Default)]
pub struct KitBuyPreview {
    pub pay_method: i64,
    pub passback_params: String,
    pub set_cookies: HashMap<String, String>,
}

/// 求购下单结果。
#[derive(Debug, Clone, Default)]
pub struct KitBuyOrderCreated {
    pub order_id: String,
    pub set_cookies: HashMap<String, String>,
}

/// BUFF 客户端。只持有 HTTP 客户端与可选日志，不持有任何账号凭据。
pub struct KitBuffClient {
    client: reqwest::Client,
    logger: Option<Arc<dyn KitLogger>>,
}

impl KitBuffClient {
    pub fn new(proxy: Option<&str>, logger: Option<Arc<dyn KitLogger>>) -> Result<Self, KitError> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .danger_accept_invalid_certs(true);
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

    fn collect_set_cookies(headers: &reqwest::header::HeaderMap) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for v in headers.get_all("set-cookie").iter() {
            if let Ok(s) = v.to_str() {
                if let Some(pair) = s.split(';').next() {
                    if let Some(eq) = pair.find('=') {
                        let k = pair[..eq].trim();
                        let val = pair[eq + 1..].trim();
                        if !k.is_empty() {
                            out.insert(k.to_string(), val.to_string());
                        }
                    }
                }
            }
        }
        out
    }

    /// 读在售挂单（web 形态，最多 3 页 × 500 条）。
    pub async fn fetch_sell_orders(&self, cookie: &str, gameid: i64) -> Result<KitBuffOrders, KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing buff cookie".into()));
        }
        let game = kit_gameid_to_buff_game(gameid);
        let mut items = Vec::new();
        let mut total = 0i64;
        let mut set_cookies = HashMap::new();

        for page in 1..=3i64 {
            let url = format!(
                "{}/api/market/sell_order/on_sale?page_num={}&page_size=500&mode=2,5&fold=0&game={}&appid={}",
                BUFF_BASE, page, game, gameid
            );
            let resp = self
                .client
                .get(&url)
                .header("Cookie", cookie)
                .header("User-Agent", WEB_UA)
                .header(
                    "Referer",
                    format!("{}/market/sell_order/on_sale?game={}", BUFF_BASE, game),
                )
                .send()
                .await
                .map_err(|e| KitError::Network(format!("buff sell_order request failed: {}", e)))?;

            set_cookies.extend(Self::collect_set_cookies(resp.headers()));
            let data: Value = resp
                .json()
                .await
                .map_err(|e| KitError::Protocol(format!("buff sell_order 解析失败: {}", e)))?;
            Self::check_code(&data)?;

            let page_items = data
                .pointer("/data/items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if page == 1 {
                total = data
                    .pointer("/data/total_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
            }
            if page_items.is_empty() {
                break;
            }
            items.extend(page_items);
            if total <= page * 500 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        self.log(&format!("buff 在售 {} 条 (total={})", items.len(), total));
        Ok(KitBuffOrders {
            items,
            total,
            set_cookies,
        })
    }

    /// 读求购单（web 形态，单页 500 条）。
    pub async fn fetch_buy_orders(&self, cookie: &str, gameid: i64) -> Result<KitBuffOrders, KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing buff cookie".into()));
        }
        let game = kit_gameid_to_buff_game(gameid);
        let url = format!(
            "{}/api/market/buy_order/wait_supply?game={}&appid={}&page_num=1&page_size=500",
            BUFF_BASE, game, gameid
        );

        let resp = self
            .client
            .get(&url)
            .header("Cookie", cookie)
            .header("User-Agent", WEB_UA)
            .header(
                "Referer",
                format!("{}/market/buy_order?game={}", BUFF_BASE, game),
            )
            .send()
            .await
            .map_err(|e| KitError::Network(format!("buff buy_order request failed: {}", e)))?;

        let set_cookies = Self::collect_set_cookies(resp.headers());
        let data: Value = resp
            .json()
            .await
            .map_err(|e| KitError::Protocol(format!("buff buy_order 解析失败: {}", e)))?;
        Self::check_code(&data)?;

        let items = data
            .pointer("/data/items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total = data
            .pointer("/data/total_count")
            .and_then(Value::as_i64)
            .unwrap_or(0);

        self.log(&format!("buff 求购 {} 条 (total={})", items.len(), total));
        Ok(KitBuffOrders {
            items,
            total,
            set_cookies,
        })
    }

    /// 改价（APP 形态）。`new_price_fen` 为分，BUFF 接口要元。
    pub async fn change_price(
        &self,
        cookie: &str,
        gameid: i64,
        order_id: &str,
        goods_id: i64,
        new_price_fen: i64,
    ) -> Result<(), KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing buff cookie".into()));
        }
        if order_id.trim().is_empty() {
            return Err(KitError::Protocol("missing order_id".into()));
        }
        if new_price_fen <= 0 {
            return Err(KitError::Protocol("price must be > 0".into()));
        }

        let price_yuan = new_price_fen as f64 / 100.0;
        let body = serde_json::json!({
            "game": kit_gameid_to_buff_game(gameid),
            "sell_orders": [{
                "sell_order_id": order_id,
                "price": price_yuan,
                "income": kit_income_yuan(price_yuan),
                "has_market_min_price": false,
                "goods_id": goods_id,
                "origin_price": format!("{:.2}", price_yuan),
                "desc": "",
                "cdkey_id": ""
            }]
        });

        let text = self.post_app("/api/market/sell_order/change", cookie, &body).await?;
        if text.contains(r#""code":"OK"#) || text.contains(r#""code":200"#) {
            self.log(&format!(
                "buff 改价成功 order_id={} price_yuan={}",
                order_id, price_yuan
            ));
            Ok(())
        } else {
            Err(KitError::Rejected(format!(
                "buff 改价失败: {}",
                text.chars().take(300).collect::<String>()
            )))
        }
    }

    /// 上架（APP 形态）。`price_yuan` 为元。BUFF 成功判定：`data.{assetid} == "OK"`。
    pub async fn create_sell_order(
        &self,
        cookie: &str,
        gameid: i64,
        asset: &KitBuffSellAsset,
        price_yuan: f64,
    ) -> Result<(), KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing buff cookie".into()));
        }
        if asset.assetid.trim().is_empty() {
            return Err(KitError::Protocol("missing assetid".into()));
        }
        if price_yuan <= 0.0 {
            return Err(KitError::Protocol("price must be > 0".into()));
        }

        let game = kit_gameid_to_buff_game(gameid);
        let body = serde_json::json!({
            "game": game,
            "assets": [{
                "game": game,
                "market_hash_name": asset.market_hash_name,
                "contextid": 2,
                "assetid": asset.assetid,
                "classid": asset.classid,
                "instanceid": asset.instanceid,
                "goods_id": asset.goods_id,
                "price": price_yuan,
                "income": kit_income_yuan(price_yuan),
                "has_market_min_price": false,
                "cdkey_id": ""
            }]
        });

        let text = self
            .post_app("/api/market/sell_order/create/manual_plus", cookie, &body)
            .await?;
        let v: Value = serde_json::from_str(&text).map_err(|_| {
            KitError::Protocol(format!(
                "buff 上架响应非 JSON: {}",
                text.chars().take(300).collect::<String>()
            ))
        })?;
        Self::check_code(&v)?;

        // 成功：{"code":"OK","data":{"<assetid>":"OK"}}；失败：data 里是该 assetid 的错误文案
        match v.pointer(&format!("/data/{}", asset.assetid)).and_then(Value::as_str) {
            Some("OK") => {
                self.log(&format!("buff 上架成功 assetid={}", asset.assetid));
                Ok(())
            }
            Some(err) => Err(KitError::Rejected(format!("buff 上架失败: {}", err))),
            None => Err(KitError::Protocol(format!(
                "buff 上架响应格式异常: {}",
                text.chars().take(300).collect::<String>()
            ))),
        }
    }

    /// 撤单（APP 形态）。
    pub async fn cancel_sell_order(
        &self,
        cookie: &str,
        gameid: i64,
        order_id: &str,
    ) -> Result<(), KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing buff cookie".into()));
        }
        if order_id.trim().is_empty() {
            return Err(KitError::Protocol("missing order_id".into()));
        }

        let body = serde_json::json!({
            "game": kit_gameid_to_buff_game(gameid),
            "sell_orders": [order_id]
        });
        let text = self
            .post_app("/api/market/sell_order/cancel", cookie, &body)
            .await?;

        if text.contains(r#""code":"OK"#) {
            self.log(&format!("buff 撤单成功 order_id={}", order_id));
            Ok(())
        } else {
            Err(KitError::Rejected(format!(
                "buff 撤单失败: {}",
                text.chars().take(200).collect::<String>()
            )))
        }
    }

    /// 求购预览：BUFF 要求先 preview 拿 `pay_method` / `passback_params`，再 create。
    /// 价格单位元，BUFF 契约要求一位小数（如 `2.2`）。
    pub async fn buy_order_preview(
        &self,
        cookie: &str,
        goods_id: i64,
        price_yuan: f64,
        num: i64,
        steamid: &str,
    ) -> Result<KitBuyPreview, KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing buff cookie".into()));
        }
        if goods_id <= 0 {
            return Err(KitError::Protocol("missing goods_id".into()));
        }
        if price_yuan <= 0.0 {
            return Err(KitError::Protocol("price must be > 0".into()));
        }
        if steamid.trim().is_empty() {
            return Err(KitError::Protocol("missing steamid".into()));
        }

        // 抓包契约：所有 ID/价格都是字符串，price 一位小数
        let body = serde_json::json!({
            "goods_id": goods_id.to_string(),
            "game": "csgo",
            "price": format!("{:.1}", price_yuan),
            "num": num,
            "specific": [],
            "steamid": steamid.to_string()
        });

        let (text, set_cookies) =
            self.post_app_with_cookies("/api/market/buy_order/create/preview", cookie, &body).await?;

        let v: Value = serde_json::from_str(&text).map_err(|_| {
            KitError::Protocol(format!(
                "buff preview 响应非 JSON: {}",
                text.chars().take(300).collect::<String>()
            ))
        })?;
        Self::check_code(&v)?;

        let pms: Vec<&Value> = v
            .pointer("/data/pay_methods")
            .and_then(Value::as_array)
            .map(|a| a.iter().collect())
            .unwrap_or_default();
        if pms.is_empty() {
            return Err(KitError::Rejected("preview 无可用支付方式".into()));
        }

        // 优先 selected=true 的支付方式；没有则取第一个 enough=true 的
        let mut chosen: Option<(i64, String, bool)> = None;
        for pm in &pms {
            if pm.get("selected").and_then(Value::as_bool).unwrap_or(false) {
                chosen = Some((
                    pm.get("value").and_then(Value::as_i64).unwrap_or(0),
                    pm.get("passback_params")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    pm.get("enough").and_then(Value::as_bool).unwrap_or(false),
                ));
            }
        }
        if chosen.is_none() {
            for pm in &pms {
                if pm.get("enough").and_then(Value::as_bool).unwrap_or(false) {
                    chosen = Some((
                        pm.get("value").and_then(Value::as_i64).unwrap_or(0),
                        pm.get("passback_params")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        true,
                    ));
                    break;
                }
            }
        }

        let (pay_method, passback_params, enough) =
            chosen.ok_or_else(|| KitError::Rejected("preview 无法确定支付方式".into()))?;
        if !enough {
            return Err(KitError::Rejected("余额不足（preview: enough=false）".into()));
        }
        if pay_method == 0 {
            return Err(KitError::Protocol("preview 返回的 pay_method 为 0".into()));
        }

        self.log(&format!(
            "buff 求购 preview 成功 pay_method={} goods_id={} price={}",
            pay_method, goods_id, price_yuan
        ));
        Ok(KitBuyPreview {
            pay_method,
            passback_params,
            set_cookies,
        })
    }

    /// 创建求购单（APP 形态）。`pay_method` / `passback_params` 来自 [`Self::buy_order_preview`]。
    pub async fn create_buy_order(
        &self,
        cookie: &str,
        goods_id: i64,
        price_yuan: f64,
        num: i64,
        steamid: &str,
        pay_method: i64,
        passback_params: &str,
    ) -> Result<KitBuyOrderCreated, KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing buff cookie".into()));
        }
        if goods_id <= 0 {
            return Err(KitError::Protocol("missing goods_id".into()));
        }
        if price_yuan <= 0.0 {
            return Err(KitError::Protocol("price must be > 0".into()));
        }
        if steamid.trim().is_empty() {
            return Err(KitError::Protocol("missing steamid".into()));
        }
        if pay_method == 0 {
            return Err(KitError::Protocol(
                "missing pay_method（需先调用 buy_order_preview）".into(),
            ));
        }

        let mut body = serde_json::json!({
            "game": "csgo",
            "goods_id": goods_id.to_string(),
            "price": format!("{:.1}", price_yuan),
            "num": num,
            "allow_tradable_cooldown": false,
            "specific": [],
            "pay_method": pay_method.to_string(),
            "hide_non_epay": false,
            "steamid": steamid.to_string(),
            "free_pay": false,
        });
        // passback_params 某些支付方式为空，非空才带
        if !passback_params.is_empty() {
            if let Some(obj) = body.as_object_mut() {
                obj.insert(
                    "passback_params".to_string(),
                    Value::String(passback_params.to_string()),
                );
            }
        }

        let (text, set_cookies) =
            self.post_app_with_cookies("/api/market/buy_order/create", cookie, &body).await?;

        let v: Value = serde_json::from_str(&text).map_err(|_| {
            KitError::Protocol(format!(
                "buff create 响应非 JSON: {}",
                text.chars().take(300).collect::<String>()
            ))
        })?;

        if let Some(code) = v.get("code").and_then(Value::as_str) {
            if code != "OK" {
                let msg = v
                    .get("error")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("msg").and_then(Value::as_str))
                    .unwrap_or(code);
                let friendly = match msg {
                    "该支付方式暂不支持" => "BUFF 端支付方式不接受（pay_method 或账号授权有问题）",
                    "需要进行身份验证" => "BUFF Cookie 失效，需要重新登录",
                    "余额不足" => "BUFF 钱包余额不足",
                    other => other,
                };
                return Err(KitError::Rejected(format!("buff create 错误: {}", friendly)));
            }
        }

        let order_id = v
            .pointer("/data/id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if order_id.is_empty() {
            return Err(KitError::Protocol(format!(
                "create 成功但无订单 id: {}",
                text.chars().take(300).collect::<String>()
            )));
        }

        self.log(&format!("buff 求购下单成功 order_id={}", order_id));
        Ok(KitBuyOrderCreated {
            order_id,
            set_cookies,
        })
    }

    /// 开店（开启出售）：先取 csrf_token，再调 `change_state`。
    /// 注意：`state=0` 是 BUFF 的「开启」值，`auto_offline` 全关。
    pub async fn open_shop(&self, cookie: &str) -> Result<(), KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing buff cookie".into()));
        }

        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let info_url = format!(
            "{}/account/api/user/info/v2?meta_list=buy_order_state%2Coffline_buy_orders_once_supplied&_={}",
            BUFF_BASE, ts
        );

        let resp = self
            .client
            .get(&info_url)
            .header("Cookie", cookie)
            .header("User-Agent", WEB_UA)
            .send()
            .await
            .map_err(|e| KitError::Network(format!("buff 取 csrf 失败: {}", e)))?;
        let set_cookies = Self::collect_set_cookies(resp.headers());
        let csrf = set_cookies.get("csrf_token").cloned().unwrap_or_default();
        if csrf.is_empty() {
            return Err(KitError::Auth(
                "无法获取 CSRF Token（cookie 可能已失效）".into(),
            ));
        }

        let body = r#"{"state":"0","auto_offline":"0","auto_offline_hour":"","auto_offline_minute":""}"#;
        let text = self
            .client
            .post(format!("{}/api/market/user_store/change_state", BUFF_BASE))
            .header("Cookie", cookie)
            .header("Content-Type", "application/json")
            .header("X-CSRFToken", csrf)
            .header("X-Requested-With", "XMLHttpRequest")
            .header(
                "Referer",
                "https://buff.163.com/market/sell_order/on_sale?game=csgo&mode=2,5",
            )
            .header("User-Agent", WEB_UA)
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| KitError::Network(format!("buff 开店请求失败: {}", e)))?
            .text()
            .await
            .map_err(|e| KitError::Network(format!("buff 开店读取响应失败: {}", e)))?;

        if text.contains("\"error\"") {
            return Err(KitError::Rejected(format!(
                "buff 开店失败: {}",
                text.chars().take(200).collect::<String>()
            )));
        }
        self.log("buff 开店成功");
        Ok(())
    }

    /// 统一的 APP 形态 POST（JSON body），返回原始响应文本。
    async fn post_app(&self, path: &str, cookiebuff: &str, body: &Value) -> Result<String, KitError> {
        Ok(self.post_app_with_cookies(path, cookiebuff, body).await?.0)
    }

    /// 同 [`Self::post_app`]，额外带回响应的 Set-Cookie（上层决定是否更新本地 cookie）。
    async fn post_app_with_cookies(
        &self,
        path: &str,
        cookiebuff: &str,
        body: &Value,
    ) -> Result<(String, HashMap<String, String>), KitError> {
        let (app_cookie, app_headers) = kit_build_app_cookie_and_headers(cookiebuff);
        let url = format!("{}{}", BUFF_BASE, path);
        let mut req = self
            .client
            .post(&url)
            .header("Cookie", app_cookie)
            .header("Content-Type", "application/json; charset=utf-8");
        for (k, v) in &app_headers {
            req = req.header(k, v);
        }

        let resp = req
            .json(body)
            .send()
            .await
            .map_err(|e| KitError::Network(format!("buff {} 请求失败: {}", path, e)))?;
        let set_cookies = Self::collect_set_cookies(resp.headers());
        let text = resp
            .text()
            .await
            .map_err(|e| KitError::Network(format!("buff {} 读取响应失败: {}", path, e)))?;
        Ok((text, set_cookies))
    }

    fn check_code(data: &Value) -> Result<(), KitError> {
        match data.get("code").and_then(Value::as_str) {
            Some("OK") => Ok(()),
            Some(c) => Err(KitError::Rejected(format!("buff code={}", c))),
            None => Err(KitError::Protocol("buff 响应缺少 code".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_mapping() {
        assert_eq!(kit_gameid_to_buff_game(730), "csgo");
        assert_eq!(kit_gameid_to_buff_game(440), "tf2");
        assert_eq!(kit_gameid_to_buff_game(570), "dota2");
        assert_eq!(kit_gameid_to_buff_game(753), "steam");
        assert_eq!(kit_gameid_to_buff_game(9999), "csgo");
    }

    #[test]
    fn cookie_field_extraction() {
        let c = "session=abc123; Device-Id=dev-456; csrf_token=x";
        assert_eq!(kit_extract_cookie_field(c, "session").as_deref(), Some("abc123"));
        assert_eq!(kit_extract_cookie_field(c, "Device-Id").as_deref(), Some("dev-456"));
        assert_eq!(kit_extract_cookie_field(c, "missing"), None);
    }

    #[test]
    fn app_cookie_only_session_and_game() {
        let (cookie, headers) = kit_build_app_cookie_and_headers(
            "session=s1; Device-Id=d1; csrf_token=c1; Locale-Support=zh",
        );
        assert_eq!(cookie, "session=s1; game=csgo");
        assert!(!cookie.contains("csrf"), "APP 形态不能带 csrf");
        let ua = headers.iter().find(|(k, _)| k == "User-Agent").unwrap();
        assert!(ua.1.ends_with("d1"), "UA 末位应是 device-id");
        assert!(headers.iter().any(|(k, v)| k == "device-id" && v == "d1"));
    }

    #[test]
    fn app_cookie_falls_back_when_no_device_id() {
        let (cookie, headers) = kit_build_app_cookie_and_headers("session=s2");
        assert_eq!(cookie, "session=s2; game=csgo");
        let did = headers.iter().find(|(k, _)| k == "device-id").unwrap();
        assert_eq!(did.1, FALLBACK_DEVICE_ID);
    }

    #[test]
    fn income_is_floored_to_cent() {
        assert_eq!(kit_income_yuan(2.21), 2.15); // 2.21*0.975=2.15475 → floor 到分 2.15
        assert_eq!(kit_income_yuan(100.0), 97.5);
    }
}
