//! 行情读取与比价动作。
//!
//! 负责：读取 Steam 盘口与 BUFF 在售/求购价、解析成统一结构、给出最低价与跨平台比价。
//! 不负责：利润率计算、分层判定、冷却、定价口径——那些是策略层（闭源）。

// 待从私有仓 pro_steam/crates/steam/src/scansteam、buffscan 裁剪进来。
