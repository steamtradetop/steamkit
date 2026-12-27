//! 在售 / 求购订单扫描 + 钱包余额（Steam 市场登录态）。
//!
//! 混合取数口径（与既有生产一致）：
//! 1. 优先 `/market/actions` 全量翻页（`QueryMyListings` / `QueryMyBuyOrders`）
//! 2. 首页遇到 429（端点/出口 IP 惩罚）时 fallback 到 SSR 市场页，只能取前 50 条 + 总数；
//!    此时 `incomplete = true`，上层据此跳过「没出现的挂单就是被下架了」这类推断，避免误删。
//!
//! 钱包余额从 `/market/buyorders` SSR 页的 `CurrentUserWalletDetails` 取；
//! `balance` 字段缺失时报错而不是返回 0（防止把 0 写进快照盖掉真实余额）。

use serde_json::Value;

use super::actions::{self, kit_extract_page, kit_price_cents};
use super::KitMarketClient;
use crate::KitError;

/// 一条在售挂单。
#[derive(Debug, Clone, Default)]
pub struct KitSellOrder {
    pub listingid: String,
    pub assetid: String,
    pub hashname: String,
    /// 金额（分）
    pub price_fen: i64,
    /// 未拥有 id（租赁/待结算等场景用，普通挂单为空）
    pub unownid: String,
}

/// 一次在售扫描结果。
#[derive(Debug, Clone, Default)]
pub struct KitSellOrderScan {
    pub orders: Vec<KitSellOrder>,
    pub total: i64,
    /// SSR fallback 只取到前 50 条时为 true
    pub incomplete: bool,
}

/// 一条求购单。
#[derive(Debug, Clone, Default)]
pub struct KitBuyOrder {
    pub orderid: String,
    pub hashname: String,
    /// 下单价（分）
    pub buyval_fen: i64,
    /// 下单数量
    pub num: i64,
    /// 剩余数量
    pub newnum: i64,
}

/// 一次求购扫描结果。
#[derive(Debug, Clone, Default)]
pub struct KitBuyOrderScan {
    pub orders: Vec<KitBuyOrder>,
    pub incomplete: bool,
}

/// 钱包余额（分）。
#[derive(Debug, Clone, Default)]
pub struct KitWalletInfo {
    pub balance_fen: i64,
    pub delayed_fen: i64,
}

fn is_limited(e: &KitError) -> bool {
    e.to_string().contains("429") || e.to_string().contains("503")
}

fn count_of(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// `rgItems` 单条 → 在售挂单（`kit_query_action` 与 SSR 结构一致，共用）。
pub fn kit_map_listing_item(item: &Value) -> Option<KitSellOrder> {
    let listing = item.get("listing")?;
    let listingid = listing
        .get("listingid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if listingid.is_empty() {
        return None;
    }
    let asset = listing.get("asset");
    let description = item.get("description");

    let assetid = asset
        .and_then(|a| a.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let unownid = asset
        .and_then(|a| a.get("unowned_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let hashname = description
        .and_then(|d| d.get("market_hash_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    // 价格：converted_price（钱包币种）优先，回退 price
    let converted = kit_price_cents(listing.get("converted_price"));
    let price_fen = if converted > 0 {
        converted
    } else {
        kit_price_cents(listing.get("price"))
    };

    Some(KitSellOrder {
        listingid,
        assetid,
        hashname,
        price_fen,
        unownid,
    })
}

/// `rgItems` 单条 → 求购单（两处结构一致，共用）。
pub fn kit_map_buy_order(item: &Value) -> Option<KitBuyOrder> {
    let order = item.get("order")?;
    let orderid = order
        .get("buy_orderid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if orderid.is_empty() {
        return None;
    }
    Some(KitBuyOrder {
        orderid,
        hashname: order
            .get("hash_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        buyval_fen: kit_price_cents(order.get("price")),
        num: count_of(order.get("quantity")),
        newnum: count_of(order.get("quantity_remaining")),
    })
}

impl KitMarketClient {
    fn market_log(&self, msg: &str) {
        self.log(msg);
    }

    /// 在售挂单全量扫描（最多 100 页 × 50 条；首页 429 时 SSR fallback 前 50 条）。
    pub async fn fetch_sell_orders(&self, cookie: &str) -> Result<KitSellOrderScan, KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing cookie".into()));
        }

        let mut orders: Vec<KitSellOrder> = Vec::new();
        let mut start: i64 = 0;
        let mut total: i64 = 0;

        for page in 0..100u32 {
            let qp = vec![
                Value::Number(start.into()),
                Value::Number(50.into()),
                serde_json::json!({"bGetAllData": true, "category": "active"}),
            ];

            let data = match actions::kit_query_action(&self.client, cookie, "QueryMyListings", &qp).await {
                Ok(d) => d,
                Err(e) if is_limited(&e) && page == 0 && orders.is_empty() => {
                    self.market_log("QueryMyListings 429(端点惩罚), fallback SSR activelistings");
                    return self.fetch_sell_orders_ssr(cookie).await;
                }
                Err(e) => return Err(e),
            };

            let (items, ctotal, more) = kit_extract_page(&data, orders.len());
            total = ctotal;
            self.market_log(&format!(
                "QueryMyListings start={} 返回{}条 cTotal={}",
                start,
                items.len(),
                total
            ));

            for item in &items {
                if let Some(o) = kit_map_listing_item(item) {
                    orders.push(o);
                }
            }

            if !(more && !items.is_empty()) {
                break;
            }
            start += 50;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }

        self.market_log(&format!(
            "在售扫描完成 {} 条 (cTotal={})",
            orders.len(),
            total
        ));
        Ok(KitSellOrderScan {
            orders,
            total,
            incomplete: false,
        })
    }

    /// SSR fallback：只能取前 50 条；`cTotal` 大于取到条数时 `incomplete=true`。
    async fn fetch_sell_orders_ssr(&self, cookie: &str) -> Result<KitSellOrderScan, KitError> {
        let data = actions::kit_fetch_ssr_query(
            &self.client,
            cookie,
            "activelistings",
            "listings",
            Some("active"),
            Some(true),
            None,
        )
        .await?;

        let (items, total, _more) = kit_extract_page(&data, 0);
        let orders: Vec<KitSellOrder> = items.iter().filter_map(kit_map_listing_item).collect();
        let incomplete = (total as usize) > orders.len();
        if incomplete {
            self.market_log(&format!(
                "SSR仅取前{}条 cTotal={} 数据不完整: 上层将跳过下架推断",
                orders.len(),
                total
            ));
        }
        Ok(KitSellOrderScan {
            orders,
            total,
            incomplete,
        })
    }

    /// 求购单全量扫描（最多 40 页 × 50 条；首页 429 时 SSR fallback 前 50 条）。
    pub async fn fetch_buy_orders(&self, cookie: &str) -> Result<KitBuyOrderScan, KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing cookie".into()));
        }

        let mut orders: Vec<KitBuyOrder> = Vec::new();
        let mut start: i64 = 0;

        for page in 0..40u32 {
            let qp = vec![
                Value::Number(start.into()),
                Value::Number(50.into()),
                Value::Bool(true),
            ];

            let data = match actions::kit_query_action(&self.client, cookie, "QueryMyBuyOrders", &qp).await
            {
                Ok(d) => d,
                Err(e) if is_limited(&e) && page == 0 && orders.is_empty() => {
                    self.market_log("QueryMyBuyOrders 429(端点惩罚), fallback SSR buyorders");
                    let d = actions::kit_fetch_ssr_query(
                        &self.client,
                        cookie,
                        "buyorders",
                        "buyorders",
                        None,
                        None,
                        Some(false),
                    )
                    .await?;
                    let (items, total, _more) = kit_extract_page(&d, 0);
                    let o: Vec<KitBuyOrder> = items.iter().filter_map(kit_map_buy_order).collect();
                    let incomplete = (total as usize) > o.len();
                    if incomplete {
                        self.market_log(&format!(
                            "SSR仅取前{}条 cTotal={} 数据不完整: 上层将跳过删除",
                            o.len(),
                            total
                        ));
                    }
                    return Ok(KitBuyOrderScan {
                        orders: o,
                        incomplete,
                    });
                }
                Err(e) => return Err(e),
            };

            let (items, _total, more) = kit_extract_page(&data, orders.len());
            self.market_log(&format!(
                "QueryMyBuyOrders start={} 返回{}条",
                start,
                items.len()
            ));

            for item in &items {
                if let Some(o) = kit_map_buy_order(item) {
                    orders.push(o);
                }
            }

            if !(more && !items.is_empty()) {
                break;
            }
            start += 50;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }

        self.market_log(&format!("求购扫描完成 {} 条", orders.len()));
        Ok(KitBuyOrderScan {
            orders,
            incomplete: false,
        })
    }

    /// 钱包余额（分）。`balance` 字段缺失时报错，避免把 0 写进快照盖掉真实余额。
    pub async fn fetch_wallet(&self, cookie: &str) -> Result<KitWalletInfo, KitError> {
        if cookie.trim().is_empty() {
            return Err(KitError::Auth("missing cookie".into()));
        }

        let data = actions::kit_fetch_ssr_query(
            &self.client,
            cookie,
            "buyorders",
            "CurrentUserWalletDetails",
            None,
            None,
            None,
        )
        .await?;

        if data.get("balance").is_none() {
            return Err(KitError::Protocol(
                "SSR解析失败: balance 字段缺失，跳过快照防止盖 0".into(),
            ));
        }

        Ok(KitWalletInfo {
            balance_fen: kit_price_cents(data.get("balance")),
            delayed_fen: kit_price_cents(data.get("delayed_balance")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn map_listing_prefers_converted_price() {
        let item = json!({
            "listing": {
                "listingid": "L1",
                "converted_price": "340",
                "price": "300",
                "asset": { "id": "A1", "unowned_id": "U1" }
            },
            "description": { "market_hash_name": "AK-47 | Test" }
        });
        let o = kit_map_listing_item(&item).unwrap();
        assert_eq!(o.listingid, "L1");
        assert_eq!(o.assetid, "A1");
        assert_eq!(o.price_fen, 340);
        assert_eq!(o.hashname, "AK-47 | Test");
    }

    #[test]
    fn map_listing_falls_back_to_price() {
        let item = json!({
            "listing": { "listingid": "L2", "price": 299, "asset": { "id": "A2" } },
            "description": { "market_hash_name": "X" }
        });
        assert_eq!(kit_map_listing_item(&item).unwrap().price_fen, 299);
    }

    #[test]
    fn map_listing_requires_listingid() {
        let item = json!({ "listing": { "price": 100 } });
        assert!(kit_map_listing_item(&item).is_none());
    }

    #[test]
    fn map_buy_order_fields() {
        let item = json!({
            "order": {
                "buy_orderid": "B1",
                "hash_name": "Case",
                "price": "199",
                "quantity": "3",
                "quantity_remaining": 2
            }
        });
        let o = kit_map_buy_order(&item).unwrap();
        assert_eq!(o.orderid, "B1");
        assert_eq!(o.buyval_fen, 199);
        assert_eq!(o.num, 3);
        assert_eq!(o.newnum, 2);
    }

    #[test]
    fn map_buy_order_requires_id() {
        assert!(kit_map_buy_order(&json!({ "order": { "hash_name": "x" } })).is_none());
    }
}
