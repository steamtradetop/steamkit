//! KitSteamGuardAccount - Steam 守卫账号
//!
//! 实现 Steam Desktop Authenticator 的核心功能
//! 包括生成二次验证码、获取确认列表、确认操作等
//!
//! 参考: Python steamauto/steampy/guard.py 和 confirmation.py

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use hmac::{Hmac, Mac};
use reqwest;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use std::time::{SystemTime, UNIX_EPOCH};

use super::confirmation::{KitConfirmation, KitConfirmationType};
use crate::{kit_normalize_proxy, KitError};

/// HMAC-SHA1 类型别名
type HmacSha1 = Hmac<Sha1>;

/// Steam 会话数据
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KitSessionData {
    pub steam_id: String,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
}

/// Steam 守卫账号
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KitSteamGuardAccount {
    /// 账号名
    pub account_name: String,
    /// Steam ID
    pub steam_id: String,
    /// 共享密钥（用于生成二次验证码）
    pub shared_secret: String,
    /// 身份密钥（用于确认操作）
    pub identity_secret: String,
    /// 设备 ID
    pub device_id: String,
    /// 会话数据
    pub session: Option<KitSessionData>,
    /// 完全注册标志
    pub fully_enrolled: bool,
    /// HTTP 客户端
    #[serde(skip)]
    pub client: Option<reqwest::Client>,
}

impl KitSteamGuardAccount {
    /// 创建新的 KitSteamGuardAccount
    pub fn new(account_name: String, shared_secret: String, identity_secret: String, steam_id: String) -> Self {
        let device_id = generate_device_id(&steam_id);
        Self {
            account_name,
            steam_id: steam_id.clone(),
            shared_secret,
            identity_secret,
            device_id,
            session: None,
            fully_enrolled: false,
            client: Some(reqwest::Client::new()),
        }
    }

    /// 给确认/守卫请求配代理。
    ///
    /// Steam 账号相关请求必须走账号自己的出口（同一账号多个出口会触发风控/429），
    /// 所以这里允许注入代理；传 `None` 保持直连。`socks5://` 会归一成 `socks5h://`，
    /// 避免在本地解析 DNS。
    pub fn with_proxy(mut self, proxy: Option<&str>) -> Result<Self, KitError> {
        let client = match proxy {
            None => reqwest::Client::new(),
            Some(url) => reqwest::Client::builder()
                .proxy(
                    reqwest::Proxy::all(kit_normalize_proxy(url))
                        .map_err(|e| KitError::Protocol(format!("代理地址非法: {e}")))?,
                )
                .build()
                .map_err(|e| KitError::Network(format!("HTTP 客户端初始化失败: {e}")))?,
        };
        self.client = Some(client);
        Ok(self)
    }

    /// 生成 Steam 守卫验证码（二次验证码）
    pub fn generate_steam_guard_code(&self) -> String {
        let timestamp = get_steam_time();
        generate_one_time_code(&self.shared_secret, timestamp)
    }

    /// 获取待确认列表
    pub async fn fetch_confirmations(&self, cookie: &str) -> Result<Vec<KitConfirmation>, String> {
        if self.identity_secret.is_empty() {
            return Err("identity_secret 为空".to_string());
        }

        let client = match &self.client {
            Some(c) => c,
            None => return Err("HTTP 客户端未初始化".to_string()),
        };

        let timestamp = get_steam_time();
        let confirmation_key = generate_confirmation_key(&self.identity_secret, "conf", timestamp);
        
        let params = [
            ("p", self.device_id.clone()),
            ("a", self.steam_id.clone()),
            ("k", confirmation_key),
            ("t", timestamp.to_string()),
            ("m", "android".to_string()),
            ("tag", "conf".to_string()),
        ];

        let url = "https://steamcommunity.com/mobileconf/getlist";
        let response = client
            .get(url)
            .query(&params)
            .header("X-Requested-With", "com.valvesoftware.android.steam.community")
            .header("Cookie", cookie)
            .header("User-Agent", "Mozilla/5.0 (Linux; Android 10; SM-G960U) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.120 Mobile Safari/537.36")
            .header("Accept", "text/javascript, text/html, application/xml, text/xml, */*")
            .header("Accept-Language", "en-US,en;q=0.9")
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await;

        match response {
            Ok(resp) => {
                let text = resp.text().await.unwrap_or_default();
                
                if text.contains("Steam Guard Mobile Authenticator is providing incorrect Steam Guard codes.") {
                    return Err("Invalid Steam Guard file".to_string());
                }

                match serde_json::from_str::<serde_json::Value>(&text) {
                    Ok(json) => {
                        let mut confirmations = Vec::new();
                        if let Some(conf_list) = json.get("conf").and_then(|v| v.as_array()) {
                            for conf in conf_list {
                                let data_confid = conf.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
                                let nonce = conf.get("nonce").and_then(|v| v.as_str()).unwrap_or_default().to_string();
                                let creator_id = conf.get("creator_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
                                
                                let conf_type = if creator_id.parse::<i64>().unwrap_or(0) > 0 {
                                    KitConfirmationType::Trade
                                } else {
                                    KitConfirmationType::MarketListing
                                };
                                
                                confirmations.push(KitConfirmation {
                                    id: data_confid,
                                    key: nonce,
                                    conf_type,
                                    creation_time: timestamp,
                                    cancel: "0".to_string(),
                                    accept: "1".to_string(),
                                    icon: None,
                                    multi: None,
                                    sender: None,
                                    sender_id: Some(creator_id),
                                });
                            }
                        }
                        Ok(confirmations)
                    }
                    Err(e) => Err(format!("解析确认列表失败: {}", e)),
                }
            }
            Err(e) => Err(format!("请求失败: {}", e)),
        }
    }

    /// 确认单个确认项
    pub async fn send_confirmation(&self, confirmation: &KitConfirmation, cookie: &str) -> Result<serde_json::Value, String> {
        let client = match &self.client {
            Some(c) => c,
            None => return Err("HTTP 客户端未初始化".to_string()),
        };

        let timestamp = get_steam_time();
        let confirmation_key = generate_confirmation_key(&self.identity_secret, "allow", timestamp);
        
        let params = [
            ("op", "allow".to_string()),
            ("p", self.device_id.clone()),
            ("a", self.steam_id.clone()),
            ("k", confirmation_key),
            ("t", timestamp.to_string()),
            ("m", "android".to_string()),
            ("tag", "allow".to_string()),
            ("cid", confirmation.id.clone()),
            ("ck", confirmation.key.clone()),
        ];

        let url = "https://steamcommunity.com/mobileconf/ajaxop";
        let response = client
            .get(url)
            .query(&params)
            .header("X-Requested-With", "XMLHttpRequest")
            .header("Cookie", cookie)
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await;

        match response {
            Ok(resp) => {
                let text = resp.text().await.unwrap_or_default();
                match serde_json::from_str(&text) {
                    Ok(json) => Ok(json),
                    Err(e) => Err(format!("解析响应失败: {}", e)),
                }
            }
            Err(e) => Err(format!("请求失败: {}", e)),
        }
    }

    /// 批量确认
    pub async fn accept_multiple_confirmations(&self, confirmations: &[KitConfirmation], cookie: &str) -> Result<bool, String> {
        if confirmations.is_empty() {
            return Ok(true);
        }

        for confirmation in confirmations {
            match self.send_confirmation(confirmation, cookie).await {
                Ok(_) => {
                    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                }
                Err(e) => {
                    return Err(format!("确认失败: {}", e));
                }
            }
        }

        Ok(true)
    }

    /// 获取确认项详情
    /// 返回详情页面 HTML，用于提取 asset_id 或 trade_offer_id
    pub async fn fetch_confirmation_details(&self, confirmation: &KitConfirmation, cookie: &str) -> Result<String, String> {
        let client = match &self.client {
            Some(c) => c,
            None => return Err("HTTP 客户端未初始化".to_string()),
        };

        let timestamp = get_steam_time();
        let tag = format!("details{}", confirmation.id);
        let confirmation_key = generate_confirmation_key(&self.identity_secret, &tag, timestamp);

        let params = [
            ("p", self.device_id.clone()),
            ("a", self.steam_id.clone()),
            ("k", confirmation_key),
            ("t", timestamp.to_string()),
            ("m", "android".to_string()),
            ("tag", tag),
        ];

        let url = format!("https://steamcommunity.com/mobileconf/details/{}", confirmation.id);
        let response = client
            .get(&url)
            .query(&params)
            .header("X-Requested-With", "com.valvesoftware.android.steam.community")
            .header("Cookie", cookie)
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await;

        match response {
            Ok(resp) => {
                let text = resp.text().await.unwrap_or_default();
                // 从 JSON 响应中提取 html 字段
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                    Ok(json.get("html").and_then(|v| v.as_str()).unwrap_or("").to_string())
                } else {
                    Ok(text)
                }
            }
            Err(e) => Err(format!("请求失败: {}", e)),
        }
    }

    /// 从确认详情 HTML 中提取 asset_id（市场上架）
    /// 参考 steamauto: _get_confirmation_sell_listing_id
    pub fn kit_extract_asset_id_from_details(html: &str) -> Option<String> {
        // 查找 confiteminfo 后面的 JSON
        // 格式: 'confiteminfo', {"id":"xxxxxxxx"}, UserYou
        if let Some(start) = html.find("'confiteminfo', ") {
            let rest = &html[start + 16..];
            if let Some(end) = rest.find(", UserYou") {
                let json_str = rest[..end].replace("\n", "");
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&json_str) {
                    return json.get("id").and_then(|v| v.as_str()).map(|s| s.to_string());
                }
            }
        }
        None
    }

}

/// 获取 Steam 服务器时间
pub async fn kit_get_steam_server_time() -> Result<i64, String> {
    let client = reqwest::Client::new();
    let url = "https://api.steampowered.com/ITwoFactorService/QueryTime/v1/";
    
    match client.post(url).timeout(std::time::Duration::from_secs(20)).send().await {
        Ok(resp) => {
            let text = resp.text().await.unwrap_or_default();
            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(json) => {
                    if let Some(server_time) = json
                        .get("response")
                        .and_then(|v| v.get("server_time"))
                        .and_then(|v| v.as_i64())
                    {
                        Ok(server_time)
                    } else {
                        Err("无法获取服务器时间".to_string())
                    }
                }
                Err(e) => Err(format!("解析响应失败: {}", e)),
            }
        }
        Err(e) => Err(format!("请求失败: {}", e)),
    }
}

/// 获取当前 Steam 时间（带偏移）
fn get_steam_time() -> i64 {
    // 简化实现，直接使用系统时间
    // 实际应该计算与 Steam 服务器的时间偏移
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// 生成一次性验证码（二次验证码）
fn generate_one_time_code(shared_secret: &str, timestamp: i64) -> String {
    let decoded_secret = match BASE64.decode(shared_secret) {
        Ok(s) => s,
        Err(_) => return String::new(),
    };

    let time_buffer = ((timestamp / 30) as u64).to_be_bytes();
    
    let mut mac = HmacSha1::new_from_slice(&decoded_secret).expect("HMAC can take key of any size");
    mac.update(&time_buffer);
    let result = mac.finalize();
    let hash = result.into_bytes();

    let begin = (hash[19] & 0xf) as usize;
    let full_code = u32::from_be_bytes([hash[begin], hash[begin + 1], hash[begin + 2], hash[begin + 3]]) & 0x7fffffff;

    let chars: Vec<char> = "23456789BCDFGHJKMNPQRTVWXY".chars().collect();
    let mut code = String::new();
    let mut full_code = full_code;

    for _ in 0..5 {
        let i = (full_code % chars.len() as u32) as usize;
        code.push(chars[i]);
        full_code /= chars.len() as u32;
    }

    code
}

/// 生成确认密钥
fn generate_confirmation_key(identity_secret: &str, tag: &str, timestamp: i64) -> String {
    let decoded_secret = match BASE64.decode(identity_secret) {
        Ok(s) => s,
        Err(_) => return String::new(),
    };

    let mut buffer = timestamp.to_be_bytes().to_vec();
    buffer.extend_from_slice(tag.as_bytes());

    let mut mac = HmacSha1::new_from_slice(&decoded_secret).expect("HMAC can take key of any size");
    mac.update(&buffer);
    let result = mac.finalize();
    let hash = result.into_bytes();

    BASE64.encode(&hash)
}

/// 生成设备 ID
fn generate_device_id(steam_id: &str) -> String {
    use sha1::{Digest, Sha1};
    
    let mut hasher = Sha1::new();
    hasher.update(steam_id.as_bytes());
    let hexed_steam_id = format!("{:x}", hasher.finalize());

    format!(
        "android:{}-{}-{}-{}-{}",
        &hexed_steam_id[0..8],
        &hexed_steam_id[8..12],
        &hexed_steam_id[12..16],
        &hexed_steam_id[16..20],
        &hexed_steam_id[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHARED: &str = "cnOgv/KdpLoP6Nbh0GMkXkPXALQ=";
    const IDENTITY: &str = "YJdvKxD+T3cNSS5wRqQBQZQ8X3E=";

    #[test]
    fn with_proxy_accepts_none_socks5_and_rejects_garbage() {
        let acc = || {
            KitSteamGuardAccount::new(
                "user".into(),
                SHARED.into(),
                IDENTITY.into(),
                "76561198000000000".into(),
            )
        };
        // 直连（None）与常规代理都应当能建出客户端；代理地址非法要在构造期报错，
        // 不要等到发请求才暴露。
        assert!(acc().with_proxy(None).is_ok());
        assert!(acc().with_proxy(Some("socks5://127.0.0.1:1080")).is_ok());
        assert!(acc().with_proxy(Some("http://127.0.0.1:7890")).is_ok());
        assert!(acc().with_proxy(Some("not a url")).is_err());
    }

    #[test]
    fn one_time_code_is_five_alphabet_chars_and_stable_in_slice() {
        let a = generate_one_time_code(SHARED, 1_700_000_000);
        let b = generate_one_time_code(SHARED, 1_700_000_001);
        assert_eq!(a, b, "同一 30s 时间片内应稳定");
        assert_eq!(a.len(), 5);
        assert!(a.chars().all(|c| "23456789BCDFGHJKMNPQRTVWXY".contains(c)));
    }

    #[test]
    fn one_time_code_changes_across_slices() {
        assert_ne!(
            generate_one_time_code(SHARED, 1_700_000_000),
            generate_one_time_code(SHARED, 1_700_000_030)
        );
    }

    #[test]
    fn confirmation_key_is_stable_and_tag_sensitive() {
        let k1 = generate_confirmation_key(IDENTITY, "conf", 1_700_000_000);
        let k2 = generate_confirmation_key(IDENTITY, "conf", 1_700_000_000);
        let k3 = generate_confirmation_key(IDENTITY, "market", 1_700_000_000);
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert!(!k1.is_empty());
    }

    #[test]
    fn device_id_shape() {
        let d = generate_device_id("76561198000000000");
        assert!(d.starts_with("android:"));
        assert_eq!(d.len(), "android:".len() + 36);
    }

    #[test]
    fn invalid_base64_yields_empty() {
        assert_eq!(generate_one_time_code("!!!", 1_700_000_000), "");
        assert_eq!(generate_confirmation_key("!!!", "conf", 1_700_000_000), "");
    }
}
