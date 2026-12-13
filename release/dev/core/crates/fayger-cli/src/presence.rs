//! 去中心化免注册在场协议（`/.well-known/ifay-presence/*`）、渠道隔离临时身份（`chn_<base32>`）
//! 与多渠道 `OR` 溯源联系人账本（`fayger-presence-state/1.0`）。
//!
//! 严格对齐 `@ifay/fayid`（`deriveChannelFacet`）与 `@ifay/faying-protocol`（`ChannelPresenceClient` /
//! `PlatformPresenceDirectory` / `ChannelPeerLedger`）字节级协议规范：
//! 1. **`HKDF-SHA256` 字节级互通派生**：`salt = "channel:<norm_platform>:<epoch_nonce_hex>"`，
//!    `info = "ifay.fayid.channel-facet.v1|<norm_owner>"` -> 32B Ed25519 种子 -> 公钥 SHA-256 的
//!    无填充小写 RFC 4648 Base32 即自证 `chn_<52-base32>`；
//! 2. **严格一平台一面相（1-Platform-1-Facet）与零根身份泄露**：全链路拦截任何包含明文 `hid_` 或
//!    `ifay_` 的外发/入站报文（`ROOT_ID_LEAKAGE_FORBIDDEN`）；
//! 3. **两档下线（`HIDE` / `SEVER`）与主权单边熔断**：即使第三方平台 503 宕机或拒绝下线请求，`SEVER`
//!    仍在本机无条件覆写清零并销毁该渠道 `chn_` 子密钥（仅留非机密墓碑），并即时切断仅依赖该渠道的联系人；
//! 4. **多渠道 `OR` 可达性与关系升级（`Promote`）**：支持跨多平台建联（任一渠道活跃即可达）与一键升级至
//!    `direct:trusted` 独立熟人直连通道，确保清退嘈杂平台后重要联系人不断联。

use crate::ego_package::{encode_hex, jcs_canonicalize};
use crate::error::CliError;
use crate::wallet::{
    encode_base32_lower_nopad, fresh_entropy_32, load_or_init_master_seed_32,
    resolve_or_derive_default_ifay_id, seal_presence_seed_32, unix_now_secs,
    unseal_presence_seed_32,
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};
use std::path::Path;
use std::time::Duration;

/// 本地持久化在场与渠道账本状态 schema 版本。
pub const PRESENCE_STATE_SCHEMA_VERSION: &str = "fayger-presence-state/1.0";

/// `chn_` 渠道面相固定前缀。
pub const CHANNEL_FACET_PREFIX: &str = "chn_";

/// `chn_` `HKDF-SHA256` 域分隔标签（与 `@ifay/fayid` 完全一致）。
pub const CHANNEL_FACET_DOMAIN: &str = "ifay.fayid.channel-facet.v1";

/// 默认渠道租约 TTL（24 小时，秒）。
pub const CHANNEL_FACET_DEFAULT_TTL_SEC: u64 = 86_400;

/// 熟人直连升级专用隔离渠道作用域标识。
pub const DIRECT_TRUSTED_PLATFORM_ID: &str = "direct:trusted";

/// 标准免注册在场协议版本。
pub const PRESENCE_PROTOCOL_VERSION: &str = "1.0";

/// 标准免注册在场协议签名域（与 `@ifay/faying-protocol` 完全一致）。
pub const PRESENCE_DOMAIN: &str = "ifay.faying.channel-presence.v1";

/// 标准开放端点前缀。
pub const PRESENCE_WELL_KNOWN_PREFIX: &str = "/.well-known/ifay-presence";

/// 默认指向本机 `faygerd` 内置开放沙箱目录的目标标记。
pub const LOCAL_SANDBOX_TARGET: &str = "local-sandbox";

const PRESENCE_STATE_FILENAME: &str = "presence_state.json";
const MAX_DIRECTORY_TTL_SEC: u64 = 86_400 * 7;

/// 渠道会话在场状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ChannelSessionStatus {
    /// 已在目标平台公开挂牌在线。
    Online,
    /// 已从平台目录撤牌隐身，但保留本地 `chn_` 密钥与既有联系人连接。
    Hidden,
    /// 熟人直连专用隔离面相（不公开挂牌于第三方大厅，仅供 `Promote` 升级联系人通讯）。
    DirectTrusted,
}

impl ChannelSessionStatus {
    /// 稳定大写状态字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Online => "ONLINE",
            Self::Hidden => "HIDDEN",
            Self::DirectTrusted => "DIRECT_TRUSTED",
        }
    }
}

/// 分档下线模式（`HIDE` 隐身撤牌 / `SEVER` 清退销钥断联）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CheckoutMode {
    /// 仅从平台撤下公开名片，保留 `chn_` 子密钥与该渠道已建联联系人。
    Hide,
    /// 尝试通知下线后，无条件在本地销毁 `chn_` 子密钥并切断该渠道全部链接。
    Sever,
}

impl CheckoutMode {
    /// 解析大小写不敏感的 `hide` / `sever`。
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "HIDE" => Ok(Self::Hide),
            "SEVER" => Ok(Self::Sever),
            other => Err(CliError::Usage(format!(
                "INVALID_CHECKOUT_MODE: expected 'hide' or 'sever', got '{other}'"
            ))),
        }
    }

    /// 返回协议报文标准大写字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hide => "HIDE",
            Self::Sever => "SEVER",
        }
    }
}

/// 公开挂牌的脱敏渠道名片（严禁包含 `hid_` 或 `ifay_`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceProfileCard {
    /// 公开展示头衔或角色描述。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    /// 技能或主题标签列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// 可选补充简介。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// 对外公开展示的活跃渠道面相视图（绝不包含主种子或子密钥）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveChannelFacetView {
    /// 所属本地 `iFay` / `coFay` 标识（仅在本机管理视图可见，永不外发至第三方平台）。
    pub owner_fay_id: String,
    /// 规范化平台标识（如 `org_zhipin-sandbox`）。
    pub platform_id: String,
    /// 自证临时渠道身份（`chn_<52-base32>`）。
    pub channel_id: String,
    /// 渠道专属 Ed25519 公钥（64 十六进制字符）。
    pub channel_public_key_hex: String,
    /// 当前会话状态（`ONLINE` / `HIDDEN` / `DIRECT_TRUSTED`）。
    pub status: ChannelSessionStatus,
    /// 目标目录地址（`"local-sandbox"` 或 `"http://host:port"`）。
    pub target_url: String,
    /// 公开渠道名片。
    pub profile_card: PresenceProfileCard,
    /// 派生签发时间（Unix 秒）。
    pub issued_at_sec: u64,
    /// 租约到期时间（Unix 秒）。
    pub expires_at_sec: u64,
    /// 零原始根身份外露静态自检通过标记。
    pub zero_root_id_leak_verified: bool,
}

/// 已销毁 `chn_` 面相的非机密墓碑记录（子种子已在内存清零并从磁盘彻底抹除）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BurnedFacetRecord {
    /// 已永久作废的 `chn_<base32>` 标识。
    pub channel_id: String,
    /// 曾绑定的平台标识。
    pub platform_id: String,
    /// 本地所属 `Fay` 标识。
    pub owner_fay_id: String,
    /// 销毁时间戳（Unix 秒）。
    pub burned_at_sec: u64,
    /// 销毁原因说明。
    pub reason: String,
}

/// 联系人单条渠道链接状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PeerLinkStatus {
    /// 渠道链接处于活跃状态。
    Active,
    /// 渠道已被单边熔断清退。
    Severed,
}

/// 联系人单条渠道溯源链接记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerChannelLink {
    /// 该链接绑定的本机 `chn_<base32>` 面相。
    pub channel_id: String,
    /// 渠道所属平台或 `direct:trusted`。
    pub platform_id: String,
    /// 本地所属 `Fay` 标识。
    pub owner_fay_id: String,
    /// 会话授权单号（`mnd_chn_<12-hex>`）。
    pub session_mandate_id: String,
    /// 建联时间（Unix 秒）。
    pub established_at_sec: u64,
    /// 链接状态（`ACTIVE` / `SEVERED`）。
    pub status: PeerLinkStatus,
    /// 若已断联，记录断联时间（Unix 秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severed_at_sec: Option<u64>,
    /// 若已断联，记录断联原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sever_reason: Option<String>,
    /// 若经 `Promote` 升级而来，记录源临时渠道 `chn_<base32>`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_from_channel_id: Option<String>,
}

/// 多渠道 `OR` 聚合后的单个外部联系人视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerContactView {
    /// 外部联系人标识（如 `peer_alice_recruiter` 或对端 `chn_...`）。
    pub peer_id: String,
    /// 多渠道 `OR` 实时可达性（至少存在 1 条未销毁且 `ACTIVE` 的渠道链接时为 `true`）。
    pub reachable: bool,
    /// 当前仍保持活跃的平台/直连渠道标签列表。
    pub active_platforms: Vec<String>,
    /// 历史与当前全部渠道链接明细。
    pub links: Vec<PeerChannelLink>,
}

/// 内置开放沙箱目录中的单条在线挂牌记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryListingRecord {
    /// 自证渠道标识（`chn_<base32>`）。
    #[serde(rename = "channelId")]
    pub channel_id: String,
    /// 渠道 Ed25519 公钥（64 hex）。
    #[serde(rename = "channelPublicKeyHex")]
    pub channel_public_key_hex: String,
    /// 挂牌目标平台标识。
    #[serde(rename = "platformId")]
    pub platform_id: String,
    /// 公开名片。
    #[serde(rename = "profileCard")]
    pub profile_card: Value,
    /// 可选联络端点。
    #[serde(rename = "contactEndpoint")]
    pub contact_endpoint: Option<String>,
    /// 上线时间（Unix 秒）。
    #[serde(rename = "checkedInAtSec")]
    pub checked_in_at_sec: u64,
    /// 租约到期时间（Unix 秒）。
    #[serde(rename = "expiresAtSec")]
    pub expires_at_sec: u64,
}

/// 免注册上线（`Check-In`）执行回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceCheckInReceipt {
    /// 所属本地 `Fay` 标识。
    pub owner_fay_id: String,
    /// 规范化平台标识。
    pub platform_id: String,
    /// 派生或复用的 `chn_<base32>` 标识。
    pub channel_id: String,
    /// 渠道公钥（64 hex）。
    pub channel_public_key_hex: String,
    /// 在线状态（`"ONLINE"`）。
    pub status: ChannelSessionStatus,
    /// 目标目录地址。
    pub target_url: String,
    /// 租约到期时间（Unix 秒）。
    pub expires_at_sec: u64,
    /// 零原始 `hid_` / `ifay_` 外露核验通过。
    pub zero_root_id_leak_verified: bool,
}

/// 租约续期（`Renew`）执行回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceRenewReceipt {
    /// 平台标识。
    pub platform_id: String,
    /// 渠道标识。
    pub channel_id: String,
    /// 新到期时间（Unix 秒）。
    pub expires_at_sec: u64,
    /// 状态（`"ONLINE"`）。
    pub status: String,
}

/// 单次渠道熔断影响的联系人统计摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeverChannelReport {
    /// 被销毁的 `chn_<base32>`。
    pub channel_id: String,
    /// 本次被标记为 `SEVERED` 的链接数量。
    pub severed_links_count: usize,
    /// 因失去唯一渠道而彻底断联的联系人列表。
    pub disconnected_peers: Vec<String>,
    /// 因拥有其他平台渠道或已升级 `direct:trusted` 而保持可达的联系人列表。
    pub still_reachable_peers: Vec<String>,
}

/// 分档下线（`HIDE` / `SEVER`）执行回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceCheckOutReceipt {
    /// 平台标识。
    pub platform_id: String,
    /// 渠道标识。
    pub channel_id: String,
    /// 下线模式（`HIDE` 或 `SEVER`）。
    pub mode: CheckoutMode,
    /// 远端或沙箱目录是否成功确认撤牌。
    pub remote_checkout_ack: bool,
    /// 若远端 503 宕机或不可达，记录远端错误信息（不影响本地 `SEVER` 立即生效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_error: Option<String>,
    /// 本地 `chn_` 私钥种子是否已被清零销毁。
    pub local_key_destroyed: bool,
    /// `SEVER` 模式下的联系人断联与多渠道留存统计。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sever_report: Option<SeverChannelReport>,
}

/// 关系升级（`Promote`）回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotePeerReceipt {
    /// 联系人标识。
    pub peer_id: String,
    /// 源临时平台标识。
    pub from_platform_id: String,
    /// 源临时渠道 `chn_<base32>`。
    pub from_channel_id: String,
    /// 升级后的独立熟人直连平台标识（固定 `"direct:trusted"`）。
    pub target_platform_id: String,
    /// 升级后绑定的独立直连 `chn_<base32>`。
    pub direct_channel_id: String,
    /// 升级后联系人可达状态。
    pub reachable: bool,
}

/// 沙箱 503 宕机模拟开关回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxOutageToggleReceipt {
    /// 当前是否开启第三方平台 503 宕机模拟。
    pub simulate_503: bool,
}

/// `fayger presence status` 与 `GET /api/v1/presence/status` 全局快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceStatusSnapshot {
    /// 状态 schema 版本。
    pub schema_version: String,
    /// 当前默认选中的本地 `Fay` 标识（若保险箱已派生）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_owner_fay_id: Option<String>,
    /// 本机内置沙箱目录是否开启 503 宕机拒响应模拟。
    pub sandbox_simulate_503: bool,
    /// 当前活跃（含 `ONLINE`、`HIDDEN`、`DIRECT_TRUSTED`）的渠道面相列表。
    pub active_facets: Vec<ActiveChannelFacetView>,
    /// 已单边熔断销毁的 `chn_` 墓碑历史。
    pub burned_facets: Vec<BurnedFacetRecord>,
    /// 多渠道 `OR` 联系人账本视图。
    pub peers: Vec<PeerContactView>,
    /// 本机内置开放沙箱目录当前在线挂牌列表。
    pub sandbox_directory_listings: Vec<DirectoryListingRecord>,
}

impl PresenceStatusSnapshot {
    /// 渲染人类可读的 CLI 终端摘要。
    #[must_use]
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "FayGer Decentralized Presence & Channel Facet Ledger ({})",
            self.schema_version
        );
        let _ = writeln!(
            out,
            "  default_owner_fay_id:   {}",
            self.default_owner_fay_id.as_deref().unwrap_or("(none)")
        );
        let _ = writeln!(
            out,
            "  sandbox_simulate_503:   {}",
            self.sandbox_simulate_503
        );
        let _ = writeln!(
            out,
            "  active_facets:          {}",
            self.active_facets.len()
        );
        for f in &self.active_facets {
            let _ = writeln!(
                out,
                "    - [{}] {} -> {} (expires={}, target={})",
                f.status.as_str(),
                f.platform_id,
                f.channel_id,
                f.expires_at_sec,
                f.target_url
            );
        }
        let _ = writeln!(
            out,
            "  burned_tombstones:      {}",
            self.burned_facets.len()
        );
        for b in &self.burned_facets {
            let _ = writeln!(
                out,
                "    - [BURNED] {} ({}) at {} reason={}",
                b.platform_id, b.channel_id, b.burned_at_sec, b.reason
            );
        }
        let _ = writeln!(out, "  peer_contacts:          {}", self.peers.len());
        for p in &self.peers {
            let reach_tag = if p.reachable {
                "REACHABLE"
            } else {
                "DISCONNECTED"
            };
            let _ = writeln!(
                out,
                "    - {} [{}] active_channels=[{}]",
                p.peer_id,
                reach_tag,
                p.active_platforms.join(", ")
            );
        }
        let _ = writeln!(
            out,
            "  local_sandbox_listings: {}",
            self.sandbox_directory_listings.len()
        );
        out
    }
}

/// `Check-In` 输入参数。
#[derive(Debug, Clone)]
pub struct CheckInInput {
    /// 可选显式本地 `iFay` / `coFay` 标识；为空时自动使用或派生默认 `iFay`。
    pub owner_fay_id: Option<String>,
    /// 目标平台标识（如 `org_zhipin-sandbox`）。
    pub platform_id: String,
    /// 可选远端开放目录 URL（留空或 `"local-sandbox"` 使用本机内置沙箱目录）。
    pub target_url: Option<String>,
    /// 公开名片角色/头衔。
    pub role: Option<String>,
    /// 公开名片技能/兴趣标签。
    pub tags: Vec<String>,
    /// 可选补充说明。
    pub summary: Option<String>,
    /// 租约有效期秒数。
    pub ttl_sec: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredActiveFacet {
    owner_fay_id: String,
    platform_id: String,
    channel_id: String,
    channel_public_key_hex: String,
    sealed_derived_seed_hex: String,
    epoch_nonce_hex: String,
    issued_at_sec: u64,
    expires_at_sec: u64,
    status: ChannelSessionStatus,
    target_url: String,
    profile_card: PresenceProfileCard,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredPresenceState {
    schema_version: String,
    #[serde(default)]
    sandbox_simulate_503: bool,
    #[serde(default)]
    active_facets: Vec<StoredActiveFacet>,
    #[serde(default)]
    burned_facets: Vec<BurnedFacetRecord>,
    #[serde(default)]
    peer_links: Vec<(String, PeerChannelLink)>,
    #[serde(default)]
    sandbox_listings: Vec<DirectoryListingRecord>,
}

impl Default for StoredPresenceState {
    fn default() -> Self {
        Self {
            schema_version: PRESENCE_STATE_SCHEMA_VERSION.to_owned(),
            sandbox_simulate_503: false,
            active_facets: Vec::new(),
            burned_facets: Vec::new(),
            peer_links: Vec::new(),
            sandbox_listings: Vec::new(),
        }
    }
}

/// 纯内存派生的 `chn_` 渠道面相密钥材料（调用方负责对 `derived_seed` 加密封存并清零）。
#[derive(Debug)]
pub struct DerivedChannelFacetMaterial {
    /// 自证渠道标识（`chn_<52-base32>`）。
    pub channel_id: String,
    /// 规范化平台标识。
    pub platform_id: String,
    /// 规范化所属 `Fay` 标识。
    pub owner_fay_id: String,
    /// 随机数十六进制。
    pub epoch_nonce_hex: String,
    /// Ed25519 公钥原始 32 字节。
    pub public_key_raw: [u8; 32],
    /// Ed25519 公钥 64 字符小写十六进制。
    pub public_key_hex: String,
    /// 派生的 32 字节 Ed25519 私钥种子（使用后须清零）。
    pub derived_seed: [u8; 32],
    /// 签发时间戳（Unix 秒）。
    pub issued_at_sec: u64,
    /// 过期时间戳（Unix 秒）。
    pub expires_at_sec: u64,
}

impl DerivedChannelFacetMaterial {
    /// 对任意字节载荷执行 Ed25519 签名并返回 64 字节签名。
    #[must_use]
    pub fn sign_payload(&self, payload: &[u8]) -> [u8; 64] {
        let sk = SigningKey::from_bytes(&self.derived_seed);
        sk.sign(payload).to_bytes()
    }

    /// 对 JSON 对象按 RFC 8785 JCS 规范化后执行 Ed25519 签名并返回 128 字符小写十六进制签名。
    pub fn sign_jcs_hex(&self, value: &Value) -> Result<String, CliError> {
        let canonical = jcs_canonicalize(value)?;
        let sig = self.sign_payload(canonical.as_bytes());
        Ok(encode_hex(&sig))
    }

    /// 显式清零内存中的 32 字节派生种子。
    pub fn zeroize_seed(&mut self) {
        self.derived_seed.fill(0);
    }
}

/// 规范化并校验平台/渠道作用域标识（禁止为空，严禁包含 `hid_<base32>`）。
pub fn normalize_channel_platform_id(platform_id: &str) -> Result<String, CliError> {
    let normalized = platform_id.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(CliError::Usage(
            "CHANNEL_SCOPE_REQUIRED: platform_id must not be empty".to_owned(),
        ));
    }
    if contains_prefixed_base32_token(&normalized, "hid_") {
        return Err(CliError::Usage(
            "CHANNEL_FACET_OWNER_NOT_ALLOWED: platform_id must never embed hid_".to_owned(),
        ));
    }
    Ok(normalized)
}

/// 校验并规范化本地所属 `iFay` / `coFay` 标识（仅接受 `ifay_<base32>` 或 `cofay_<base32>`）。
pub fn validate_owner_fay_id(owner_fay_id: &str) -> Result<String, CliError> {
    let norm = owner_fay_id.trim().to_ascii_lowercase();
    let valid = norm
        .strip_prefix("ifay_")
        .or_else(|| norm.strip_prefix("cofay_"))
        .is_some_and(|rest| {
            (16..=64).contains(&rest.len())
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
        });
    if !valid {
        return Err(CliError::Usage(format!(
            "CHANNEL_FACET_OWNER_NOT_ALLOWED: owner_fay_id must be canonical ifay_ or cofay_, got '{owner_fay_id}'"
        )));
    }
    Ok(norm)
}

/// 校验自证 `chn_<base32>` 语法以及与 32 字节 Ed25519 公钥的哈希绑定关系。
#[must_use]
pub fn matches_channel_facet_public_key(channel_id: &str, public_key_hex: &str) -> bool {
    let norm_id = channel_id.trim().to_ascii_lowercase();
    let Some(rest) = norm_id.strip_prefix(CHANNEL_FACET_PREFIX) else {
        return false;
    };
    if !(16..=64).contains(&rest.len())
        || !rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    {
        return false;
    }
    let Some(pub_vec) = decode_hex_exact(public_key_hex, 32) else {
        return false;
    };
    let digest = Sha256::digest(&pub_vec);
    let expected = format!(
        "{CHANNEL_FACET_PREFIX}{}",
        encode_base32_lower_nopad(&digest)
    );
    expected == norm_id
}

/// 按 `@ifay/fayid` `deriveChannelFacet` 字节级互通规范（`HKDF-SHA256`）派生 `chn_<base32>` 临时面相。
pub fn derive_channel_facet_raw(
    master_seed: &[u8],
    owner_fay_id: &str,
    platform_id: &str,
    epoch_nonce: &[u8],
    issued_at_sec: u64,
    ttl_sec: u64,
) -> Result<DerivedChannelFacetMaterial, CliError> {
    if master_seed.len() < 32 {
        return Err(CliError::Usage(
            "INSUFFICIENT_ENTROPY: master_seed must be at least 32 bytes".to_owned(),
        ));
    }
    let norm_owner = validate_owner_fay_id(owner_fay_id)?;
    let norm_platform = normalize_channel_platform_id(platform_id)?;
    if ttl_sec == 0 {
        return Err(CliError::Usage(
            "CHANNEL_FACET_INVALID: ttl_sec must be > 0".to_owned(),
        ));
    }
    if epoch_nonce.len() < 16 {
        return Err(CliError::Usage(
            "INSUFFICIENT_ENTROPY: epoch_nonce must be at least 16 bytes".to_owned(),
        ));
    }

    let epoch_nonce_hex = encode_hex(epoch_nonce);
    let salt = format!("channel:{norm_platform}:{epoch_nonce_hex}");
    let info = format!("{CHANNEL_FACET_DOMAIN}|{norm_owner}");
    let derived_seed = hkdf_sha256_32(master_seed, salt.as_bytes(), info.as_bytes());

    let signing_key = SigningKey::from_bytes(&derived_seed);
    let public_key_raw = signing_key.verifying_key().to_bytes();
    let public_key_hex = encode_hex(&public_key_raw);
    let pub_digest = Sha256::digest(public_key_raw);
    let channel_id = format!(
        "{CHANNEL_FACET_PREFIX}{}",
        encode_base32_lower_nopad(&pub_digest)
    );

    Ok(DerivedChannelFacetMaterial {
        channel_id,
        platform_id: norm_platform,
        owner_fay_id: norm_owner,
        epoch_nonce_hex,
        public_key_raw,
        public_key_hex,
        derived_seed,
        issued_at_sec,
        expires_at_sec: issued_at_sec.saturating_add(ttl_sec),
    })
}

/// 读取当前本机在场状态、渠道面相墓碑、多渠道联系人账本与本地沙箱目录挂牌快照。
pub fn get_presence_status(
    state_dir: &Path,
    preferred_owner_fay_id: Option<&str>,
) -> Result<PresenceStatusSnapshot, CliError> {
    let mut state = load_presence_state(state_dir)?;
    let now = unix_now_secs();
    let pruned = prune_expired_sandbox_listings(&mut state, now);
    if pruned {
        save_presence_state(state_dir, &state)?;
    }

    let default_owner = preferred_owner_fay_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            crate::wallet::show_wallet(state_dir).ok().and_then(|w| {
                w.derived_ifays
                    .first()
                    .map(|i| i.ifay_id.clone())
                    .or_else(|| w.derived_cofays.first().map(|c| c.cofay_id.clone()))
            })
        });

    let active_facets = state
        .active_facets
        .iter()
        .map(|f| ActiveChannelFacetView {
            owner_fay_id: f.owner_fay_id.clone(),
            platform_id: f.platform_id.clone(),
            channel_id: f.channel_id.clone(),
            channel_public_key_hex: f.channel_public_key_hex.clone(),
            status: f.status,
            target_url: f.target_url.clone(),
            profile_card: f.profile_card.clone(),
            issued_at_sec: f.issued_at_sec,
            expires_at_sec: f.expires_at_sec,
            zero_root_id_leak_verified: !f.channel_id.contains("hid_")
                && !f.channel_id.contains("ifay_"),
        })
        .collect();

    let peers = build_peer_contact_views(&state);

    Ok(PresenceStatusSnapshot {
        schema_version: PRESENCE_STATE_SCHEMA_VERSION.to_owned(),
        default_owner_fay_id: default_owner,
        sandbox_simulate_503: state.sandbox_simulate_503,
        active_facets,
        burned_facets: state.burned_facets,
        peers,
        sandbox_directory_listings: state.sandbox_listings,
    })
}

/// 执行免注册一键上线（`Check-In`）：校验零根身份泄露，按一平台一面相派生（或从 `HIDDEN` 唤醒）`chn_`，
/// 签发 JCS Ed25519 上线信封并提交至本地沙箱或远端开放目录。
#[allow(clippy::too_many_lines)]
pub fn presence_checkin(
    state_dir: &Path,
    input: &CheckInInput,
) -> Result<PresenceCheckInReceipt, CliError> {
    let norm_platform = normalize_channel_platform_id(&input.platform_id)?;
    if norm_platform == DIRECT_TRUSTED_PLATFORM_ID {
        return Err(CliError::Usage(
            "CHANNEL_FACET_INVALID: 'direct:trusted' is reserved for peer promotion".to_owned(),
        ));
    }

    let owner_fay_id = match input
        .owner_fay_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(explicit) => validate_owner_fay_id(explicit)?,
        None => resolve_or_derive_default_ifay_id(state_dir)?,
    };

    let ttl_sec = if input.ttl_sec == 0 {
        CHANNEL_FACET_DEFAULT_TTL_SEC
    } else {
        input.ttl_sec.min(MAX_DIRECTORY_TTL_SEC)
    };
    let target_url = normalize_target_url(input.target_url.as_deref());

    let profile_card = PresenceProfileCard {
        role: input.role.clone().unwrap_or_default().trim().to_owned(),
        tags: input
            .tags
            .iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect(),
        summary: input
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };
    let card_val = serde_json::to_value(&profile_card).unwrap_or_else(|_| json!({}));
    if contains_forbidden_root_id(&card_val) {
        return Err(CliError::Usage(
            "ROOT_ID_LEAKAGE_FORBIDDEN: profileCard must never contain plaintext hid_ or ifay_"
                .to_owned(),
        ));
    }

    let mut state = load_presence_state(state_dir)?;
    let now = unix_now_secs();

    // 严格 1-Platform-1-Facet 门禁：同一 (owner_fay_id, platform_id) 若已处于 ONLINE，拒绝重复派生。
    if let Some(existing) = state
        .active_facets
        .iter()
        .find(|f| f.owner_fay_id == owner_fay_id && f.platform_id == norm_platform)
    {
        if existing.status == ChannelSessionStatus::Online {
            return Err(CliError::Usage(format!(
                "CHANNEL_PLATFORM_ALREADY_ACTIVE: {} already has an active ONLINE facet ({}) on {}",
                owner_fay_id, existing.channel_id, norm_platform
            )));
        }
    }

    // 若此前处于 HIDDEN 状态，则复用同一枚 1-platform-1-facet 渠道身份重新挂牌；否则用新随机盐派生。
    let (
        channel_id,
        channel_pub_hex,
        sealed_seed_hex,
        epoch_nonce_hex,
        issued_at_sec,
        signature_hex,
        core_obj,
        newly_created,
    ) = if let Some(hidden) = state
        .active_facets
        .iter()
        .find(|f| f.owner_fay_id == owner_fay_id && f.platform_id == norm_platform)
    {
        let mut seed_32 = unseal_presence_seed_32(
            state_dir,
            &hidden.channel_id,
            &hidden.sealed_derived_seed_hex,
        )?;
        let sk = SigningKey::from_bytes(&seed_32);
        let core = json!({
            "version": PRESENCE_PROTOCOL_VERSION,
            "domain": PRESENCE_DOMAIN,
            "action": "CHECK_IN",
            "platformId": norm_platform,
            "channelId": hidden.channel_id,
            "channelPublicKeyHex": hidden.channel_public_key_hex,
            "profileCard": card_val,
            "contactEndpoint": Value::Null,
            "ttlSec": ttl_sec,
            "issuedAtSec": now,
        });
        let canonical = jcs_canonicalize(&core)?;
        let sig_bytes = sk.sign(canonical.as_bytes()).to_bytes();
        seed_32.fill(0);
        (
            hidden.channel_id.clone(),
            hidden.channel_public_key_hex.clone(),
            hidden.sealed_derived_seed_hex.clone(),
            hidden.epoch_nonce_hex.clone(),
            hidden.issued_at_sec,
            encode_hex(&sig_bytes),
            core,
            false,
        )
    } else {
        let mut master_seed = load_or_init_master_seed_32(state_dir)?;
        let entropy = fresh_entropy_32();
        let mut derived = match derive_channel_facet_raw(
            &master_seed,
            &owner_fay_id,
            &norm_platform,
            &entropy[..16],
            now,
            ttl_sec,
        ) {
            Ok(d) => {
                master_seed.fill(0);
                d
            }
            Err(err) => {
                master_seed.fill(0);
                return Err(err);
            }
        };
        let core = json!({
            "version": PRESENCE_PROTOCOL_VERSION,
            "domain": PRESENCE_DOMAIN,
            "action": "CHECK_IN",
            "platformId": norm_platform,
            "channelId": derived.channel_id,
            "channelPublicKeyHex": derived.public_key_hex,
            "profileCard": card_val,
            "contactEndpoint": Value::Null,
            "ttlSec": ttl_sec,
            "issuedAtSec": now,
        });
        let sig_hex = match derived.sign_jcs_hex(&core) {
            Ok(s) => s,
            Err(err) => {
                derived.zeroize_seed();
                return Err(err);
            }
        };
        let sealed_hex =
            match seal_presence_seed_32(state_dir, &derived.channel_id, &derived.derived_seed) {
                Ok(s) => s,
                Err(err) => {
                    derived.zeroize_seed();
                    return Err(err);
                }
            };
        derived.zeroize_seed();
        (
            derived.channel_id,
            derived.public_key_hex,
            sealed_hex,
            derived.epoch_nonce_hex,
            now,
            sig_hex,
            core,
            true,
        )
    };

    let envelope = attach_signature(&core_obj, &signature_hex);
    let remote_val = if target_url == LOCAL_SANDBOX_TARGET {
        let (code, resp) = apply_directory_checkin(&mut state, &envelope, now);
        if code >= 400 || !resp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let err_code = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("CHECKIN_REJECTED");
            return Err(CliError::Usage(format!(
                "{err_code}: local sandbox directory rejected check-in (HTTP {code})"
            )));
        }
        resp
    } else {
        let (code, resp) = post_remote_presence_json(&target_url, "checkin", &envelope)?;
        if code >= 400 || !resp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let err_code = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("CHECKIN_REJECTED");
            return Err(CliError::Usage(format!(
                "{err_code}: remote platform {target_url} rejected check-in (HTTP {code})"
            )));
        }
        // Reload state in case target_url pointed over loopback HTTP to this same state_dir
        state = load_presence_state(state_dir)?;
        resp
    };

    let expires_at_sec = remote_val
        .get("value")
        .and_then(|v| v.get("expiresAtSec"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| now.saturating_add(ttl_sec));

    if newly_created {
        state.active_facets.push(StoredActiveFacet {
            owner_fay_id: owner_fay_id.clone(),
            platform_id: norm_platform.clone(),
            channel_id: channel_id.clone(),
            channel_public_key_hex: channel_pub_hex.clone(),
            sealed_derived_seed_hex: sealed_seed_hex,
            epoch_nonce_hex,
            issued_at_sec,
            expires_at_sec,
            status: ChannelSessionStatus::Online,
            target_url: target_url.clone(),
            profile_card,
        });
    } else if let Some(existing) = state
        .active_facets
        .iter_mut()
        .find(|f| f.owner_fay_id == owner_fay_id && f.platform_id == norm_platform)
    {
        existing.status = ChannelSessionStatus::Online;
        existing.expires_at_sec = expires_at_sec;
        existing.target_url.clone_from(&target_url);
        existing.profile_card = profile_card;
    }

    save_presence_state(state_dir, &state)?;

    Ok(PresenceCheckInReceipt {
        owner_fay_id,
        platform_id: norm_platform,
        channel_id,
        channel_public_key_hex: channel_pub_hex,
        status: ChannelSessionStatus::Online,
        target_url,
        expires_at_sec,
        zero_root_id_leak_verified: true,
    })
}

/// 对已在线的平台渠道面相延长租约（`POST /.well-known/ifay-presence/renew`）。
pub fn presence_renew(
    state_dir: &Path,
    owner_fay_id_opt: Option<&str>,
    platform_id: &str,
    ttl_sec: u64,
) -> Result<PresenceRenewReceipt, CliError> {
    let norm_platform = normalize_channel_platform_id(platform_id)?;
    let mut state = load_presence_state(state_dir)?;
    let now = unix_now_secs();
    let effective_ttl = if ttl_sec == 0 {
        CHANNEL_FACET_DEFAULT_TTL_SEC
    } else {
        ttl_sec.min(MAX_DIRECTORY_TTL_SEC)
    };

    let facet_idx = find_active_facet_index(&state, owner_fay_id_opt, &norm_platform)?;
    let facet_snapshot = state.active_facets[facet_idx].clone();
    if facet_snapshot.status != ChannelSessionStatus::Online {
        return Err(CliError::Usage(format!(
            "PLATFORM_NOT_ONLINE: facet on {} is currently {}",
            norm_platform,
            facet_snapshot.status.as_str()
        )));
    }

    let mut seed_32 = unseal_presence_seed_32(
        state_dir,
        &facet_snapshot.channel_id,
        &facet_snapshot.sealed_derived_seed_hex,
    )?;
    let sk = SigningKey::from_bytes(&seed_32);
    let card_val = serde_json::to_value(&facet_snapshot.profile_card).unwrap_or_else(|_| json!({}));
    let core = json!({
        "version": PRESENCE_PROTOCOL_VERSION,
        "domain": PRESENCE_DOMAIN,
        "action": "RENEW",
        "platformId": norm_platform,
        "channelId": facet_snapshot.channel_id,
        "profileCard": card_val,
        "ttlSec": effective_ttl,
        "issuedAtSec": now,
    });
    let canonical = jcs_canonicalize(&core)?;
    let sig_hex = encode_hex(&sk.sign(canonical.as_bytes()).to_bytes());
    seed_32.fill(0);

    let envelope = attach_signature(&core, &sig_hex);
    let resp = if facet_snapshot.target_url == LOCAL_SANDBOX_TARGET {
        let (http_status, val) = apply_directory_renew(&mut state, &envelope, now);
        if http_status >= 400 || !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let err_code = val
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("RENEW_REJECTED");
            return Err(CliError::Usage(format!(
                "{err_code}: renew failed on {norm_platform} (HTTP {http_status})"
            )));
        }
        val
    } else {
        let (http_status, val) =
            post_remote_presence_json(&facet_snapshot.target_url, "renew", &envelope)?;
        if http_status >= 400 || !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let err_code = val
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("RENEW_REJECTED");
            return Err(CliError::Usage(format!(
                "{err_code}: remote renew failed on {} (HTTP {http_status})",
                facet_snapshot.target_url
            )));
        }
        state = load_presence_state(state_dir)?;
        val
    };

    let expires_at_sec = resp
        .get("value")
        .and_then(|v| v.get("expiresAtSec"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| now.saturating_add(effective_ttl));
    if let Ok(re_idx) = find_active_facet_index(&state, owner_fay_id_opt, &norm_platform) {
        state.active_facets[re_idx].expires_at_sec = expires_at_sec;
    }
    save_presence_state(state_dir, &state)?;

    Ok(PresenceRenewReceipt {
        platform_id: norm_platform,
        channel_id: facet_snapshot.channel_id,
        expires_at_sec,
        status: "RENEWED".to_owned(),
    })
}

/// 执行两档下线（`HIDE` 隐身撤牌 / `SEVER` 单边清退销钥断联）。
///
/// 主权铁律：`mode == CheckoutMode::Sever` 时，无论远端或沙箱目录是否返回 503 宕机、超时或拒响应，
/// 本地必定立即清零销毁 `chn_` 子密钥并切断该渠道所有链接！
#[allow(clippy::too_many_lines)]
pub fn presence_checkout(
    state_dir: &Path,
    owner_fay_id_opt: Option<&str>,
    platform_id: &str,
    mode: CheckoutMode,
    reason_opt: Option<&str>,
) -> Result<PresenceCheckOutReceipt, CliError> {
    let norm_platform = normalize_channel_platform_id(platform_id)?;
    let mut state = load_presence_state(state_dir)?;
    let now = unix_now_secs();
    let reason = reason_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(match mode {
            CheckoutMode::Hide => "user-requested-hide",
            CheckoutMode::Sever => "sovereign-unilateral-sever",
        })
        .to_owned();

    let facet_idx = find_active_facet_index(&state, owner_fay_id_opt, &norm_platform)?;
    let facet_snapshot = state.active_facets[facet_idx].clone();
    let channel_id = facet_snapshot.channel_id.clone();

    // 在销毁本地密钥前，尽最大努力构造签名下线通知（即便失败也绝不阻断 SEVER）
    let mut remote_checkout_ack = false;
    let mut remote_error = None;

    if facet_snapshot.status == ChannelSessionStatus::Online {
        match unseal_presence_seed_32(
            state_dir,
            &channel_id,
            &facet_snapshot.sealed_derived_seed_hex,
        ) {
            Ok(mut seed_32) => {
                let sk = SigningKey::from_bytes(&seed_32);
                let core = json!({
                    "version": PRESENCE_PROTOCOL_VERSION,
                    "domain": PRESENCE_DOMAIN,
                    "action": "CHECK_OUT",
                    "platformId": norm_platform,
                    "channelId": channel_id,
                    "mode": mode.as_str(),
                    "reason": reason,
                    "issuedAtSec": now,
                });
                let sig_res = jcs_canonicalize(&core)
                    .map(|canon| encode_hex(&sk.sign(canon.as_bytes()).to_bytes()));
                seed_32.fill(0);

                match sig_res {
                    Ok(sig_hex) => {
                        let envelope = attach_signature(&core, &sig_hex);
                        if facet_snapshot.target_url == LOCAL_SANDBOX_TARGET {
                            let (http_status, val) =
                                apply_directory_checkout(&mut state, &envelope, now);
                            if http_status == 200
                                && val.get("ok").and_then(Value::as_bool).unwrap_or(false)
                            {
                                remote_checkout_ack = true;
                            } else {
                                let code_str = val
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("REMOTE_CHECKOUT_REJECTED");
                                remote_error = Some(format!("HTTP {http_status}: {code_str}"));
                            }
                        } else {
                            match post_remote_presence_json(
                                &facet_snapshot.target_url,
                                "checkout",
                                &envelope,
                            ) {
                                Ok((http_status, val))
                                    if http_status == 200
                                        && val
                                            .get("ok")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false) =>
                                {
                                    remote_checkout_ack = true;
                                }
                                Ok((http_status, val)) => {
                                    let code_str = val
                                        .get("error")
                                        .and_then(Value::as_str)
                                        .unwrap_or("REMOTE_CHECKOUT_REJECTED");
                                    remote_error = Some(format!("HTTP {http_status}: {code_str}"));
                                }
                                Err(err) => {
                                    remote_error = Some(err.to_string());
                                }
                            }
                            if let Ok(reloaded) = load_presence_state(state_dir) {
                                state = reloaded;
                            }
                        }
                    }
                    Err(err) => {
                        remote_error = Some(err.to_string());
                    }
                }
            }
            Err(err) => {
                remote_error = Some(err.to_string());
            }
        }
    }

    let current_idx = find_active_facet_index(&state, owner_fay_id_opt, &norm_platform)?;
    if mode == CheckoutMode::Hide {
        state.active_facets[current_idx].status = ChannelSessionStatus::Hidden;
        save_presence_state(state_dir, &state)?;
        return Ok(PresenceCheckOutReceipt {
            platform_id: norm_platform,
            channel_id,
            mode: CheckoutMode::Hide,
            remote_checkout_ack,
            remote_error,
            local_key_destroyed: false,
            sever_report: None,
        });
    }

    // mode == CheckoutMode::Sever：无条件销毁本地密封密钥（内存覆写 '0' + 移除记录 + 写入墓碑）并级联断联！
    let mut removed = state.active_facets.remove(current_idx);
    let zero_mask = "0".repeat(removed.sealed_derived_seed_hex.len());
    removed.sealed_derived_seed_hex = zero_mask;
    removed.epoch_nonce_hex.clear();

    state.burned_facets.push(BurnedFacetRecord {
        channel_id: channel_id.clone(),
        platform_id: norm_platform.clone(),
        owner_fay_id: removed.owner_fay_id,
        burned_at_sec: now,
        reason: reason.clone(),
    });

    // 切断联系人账本中所有绑定该 channel_id 的链接，并按多渠道 OR 统计断联与留存名单
    let mut affected_peers = BTreeSet::new();
    let mut severed_links_count = 0usize;
    for (peer_id, link) in &mut state.peer_links {
        if link.channel_id == channel_id && link.status == PeerLinkStatus::Active {
            link.status = PeerLinkStatus::Severed;
            link.severed_at_sec = Some(now);
            link.sever_reason = Some(reason.clone());
            severed_links_count = severed_links_count.saturating_add(1);
            affected_peers.insert(peer_id.clone());
        }
    }

    let peer_views = build_peer_contact_views(&state);
    let mut disconnected_peers = Vec::new();
    let mut still_reachable_peers = Vec::new();
    for pid in affected_peers {
        let reachable = peer_views
            .iter()
            .find(|v| v.peer_id == pid)
            .is_some_and(|v| v.reachable);
        if reachable {
            still_reachable_peers.push(pid);
        } else {
            disconnected_peers.push(pid);
        }
    }

    save_presence_state(state_dir, &state)?;

    Ok(PresenceCheckOutReceipt {
        platform_id: norm_platform,
        channel_id: channel_id.clone(),
        mode: CheckoutMode::Sever,
        remote_checkout_ack,
        remote_error,
        local_key_destroyed: true,
        sever_report: Some(SeverChannelReport {
            channel_id,
            severed_links_count,
            disconnected_peers,
            still_reachable_peers,
        }),
    })
}

/// 在指定活跃平台渠道上登记一个建联外部联系人（溯源绑定至该平台的 `chn_` 面相）。
pub fn presence_connect_peer(
    state_dir: &Path,
    owner_fay_id_opt: Option<&str>,
    peer_id: &str,
    platform_id: &str,
) -> Result<PeerContactView, CliError> {
    let clean_peer = normalize_peer_id(peer_id)?;
    let norm_platform = normalize_channel_platform_id(platform_id)?;
    let mut state = load_presence_state(state_dir)?;
    let now = unix_now_secs();

    let facet_idx = find_active_facet_index(&state, owner_fay_id_opt, &norm_platform)?;
    let facet = &state.active_facets[facet_idx];
    let channel_id = facet.channel_id.clone();
    let owner_fay_id = facet.owner_fay_id.clone();

    let already_linked = state.peer_links.iter().any(|(pid, link)| {
        pid == &clean_peer && link.channel_id == channel_id && link.status == PeerLinkStatus::Active
    });
    if !already_linked {
        let nonce_hex = encode_hex(&fresh_entropy_32()[..6]);
        state.peer_links.push((
            clean_peer.clone(),
            PeerChannelLink {
                channel_id,
                platform_id: norm_platform,
                owner_fay_id,
                session_mandate_id: format!("mnd_chn_{nonce_hex}"),
                established_at_sec: now,
                status: PeerLinkStatus::Active,
                severed_at_sec: None,
                sever_reason: None,
                promoted_from_channel_id: None,
            },
        ));
        save_presence_state(state_dir, &state)?;
    }

    build_peer_contact_views(&state)
        .into_iter()
        .find(|p| p.peer_id == clean_peer)
        .ok_or_else(|| CliError::Usage("failed to locate connected peer in ledger".to_owned()))
}

/// 将指定外部联系人从临时平台渠道升级至独立隔离的熟人直连通道（`direct:trusted`），
/// 使其在原平台执行 `SEVER` 清退销钥后依然保持可达！
#[allow(clippy::too_many_lines)]
pub fn presence_promote_peer(
    state_dir: &Path,
    owner_fay_id_opt: Option<&str>,
    peer_id: &str,
    from_platform_id: &str,
) -> Result<PromotePeerReceipt, CliError> {
    let clean_peer = normalize_peer_id(peer_id)?;
    let norm_from = normalize_channel_platform_id(from_platform_id)?;
    let mut state = load_presence_state(state_dir)?;
    let now = unix_now_secs();

    let active_channel_ids: BTreeSet<String> = state
        .active_facets
        .iter()
        .map(|f| f.channel_id.clone())
        .collect();

    // 查找该联系人在源平台上的活跃链接
    let Some((_, source_link)) = state.peer_links.iter().find(|(pid, link)| {
        pid == &clean_peer
            && link.platform_id == norm_from
            && link.status == PeerLinkStatus::Active
            && active_channel_ids.contains(&link.channel_id)
            && owner_fay_id_opt
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none_or(|o| link.owner_fay_id.eq_ignore_ascii_case(o))
    }) else {
        return Err(CliError::Usage(format!(
            "PEER_LINK_NOT_ACTIVE: peer '{clean_peer}' has no active unburned link on platform '{norm_from}'"
        )));
    };
    let from_channel_id = source_link.channel_id.clone();
    let owner_fay_id = source_link.owner_fay_id.clone();

    // 确保该 owner_fay_id 拥有独立隔离的 direct:trusted 渠道面相
    let direct_channel_id = if let Some(existing_direct) = state
        .active_facets
        .iter()
        .find(|f| f.owner_fay_id == owner_fay_id && f.platform_id == DIRECT_TRUSTED_PLATFORM_ID)
    {
        existing_direct.channel_id.clone()
    } else {
        let mut master_seed = load_or_init_master_seed_32(state_dir)?;
        let entropy = fresh_entropy_32();
        let mut derived = match derive_channel_facet_raw(
            &master_seed,
            &owner_fay_id,
            DIRECT_TRUSTED_PLATFORM_ID,
            &entropy[..16],
            now,
            MAX_DIRECTORY_TTL_SEC,
        ) {
            Ok(d) => {
                master_seed.fill(0);
                d
            }
            Err(err) => {
                master_seed.fill(0);
                return Err(err);
            }
        };
        let sealed_hex =
            match seal_presence_seed_32(state_dir, &derived.channel_id, &derived.derived_seed) {
                Ok(s) => s,
                Err(err) => {
                    derived.zeroize_seed();
                    return Err(err);
                }
            };
        derived.zeroize_seed();
        let cid = derived.channel_id.clone();
        state.active_facets.push(StoredActiveFacet {
            owner_fay_id: owner_fay_id.clone(),
            platform_id: DIRECT_TRUSTED_PLATFORM_ID.to_owned(),
            channel_id: cid.clone(),
            channel_public_key_hex: derived.public_key_hex,
            sealed_derived_seed_hex: sealed_hex,
            epoch_nonce_hex: derived.epoch_nonce_hex,
            issued_at_sec: now,
            expires_at_sec: derived.expires_at_sec,
            status: ChannelSessionStatus::DirectTrusted,
            target_url: LOCAL_SANDBOX_TARGET.to_owned(),
            profile_card: PresenceProfileCard {
                role: "Direct Trusted Acquaintance Channel".to_owned(),
                tags: vec!["direct".to_owned(), "trusted".to_owned()],
                summary: None,
            },
        });
        cid
    };

    let already_direct = state.peer_links.iter().any(|(pid, link)| {
        pid == &clean_peer
            && link.channel_id == direct_channel_id
            && link.status == PeerLinkStatus::Active
    });
    if !already_direct {
        let nonce_hex = encode_hex(&fresh_entropy_32()[..6]);
        state.peer_links.push((
            clean_peer.clone(),
            PeerChannelLink {
                channel_id: direct_channel_id.clone(),
                platform_id: DIRECT_TRUSTED_PLATFORM_ID.to_owned(),
                owner_fay_id,
                session_mandate_id: format!("mnd_direct_{nonce_hex}"),
                established_at_sec: now,
                status: PeerLinkStatus::Active,
                severed_at_sec: None,
                sever_reason: None,
                promoted_from_channel_id: Some(from_channel_id.clone()),
            },
        ));
    }

    save_presence_state(state_dir, &state)?;

    Ok(PromotePeerReceipt {
        peer_id: clean_peer,
        from_platform_id: norm_from,
        from_channel_id,
        target_platform_id: DIRECT_TRUSTED_PLATFORM_ID.to_owned(),
        direct_channel_id,
        reachable: true,
    })
}

/// 一键注入求职大厅 + 开源社区多渠道建联演示样本（Alice 单渠道 / Bob 双渠道 `OR` / Carol 已升级 `direct:trusted`）。
pub fn presence_seed_demo_scenario(
    state_dir: &Path,
    owner_fay_id_opt: Option<&str>,
) -> Result<PresenceStatusSnapshot, CliError> {
    let owner_fay_id = match owner_fay_id_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => validate_owner_fay_id(explicit)?,
        None => resolve_or_derive_default_ifay_id(state_dir)?,
    };

    // 确保模拟开关先关闭以便顺利演示双平台上线建联
    let _ = set_sandbox_outage(state_dir, false)?;

    let status_before = get_presence_status(state_dir, Some(&owner_fay_id))?;
    let has_zhipin = status_before.active_facets.iter().any(|f| {
        f.owner_fay_id == owner_fay_id
            && f.platform_id == "org_zhipin-sandbox"
            && f.status == ChannelSessionStatus::Online
    });
    if !has_zhipin {
        let _ = presence_checkin(
            state_dir,
            &CheckInInput {
                owner_fay_id: Some(owner_fay_id.clone()),
                platform_id: "org_zhipin-sandbox".to_owned(),
                target_url: None,
                role: Some("Senior Rust Systems Architect".to_owned()),
                tags: vec![
                    "rust".to_owned(),
                    "distributed-systems".to_owned(),
                    "open-to-opportunities".to_owned(),
                ],
                summary: Some("Registration-free stealth job seeker via chn_".to_owned()),
                ttl_sec: CHANNEL_FACET_DEFAULT_TTL_SEC,
            },
        )?;
    }

    let has_rust_comm = status_before.active_facets.iter().any(|f| {
        f.owner_fay_id == owner_fay_id
            && f.platform_id == "org_rust-community"
            && f.status == ChannelSessionStatus::Online
    });
    if !has_rust_comm {
        let _ = presence_checkin(
            state_dir,
            &CheckInInput {
                owner_fay_id: Some(owner_fay_id.clone()),
                platform_id: "org_rust-community".to_owned(),
                target_url: None,
                role: Some("Open-Source Maintainer & Crate Author".to_owned()),
                tags: vec!["rust".to_owned(), "ed25519".to_owned(), "oss".to_owned()],
                summary: Some("Community contributor via isolated chn_".to_owned()),
                ttl_sec: CHANNEL_FACET_DEFAULT_TTL_SEC,
            },
        )?;
    }

    // 1. Alice：仅在求职平台建联（求职平台 SEVER 后立即断联）
    let _ = presence_connect_peer(
        state_dir,
        Some(&owner_fay_id),
        "peer_alice_recruiter",
        "org_zhipin-sandbox",
    )?;

    // 2. Bob：同时在求职平台与开源社区建联（多渠道 OR：求职平台 SEVER 后仍通过开源社区可达！）
    let _ = presence_connect_peer(
        state_dir,
        Some(&owner_fay_id),
        "peer_bob_rustacean",
        "org_zhipin-sandbox",
    )?;
    let _ = presence_connect_peer(
        state_dir,
        Some(&owner_fay_id),
        "peer_bob_rustacean",
        "org_rust-community",
    )?;

    // 3. Carol：在求职平台结识并已一键 Promote 升级至 direct:trusted 熟人直连通道（求职平台 SEVER 后依然直连可达！）
    let _ = presence_connect_peer(
        state_dir,
        Some(&owner_fay_id),
        "peer_carol_cofounder",
        "org_zhipin-sandbox",
    )?;
    let _ = presence_promote_peer(
        state_dir,
        Some(&owner_fay_id),
        "peer_carol_cofounder",
        "org_zhipin-sandbox",
    )?;

    get_presence_status(state_dir, Some(&owner_fay_id))
}

/// 查询本地沙箱目录或指定远端平台目录中的当前在线 `chn_` 名片列表。
pub fn presence_discover(
    state_dir: &Path,
    target_url_opt: Option<&str>,
    query: &str,
    tags: &[String],
    platform_opt: Option<&str>,
) -> Result<Vec<DirectoryListingRecord>, CliError> {
    let target = normalize_target_url(target_url_opt);
    if target == LOCAL_SANDBOX_TARGET {
        let (code, body) = well_known_discover(state_dir, query, tags, platform_opt)?;
        if code >= 400 || !body.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let err_code = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("DISCOVER_FAILED");
            return Err(CliError::Usage(format!(
                "{err_code}: local sandbox discover failed (HTTP {code})"
            )));
        }
        let listings = body
            .get("listings")
            .cloned()
            .and_then(|v| serde_json::from_value::<Vec<DirectoryListingRecord>>(v).ok())
            .unwrap_or_default();
        return Ok(listings);
    }

    let (code, body) = get_remote_presence_discover(&target, query, tags, platform_opt)?;
    if code >= 400 || !body.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let err_code = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("DISCOVER_FAILED");
        return Err(CliError::Usage(format!(
            "{err_code}: remote discover failed on {target} (HTTP {code})"
        )));
    }
    let listings = body
        .get("listings")
        .cloned()
        .and_then(|v| serde_json::from_value::<Vec<DirectoryListingRecord>>(v).ok())
        .unwrap_or_default();
    Ok(listings)
}

/// 切换本机内置沙箱目录的 503 宕机拒响应模拟开关。
pub fn set_sandbox_outage(
    state_dir: &Path,
    simulate_503: bool,
) -> Result<SandboxOutageToggleReceipt, CliError> {
    let mut state = load_presence_state(state_dir)?;
    state.sandbox_simulate_503 = simulate_503;
    save_presence_state(state_dir, &state)?;
    Ok(SandboxOutageToggleReceipt { simulate_503 })
}

// ============================================================================
// 标准开放端点处理器 (`/.well-known/ifay-presence/*`，直接挂载于 `faygerd`)
// ============================================================================

/// 处理 `POST /.well-known/ifay-presence/checkin` 请求（自证 `chn_` JCS 验签 + 零根身份泄露守卫）。
pub fn well_known_checkin(state_dir: &Path, envelope: &Value) -> Result<(u16, Value), CliError> {
    let mut state = load_presence_state(state_dir)?;
    if state.sandbox_simulate_503 {
        return Ok((
            503,
            json!({
                "ok": false,
                "error": "SANDBOX_SIMULATED_503_OUTAGE",
                "detail": "Simulated third-party platform 503 outage"
            }),
        ));
    }
    let now = unix_now_secs();
    let (status, resp) = apply_directory_checkin(&mut state, envelope, now);
    if status == 200 {
        save_presence_state(state_dir, &state)?;
    }
    Ok((status, resp))
}

/// 处理 `POST /.well-known/ifay-presence/renew` 请求。
pub fn well_known_renew(state_dir: &Path, envelope: &Value) -> Result<(u16, Value), CliError> {
    let mut state = load_presence_state(state_dir)?;
    if state.sandbox_simulate_503 {
        return Ok((
            503,
            json!({
                "ok": false,
                "error": "SANDBOX_SIMULATED_503_OUTAGE",
                "detail": "Simulated third-party platform 503 outage"
            }),
        ));
    }
    let now = unix_now_secs();
    let (status, resp) = apply_directory_renew(&mut state, envelope, now);
    if status == 200 {
        save_presence_state(state_dir, &state)?;
    }
    Ok((status, resp))
}

/// 处理 `POST /.well-known/ifay-presence/checkout` 请求。
pub fn well_known_checkout(state_dir: &Path, envelope: &Value) -> Result<(u16, Value), CliError> {
    let mut state = load_presence_state(state_dir)?;
    if state.sandbox_simulate_503 {
        return Ok((
            503,
            json!({
                "ok": false,
                "error": "SANDBOX_SIMULATED_503_OUTAGE",
                "detail": "Simulated third-party platform 503 outage (refusing checkout)"
            }),
        ));
    }
    let now = unix_now_secs();
    let (status, resp) = apply_directory_checkout(&mut state, envelope, now);
    if status == 200 {
        save_presence_state(state_dir, &state)?;
    }
    Ok((status, resp))
}

/// 处理 `GET /.well-known/ifay-presence/discover` 请求。
pub fn well_known_discover(
    state_dir: &Path,
    query: &str,
    tags: &[String],
    platform_opt: Option<&str>,
) -> Result<(u16, Value), CliError> {
    let mut state = load_presence_state(state_dir)?;
    if state.sandbox_simulate_503 {
        return Ok((
            503,
            json!({
                "ok": false,
                "error": "SANDBOX_SIMULATED_503_OUTAGE",
                "detail": "Simulated third-party platform 503 outage"
            }),
        ));
    }
    let now = unix_now_secs();
    if prune_expired_sandbox_listings(&mut state, now) {
        save_presence_state(state_dir, &state)?;
    }

    let q_lower = query.trim().to_ascii_lowercase();
    let req_tags: Vec<String> = tags
        .iter()
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let platform_filter = platform_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut listings = Vec::new();
    for item in &state.sandbox_listings {
        if let Some(ref pf) = platform_filter {
            if &item.platform_id != pf {
                continue;
            }
        }
        if !req_tags.is_empty() {
            let card_tags: BTreeSet<String> = item
                .profile_card
                .get("tags")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .collect()
                })
                .unwrap_or_default();
            if !req_tags.iter().all(|t| card_tags.contains(t)) {
                continue;
            }
        }
        if !q_lower.is_empty() {
            let haystack = format!(
                "{} {} {}",
                item.platform_id, item.channel_id, item.profile_card
            )
            .to_ascii_lowercase();
            if !haystack.contains(&q_lower) {
                continue;
            }
        }
        listings.push(item.clone());
    }

    Ok((200, json!({ "ok": true, "listings": listings })))
}

// ============================================================================
// 内部目录验签引擎、HKDF-SHA256、存储与 HTTP 传输辅助函数
// ============================================================================

fn apply_directory_checkin(
    state: &mut StoredPresenceState,
    envelope: &Value,
    now_sec: u64,
) -> (u16, Value) {
    if state.sandbox_simulate_503 {
        return (
            503,
            json!({
                "ok": false,
                "error": "SANDBOX_SIMULATED_503_OUTAGE",
                "detail": "Simulated third-party platform 503 outage"
            }),
        );
    }
    let Some((core, signature_hex)) = split_envelope_signature(envelope) else {
        return (400, json!({ "ok": false, "error": "LEASE_INVALID" }));
    };
    if core.get("domain").and_then(Value::as_str) != Some(PRESENCE_DOMAIN)
        || core.get("action").and_then(Value::as_str) != Some("CHECK_IN")
    {
        return (400, json!({ "ok": false, "error": "LEASE_INVALID" }));
    }
    if contains_forbidden_root_id(&core) {
        return (
            400,
            json!({ "ok": false, "error": "ROOT_ID_LEAKAGE_FORBIDDEN" }),
        );
    }
    let raw_platform = core.get("platformId").and_then(Value::as_str).unwrap_or("");
    let Ok(norm_platform) = normalize_channel_platform_id(raw_platform) else {
        return (400, json!({ "ok": false, "error": "LEASE_INVALID" }));
    };
    let Some(ttl_sec) = core.get("ttlSec").and_then(Value::as_u64) else {
        return (400, json!({ "ok": false, "error": "LEASE_INVALID" }));
    };
    if ttl_sec == 0 || ttl_sec > MAX_DIRECTORY_TTL_SEC {
        return (400, json!({ "ok": false, "error": "LEASE_INVALID" }));
    }

    let channel_id = core
        .get("channelId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let pub_hex = core
        .get("channelPublicKeyHex")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if let Err(err_code) =
        verify_self_certifying_channel_signature(&channel_id, &pub_hex, &core, &signature_hex)
    {
        return (400, json!({ "ok": false, "error": err_code }));
    }

    let expires_at_sec = now_sec.saturating_add(ttl_sec);
    let profile_card = core
        .get("profileCard")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let contact_endpoint = core
        .get("contactEndpoint")
        .and_then(Value::as_str)
        .map(str::to_owned);

    state
        .sandbox_listings
        .retain(|item| item.channel_id != channel_id);
    state.sandbox_listings.push(DirectoryListingRecord {
        channel_id: channel_id.clone(),
        channel_public_key_hex: pub_hex,
        platform_id: norm_platform.clone(),
        profile_card,
        contact_endpoint,
        checked_in_at_sec: now_sec,
        expires_at_sec,
    });

    (
        200,
        json!({
            "ok": true,
            "value": {
                "status": "ONLINE",
                "platformId": norm_platform,
                "channelId": channel_id,
                "checkedInAtSec": now_sec,
                "expiresAtSec": expires_at_sec,
            }
        }),
    )
}

fn apply_directory_renew(
    state: &mut StoredPresenceState,
    envelope: &Value,
    now_sec: u64,
) -> (u16, Value) {
    if state.sandbox_simulate_503 {
        return (
            503,
            json!({
                "ok": false,
                "error": "SANDBOX_SIMULATED_503_OUTAGE",
                "detail": "Simulated third-party platform 503 outage"
            }),
        );
    }
    let Some((core, signature_hex)) = split_envelope_signature(envelope) else {
        return (400, json!({ "ok": false, "error": "LEASE_INVALID" }));
    };
    if core.get("domain").and_then(Value::as_str) != Some(PRESENCE_DOMAIN)
        || core.get("action").and_then(Value::as_str) != Some("RENEW")
    {
        return (400, json!({ "ok": false, "error": "LEASE_INVALID" }));
    }
    if contains_forbidden_root_id(&core) {
        return (
            400,
            json!({ "ok": false, "error": "ROOT_ID_LEAKAGE_FORBIDDEN" }),
        );
    }
    let norm_platform = core
        .get("platformId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let channel_id = core
        .get("channelId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let Some(existing_idx) = state.sandbox_listings.iter().position(|item| {
        item.channel_id == channel_id
            && item.platform_id == norm_platform
            && item.expires_at_sec > now_sec
    }) else {
        return (400, json!({ "ok": false, "error": "LISTING_NOT_FOUND" }));
    };

    let existing_pub = state.sandbox_listings[existing_idx]
        .channel_public_key_hex
        .clone();
    if let Err(err_code) =
        verify_self_certifying_channel_signature(&channel_id, &existing_pub, &core, &signature_hex)
    {
        return (400, json!({ "ok": false, "error": err_code }));
    }

    let ttl_sec = core
        .get("ttlSec")
        .and_then(Value::as_u64)
        .unwrap_or(MAX_DIRECTORY_TTL_SEC)
        .min(MAX_DIRECTORY_TTL_SEC);
    if ttl_sec == 0 {
        return (400, json!({ "ok": false, "error": "LEASE_INVALID" }));
    }

    let new_expires = now_sec.saturating_add(ttl_sec);
    let listing = &mut state.sandbox_listings[existing_idx];
    listing.expires_at_sec = new_expires;
    if let Some(card) = core.get("profileCard") {
        listing.profile_card = card.clone();
    }
    if let Some(ep) = core.get("contactEndpoint") {
        listing.contact_endpoint = ep.as_str().map(str::to_owned);
    }

    (
        200,
        json!({
            "ok": true,
            "value": {
                "status": "RENEWED",
                "platformId": norm_platform,
                "channelId": channel_id,
                "expiresAtSec": new_expires,
            }
        }),
    )
}

fn apply_directory_checkout(
    state: &mut StoredPresenceState,
    envelope: &Value,
    now_sec: u64,
) -> (u16, Value) {
    if state.sandbox_simulate_503 {
        return (
            503,
            json!({
                "ok": false,
                "error": "SANDBOX_SIMULATED_503_OUTAGE",
                "detail": "Simulated third-party platform 503 outage (refusing checkout)"
            }),
        );
    }
    let Some((core, signature_hex)) = split_envelope_signature(envelope) else {
        return (400, json!({ "ok": false, "error": "LEASE_INVALID" }));
    };
    if core.get("domain").and_then(Value::as_str) != Some(PRESENCE_DOMAIN)
        || core.get("action").and_then(Value::as_str) != Some("CHECK_OUT")
    {
        return (400, json!({ "ok": false, "error": "LEASE_INVALID" }));
    }
    let mode_str = core.get("mode").and_then(Value::as_str).unwrap_or("");
    if mode_str != "HIDE" && mode_str != "SEVER" {
        return (
            400,
            json!({ "ok": false, "error": "INVALID_CHECKOUT_MODE" }),
        );
    }
    let norm_platform = core
        .get("platformId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let channel_id = core
        .get("channelId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let Some(existing_idx) = state
        .sandbox_listings
        .iter()
        .position(|item| item.channel_id == channel_id && item.platform_id == norm_platform)
    else {
        return (400, json!({ "ok": false, "error": "LISTING_NOT_FOUND" }));
    };

    let existing_pub = state.sandbox_listings[existing_idx]
        .channel_public_key_hex
        .clone();
    if let Err(err_code) =
        verify_self_certifying_channel_signature(&channel_id, &existing_pub, &core, &signature_hex)
    {
        return (400, json!({ "ok": false, "error": err_code }));
    }

    state.sandbox_listings.remove(existing_idx);
    (
        200,
        json!({
            "ok": true,
            "value": {
                "status": "OFFLINE",
                "mode": mode_str,
                "platformId": norm_platform,
                "channelId": channel_id,
                "checkedOutAtSec": now_sec,
            }
        }),
    )
}

fn verify_self_certifying_channel_signature(
    channel_id: &str,
    channel_public_key_hex: &str,
    core_obj: &Value,
    signature_hex: &str,
) -> Result<(), &'static str> {
    if !matches_channel_facet_public_key(channel_id, channel_public_key_hex) {
        let norm_id = channel_id.trim().to_ascii_lowercase();
        let valid_id_syntax = norm_id.strip_prefix(CHANNEL_FACET_PREFIX).is_some_and(|r| {
            (16..=64).contains(&r.len())
                && r.bytes()
                    .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
        });
        if !valid_id_syntax {
            return Err("INVALID_CHANNEL_ID");
        }
        if decode_hex_exact(channel_public_key_hex, 32).is_none() {
            return Err("SIGNATURE_INVALID");
        }
        return Err("INVALID_CHANNEL_ID");
    }

    let Some(pub_vec) = decode_hex_exact(channel_public_key_hex, 32) else {
        return Err("SIGNATURE_INVALID");
    };
    let mut pub_arr = [0u8; 32];
    pub_arr.copy_from_slice(&pub_vec);
    let Ok(verifying_key) = VerifyingKey::from_bytes(&pub_arr) else {
        return Err("SIGNATURE_INVALID");
    };

    let Some(sig_vec) = decode_hex_exact(signature_hex, 64) else {
        return Err("SIGNATURE_INVALID");
    };
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&sig_vec);
    let signature = Signature::from_bytes(&sig_arr);

    let Ok(canonical) = jcs_canonicalize(core_obj) else {
        return Err("SIGNATURE_INVALID");
    };
    verifying_key
        .verify_strict(canonical.as_bytes(), &signature)
        .map_err(|_| "SIGNATURE_INVALID")
}

fn split_envelope_signature(envelope: &Value) -> Option<(Value, String)> {
    let obj = envelope.as_object()?;
    let sig_hex = obj.get("signatureHex")?.as_str()?.to_owned();
    let mut core_map = Map::new();
    for (k, v) in obj {
        if k != "signatureHex" {
            core_map.insert(k.clone(), v.clone());
        }
    }
    Some((Value::Object(core_map), sig_hex))
}

fn attach_signature(core_obj: &Value, signature_hex: &str) -> Value {
    let mut map = core_obj.as_object().cloned().unwrap_or_default();
    map.insert(
        "signatureHex".to_owned(),
        Value::String(signature_hex.to_owned()),
    );
    Value::Object(map)
}

/// 递归检测任意 JSON 值中是否包含禁止外发的明文 `hid_<base32>` 或 `ifay_<base32>` 根标识。
#[must_use]
pub fn contains_forbidden_root_id(value: &Value) -> bool {
    match value {
        Value::String(s) => {
            let lower = s.to_ascii_lowercase();
            contains_prefixed_base32_token(&lower, "hid_")
                || contains_prefixed_base32_token(&lower, "ifay_")
        }
        Value::Array(arr) => arr.iter().any(contains_forbidden_root_id),
        Value::Object(map) => map.iter().any(|(k, v)| {
            let lower_k = k.to_ascii_lowercase();
            contains_prefixed_base32_token(&lower_k, "hid_")
                || contains_prefixed_base32_token(&lower_k, "ifay_")
                || contains_forbidden_root_id(v)
        }),
        _ => false,
    }
}

fn contains_prefixed_base32_token(lower_haystack: &str, prefix: &str) -> bool {
    let bytes = lower_haystack.as_bytes();
    let pbytes = prefix.as_bytes();
    if bytes.len() < pbytes.len() + 16 {
        return false;
    }
    let mut idx = 0usize;
    while idx + pbytes.len() + 16 <= bytes.len() {
        if &bytes[idx..idx + pbytes.len()] == pbytes {
            let prev_is_word = idx > 0 && is_word_byte(bytes[idx - 1]);
            if !prev_is_word {
                let mut end = idx + pbytes.len();
                while end < bytes.len()
                    && (bytes[end].is_ascii_lowercase() || (b'2'..=b'7').contains(&bytes[end]))
                {
                    end += 1;
                }
                let body_len = end - (idx + pbytes.len());
                let next_is_word = end < bytes.len() && is_word_byte(bytes[end]);
                if body_len >= 16 && !next_is_word {
                    return true;
                }
            }
        }
        idx += 1;
    }
    false
}

const fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    k_block.fill(0);

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();
    ipad.fill(0);

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let outer_digest = outer.finalize();
    opad.fill(0);

    let mut out = [0u8; 32];
    out.copy_from_slice(&outer_digest);
    out
}

/// 纯安全 Rust RFC 5869 `HKDF-SHA256`（32 字节输出，与 Node `crypto.hkdfSync("sha256", ...)` 字节级一致）。
#[must_use]
pub fn hkdf_sha256_32(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let zero_salt = [0u8; 32];
    let actual_salt = if salt.is_empty() {
        &zero_salt[..]
    } else {
        salt
    };
    let mut prk = hmac_sha256(actual_salt, ikm);
    let mut expand_input = Vec::with_capacity(info.len() + 1);
    expand_input.extend_from_slice(info);
    expand_input.push(0x01);
    let okm = hmac_sha256(&prk, &expand_input);
    prk.fill(0);
    expand_input.fill(0);
    okm
}

fn decode_hex_exact(hex_str: &str, expected_bytes: usize) -> Option<Vec<u8>> {
    let trimmed = hex_str.trim();
    if trimmed.len() != expected_bytes * 2 {
        return None;
    }
    let mut out = Vec::with_capacity(expected_bytes);
    for pair in trimmed.as_bytes().chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_peer_id(peer_id: &str) -> Result<String, CliError> {
    let clean = peer_id.trim();
    if clean.is_empty() {
        return Err(CliError::Usage("peer_id must not be empty".to_owned()));
    }
    let lower = clean.to_ascii_lowercase();
    if contains_prefixed_base32_token(&lower, "hid_") {
        return Err(CliError::Usage(
            "ROOT_ID_LEAKAGE_FORBIDDEN: peer_id must never contain plaintext hid_".to_owned(),
        ));
    }
    Ok(clean.to_owned())
}

fn normalize_target_url(target_url: Option<&str>) -> String {
    let Some(raw) = target_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return LOCAL_SANDBOX_TARGET.to_owned();
    };
    if raw.eq_ignore_ascii_case(LOCAL_SANDBOX_TARGET) {
        return LOCAL_SANDBOX_TARGET.to_owned();
    }
    raw.trim_end_matches('/').to_owned()
}

fn find_active_facet_index(
    state: &StoredPresenceState,
    owner_fay_id_opt: Option<&str>,
    norm_platform: &str,
) -> Result<usize, CliError> {
    let owner_filter = owner_fay_id_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    state
        .active_facets
        .iter()
        .position(|f| {
            f.platform_id == norm_platform
                && owner_filter
                    .as_ref()
                    .is_none_or(|o| &f.owner_fay_id == o)
        })
        .ok_or_else(|| {
            CliError::Usage(format!(
                "CHANNEL_PLATFORM_NOT_FOUND: no active chn_ facet found for platform '{norm_platform}'"
            ))
        })
}

fn build_peer_contact_views(state: &StoredPresenceState) -> Vec<PeerContactView> {
    let active_channel_ids: BTreeSet<&str> = state
        .active_facets
        .iter()
        .map(|f| f.channel_id.as_str())
        .collect();
    let burned_channel_ids: BTreeSet<&str> = state
        .burned_facets
        .iter()
        .map(|b| b.channel_id.as_str())
        .collect();

    let mut ordered_peers = Vec::new();
    for (pid, _) in &state.peer_links {
        if !ordered_peers.contains(pid) {
            ordered_peers.push(pid.clone());
        }
    }

    let mut views = Vec::with_capacity(ordered_peers.len());
    for pid in ordered_peers {
        let links: Vec<PeerChannelLink> = state
            .peer_links
            .iter()
            .filter(|(p, _)| p == &pid)
            .map(|(_, l)| l.clone())
            .collect();
        let mut active_platforms = Vec::new();
        for link in &links {
            let channel_alive = active_channel_ids.contains(link.channel_id.as_str())
                && !burned_channel_ids.contains(link.channel_id.as_str());
            if link.status == PeerLinkStatus::Active
                && channel_alive
                && !active_platforms.contains(&link.platform_id)
            {
                active_platforms.push(link.platform_id.clone());
            }
        }
        let reachable = !active_platforms.is_empty();
        views.push(PeerContactView {
            peer_id: pid,
            reachable,
            active_platforms,
            links,
        });
    }
    views
}

fn prune_expired_sandbox_listings(state: &mut StoredPresenceState, now_sec: u64) -> bool {
    let before = state.sandbox_listings.len();
    state
        .sandbox_listings
        .retain(|item| item.expires_at_sec > now_sec);
    state.sandbox_listings.len() != before
}

fn load_presence_state(state_dir: &Path) -> Result<StoredPresenceState, CliError> {
    let path = state_dir.join(PRESENCE_STATE_FILENAME);
    if !path.exists() {
        return Ok(StoredPresenceState::default());
    }
    let raw = fs::read_to_string(&path).map_err(|err| CliError::Io {
        path: path.display().to_string(),
        detail: format!("failed to read presence_state.json: {err}"),
    })?;
    serde_json::from_str(&raw).map_err(|err| CliError::Io {
        path: path.display().to_string(),
        detail: format!("corrupted presence_state.json: {err}"),
    })
}

fn save_presence_state(state_dir: &Path, state: &StoredPresenceState) -> Result<(), CliError> {
    fs::create_dir_all(state_dir).map_err(|err| CliError::Io {
        path: state_dir.display().to_string(),
        detail: err.to_string(),
    })?;
    let path = state_dir.join(PRESENCE_STATE_FILENAME);
    let pretty = serde_json::to_string_pretty(state).map_err(|err| CliError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    fs::write(&path, pretty).map_err(|err| CliError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn post_remote_presence_json(
    origin_url: &str,
    subpath: &str,
    envelope: &Value,
) -> Result<(u16, Value), CliError> {
    let (host_port, base_path) = parse_http_origin(origin_url)?;
    let full_path = format!("{base_path}{PRESENCE_WELL_KNOWN_PREFIX}/{subpath}");
    let body_bytes = serde_json::to_vec(envelope).map_err(|err| CliError::Io {
        path: origin_url.to_owned(),
        detail: err.to_string(),
    })?;

    let mut stream = connect_http_socket(&host_port, origin_url)?;
    let req_head = format!(
        "POST {full_path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    );
    stream
        .write_all(req_head.as_bytes())
        .and_then(|()| stream.write_all(&body_bytes))
        .and_then(|()| stream.flush())
        .map_err(|err| CliError::Io {
            path: origin_url.to_owned(),
            detail: format!("presence HTTP POST write failed: {err}"),
        })?;

    read_presence_http_json(&stream, origin_url)
}

fn get_remote_presence_discover(
    origin_url: &str,
    query: &str,
    tags: &[String],
    platform_opt: Option<&str>,
) -> Result<(u16, Value), CliError> {
    let (host_port, base_path) = parse_http_origin(origin_url)?;
    let mut qs_parts = Vec::new();
    if !query.trim().is_empty() {
        qs_parts.push(format!("q={}", url_encode_component(query.trim())));
    }
    let joined_tags: Vec<&str> = tags
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    if !joined_tags.is_empty() {
        qs_parts.push(format!(
            "tags={}",
            url_encode_component(&joined_tags.join(","))
        ));
    }
    if let Some(pf) = platform_opt.map(str::trim).filter(|s| !s.is_empty()) {
        qs_parts.push(format!("platform={}", url_encode_component(pf)));
    }
    let qs = if qs_parts.is_empty() {
        String::new()
    } else {
        format!("?{}", qs_parts.join("&"))
    };
    let full_path = format!("{base_path}{PRESENCE_WELL_KNOWN_PREFIX}/discover{qs}");

    let mut stream = connect_http_socket(&host_port, origin_url)?;
    let req_head = format!(
        "GET {full_path} HTTP/1.1\r\nHost: {host_port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req_head.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|err| CliError::Io {
            path: origin_url.to_owned(),
            detail: format!("presence HTTP GET write failed: {err}"),
        })?;

    read_presence_http_json(&stream, origin_url)
}

fn parse_http_origin(origin_url: &str) -> Result<(String, String), CliError> {
    let trimmed = origin_url.trim();
    let Some(without_scheme) = trimmed.strip_prefix("http://") else {
        return Err(CliError::Usage(format!(
            "PLATFORM_UNREACHABLE: expected 'http://host:port' or 'local-sandbox', got '{trimmed}'"
        )));
    };
    let (authority, rest) = match without_scheme.split_once('/') {
        Some((a, r)) => (a, format!("/{}", r.trim_matches('/'))),
        None => (without_scheme, String::new()),
    };
    if authority.is_empty() {
        return Err(CliError::Usage(
            "PLATFORM_UNREACHABLE: empty HTTP host".to_owned(),
        ));
    }
    let host_port = if authority.contains(':') {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };
    let clean_base = if rest == "/" { String::new() } else { rest };
    Ok((host_port, clean_base))
}

fn connect_http_socket(host_port: &str, origin_url: &str) -> Result<TcpStream, CliError> {
    let addrs: Vec<SocketAddr> = host_port
        .to_socket_addrs()
        .map_err(|err| CliError::Io {
            path: origin_url.to_owned(),
            detail: format!("DNS/address resolution failed for {host_port}: {err}"),
        })?
        .collect();
    let Some(first_addr) = addrs.first() else {
        return Err(CliError::Io {
            path: origin_url.to_owned(),
            detail: format!("no socket address resolved for {host_port}"),
        });
    };
    let stream = TcpStream::connect_timeout(first_addr, Duration::from_secs(3)).map_err(|err| {
        CliError::Io {
            path: origin_url.to_owned(),
            detail: format!("PLATFORM_UNREACHABLE: connect failed to {host_port}: {err}"),
        }
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    Ok(stream)
}

fn read_presence_http_json(stream: &TcpStream, origin_url: &str) -> Result<(u16, Value), CliError> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .map_err(|err| CliError::Io {
            path: origin_url.to_owned(),
            detail: format!("failed reading HTTP status line: {err}"),
        })?;
    if n == 0 {
        return Err(CliError::Io {
            path: origin_url.to_owned(),
            detail: "empty HTTP response from presence server".to_owned(),
        });
    }
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);

    let mut content_len: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let bytes_read = reader.read_line(&mut line).unwrap_or(0);
        if bytes_read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().ok();
            } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let raw_body = if let Some(len) = content_len {
        let capped = len.min(8 * 1024 * 1024);
        let mut buf = vec![0u8; capped];
        if capped > 0 {
            reader.read_exact(&mut buf).map_err(|err| CliError::Io {
                path: origin_url.to_owned(),
                detail: format!("incomplete HTTP body: {err}"),
            })?;
        }
        buf
    } else if chunked {
        let mut out = Vec::new();
        loop {
            let mut sz_line = String::new();
            if reader.read_line(&mut sz_line).unwrap_or(0) == 0 {
                break;
            }
            let hex_part = sz_line.trim().split(';').next().unwrap_or("0");
            let Ok(sz) = usize::from_str_radix(hex_part, 16) else {
                break;
            };
            if sz == 0 || out.len().saturating_add(sz) > 8 * 1024 * 1024 {
                break;
            }
            let mut chunk = vec![0u8; sz];
            if reader.read_exact(&mut chunk).is_err() {
                break;
            }
            out.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
        out
    } else {
        let mut rest = Vec::new();
        let _ = reader.read_to_end(&mut rest);
        rest
    };

    let parsed = serde_json::from_slice::<Value>(&raw_body)
        .unwrap_or_else(|_| json!({ "ok": false, "error": format!("HTTP_{status_code}") }));
    Ok((status_code, parsed))
}

fn url_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names
)]
mod tests {
    use super::{
        contains_forbidden_root_id, derive_channel_facet_raw, get_presence_status,
        matches_channel_facet_public_key, presence_checkin, presence_checkout,
        presence_connect_peer, presence_discover, presence_promote_peer, set_sandbox_outage,
        well_known_checkin, CheckInInput, CheckoutMode, PRESENCE_DOMAIN, PRESENCE_PROTOCOL_VERSION,
    };
    use serde_json::json;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> std::path::PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("fayger-presence-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn golden_vector_matches_node_fayid_derive_channel_facet_byte_for_byte() {
        // Golden vector generated directly from `@ifay/fayid/src/channel-facet.mjs`:
        // masterSeed = [0x42; 32], ownerFayId = "ifay_abcdefghijklmnopqrstuvwxyz",
        // platformId = "org_zhipin", epochNonce = [0x11; 16].
        let master_seed = [0x42u8; 32];
        let epoch_nonce = [0x11u8; 16];
        let mut derived = derive_channel_facet_raw(
            &master_seed,
            "ifay_abcdefghijklmnopqrstuvwxyz",
            "org_zhipin",
            &epoch_nonce,
            1_700_000_000,
            86_400,
        )
        .expect("derive golden channel facet");

        assert_eq!(
            derived.channel_id,
            "chn_xv2qjnmicqqf3lqa77dknnx2xxppzjlvahfgx2ufw5qyqoxz3s5q"
        );
        assert_eq!(
            derived.public_key_hex,
            "49f3015011909795d83f13f3678c1cc262ecf6b159099231ba9b2ba26206373e"
        );
        assert!(matches_channel_facet_public_key(
            &derived.channel_id,
            &derived.public_key_hex
        ));

        let sample_sig = derived
            .sign_jcs_hex(&json!({
                "action": "CHECK_IN",
                "platformId": "org_zhipin",
                "ttlSec": 86_400
            }))
            .expect("sign jcs");
        assert_eq!(
            sample_sig,
            "9cd4e0f9d0fc53622b99a2edd41b20e08163723b3578313fda340d46e0a806032cbe6f37a387540857c3d8faa6b3510cda77d815bd293c01022cf5b8ffb38501"
        );

        derived.zeroize_seed();
        assert_eq!(derived.derived_seed, [0u8; 32]);
    }

    #[test]
    fn rejects_root_id_leakage_and_enforces_one_platform_one_facet() {
        let dir = temp_dir();
        assert!(contains_forbidden_root_id(&json!({
            "bio": "Contact me at hid_abcdefghijklmnopqrstuvwxyz"
        })));
        assert!(contains_forbidden_root_id(&json!({
            "owner": "ifay_abcdefghijklmnopqrstuvwxyz"
        })));

        // Reject check-in containing leaked ifay_ in profile card
        let leak_err = presence_checkin(
            &dir,
            &CheckInInput {
                owner_fay_id: None,
                platform_id: "org_zhipin-sandbox".to_owned(),
                target_url: None,
                role: Some("Leaked ifay_abcdefghijklmnopqrstuvwxyz".to_owned()),
                tags: vec![],
                summary: None,
                ttl_sec: 3600,
            },
        )
        .expect_err("must reject root id leak");
        assert!(leak_err.to_string().contains("ROOT_ID_LEAKAGE_FORBIDDEN"));

        // Direct well-known directory check also rejects root id leak
        let (code, body) = well_known_checkin(
            &dir,
            &json!({
                "version": PRESENCE_PROTOCOL_VERSION,
                "domain": PRESENCE_DOMAIN,
                "action": "CHECK_IN",
                "platformId": "org_zhipin-sandbox",
                "channelId": "chn_xv2qjnmicqqf3lqa77dknnx2xxppzjlvahfgx2ufw5qyqoxz3s5q",
                "channelPublicKeyHex": "49f3015011909795d83f13f3678c1cc262ecf6b159099231ba9b2ba26206373e",
                "profileCard": { "note": "hid_abcdefghijklmnopqrstuvwxyz" },
                "ttlSec": 3600,
                "signatureHex": "00"
            }),
        )
        .expect("well_known_checkin");
        assert_eq!(code, 400);
        assert_eq!(body["error"], "ROOT_ID_LEAKAGE_FORBIDDEN");

        // Valid check-in succeeds
        let receipt = presence_checkin(
            &dir,
            &CheckInInput {
                owner_fay_id: None,
                platform_id: "org_zhipin-sandbox".to_owned(),
                target_url: None,
                role: Some("Rust Kernel Engineer".to_owned()),
                tags: vec!["rust".to_owned(), "cap".to_owned()],
                summary: None,
                ttl_sec: 3600,
            },
        )
        .expect("first checkin");
        assert!(receipt.channel_id.starts_with("chn_"));

        // Second concurrent check-in on same platform is blocked (1-Platform-1-Facet)
        let dup_err = presence_checkin(
            &dir,
            &CheckInInput {
                owner_fay_id: Some(receipt.owner_fay_id.clone()),
                platform_id: "org_zhipin-sandbox".to_owned(),
                target_url: None,
                role: Some("Sockpuppet".to_owned()),
                tags: vec![],
                summary: None,
                ttl_sec: 3600,
            },
        )
        .expect_err("duplicate active platform must fail");
        assert!(dup_err
            .to_string()
            .contains("CHANNEL_PLATFORM_ALREADY_ACTIVE"));

        let discovered =
            presence_discover(&dir, None, "kernel", &["rust".to_owned()], None).expect("discover");
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].channel_id, receipt.channel_id);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_channel_or_promote_and_unilateral_sever_under_simulated_503_outage() {
        let dir = temp_dir();
        let c1 = presence_checkin(
            &dir,
            &CheckInInput {
                owner_fay_id: None,
                platform_id: "org_zhipin-sandbox".to_owned(),
                target_url: None,
                role: Some("Systems Architect".to_owned()),
                tags: vec!["rust".to_owned()],
                summary: None,
                ttl_sec: 3600,
            },
        )
        .expect("checkin zhipin");
        let _c2 = presence_checkin(
            &dir,
            &CheckInInput {
                owner_fay_id: Some(c1.owner_fay_id.clone()),
                platform_id: "org_rust-community".to_owned(),
                target_url: None,
                role: Some("Crate Maintainer".to_owned()),
                tags: vec!["rust".to_owned()],
                summary: None,
                ttl_sec: 3600,
            },
        )
        .expect("checkin rust community");

        // Alice: zhipin only; Bob: zhipin + rust-community; Carol: zhipin -> promoted to direct:trusted
        let _ = presence_connect_peer(&dir, None, "peer_alice", "org_zhipin-sandbox")
            .expect("connect alice");
        let _ = presence_connect_peer(&dir, None, "peer_bob", "org_zhipin-sandbox")
            .expect("connect bob 1");
        let _ = presence_connect_peer(&dir, None, "peer_bob", "org_rust-community")
            .expect("connect bob 2");
        let _ = presence_connect_peer(&dir, None, "peer_carol", "org_zhipin-sandbox")
            .expect("connect carol");
        let promo = presence_promote_peer(&dir, None, "peer_carol", "org_zhipin-sandbox")
            .expect("promote carol");
        assert_eq!(promo.target_platform_id, "direct:trusted");
        assert_ne!(promo.direct_channel_id, c1.channel_id);

        // Simulate third-party platform 503 outage!
        let _ = set_sandbox_outage(&dir, true).expect("enable 503 outage");

        // Execute SEVER on org_zhipin-sandbox during 503 outage
        let out = presence_checkout(
            &dir,
            Some(&c1.owner_fay_id),
            "org_zhipin-sandbox",
            CheckoutMode::Sever,
            Some("hiring-season-finished"),
        )
        .expect("unilateral sever must succeed despite 503");

        assert!(!out.remote_checkout_ack);
        assert!(out.remote_error.as_deref().unwrap_or("").contains("503"));
        assert!(out.local_key_destroyed);
        let report = out.sever_report.expect("sever report");
        assert_eq!(report.disconnected_peers, vec!["peer_alice".to_owned()]);
        assert!(report
            .still_reachable_peers
            .contains(&"peer_bob".to_owned()));
        assert!(report
            .still_reachable_peers
            .contains(&"peer_carol".to_owned()));

        // Verify disk state contains tombstone and no active zhipin seed
        let status = get_presence_status(&dir, Some(&c1.owner_fay_id)).expect("status");
        assert_eq!(status.burned_facets.len(), 1);
        assert_eq!(status.burned_facets[0].channel_id, c1.channel_id);
        assert!(!status
            .active_facets
            .iter()
            .any(|f| f.platform_id == "org_zhipin-sandbox"));

        let alice = status
            .peers
            .iter()
            .find(|p| p.peer_id == "peer_alice")
            .expect("alice");
        let bob = status
            .peers
            .iter()
            .find(|p| p.peer_id == "peer_bob")
            .expect("bob");
        let carol = status
            .peers
            .iter()
            .find(|p| p.peer_id == "peer_carol")
            .expect("carol");
        assert!(!alice.reachable);
        assert!(bob.reachable);
        assert_eq!(bob.active_platforms, vec!["org_rust-community".to_owned()]);
        assert!(carol.reachable);
        assert_eq!(carol.active_platforms, vec!["direct:trusted".to_owned()]);

        let _ = fs::remove_dir_all(&dir);
    }
}
