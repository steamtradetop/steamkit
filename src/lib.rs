//! steam-kit —— Steam 饰品交易的基础动作库（MIT）
//!
//! 只做「手」做的事：登录 / SDA、库存读取、上架 / 改价 / 撤单、
//! 自动发货 / 求购收货 / 报价确认、行情读取与最低价比价。
//!
//! 不做「脑」做的事：多账号编排、账号池 / 代理池调度、策略决策、
//! 中心同步、Web 平台、计费。那些属于使用方的决策层，各自实现。
//!
//! 依赖约束：本库只依赖公开 crate，禁止引入私有基础库；也不得反向依赖
//! 公开仓应用层或私有仓，否则两方都无法共用。

pub mod buff;
pub mod inventory;
pub mod login;
pub mod market;
pub mod trade;

/// 统一错误类型：所有动作的失败都收敛到这里，便于上层决策层区分处理。
#[derive(Debug, Clone)]
pub enum KitError {
    /// 网络 / 传输层失败（可重试）
    Network(String),
    /// 认证失败（凭据失效、需要重新登录）
    Auth(String),
    /// 协议解析失败或响应不符合预期
    Protocol(String),
    /// 平台明确拒绝（如钱包上限、物品不可交易），重试同一请求无意义
    Rejected(String),
    /// 平台不支持该动作
    Unsupported(String),
}

impl std::fmt::Display for KitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KitError::Network(e) => write!(f, "network: {e}"),
            KitError::Auth(e) => write!(f, "auth: {e}"),
            KitError::Protocol(e) => write!(f, "protocol: {e}"),
            KitError::Rejected(e) => write!(f, "rejected: {e}"),
            KitError::Unsupported(e) => write!(f, "unsupported: {e}"),
        }
    }
}

impl std::error::Error for KitError {}

pub type KitResult<T> = Result<T, KitError>;
