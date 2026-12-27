//! 交易动作：上架 / 改价 / 撤单 / 发货 / 收货 / 报价确认。
//!
//! 负责：构造请求、发送、解析结果。
//! 不负责：对谁发货、是否允许、限额、风控——那些是决策层，必须由使用方各自实现。
//!
//! 特别注意：报价与发货类动作在本库中只提供「怎么发」，不内置任何「发给谁」的判断。

// 待从私有仓 pro_steam/crates/steam 的 ssellup / buffchange / buffcancel /
// steamtran / steamaccept / bufftradeconfirm 等动作裁剪进来。
