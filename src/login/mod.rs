//! steam-login: open-source Steam Cookie login algorithm.
//!
//! Logs in to Steam with username / password / SDA (shared_secret) and obtains a fresh Cookie.
//! Based on the public protocol implementation of steamguard-cli -- the login path is fully
//! open source so it can be audited.
//!
//! ## Public/private code sharing (key design)
//!
//! The login algorithm is pure logic and never touches any private framework. All private
//! coupling is abstracted into two traits:
//!
//! - [`KitAccountStore`]: credential read/write (password / SDA / cookie). The public repo only
//!   defines the trait; the private repo implements it against its own DB (SteamUserTrade).
//! - [`KitLogger`]: log output. The private repo plugs in its own logger implementation.
//!
//! Result: there is exactly **one copy of the login algorithm (this crate)**. The public
//! client uses it directly, and the private repo reuses the same algorithm by implementing
//! the traits and swapping in its own storage/logging. No duplicated code, no submodules.

mod flow;
mod proto;
mod sda;
mod totp;

pub use flow::{KitLoginError, KitLoginOutcome, KitSteamLogin};
pub use proto::*;
pub use sda::{kit_decrypt_sda, kit_encrypt_sda};
pub use totp::kit_generate_steam_code;
use async_trait::async_trait;
use serde_json::Value;

/// Account storage contract. Implemented by the private repo to connect the login
/// algorithm to its own database. The public repo does not know where or how data is
/// stored/synced; it only reads and writes through this interface.
#[async_trait]
pub trait KitAccountStore: Send + Sync {
    /// Load credentials by account name.
    /// Returns (steamid, password, base64 SDA, old cookie, row id).
    async fn load(&self, suser: &str) -> Result<KitAccountCredential, String>;

    /// Persist the new cookie / steamid after a successful login.
    /// `row_id` locates the row; `reason` is for audit trails.
    async fn save_cookie(
        &self,
        row_id: &str,
        new_cookie: &str,
        steamid: &str,
        reason: &str,
    ) -> Result<(), String>;
}

/// Account credentials (loaded from the storage layer, fed into the login algorithm).
#[derive(Debug, Clone)]
pub struct KitAccountCredential {
    pub row_id: String,
    pub steamid: String,
    pub password: String,
    /// SDA data (base64, contains shared_secret etc.), decoded by `kit_decrypt_sda`.
    pub sda: String,
    pub old_cookie: String,
}

/// KitLogger contract. The private repo plugs in its own logger; public clients can use
/// the built-in `KitPrintLogger`.
pub trait KitLogger: Send + Sync {
    fn log(&self, msg: &str);
}

/// Default logger for public clients (prints to stdout).
pub struct KitPrintLogger;
impl KitLogger for KitPrintLogger {
    fn log(&self, msg: &str) {
        println!("[steam-login] {}", msg);
    }
}

/// No-op logger (discards output).
pub struct KitNoopLogger;
impl KitLogger for KitNoopLogger {
    fn log(&self, _msg: &str) {}
}

/// Re-export of `Value` so private trait implementations can build audit fields.
pub type KitJsonValue = Value;
