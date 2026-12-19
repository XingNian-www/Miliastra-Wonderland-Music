//! 酷狗音乐公开接口适配器（纯 Rust 内置直连官方接口）。

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use md5::compute;
use rand::{Rng, distributions::Alphanumeric};
use reqwest::{Client, StatusCode};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::catalog::{
    AccountStatusCache, CatalogError, PlaybackEligibility, ProviderSearchCandidate, SourceAdapter,
    account_status_error_code,
};
use crate::credentials::{CredentialStore, ProviderCredential};
use crate::domain::{ResolverLocator, SearchSpec, Song, SongKey, StreamSource};
use crate::lyrics::{TimedLyrics, parse_lrc_pair};

use super::kugou_crypto::{
    KUGOU_LITE_RSA_PUBLIC_KEY, KugouCryptoError, aes_cbc_decrypt_hex, aes_cbc_encrypt_hex,
    decode_krc_base64, md5_hex, playlist_aes_decrypt_base64, playlist_aes_encrypt_base64,
    rsa_pkcs1_encrypt_hex, rsa_raw_encrypt_hex,
};

const PROVIDER: &str = "kugou";

/// 酷狗测试版（概念版/lite）Android API 的签名盐值。
const KUGOU_LITE_SIGN_SALT: &str = "LnT6xpN3khm36zse0QzvmgTZ3waWdRSA";
const KUGOU_LITE_SIGN_KEY_SALT: &str = "185672dd44712f60bb1736df5a377e82";
const KUGOU_LITE_APPID: i64 = 3116;
const KUGOU_LITE_CLIENTVER: i64 = 11440;
/// 标准 Android 版本参数；歌词等公共接口按官方标准版参数请求。
const KUGOU_ANDROID_APPID: i64 = 1005;
const KUGOU_ANDROID_CLIENTVER: i64 = 20489;
/// 登录续期端点与固定密钥（上游 module/login_token.js）。
///
/// 请求经 `gateway.kugou.com` 发出，并用 `x-router` 头路由到 `login.user.kugou.com`，
/// 与上游 `module/login.js` 的做法完全一致。不能直接请求
/// `https://login.user.kugou.com/v5/login_by_token`：该主机证书只含 `*.kugou.com`，
/// 而通配符不覆盖 `login.user.` 这个两级子域，严格 TLS 校验证书必然失败，
/// 续期在传输层就会中断（用户可见后果是刷新静默失效、token 过期即掉登录）。
/// `x-router` 是酷狗网关的内部路由头；若上游调整路由方式需重新复核此约定。
const URL_LOGIN_BY_TOKEN: &str = "https://gateway.kugou.com/v5/login_by_token";
/// `/v5/login_by_token` 的路由目标。仅用于 `x-router` 请求头，不用于拼接 URL。
const KUGOU_LOGIN_ROUTER: &str = "login.user.kugou.com";
const KUGOU_LITE_LOGIN_TOKEN_KEY: &str = "c24f74ca2820225badc01946dba4fdf7";
const KUGOU_LITE_LOGIN_TOKEN_IV: &str = "adc01946dba4fdf7";
const KUGOU_LITE_LOGIN_T2_KEY: &str = "fd14b35e3f81af3817a20ae7adae7020";
const KUGOU_LITE_LOGIN_T2_IV: &str = "17a20ae7adae7020";
const KUGOU_LITE_LOGIN_T1_KEY: &str = "5e4ef500e9597fe004bd09a46d8add98";
const KUGOU_LITE_LOGIN_T1_IV: &str = "04bd09a46d8add98";
/// 固定的客户端签名串，官方客户端在此接口上恒定发送。
const KUGOU_LOGIN_T3: &str = "MCwwLDAsMCwwLDAsMCwwLDA=";
/// t2 中的固定常量（上游与官方客户端一致）。
const KUGOU_LOGIN_T2_CONST: &str = "0f607264fc6318a92b9e13c65db7cd3c";

// ---------------------------------------------------------------------------
// 概念版（lite）手机号验证码登录
// ---------------------------------------------------------------------------
//
// 网页扫码登录只能拿到 Web 会话 Cookie，`KuGoo` 里的 `t1` 恒为空且不会产生
// `KUGOU_API_TOKEN`，因此那类凭据在协议上无法自动续期。概念版验证码登录是唯一
// 能在登录阶段就拿到设备绑定 `t1` / `vip_token` 的路径（上游 module/login_cellphone.js）。
//
// 端点选 `loginserviceretry.kugou.com`：它是单层子域，`*.kugou.com` 证书可以覆盖，
// 严格 TLS 校验天然通过。上游写的是 `http://login.user.kugou.com`（那个主机的证书
// 不覆盖两级子域），这里不使用它。
const URL_SEND_MOBILE_CODE: &str = "https://loginserviceretry.kugou.com/v7/send_mobile_code";
const URL_LOGIN_BY_VERIFYCODE: &str = "https://loginserviceretry.kugou.com/v7/login_by_verifycode";
/// 验证码登录接口要求的专用 UA（上游 module/login_cellphone.js 固定值）。
const KUGOU_LOGIN_UA: &str = "Android16-1070-11440-130-0-LOGIN-wifi";
/// 发送验证码的业务号（上游 captcha_sent.js 固定值）。
const KUGOU_MOBILE_CODE_BUSINESS_ID: i64 = 5;
/// 验证码登录的 plat 参数（上游 login_cellphone.js 固定值）。
const KUGOU_LOGIN_PLAT: i64 = 1;
/// 概念版登录请求体里的 gitversion（上游固定值）。
const KUGOU_LOGIN_GITVERSION: &str = "5f0b7c4";

/// `/v7/send_mobile_code` 请求体。
#[derive(Serialize)]
struct KugouSendMobileCodeBody {
    businessid: i64,
    mobile: String,
    plat: i64,
}

/// `/v7/login_by_verifycode` 请求体（概念版分支）。
///
/// 字段顺序沿用官方客户端；Android 签名覆盖该请求体的序列化文本。
#[derive(Serialize)]
struct KugouLoginByVerifyCodeBody {
    plat: i64,
    support_multi: i64,
    t1: String,
    t2: String,
    clienttime_ms: u64,
    mobile: String,
    key: String,
    pk: String,
    params: String,
    dfid: String,
    dev: String,
    gitversion: String,
}

/// 验证码登录 `params` 字段的明文。
#[derive(Serialize)]
struct KugouLoginVerifyParams {
    mobile: String,
    code: String,
}
const KUGOU_UA: &str = "Android15-1070-11083-46-0-DiscoveryDRADProtocol-wifi";
const KUGOU_KG_RFC: &str = "B9EDA08A64250DEFFBCADDEE00F8F25F";
const KUGOU_LITE_URL_VERSION: &str = "11430";
const KUGOU_LITE_URL_PAGE_ID: &str = "967177915";
const KUGOU_LITE_URL_PPAGE_ID: &str = "356753938,823673182,967485191";
const KUGOU_DEVICE_FILE: &str = "kugou-device.json";
/// Web 播放接口使用的签名盐和客户端参数。网页登录得到的 `KuGoo.t`
/// 属于 Web 会话，不能送入上面的 Lite/Android 登录协议。
const KUGOU_WEB_SIGN_SALT: &str = "NVPh5oo715z5DIWAeQlhMDsWXXQV4hwt";
const KUGOU_WEB_SRCAPPID: &str = "2919";
const KUGOU_WEB_CLIENTVER: &str = "20000";
const KUGOU_WEB_APPID: &str = "1014";
const KUGOU_WEB_PLATID: &str = "4";
/// 概念版搜索使用的 versionCode；官方客户端在此请求上覆盖默认 clientver。
const KUGOU_LITE_SEARCH_CLIENTVER: i64 = 201;
const KUGOU_WEB_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";

/// 官方端点
const URL_SEARCH: &str = "https://gateway.kugou.com/v2/search/song";
const URL_SONG_STREAM: &str = "https://gateway.kugou.com/v5/url";
/// 官方 VIP 私密取流端点；Lite 的 /v5/url 无法给出地址时作为兜底。
const URL_PRIV_SONG_STREAM: &str = "https://gateway.kugou.com/v6/priv_url";
/// VIP 私密取流经网关转发到 tracker 服务，与官方客户端行为一致。
const KUGOU_PRIV_SONG_STREAM_ROUTER: &str = "tracker.kugou.com";
const URL_SEARCH_LYRIC: &str = "https://lyrics.kugou.com/v1/search";
const URL_DOWNLOAD_LYRIC: &str = "https://lyrics.kugou.com/download";
const URL_WEB_SONGINFO: &str = "https://wwwapi.kugou.com/play/songinfo";
const URL_YOUTH_UNION_VIP: &str = "https://kugouvip.kugou.com/v1/get_union_vip";
const URL_YOUTH_VIP_CLAIM: &str =
    "https://gateway.kugou.com/youth/v1/recharge/receive_vip_listen_song";
const URL_YOUTH_VIP_UPGRADE: &str =
    "https://gateway.kugou.com/youth/v1/listen_song/upgrade_vip_reward";

/// 酷狗账户/VIP 服务返回的脱敏状态。
#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KugouAccountStatus {
    pub logged_in: bool,
    pub user_id: Option<String>,
    pub nickname: Option<String>,
    pub vip: bool,
    pub vip_type: Option<String>,
    pub vip_expire_at_ms: Option<u64>,
    pub listen_report_available: bool,
}

/// 测试版（概念版/lite）VIP 领取/升级结果。
#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KugouListenReport {
    pub accepted: bool,
    pub vip_days: u32,
    pub message: String,
}

/// get_union_vip 响应解析出的 VIP 状态（测试版/概念版 busi_vip 优先）。
#[derive(Clone, Debug, Default)]
struct UnionVipStatus {
    /// 是否判定为 VIP；`None` 表示响应无法判定。
    active: Option<bool>,
    /// 业务线 VIP 类型（svip/tvip/...），来自 busi_vip。
    product_type: Option<String>,
    /// VIP 到期时间（毫秒），来自 busi_vip 的 vip_end_time。
    expire_at_ms: Option<u64>,
}

#[derive(Clone)]
pub struct KugouAdapter {
    client: Client,
    credentials: CredentialStore,
    legacy_device: Option<KugouDeviceIdentity>,
    /// Web 请求默认直连；仅当酷狗返回 SSA 挑战时才回落到此 WebView2 helper，
    /// 让挑战在真实浏览器上下文内完成。
    login_helper_executable: Option<PathBuf>,
    web_request_lock: Arc<tokio::sync::Mutex<()>>,
    /// 账号状态整体缓存（成功 24 小时/失败 15 分钟），防止轮询频繁打账号接口触发风控。
    account_cache: Arc<std::sync::Mutex<AccountStatusCache>>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct KugouDeviceIdentity {
    guid: String,
    dev: String,
    mac: String,
}

/// /v6/priv_url 请求体；字段顺序沿用官方客户端，Android 签名覆盖该请求体文本。
#[derive(Serialize)]
struct KugouPrivUrlBody {
    area_code: String,
    behavior: String,
    qualities: Vec<String>,
    resource: KugouPrivUrlResource,
    token: String,
    tracker_param: KugouPrivUrlTracker,
    userid: String,
    vip: i64,
}

#[derive(Serialize)]
struct KugouPrivUrlResource {
    album_audio_id: String,
    collect_list_id: String,
    collect_time: u64,
    hash: String,
    id: u64,
    page_id: u64,
    #[serde(rename = "type")]
    resource_type: String,
}

#[derive(Serialize)]
struct KugouPrivUrlTracker {
    all_m: u64,
    auth: String,
    is_free_part: u64,
    key: String,
    module_id: u64,
    need_climax: u64,
    need_xcdn: u64,
    open_time: String,
    pid: String,
    pidversion: String,
    priv_vip_type: String,
    viptoken: String,
}

/// 登录续期返回的 Lite 会话令牌；与 Web 会话令牌分开保存，
/// 让 Lite/Android 请求始终使用设备绑定的令牌。
pub(crate) const KUGOU_LITE_TOKEN_COOKIE: &str = "KUGOU_API_TOKEN";

/// 允许持久化的酷狗凭据 Cookie 名（与 credentials.rs 的校验白名单保持一致）。
/// 刷新接口的 `secu_params` 可能含 token/userid 等仅用于本次请求的键，
/// 它们不进入持久化，避免保存校验失败导致续期结果丢失。
const KUGOU_CREDENTIAL_COOKIE_NAMES: &[&str] = &[
    "KuGoo",
    "dfid",
    "KugouGUID",
    "KUGOU_API_GUID",
    "KUGOU_API_DFID",
    "KUGOU_API_MID",
    "KUGOU_API_MAC",
    "KUGOU_API_DEV",
    KUGOU_LITE_TOKEN_COOKIE,
    "kg_mid",
    "mid",
    "t1",
    "vip_type",
    "vip_token",
];

/// /v5/login_by_token 的 p3 明文；字段顺序与官方客户端一致。
#[derive(Serialize)]
struct KugouLoginP3 {
    clienttime: u64,
    token: String,
}

/// /v5/login_by_token 的 pk 明文：上报本次会话的 AES 密钥种子。
#[derive(Serialize)]
struct KugouLoginPk {
    clienttime_ms: u64,
    key: String,
}

/// /v5/login_by_token 请求体；字段顺序沿用官方客户端。
#[derive(Serialize)]
struct KugouLoginByTokenBody {
    dfid: String,
    p3: String,
    plat: i64,
    t1: String,
    t2: String,
    t3: String,
    pk: String,
    params: String,
    userid: String,
    clienttime_ms: u64,
    dev: String,
}

fn serialize_kugou_body<T: Serialize>(body: &T) -> Result<String, CatalogError> {
    serde_json::to_string(body).map_err(|error| CatalogError::InvalidResponse(error.to_string()))
}

/// 账号 VIP 状态缓存有效期（判定成功时）。
const VIP_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// 判定失败（接口风控/超时）时的短缓存，尽快重试账号接口。
const VIP_CACHE_FAILED_TTL: Duration = Duration::from_secs(15 * 60);

/// 命中酷狗 SSA 人机验证后的冷静期。期间不再向酷狗发起任何请求，
/// 避免重试、换源与继续点歌把风控窗口反复续期（上游 issue 的共识是该状态会自行恢复）。
const KUGOU_VERIFICATION_COOLDOWN: Duration = Duration::from_secs(30 * 60);

/// 「本次请求需要验证」错误码；出现在任意端点都表示 SSA 人机验证。
const KUGOU_VERIFICATION_CODE: i64 = 20028;

/// 两次酷狗请求之间的最小间隔。上游风控会观察请求节奏，
/// 零间隔突发与固定周期都是典型的自动化特征。
const KUGOU_MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(600);
/// 逐请求抖动上限；用时间纳秒取模产生，避免引入随机数依赖。
const KUGOU_REQUEST_JITTER_MS: u32 = 150;

/// 异步请求共用的节奏闸门；持锁等待即串行化，保证最小间隔生效。
static KUGOU_REQUEST_PACER: std::sync::LazyLock<tokio::sync::Mutex<Option<std::time::Instant>>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(None));

/// 设备注册等阻塞路径共用的节奏闸门。
static KUGOU_BLOCKING_PACER: std::sync::LazyLock<std::sync::Mutex<Option<std::time::Instant>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

fn kugou_request_jitter() -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    Duration::from_millis(u64::from(nanos % KUGOU_REQUEST_JITTER_MS.max(1)))
}

/// 按最小间隔 + 抖动等待，然后记录本次请求时间。
async fn pace_kugou_request() {
    let mut last = KUGOU_REQUEST_PACER.lock().await;
    let now = std::time::Instant::now();
    if let Some(previous) = *last {
        let target = KUGOU_MIN_REQUEST_INTERVAL + kugou_request_jitter();
        let elapsed = now.saturating_duration_since(previous);
        if elapsed < target {
            tokio::time::sleep(target - elapsed).await;
        }
    }
    *last = Some(std::time::Instant::now());
}

/// 阻塞路径（登录设备注册）的同等限速。
fn pace_kugou_request_blocking() {
    let mut last = KUGOU_BLOCKING_PACER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let now = std::time::Instant::now();
    if let Some(previous) = *last {
        let target = KUGOU_MIN_REQUEST_INTERVAL + kugou_request_jitter();
        let elapsed = now.saturating_duration_since(previous);
        if elapsed < target {
            std::thread::sleep(target - elapsed);
        }
    }
    *last = Some(std::time::Instant::now());
}

/// 酷狗 SSA 人机验证的全局冷静截止时间。风控按账号与出口 IP 生效，
/// 因此登录设备注册、播放取流、账号查询共享同一个窗口。
static KUGOU_VERIFICATION_UNTIL: std::sync::LazyLock<std::sync::Mutex<Option<std::time::Instant>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

fn kugou_verification_lock() -> std::sync::MutexGuard<'static, Option<std::time::Instant>> {
    KUGOU_VERIFICATION_UNTIL
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// 请求前的风控冷静检查：命中过 SSA 挑战时直接短路，不再打扰酷狗。
fn ensure_kugou_verification_window() -> Result<(), CatalogError> {
    let guard = kugou_verification_lock();
    let Some(until) = *guard else {
        return Ok(());
    };
    let remaining = until.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return Ok(());
    }
    Err(CatalogError::VerificationRequired(format!(
        "Kugou human verification cooldown remaining {}s",
        remaining.as_secs()
    )))
}

/// 开启（或延长）冷静期，返回可直接上抛的错误。
fn kugou_verification_error(reason: &str) -> CatalogError {
    *kugou_verification_lock() = Some(std::time::Instant::now() + KUGOU_VERIFICATION_COOLDOWN);
    log::warn!(
        "Kugou SSA human verification required ({reason}); pausing Kugou requests for {}s",
        KUGOU_VERIFICATION_COOLDOWN.as_secs()
    );
    CatalogError::VerificationRequired(format!("Kugou requires human verification ({reason})"))
}

/// 计算测试版（概念版/lite）Android 请求签名。
///
/// 酷狗 Android 请求把排序后的 `key=value` 参数串、原始请求体和盐值
/// 一起计算 MD5；请求体必须是发送时完全相同的紧凑 JSON 字节序列。
pub fn kugou_android_signature(params: &BTreeMap<String, String>, body: &str) -> String {
    let mut pairs = params.iter().collect::<Vec<_>>();
    pairs.sort_by(|left, right| left.0.cmp(right.0));
    let joined = pairs
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<String>();
    let digest = compute(format!(
        "{KUGOU_LITE_SIGN_SALT}{joined}{body}{KUGOU_LITE_SIGN_SALT}"
    ));
    format!("{digest:x}")
}

/// 构造测试版/lite `/v5/url` 端点接受的 `key`。
///
/// 该值与请求 `signature` 分开：上游 `song_url` 模块启用 `encryptKey`，
/// 因此播放请求携带此哈希密钥，并使用端点固定的播放参数映射。
fn kugou_lite_sign_key(hash: &str, mid: &str, userid: &str) -> String {
    kugou_stream_key(hash, mid, userid, KUGOU_LITE_APPID)
}

/// 取流端点的 key 参数：md5(hash + signKey 盐 + appid + mid + userid)。
///
/// Lite 的 /v5/url 使用概念版 appid；/v6/priv_url 按上游模块固定使用标准版 appid。
fn kugou_md5_hex(value: &str) -> String {
    md5_hex(value)
}

fn kugou_crypto_error(error: KugouCryptoError) -> CatalogError {
    CatalogError::InvalidResponse(error.to_string())
}

/// 生成小写字母数字临时密钥；长度与上游 randomString(16) 一致。
fn random_lowercase_string(length: usize) -> String {
    use rand::Rng;
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    (0..length)
        .map(|_| CHARSET[rng.gen_range(0..CHARSET.len())] as char)
        .collect()
}

fn kugou_stream_key(hash: &str, mid: &str, userid: &str, appid: i64) -> String {
    let digest = compute(format!(
        "{hash}{KUGOU_LITE_SIGN_KEY_SALT}{appid}{mid}{userid}"
    ));
    format!("{digest:x}")
}

/// 计算酷狗 Web 接口签名。
///
/// Web 版本只对查询参数签名：按参数名排序后拼接 `key=value`，不包含
/// `&` 分隔符，也不包含最终的 `signature` 字段。
pub fn kugou_web_signature(params: &BTreeMap<String, String>) -> String {
    let joined = params
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<String>();
    let digest = compute(format!(
        "{KUGOU_WEB_SIGN_SALT}{joined}{KUGOU_WEB_SIGN_SALT}"
    ));
    format!("{digest:x}")
}

/// 注册 lite 客户端使用的持久化设备，并获取服务器下发的 `dfid`。
/// 这是旧侧车在解析 URL 前调用的上游 `/risk/v2/r_register_dev` 模块的 Rust 等价实现。
pub fn kugou_register_device(
    token: &str,
    userid: &str,
    cookies: &BTreeMap<String, String>,
) -> Result<String, CatalogError> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct RegistrationPayload<'a> {
        #[serde(rename = "availableRamSize")]
        available_ram_size: u64,
        #[serde(rename = "availableRomSize")]
        available_rom_size: u64,
        // 酷狗 register_dev 载荷在此保留缩写大小写；serde 的通用 camelCase 会输出
        // `availableSdSize`。
        #[serde(rename = "availableSDSize")]
        available_sd_size: u64,
        baseband_ver: &'a str,
        battery_level: u8,
        battery_status: u8,
        brand: &'a str,
        build_serial: &'a str,
        device: &'a str,
        imei: &'a str,
        imsi: &'a str,
        manufacturer: &'a str,
        uuid: &'a str,
        accelerometer: bool,
        accelerometer_value: &'a str,
        gravity: bool,
        gravity_value: &'a str,
        gyroscope: bool,
        gyroscope_value: &'a str,
        light: bool,
        light_value: &'a str,
        magnetic: bool,
        magnetic_value: &'a str,
        orientation: bool,
        orientation_value: &'a str,
        pressure: bool,
        pressure_value: &'a str,
        #[serde(rename = "step_counter")]
        step_counter: bool,
        #[serde(rename = "step_counterValue")]
        step_counter_value: &'a str,
        temperature: bool,
        #[serde(rename = "temperatureValue")]
        temperature_value: &'a str,
    }
    #[derive(serde::Serialize)]
    struct RegistrationProof<'a> {
        aes: &'a str,
        uid: &'a str,
        token: &'a str,
    }

    let guid = cookies
        .get("KUGOU_API_GUID")
        .or_else(|| cookies.get("KugouGUID"))
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("miliastra-device");
    let guid = kugou_normalize_guid(guid);
    let device = RegistrationPayload {
        available_ram_size: 4_983_533_568,
        available_rom_size: 48_114_719,
        available_sd_size: 48_114_717,
        baseband_ver: "",
        battery_level: 100,
        battery_status: 3,
        brand: "Redmi",
        build_serial: "unknown",
        device: "marble",
        imei: &guid,
        imsi: "",
        manufacturer: "Xiaomi",
        uuid: &guid,
        accelerometer: false,
        accelerometer_value: "",
        gravity: false,
        gravity_value: "",
        gyroscope: false,
        gyroscope_value: "",
        light: false,
        light_value: "",
        magnetic: false,
        magnetic_value: "",
        orientation: false,
        orientation_value: "",
        pressure: false,
        pressure_value: "",
        step_counter: false,
        step_counter_value: "",
        temperature: false,
        temperature_value: "",
    };
    let temporary_key = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(6)
        .map(char::from)
        .collect::<String>()
        .to_ascii_lowercase();
    let encrypted_body = playlist_aes_encrypt_base64(
        &serde_json::to_vec(&device)
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
        &temporary_key,
    )
    .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
    let proof = RegistrationProof {
        aes: &temporary_key,
        uid: if userid.is_empty() { "0" } else { userid },
        token,
    };
    let proof = rsa_pkcs1_encrypt_hex(
        &serde_json::to_vec(&proof)
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
        KUGOU_LITE_RSA_PUBLIC_KEY,
    )
    .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
        .to_string();
    let dfid = cookies
        .get("dfid")
        .map(String::as_str)
        .filter(|value| {
            let value = value.trim();
            !value.is_empty() && !value.eq_ignore_ascii_case("undefined")
        })
        .unwrap_or("-");
    let mid = cookies
        .get("KUGOU_API_MID")
        .or_else(|| cookies.get("mid"))
        .or_else(|| cookies.get("kg_mid"))
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| kugou_calculate_mid(&guid));
    let mut params = BTreeMap::from([
        ("appid".to_owned(), KUGOU_LITE_APPID.to_string()),
        ("clientver".to_owned(), KUGOU_LITE_CLIENTVER.to_string()),
        ("clienttime".to_owned(), now),
        ("dfid".to_owned(), dfid.to_owned()),
        ("mid".to_owned(), mid),
        ("uuid".to_owned(), "-".to_owned()),
        ("part".to_owned(), "1".to_owned()),
        ("platid".to_owned(), "1".to_owned()),
        ("p".to_owned(), proof),
    ]);
    if !token.is_empty() {
        params.insert("token".to_owned(), token.to_owned());
    }
    if !userid.is_empty() {
        params.insert("userid".to_owned(), userid.to_owned());
    }
    let signature = kugou_android_signature(&params, &encrypted_body);
    params.insert("signature".to_owned(), signature);
    ensure_kugou_verification_window()?;
    pace_kugou_request_blocking();
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .http1_only()
        .user_agent(KUGOU_UA)
        .build()
        .map_err(|error| CatalogError::Transient(error.to_string()))?
        .post("https://userservice.kugou.com/risk/v2/r_register_dev")
        .query(&params)
        .headers(reqwest::header::HeaderMap::from_iter([
            (
                reqwest::header::HeaderName::from_static("clienttime"),
                reqwest::header::HeaderValue::from_str(
                    params.get("clienttime").map(String::as_str).unwrap_or("0"),
                )
                .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            ),
            (
                reqwest::header::HeaderName::from_static("dfid"),
                reqwest::header::HeaderValue::from_str(dfid)
                    .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            ),
            (
                reqwest::header::HeaderName::from_static("mid"),
                reqwest::header::HeaderValue::from_str(
                    params.get("mid").map(String::as_str).unwrap_or("-"),
                )
                .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            ),
            (
                reqwest::header::HeaderName::from_static("kg-rc"),
                reqwest::header::HeaderValue::from_static("1"),
            ),
            (
                reqwest::header::HeaderName::from_static("kg-thash"),
                reqwest::header::HeaderValue::from_static("5d816a0"),
            ),
            (
                reqwest::header::HeaderName::from_static("kg-rec"),
                reqwest::header::HeaderValue::from_static("1"),
            ),
            (
                reqwest::header::HeaderName::from_static("kg-rf"),
                reqwest::header::HeaderValue::from_static(KUGOU_KG_RFC),
            ),
        ]))
        // Axios 1.10 会直接转发此加密字符串，不设置 Content-Type；注册端点要求保持该格式。
        .body(encrypted_body.clone())
        .send()
        .map_err(classify_request_error_blocking)?;
    let status = response.status();
    let bytes = response
        .bytes()
        .map_err(|error| CatalogError::Transient(error.to_string()))?;
    if !status.is_success() {
        return Err(CatalogError::Unavailable(format!(
            "Kugou device registration returned HTTP {status}"
        )));
    }
    let value = serde_json::from_slice::<Value>(&bytes)
        .or_else(|_| {
            let decrypted = playlist_aes_decrypt_base64(&bytes, &temporary_key)
                .map_err(|error| serde_json::Error::io(std::io::Error::other(error.to_string())))?;
            serde_json::from_slice::<Value>(&decrypted)
        })
        .map_err(|error| {
            CatalogError::InvalidResponse(format!(
                "Kugou device registration response is invalid: {error}"
            ))
        })?;
    classify_business_response(&value)?;
    let data = response_data(&value);
    let registered = data
        .get("dfid")
        .and_then(value_string)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            CatalogError::CredentialRejected(
                "Kugou device registration returned no dfid".to_owned(),
            )
        })?;
    Ok(registered)
}

fn classify_request_error_blocking(error: reqwest::Error) -> CatalogError {
    // 隐私红线：`reqwest::Error` 的 Display 会附上完整请求 URL，而请求查询串里带着
    // token / signature 等凭据；CatalogError 会被 `#[error(transparent)]` 透出到日志，
    // 因此取文本前必须先剥离 URL。
    let timed_out = error.is_timeout();
    let detail = error.without_url().to_string();
    if timed_out {
        CatalogError::TimedOut(detail)
    } else {
        CatalogError::Transient(detail)
    }
}

/// 计算酷狗设备 MID：md5(GUID) 的 hex 视为 128 位无符号大整数，转十进制。
pub fn kugou_calculate_mid(guid: &str) -> String {
    let digest = compute(guid.as_bytes());
    let hex = format!("{digest:x}");
    u128::from_str_radix(&hex, 16)
        .map(|value| value.to_string())
        .unwrap_or_else(|_| "-".to_owned())
}

/// 对齐 KuGouMusicApi 的设备初始化：UUIDv4 先转换为 MD5 十六进制值，
/// 已规范化的设备标识保持不变。旧侧车可能持久化 UUID 形式，升级后读取共享设备文件时
/// 也要使用此辅助函数。
pub fn kugou_normalize_guid(guid: &str) -> String {
    let guid = guid.trim();
    let bytes = guid.as_bytes();
    let is_uuid_v4 = bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes[14].eq_ignore_ascii_case(&b'4')
        && matches!(bytes[19].to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b')
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 8 | 13 | 18 | 23) || byte.is_ascii_hexdigit());
    if is_uuid_v4 {
        format!("{:x}", compute(guid.as_bytes()))
    } else {
        guid.to_owned()
    }
}

fn load_legacy_device_identity(credentials: &CredentialStore) -> Option<KugouDeviceIdentity> {
    let path = credentials.auxiliary_path(KUGOU_DEVICE_FILE)?;
    if !path.is_file() {
        return None;
    }
    let loaded = (|| -> Result<KugouDeviceIdentity, String> {
        let text = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
        let device = serde_json::from_str::<KugouDeviceIdentity>(&text)
            .map_err(|error| error.to_string())?;
        if device.guid.trim().is_empty()
            || device.dev.trim().is_empty()
            || device.mac.trim().is_empty()
        {
            return Err("device identity contains an empty field".to_owned());
        }
        Ok(KugouDeviceIdentity {
            guid: kugou_normalize_guid(&device.guid),
            dev: device.dev.trim().to_ascii_uppercase(),
            mac: device.mac.trim().to_ascii_uppercase(),
        })
    })();
    match loaded {
        Ok(device) => Some(device),
        Err(error) => {
            log::warn!("failed to load legacy KuGou device identity: {error}");
            None
        }
    }
}

fn insert_cookie_default(cookies: &mut BTreeMap<String, String>, name: &str, value: &str) {
    let missing = cookies.get(name).is_none_or(|current| {
        let current = current.trim();
        current.is_empty() || current == "-" || current.eq_ignore_ascii_case("undefined")
    });
    if missing {
        cookies.insert(name.to_owned(), value.to_owned());
    }
}

impl KugouAdapter {
    pub fn new(credentials: CredentialStore, timeout: Duration) -> Result<Self, CatalogError> {
        Self::new_with_login_helper(credentials, timeout, None)
    }

    pub fn new_with_login_helper(
        credentials: CredentialStore,
        timeout: Duration,
        login_helper_executable: Option<PathBuf>,
    ) -> Result<Self, CatalogError> {
        // 官方客户端是 HTTP/1.1 + OkHttp；HTTP/2 的 ALPN 与头部形态本身
        // 就是与客户端不同的指纹，因此显式固定为 HTTP/1.1。
        let client = Client::builder()
            .timeout(timeout)
            .http1_only()
            .user_agent(KUGOU_UA)
            .build()
            .map_err(|error| CatalogError::Transient(error.to_string()))?;
        let legacy_device = load_legacy_device_identity(&credentials);
        Ok(Self {
            client,
            credentials,
            legacy_device,
            login_helper_executable: login_helper_executable
                .filter(|path| !path.as_os_str().is_empty()),
            web_request_lock: Arc::new(tokio::sync::Mutex::new(())),
            account_cache: Arc::new(std::sync::Mutex::new(AccountStatusCache::default())),
        })
    }

    fn credential_with_device(&self, credential: &ProviderCredential) -> ProviderCredential {
        let Some(device) = self.legacy_device.as_ref() else {
            return credential.clone();
        };
        let ProviderCredential::Kugou {
            token,
            userid,
            dfid,
            cookies,
        } = credential
        else {
            return credential.clone();
        };
        let mut cookies = cookies.clone();
        insert_cookie_default(&mut cookies, "KUGOU_API_GUID", &device.guid);
        insert_cookie_default(&mut cookies, "KUGOU_API_DFID", dfid);
        insert_cookie_default(
            &mut cookies,
            "KUGOU_API_MID",
            &kugou_calculate_mid(&device.guid),
        );
        insert_cookie_default(&mut cookies, "KUGOU_API_DEV", &device.dev);
        insert_cookie_default(&mut cookies, "KUGOU_API_MAC", &device.mac);
        ProviderCredential::Kugou {
            token: token.clone(),
            userid: userid.clone(),
            dfid: dfid.clone(),
            cookies,
        }
    }

    fn web_credential_cookie_header(credential: &ProviderCredential) -> String {
        let ProviderCredential::Kugou { token, userid, .. } = credential else {
            return cookie_header(credential.cookies());
        };
        let mut cookies = credential.cookies().clone();
        let ku_goo = cookies
            .remove("KuGoo")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| format!("t={token}&KugooID={userid}"));

        // 不要将合成的 Lite 标识泄露到浏览器请求中；原始 KuGoo 值与 Web dfid 保持配对。
        for name in [
            "KUGOU_API_DFID",
            "KUGOU_API_GUID",
            "KUGOU_API_MID",
            "KUGOU_API_MAC",
            "KUGOU_API_DEV",
        ] {
            cookies.remove(name);
        }
        cookies.insert("KuGoo".to_owned(), ku_goo);
        // 部分 Web API 部署即使存在 KuGoo 仍会读取拆分别名，需保持两种表示一致。
        cookies.insert("token".to_owned(), token.clone());
        cookies.insert("userid".to_owned(), userid.clone());
        cookies.insert("dfid".to_owned(), Self::web_credential_dfid(credential));
        cookie_header(&cookies)
    }

    fn credential(&self) -> Result<ProviderCredential, CatalogError> {
        self.credentials
            .get(PROVIDER)
            .map_err(|error| CatalogError::AuthRequired(error.to_string()))?
            .ok_or_else(|| CatalogError::AuthRequired("Kugou credential_required".to_owned()))
            .map(|credential| self.credential_with_device(&credential))
    }

    fn credential_fields(
        credential: &ProviderCredential,
    ) -> Result<(&str, &str, &str), CatalogError> {
        let ProviderCredential::Kugou {
            token,
            userid,
            dfid,
            ..
        } = credential
        else {
            return Err(CatalogError::InvalidResponse(
                "Kugou candidate provider does not match adapter".to_owned(),
            ));
        };
        Ok((token, userid, dfid))
    }

    fn lite_credential_dfid(credential: &ProviderCredential) -> String {
        let ProviderCredential::Kugou { dfid, cookies, .. } = credential else {
            return "-".to_owned();
        };
        cookies
            .get("KUGOU_API_DFID")
            .filter(|value| {
                let value = value.trim();
                !value.is_empty() && !value.eq_ignore_ascii_case("undefined")
            })
            .cloned()
            .unwrap_or_else(|| dfid.clone())
    }

    fn web_credential_dfid(credential: &ProviderCredential) -> String {
        let ProviderCredential::Kugou { dfid, cookies, .. } = credential else {
            return "-".to_owned();
        };
        cookies
            .get("dfid")
            .filter(|value| {
                let value = value.trim();
                !value.is_empty() && !value.eq_ignore_ascii_case("undefined") && value != "-"
            })
            .cloned()
            .unwrap_or_else(|| dfid.clone())
    }

    /// 从登录捕获的 Cookie 中取出 Android 请求所需的设备 MID。
    /// `mid`/`kg_mid` 是服务端下发的十进制 MID；只有在旧凭据没有这两个
    /// 字段时才从 `KugouGUID` 按官方算法派生，不能把 dfid 当作 GUID。
    fn credential_mid(credential: Option<&ProviderCredential>) -> String {
        let Some(credential) = credential else {
            return "-".to_owned();
        };
        let cookies = credential.cookies();
        for name in ["KUGOU_API_MID", "mid", "kg_mid"] {
            if let Some(value) = cookies.get(name).map(String::as_str)
                && !value.trim().is_empty()
                && value != "undefined"
            {
                return value.trim().to_owned();
            }
        }
        cookies
            .get("KUGOU_API_GUID")
            .or_else(|| cookies.get("KugouGUID"))
            .filter(|value| !value.trim().is_empty())
            .map(|value| kugou_calculate_mid(&kugou_normalize_guid(value)))
            .unwrap_or_else(|| "-".to_owned())
    }

    /// Web 播放优先使用登录页面返回的 `mid`/`kg_mid`。持久化的
    /// `KUGOU_API_MID` 是 Lite 设备身份，不能覆盖 Web 会话的 MID。
    fn web_credential_mid(credential: &ProviderCredential) -> String {
        let cookies = credential.cookies();
        ["mid", "kg_mid", "KUGOU_API_MID"]
            .into_iter()
            .find_map(|name| {
                cookies.get(name).map(String::as_str).filter(|value| {
                    let value = value.trim();
                    !value.is_empty() && !value.eq_ignore_ascii_case("undefined")
                })
            })
            .map(str::to_owned)
            .unwrap_or_else(|| "-".to_owned())
    }

    fn device_params(
        credential: Option<&ProviderCredential>,
        appid: i64,
        clientver: i64,
    ) -> BTreeMap<String, String> {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
            .to_string();
        let (token, userid) = credential
            .and_then(|cred| Self::credential_fields(cred).ok())
            .map(|(token, userid, _)| (token, userid))
            .unwrap_or(("", ""));
        // Lite 请求优先使用登录续期得到的设备绑定令牌；Web 会话令牌只留给 Web 端点。
        let token = credential
            .and_then(Self::lite_credential_token)
            .unwrap_or_else(|| token.to_owned());
        let dfid = credential
            .map(Self::lite_credential_dfid)
            .unwrap_or_else(|| "-".to_owned());
        let mut params = BTreeMap::from([
            ("appid".to_owned(), appid.to_string()),
            ("clientver".to_owned(), clientver.to_string()),
            ("clienttime".to_owned(), now_secs),
            (
                "dfid".to_owned(),
                if dfid.trim().is_empty() {
                    "-".to_owned()
                } else {
                    dfid
                },
            ),
            ("mid".to_owned(), Self::credential_mid(credential)),
            ("uuid".to_owned(), "-".to_owned()),
        ]);
        if !token.is_empty() {
            params.insert("token".to_owned(), token);
        }
        if !userid.is_empty() {
            params.insert("userid".to_owned(), userid.to_owned());
        }
        params
    }

    fn signed_params(
        credential: Option<&ProviderCredential>,
        extra: Vec<(&str, String)>,
        body: &str,
    ) -> BTreeMap<String, String> {
        let mut params = Self::device_params(credential, KUGOU_LITE_APPID, KUGOU_LITE_CLIENTVER);
        for (k, v) in extra {
            params.insert(k.to_owned(), v);
        }
        let signature = kugou_android_signature(&params, body);
        params.insert("signature".to_owned(), signature);
        params
    }

    /// 构造测试版/lite `module/song_url` 的完整参数映射。
    ///
    /// 上游模块会将默认客户端版本覆盖为 11430，加入固定的 lite 播放标识并启用 `encryptKey`。
    /// 该流程不使用 Web 会话签名或 Web 播放端点。
    fn lite_song_url_params(
        credential: &ProviderCredential,
        hash: &str,
        album_id: &str,
        album_audio_id: &str,
    ) -> Result<BTreeMap<String, String>, CatalogError> {
        let (token, userid, _) = Self::credential_fields(credential)?;
        let mut params =
            Self::device_params(Some(credential), KUGOU_LITE_APPID, KUGOU_LITE_CLIENTVER);
        params.extend([
            ("album_id".to_owned(), album_id.to_owned()),
            ("area_code".to_owned(), "1".to_owned()),
            ("hash".to_owned(), hash.to_ascii_lowercase()),
            ("ssa_flag".to_owned(), "is_fromtrack".to_owned()),
            ("version".to_owned(), KUGOU_LITE_URL_VERSION.to_owned()),
            ("page_id".to_owned(), KUGOU_LITE_URL_PAGE_ID.to_owned()),
            ("quality".to_owned(), "128".to_owned()),
            ("album_audio_id".to_owned(), album_audio_id.to_owned()),
            ("behavior".to_owned(), "play".to_owned()),
            ("pid".to_owned(), "411".to_owned()),
            ("cmd".to_owned(), "26".to_owned()),
            ("pidversion".to_owned(), "3001".to_owned()),
            ("IsFreePart".to_owned(), "0".to_owned()),
            ("ppage_id".to_owned(), KUGOU_LITE_URL_PPAGE_ID.to_owned()),
            ("cdnBackup".to_owned(), "1".to_owned()),
            ("module".to_owned(), String::new()),
            // `song_url.js` 会在合并请求辅助函数的默认 clientver 后提供该端点专用版本。
            ("clientver".to_owned(), KUGOU_LITE_URL_VERSION.to_owned()),
        ]);
        let mid = params.get("mid").map(String::as_str).unwrap_or("-");
        params.insert(
            "key".to_owned(),
            kugou_lite_sign_key(
                &params["hash"],
                mid,
                if userid.is_empty() { "0" } else { userid },
            ),
        );
        // 上游模块传递 `notSign`（而非请求辅助函数的 `notSignature` 标志），
        // 因此 request.js 注入 `key` 后仍会添加标准 Android 签名。此处保持相同线协议。
        params.insert("signature".to_owned(), kugou_android_signature(&params, ""));
        // Lite 请求使用设备绑定令牌（登录续期产物），Web 会话令牌只留给 Web 端点。
        let token = Self::lite_credential_token(credential).unwrap_or_else(|| token.to_owned());
        if !token.is_empty() {
            params.insert("token".to_owned(), token);
        }
        Ok(params)
    }

    fn apply_device_headers(
        request: reqwest::RequestBuilder,
        params: &BTreeMap<String, String>,
    ) -> reqwest::RequestBuilder {
        request
            .header("User-Agent", KUGOU_UA)
            .header("Accept", "*/*")
            .header(
                "dfid",
                params.get("dfid").map(String::as_str).unwrap_or("-"),
            )
            .header(
                "clienttime",
                params.get("clienttime").map(String::as_str).unwrap_or("0"),
            )
            .header("mid", params.get("mid").map(String::as_str).unwrap_or("-"))
            .header("kg-rc", "1")
            .header("kg-thash", "5d816a0")
            .header("kg-rec", "1")
            .header("kg-rf", KUGOU_KG_RFC)
    }

    /// 构造 `wwwapi.kugou.com/play/songinfo` 使用的查询参数。
    fn web_songinfo_params(
        credential: &ProviderCredential,
        selector: Option<(&str, String)>,
    ) -> Result<BTreeMap<String, String>, CatalogError> {
        let (token, userid, _) = Self::credential_fields(credential)?;
        let dfid = Self::web_credential_dfid(credential);
        let mut params = BTreeMap::from([
            ("srcappid".to_owned(), KUGOU_WEB_SRCAPPID.to_owned()),
            ("clientver".to_owned(), KUGOU_WEB_CLIENTVER.to_owned()),
            // 秒级时间戳，对齐上游 KuGouMusicApi request.js 的
            // `Math.floor(Date.now() / 1000)`。
            ("clienttime".to_owned(), epoch_secs().to_string()),
            ("mid".to_owned(), Self::web_credential_mid(credential)),
            ("uuid".to_owned(), Self::web_credential_mid(credential)),
            (
                "dfid".to_owned(),
                if dfid.trim().is_empty() {
                    "-".to_owned()
                } else {
                    dfid
                },
            ),
            ("appid".to_owned(), KUGOU_WEB_APPID.to_owned()),
            ("platid".to_owned(), KUGOU_WEB_PLATID.to_owned()),
            ("token".to_owned(), token.to_owned()),
            ("userid".to_owned(), userid.to_owned()),
        ]);
        if let Some((name, value)) = selector {
            params.insert(name.to_owned(), value);
        }
        Ok(params)
    }

    fn web_request_url(
        endpoint: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<String, CatalogError> {
        let mut url = Url::parse(endpoint)
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        {
            let mut query = url.query_pairs_mut();
            for (name, value) in params {
                query.append_pair(name, value);
            }
        }
        Ok(url.into())
    }

    fn web_request_cookies(credential: &ProviderCredential) -> BTreeMap<String, String> {
        let ProviderCredential::Kugou {
            token,
            userid,
            cookies,
            ..
        } = credential
        else {
            return BTreeMap::new();
        };
        let mut result = cookies.clone();
        // WebView2 必须只使用浏览器会话标识。将 Lite 设备 Cookie 与 KuGoo 混用会让 SSA
        // 识别到两个设备会话。
        for name in [
            "KUGOU_API_DFID",
            "KUGOU_API_GUID",
            "KUGOU_API_MID",
            "KUGOU_API_MAC",
            "KUGOU_API_DEV",
        ] {
            result.remove(name);
        }
        if result
            .get("KuGoo")
            .is_none_or(|value| value.trim().is_empty())
        {
            result.insert("KuGoo".to_owned(), format!("t={token}&KugooID={userid}"));
        }
        if result
            .get("dfid")
            .is_none_or(|value| value.trim().is_empty())
        {
            result.insert("dfid".to_owned(), Self::web_credential_dfid(credential));
        }
        result
    }

    async fn web_request_via_helper(
        &self,
        url: String,
        credential: &ProviderCredential,
        executable: &Path,
    ) -> Result<Value, CatalogError> {
        let _request_guard = self.web_request_lock.lock().await;
        let profile = self
            .credentials
            .auxiliary_path(".kugou-web-request-profile")
            .ok_or_else(|| {
                CatalogError::Transient("Kugou WebView2 request profile is unavailable".to_owned())
            })?;
        std::fs::create_dir_all(&profile)
            .map_err(|error| CatalogError::Transient(error.to_string()))?;
        let ProviderCredential::Kugou { userid, .. } = credential else {
            return Err(CatalogError::InvalidResponse(
                "Kugou credential provider does not match adapter".to_owned(),
            ));
        };
        let request = serde_json::json!({
            "url": url,
            "userid": userid,
            "mid": Self::web_credential_mid(credential),
            "cookies": Self::web_request_cookies(credential),
        });
        let executable = executable.to_owned();
        // 将子进程超时控制在 15 秒播放源超时以内，避免辅助程序仍运行时取消操作释放配置文件锁。
        let timeout = Duration::from_secs(14);
        tokio::task::spawn_blocking(move || {
            run_kugou_web_helper(&executable, &profile, timeout, &request)
        })
        .await
        .map_err(|error| CatalogError::Transient(error.to_string()))?
    }

    /// 直连酷狗 Web 端点。返回 `Ok(Some)` 为正常 JSON；检测到 SSA 挑战
    /// （`ssa-code` 响应头或非 JSON 安全页正文）返回 `Ok(None)`，由调用方
    /// 回落 WebView2 helper；其余 HTTP 错误照常上抛。
    async fn web_get_direct(
        &self,
        url: &str,
        params: &BTreeMap<String, String>,
        credential: &ProviderCredential,
    ) -> Result<Option<Value>, CatalogError> {
        let response = self
            .client
            .get(url)
            .query(params)
            .header("User-Agent", KUGOU_WEB_UA)
            .header("Referer", "https://www.kugou.com/")
            .header("Origin", "https://www.kugou.com")
            .header("Cookie", Self::web_credential_cookie_header(credential))
            .send()
            .await
            .map_err(classify_request_error)?;
        if response.headers().contains_key("ssa-code") {
            return Ok(None);
        }
        classify_status(&response)?;
        match response.json::<Value>().await {
            Ok(value) if is_web_challenge_response(&value) => Ok(None),
            Ok(value) => Ok(Some(value)),
            Err(_) => Ok(None),
        }
    }

    /// 发送 Web songinfo 请求，不解释其业务状态。
    /// resolve 需要完整错误信封，以区分 VIP 限制和凭据无效。
    async fn web_songinfo_json(
        &self,
        credential: &ProviderCredential,
        selector: Option<(&str, String)>,
    ) -> Result<Value, CatalogError> {
        let mut params = Self::web_songinfo_params(credential, selector)?;
        let signature = kugou_web_signature(&params);
        params.insert("signature".to_owned(), signature);
        if let Some(value) = self
            .web_get_direct(URL_WEB_SONGINFO, &params, credential)
            .await?
        {
            return Ok(value);
        }
        if let Some(executable) = self.login_helper_executable.as_deref() {
            let url = Self::web_request_url(URL_WEB_SONGINFO, &params)?;
            return self
                .web_request_via_helper(url, credential, executable)
                .await;
        }
        Err(kugou_verification_error(
            "ssa challenge without a WebView2 login helper",
        ))
    }

    async fn validate_web_credential(
        &self,
        credential: &ProviderCredential,
    ) -> Result<(), CatalogError> {
        // 省略 selector 时，有效会话返回 err_code=20010，而过期 Web 令牌返回 err_code=30020。
        let response = self.web_songinfo_json(credential, None).await?;
        validate_web_credential_response(&response)
    }

    fn union_vip_query() -> Vec<(&'static str, String)> {
        vec![
            ("busi_type", "concept".to_owned()),
            ("opt_product_types", "dvip,qvip".to_owned()),
            ("product_type", "svip".to_owned()),
        ]
    }

    fn union_vip_params(
        credential: &ProviderCredential,
    ) -> Result<BTreeMap<String, String>, CatalogError> {
        // 概念版会员端点使用 Android 签名与设备查询参数，不携带 Web Cookie。
        Ok(Self::signed_params(
            Some(credential),
            Self::union_vip_query(),
            "",
        ))
    }

    fn union_vip_request(
        client: &Client,
        credential: &ProviderCredential,
    ) -> Result<reqwest::RequestBuilder, CatalogError> {
        let params = Self::union_vip_params(credential)?;
        Ok(Self::apply_device_headers(
            client.get(URL_YOUTH_UNION_VIP).query(&params),
            &params,
        ))
    }

    async fn web_union_vip_json(
        &self,
        credential: &ProviderCredential,
    ) -> Result<Value, CatalogError> {
        let request = Self::union_vip_request(&self.client, credential)?;
        ensure_kugou_verification_window()?;
        pace_kugou_request().await;
        let response = request.send().await.map_err(classify_request_error)?;
        classify_status(&response)?;
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        classify_business_response(&value)?;
        Ok(value)
    }

    async fn get_json_direct(
        &self,
        endpoint: &str,
        query: Vec<(&str, String)>,
        credential: Option<&ProviderCredential>,
    ) -> Result<Value, CatalogError> {
        self.get_json_direct_with_headers(endpoint, query, credential, &[])
            .await
    }

    async fn get_json_direct_with_headers(
        &self,
        endpoint: &str,
        query: Vec<(&str, String)>,
        credential: Option<&ProviderCredential>,
        headers: &[(&str, &str)],
    ) -> Result<Value, CatalogError> {
        let signed = Self::signed_params(credential, query, "");
        let mut request =
            Self::apply_device_headers(self.client.get(endpoint).query(&signed), &signed);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }

        ensure_kugou_verification_window()?;
        pace_kugou_request().await;
        let response = request.send().await.map_err(classify_request_error)?;
        classify_status(&response)?;
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        if endpoint != URL_SONG_STREAM {
            classify_business_response(&value)?;
        }
        Ok(value)
    }

    async fn get_lite_song_url(
        &self,
        credential: &ProviderCredential,
        hash: &str,
        album_id: &str,
        album_audio_id: &str,
    ) -> Result<Value, CatalogError> {
        let params = Self::lite_song_url_params(credential, hash, album_id, album_audio_id)?;
        let request =
            Self::apply_device_headers(self.client.get(URL_SONG_STREAM).query(&params), &params)
                .header("x-router", "trackercdn.kugou.com");
        ensure_kugou_verification_window()?;
        pace_kugou_request().await;
        let response = request.send().await.map_err(classify_request_error)?;
        classify_status(&response)?;
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        classify_business_response(&value)?;
        Ok(value)
    }

    /// 按原样发送调用方提供的查询参数，不附加签名。
    /// 上游歌词搜索模块启用 `clearDefaultParams` 和 `notSign`，因此
    /// `lyrics.kugou.com/v1/search` 仅携带端点专用字段，不包含设备默认参数或签名。
    async fn get_json_explicit_params(
        &self,
        endpoint: &str,
        query: BTreeMap<String, String>,
        credential: Option<&ProviderCredential>,
    ) -> Result<Value, CatalogError> {
        let device = Self::device_params(credential, KUGOU_LITE_APPID, KUGOU_LITE_CLIENTVER);
        let request = Self::apply_device_headers(self.client.get(endpoint).query(&query), &device);
        ensure_kugou_verification_window()?;
        pace_kugou_request().await;
        let response = request.send().await.map_err(classify_request_error)?;
        classify_status(&response)?;
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        classify_business_response(&value)?;
        Ok(value)
    }

    async fn post_json_direct(
        &self,
        endpoint: &str,
        query: Vec<(&str, String)>,
        body: Option<&Value>,
        credential: Option<&ProviderCredential>,
    ) -> Result<(Value, reqwest::header::HeaderMap), CatalogError> {
        self.post_json_direct_with_headers(endpoint, query, body, credential, &[])
            .await
    }

    async fn post_json_direct_with_headers(
        &self,
        endpoint: &str,
        query: Vec<(&str, String)>,
        body: Option<&Value>,
        credential: Option<&ProviderCredential>,
        headers: &[(&str, &str)],
    ) -> Result<(Value, reqwest::header::HeaderMap), CatalogError> {
        let body_text = body
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        self.post_json_text_direct_with_headers(
            endpoint,
            query,
            body_text.as_deref(),
            credential,
            headers,
        )
        .await
    }

    /// 发送调用方提供序列化字节的 JSON 请求体。
    ///
    /// 酷狗 Android 签名包含原始请求体文本。将此路径与 `serde_json::Value` 分开，
    /// 可让协议调用方保留上游 JavaScript `JSON.stringify` 产生的插入顺序。
    async fn post_json_text_direct_with_headers(
        &self,
        endpoint: &str,
        query: Vec<(&str, String)>,
        body_text: Option<&str>,
        credential: Option<&ProviderCredential>,
        headers: &[(&str, &str)],
    ) -> Result<(Value, reqwest::header::HeaderMap), CatalogError> {
        let signed = Self::signed_params(credential, query, body_text.unwrap_or(""));
        let mut request =
            Self::apply_device_headers(self.client.post(endpoint).query(&signed), &signed);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }

        if let Some(body_text) = body_text {
            request = request
                .header("Content-Type", "application/json")
                .body(body_text.to_owned());
        }

        ensure_kugou_verification_window()?;
        pace_kugou_request().await;
        let response = request.send().await.map_err(classify_request_error)?;
        classify_status(&response)?;
        let headers = response.headers().clone();
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        classify_business_response(&value)?;
        Ok((value, headers))
    }

    /// 判断凭据是否带有完整的 Lite 设备标识（GUID/MAC/DEV）。
    fn has_lite_device_identity(credential: &ProviderCredential) -> bool {
        ["KUGOU_API_GUID", "KUGOU_API_MAC", "KUGOU_API_DEV"]
            .into_iter()
            .all(|name| Self::credential_cookie_value(credential, name).is_some())
    }

    /// 读取凭据里的一个非空 Cookie 值。
    fn credential_cookie_value(credential: &ProviderCredential, name: &str) -> Option<String> {
        credential
            .cookies()
            .get(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| {
                !value.is_empty() && !value.eq_ignore_ascii_case("undefined") && value != "-"
            })
    }

    /// Lite/Android 请求使用的令牌：优先取登录续期得到的设备绑定令牌。
    fn lite_credential_token(credential: &ProviderCredential) -> Option<String> {
        Self::credential_cookie_value(credential, KUGOU_LITE_TOKEN_COOKIE)
    }

    /// 构造 /v5/login_by_token 请求体。
    ///
    /// t1/t2 把登录会话绑定到本机设备标识，密钥由本次调用随机生成并随 pk 一起加密上报；
    /// 返回的 secu_params 必须用同一密钥解密。
    fn login_by_token_body(
        credential: &ProviderCredential,
        date_now_ms: u64,
        session_key: &str,
    ) -> Result<String, CatalogError> {
        let (token, userid, _) = Self::credential_fields(credential)?;
        let derived = kugou_md5_hex(session_key);
        let session_aes_key = derived.get(..32).unwrap_or(derived.as_str()).to_owned();
        let session_aes_iv = derived
            .get(derived.len().saturating_sub(16)..)
            .unwrap_or_default()
            .to_owned();
        let p3_plaintext = serde_json::to_vec(&KugouLoginP3 {
            clienttime: date_now_ms / 1000,
            token: token.to_owned(),
        })
        .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        let p3 = aes_cbc_encrypt_hex(
            &p3_plaintext,
            KUGOU_LITE_LOGIN_TOKEN_KEY,
            KUGOU_LITE_LOGIN_TOKEN_IV,
        )
        .map_err(kugou_crypto_error)?;
        let pk_plaintext = serde_json::to_vec(&KugouLoginPk {
            clienttime_ms: date_now_ms,
            key: session_key.to_owned(),
        })
        .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        let pk = rsa_raw_encrypt_hex(&pk_plaintext, KUGOU_LITE_RSA_PUBLIC_KEY)
            .map_err(kugou_crypto_error)?;
        let params = aes_cbc_encrypt_hex(b"{}", &session_aes_key, &session_aes_iv)
            .map_err(kugou_crypto_error)?;
        let guid = Self::credential_cookie_value(credential, "KUGOU_API_GUID").unwrap_or_default();
        let mac = Self::credential_cookie_value(credential, "KUGOU_API_MAC").unwrap_or_default();
        let dev = Self::credential_cookie_value(credential, "KUGOU_API_DEV").unwrap_or_default();
        let t2_plaintext = format!("{guid}|{KUGOU_LOGIN_T2_CONST}|{mac}|{dev}|{date_now_ms}");
        let t2 = aes_cbc_encrypt_hex(
            t2_plaintext.as_bytes(),
            KUGOU_LITE_LOGIN_T2_KEY,
            KUGOU_LITE_LOGIN_T2_IV,
        )
        .map_err(kugou_crypto_error)?;
        let previous_t1 = Self::credential_cookie_value(credential, "t1").unwrap_or_default();
        let t1 = aes_cbc_encrypt_hex(
            format!("{previous_t1}|{date_now_ms}").as_bytes(),
            KUGOU_LITE_LOGIN_T1_KEY,
            KUGOU_LITE_LOGIN_T1_IV,
        )
        .map_err(kugou_crypto_error)?;
        let body = KugouLoginByTokenBody {
            dfid: Self::lite_credential_dfid(credential),
            p3,
            plat: 1,
            t1,
            t2,
            t3: KUGOU_LOGIN_T3.to_owned(),
            pk,
            params,
            userid: if userid.is_empty() {
                "0".to_owned()
            } else {
                userid.to_owned()
            },
            clienttime_ms: date_now_ms,
            dev,
        };
        serialize_kugou_body(&body)
    }

    /// 用设备绑定身份续期 Lite 登录令牌。
    /// 构造 `/v7/login_by_verifycode`（概念版）请求体。
    ///
    /// `t1`/`t2` 由客户端现场自造（上游 login_cellphone.js 的做法），不依赖任何
    /// 前置会话字段——这正是它能在“还没有 t1”时完成登录的原因。响应里的 `t1`
    /// 是服务端下发的真实续期字段。
    fn login_by_verifycode_body(
        mobile: &str,
        code: &str,
        device: &KugouDeviceIdentity,
        date_now_ms: u64,
        session_key: &str,
    ) -> Result<String, CatalogError> {
        let derived = kugou_md5_hex(session_key);
        let session_aes_key = derived.get(..32).unwrap_or(derived.as_str());
        let session_aes_iv = derived
            .get(derived.len().saturating_sub(16)..)
            .unwrap_or_default();
        let params_plaintext = serde_json::to_vec(&KugouLoginVerifyParams {
            mobile: mobile.to_owned(),
            code: code.to_owned(),
        })
        .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        let params = aes_cbc_encrypt_hex(&params_plaintext, session_aes_key, session_aes_iv)
            .map_err(kugou_crypto_error)?;
        let pk_plaintext = serde_json::to_vec(&KugouLoginPk {
            clienttime_ms: date_now_ms,
            key: session_key.to_owned(),
        })
        .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        let pk = rsa_raw_encrypt_hex(&pk_plaintext, KUGOU_LITE_RSA_PUBLIC_KEY)
            .map_err(kugou_crypto_error)?;
        // 上游状态：t1 = AES("|" + clienttime_ms)，t2 绑定本机设备标识。
        let t1 = aes_cbc_encrypt_hex(
            format!("|{date_now_ms}").as_bytes(),
            KUGOU_LITE_LOGIN_T1_KEY,
            KUGOU_LITE_LOGIN_T1_IV,
        )
        .map_err(kugou_crypto_error)?;
        let t2 = aes_cbc_encrypt_hex(
            format!(
                "{}|{KUGOU_LOGIN_T2_CONST}|{}|{}|{date_now_ms}",
                device.guid, device.mac, device.dev
            )
            .as_bytes(),
            KUGOU_LITE_LOGIN_T2_KEY,
            KUGOU_LITE_LOGIN_T2_IV,
        )
        .map_err(kugou_crypto_error)?;
        // key = md5(appid + 概念版盐 + clientver + clienttime_ms)
        let key = md5_hex(&format!(
            "{KUGOU_LITE_APPID}{KUGOU_LITE_SIGN_SALT}{KUGOU_LITE_CLIENTVER}{date_now_ms}"
        ));
        let body = KugouLoginByVerifyCodeBody {
            plat: KUGOU_LOGIN_PLAT,
            support_multi: 1,
            t1,
            t2,
            clienttime_ms: date_now_ms,
            mobile: mask_kugou_mobile(mobile),
            key,
            pk,
            params,
            dfid: "-".to_owned(),
            dev: device.dev.clone(),
            gitversion: KUGOU_LOGIN_GITVERSION.to_owned(),
        };
        serialize_kugou_body(&body)
    }

    /// 从 `/v7/login_by_verifycode` 响应组装凭据。
    ///
    /// `secu_params` 用本次会话密钥解密，里面可能带 `token`/`userid`/`t1`/
    /// `vip_token` 等；顶层同名字段作为兜底。`t1` 与 `vip_token` 是后续续期和
    /// VIP 判定所需的关键字段，缺 `t1` 时直接报错，避免又产出一份不可续期凭据。
    fn credential_from_verifycode_response(
        value: &Value,
        device: &KugouDeviceIdentity,
        session_key: &str,
        lite_dfid: &str,
    ) -> Result<ProviderCredential, CatalogError> {
        let data = response_data(value);
        let mut token = data.get("token").and_then(value_string);
        let mut userid = data.get("userid").and_then(value_string);
        let mut cookies = BTreeMap::new();
        if let Some(secu_params) = data.get("secu_params").and_then(Value::as_str) {
            let derived = kugou_md5_hex(session_key);
            let key = derived.get(..32).unwrap_or(derived.as_str());
            let iv = derived
                .get(derived.len().saturating_sub(16)..)
                .unwrap_or_default();
            let decrypted =
                aes_cbc_decrypt_hex(secu_params, key, iv).map_err(kugou_crypto_error)?;
            let text = String::from_utf8(decrypted).map_err(|error| {
                CatalogError::InvalidResponse(format!(
                    "Kugou verifycode payload is not UTF-8: {error}"
                ))
            })?;
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(map)) => {
                    for (name, value) in map {
                        let text = match value {
                            Value::String(text) => text,
                            other => value_string(&other).unwrap_or_default(),
                        };
                        if text.is_empty() {
                            continue;
                        }
                        if name == "token" {
                            token = Some(text.clone());
                        }
                        if name == "userid" {
                            userid = Some(text.clone());
                        }
                        if KUGOU_CREDENTIAL_COOKIE_NAMES.contains(&name.as_str()) {
                            cookies.insert(name, text);
                        }
                    }
                }
                // 上游在旧版本里 secu_params 直接就是令牌本身。
                _ => token = Some(text),
            }
        }
        for name in ["t1", "vip_type", "vip_token"] {
            if let Some(value) = data.get(name).and_then(value_string)
                && !value.trim().is_empty()
            {
                cookies.insert(name.to_owned(), value);
            }
        }
        let token = token
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                CatalogError::CredentialRejected(
                    "Kugou verifycode login returned no session token".to_owned(),
                )
            })?;
        let userid = userid
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                CatalogError::CredentialRejected(
                    "Kugou verifycode login returned no userid".to_owned(),
                )
            })?;
        // t1 缺失意味着又拿到一份不可续期凭据，必须在登录阶段就暴露。
        if !cookies
            .get("t1")
            .is_some_and(|value| !value.trim().is_empty())
        {
            return Err(CatalogError::RefreshUnavailable {
                reason: "kugou_verifycode_login_returned_no_t1: 服务端未下发 t1".to_owned(),
            });
        }
        cookies.insert("KUGOU_API_GUID".to_owned(), device.guid.clone());
        cookies.insert("KUGOU_API_DEV".to_owned(), device.dev.clone());
        cookies.insert("KUGOU_API_MAC".to_owned(), device.mac.clone());
        cookies.insert(
            "KUGOU_API_MID".to_owned(),
            kugou_calculate_mid(&device.guid),
        );
        // 概念版会话令牌同时作为 Lite 令牌保存，续期与 Lite 取流都使用它。
        cookies.insert(KUGOU_LITE_TOKEN_COOKIE.to_owned(), token.clone());
        cookies.retain(|name, _| KUGOU_CREDENTIAL_COOKIE_NAMES.contains(&name.as_str()));
        // dfid 不是登录响应会下发的字段（上游由客户端生成或复用），必须由调用方
        // 通过设备注册补齐；凭据保存校验要求 dfid 非空。
        let dfid = cookies
            .get("KUGOU_API_DFID")
            .cloned()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| Some(lite_dfid.trim().to_owned()).filter(|value| !value.is_empty()))
            .ok_or_else(|| {
                CatalogError::AuthRequired(
                    "酷狗登录缺少设备 dfid：请确认设备信息完整后重试".to_owned(),
                )
            })?;
        cookies.insert("KUGOU_API_DFID".to_owned(), dfid.clone());
        Ok(ProviderCredential::Kugou {
            token,
            userid,
            dfid,
            cookies,
        })
    }

    async fn refresh_login_by_token(
        &self,
        credential: &ProviderCredential,
    ) -> Result<ProviderCredential, CatalogError> {
        let ProviderCredential::Kugou {
            token: web_token,
            userid: web_userid,
            dfid: web_dfid,
            ..
        } = credential
        else {
            return Err(CatalogError::InvalidResponse(
                "Kugou login refresh requires Kugou credentials".to_owned(),
            ));
        };
        let date_now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        let session_key = random_lowercase_string(16);
        let body = Self::login_by_token_body(credential, date_now_ms, &session_key)?;
        let (value, _headers) = self
            .post_json_text_direct_with_headers(
                URL_LOGIN_BY_TOKEN,
                Vec::new(),
                Some(&body),
                Some(credential),
                &[("x-router", KUGOU_LOGIN_ROUTER)],
            )
            .await?;
        let data = response_data(&value);
        let mut cookies = credential.cookies().clone();
        let mut token = data.get("token").and_then(value_string);
        let mut userid = data.get("userid").and_then(value_string);
        if let Some(secu_params) = data.get("secu_params").and_then(Value::as_str) {
            let derived = kugou_md5_hex(&session_key);
            let key = derived.get(..32).unwrap_or(derived.as_str());
            let iv = derived
                .get(derived.len().saturating_sub(16)..)
                .unwrap_or_default();
            let decrypted =
                aes_cbc_decrypt_hex(secu_params, key, iv).map_err(kugou_crypto_error)?;
            let text = String::from_utf8(decrypted).map_err(|error| {
                CatalogError::InvalidResponse(format!(
                    "Kugou login refresh payload is not UTF-8: {error}"
                ))
            })?;
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(map)) => {
                    for (name, value) in map {
                        let value = match value {
                            Value::String(text) => text,
                            other => value_string(&other).unwrap_or_default(),
                        };
                        if value.is_empty() {
                            continue;
                        }
                        if name == "token" {
                            token = Some(value.clone());
                        }
                        if name == "userid" {
                            userid = Some(value.clone());
                        }
                        if KUGOU_CREDENTIAL_COOKIE_NAMES.contains(&name.as_str()) {
                            cookies.insert(name, value);
                        }
                    }
                }
                _ => token = Some(text),
            }
        }
        let token = token
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                CatalogError::CredentialRejected(
                    "Kugou login refresh returned no session token".to_owned(),
                )
            })?;
        cookies.insert(KUGOU_LITE_TOKEN_COOKIE.to_owned(), token);
        for name in ["t1", "vip_type", "vip_token"] {
            if let Some(value) = data.get(name).and_then(value_string) {
                cookies.insert(name.to_owned(), value);
            }
        }
        // 防串号：上游若回显 userid 且与当前账号不一致，绝不能把这份会话写回。
        verify_refreshed_userid(userid.as_deref(), web_userid)?;
        // userid 由 KuGoo/token 字段与请求侧合成，不作为凭据 Cookie 持久化；
        // 同时清理历史保存中可能残留的非白名单键，保证保存校验通过。
        cookies.retain(|name, _| KUGOU_CREDENTIAL_COOKIE_NAMES.contains(&name.as_str()));
        Ok(ProviderCredential::Kugou {
            token: web_token.clone(),
            userid: web_userid.clone(),
            dfid: web_dfid.clone(),
            cookies,
        })
    }

    /// 读取凭据里的一个非空 Cookie 值。
    /// 概念版（lite）歌曲搜索参数。
    ///
    /// 官方概念版搜索把 clientver 覆盖为 201，并使用 privilegefilter/area_code/dopicfull；
    /// 旧的 albumhide/nocollect 组合已经不再是客户端发出的请求形状。
    fn search_params(keyword: &str, limit: usize) -> Vec<(&'static str, String)> {
        vec![
            ("clientver", KUGOU_LITE_SEARCH_CLIENTVER.to_string()),
            ("area_code", "1".to_owned()),
            ("dopicfull", "1".to_owned()),
            ("iscorrection", "1".to_owned()),
            ("keyword", keyword.to_owned()),
            ("page", "1".to_owned()),
            ("pagesize", limit.clamp(1, 30).to_string()),
            ("platform", "AndroidFilter".to_owned()),
            ("privilegefilter", "0".to_owned()),
        ]
    }

    /// 官方 VIP 私密取流请求体（对应上游 module/song_url_new.js）。
    ///
    /// key 按上游模块固定使用标准版 appid 计算；viptoken/vip 来自登录凭据，缺失时留空。
    fn priv_url_body(
        credential: &ProviderCredential,
        hash: &str,
        album_audio_id: &str,
        clienttime_ms: u64,
    ) -> Result<String, CatalogError> {
        let (token, userid, _) = Self::credential_fields(credential)?;
        let cookies = credential.cookies();
        let cookie_value = |name: &str| {
            cookies
                .get(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("undefined"))
        };
        let vip_token = cookie_value("vip_token").unwrap_or_default();
        let vip_type = cookie_value("vip_type")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let resource_hash = hash.to_owned();
        let body = KugouPrivUrlBody {
            area_code: "1".to_owned(),
            behavior: "play".to_owned(),
            qualities: [
                "128",
                "320",
                "flac",
                "high",
                "multitrack",
                "viper_atmos",
                "viper_tape",
                "viper_clear",
                "super",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            resource: KugouPrivUrlResource {
                album_audio_id: album_audio_id.to_owned(),
                collect_list_id: "3".to_owned(),
                collect_time: clienttime_ms,
                hash: resource_hash.clone(),
                id: 0,
                page_id: 1,
                resource_type: "audio".to_owned(),
            },
            token: token.to_owned(),
            tracker_param: KugouPrivUrlTracker {
                all_m: 1,
                auth: String::new(),
                is_free_part: 0,
                key: kugou_stream_key(
                    &resource_hash,
                    &Self::credential_mid(Some(credential)),
                    if userid.is_empty() { "0" } else { userid },
                    KUGOU_ANDROID_APPID,
                ),
                module_id: 0,
                need_climax: 1,
                need_xcdn: 1,
                open_time: String::new(),
                pid: "411".to_owned(),
                pidversion: "3001".to_owned(),
                priv_vip_type: "6".to_owned(),
                viptoken: vip_token,
            },
            userid: if userid.is_empty() {
                "0".to_owned()
            } else {
                userid.to_owned()
            },
            vip: vip_type,
        };
        serialize_kugou_body(&body)
    }

    fn priv_url_request(
        client: &Client,
        credential: &ProviderCredential,
        hash: &str,
        album_audio_id: &str,
        clienttime_ms: u64,
    ) -> Result<reqwest::RequestBuilder, CatalogError> {
        let body = Self::priv_url_body(credential, hash, album_audio_id, clienttime_ms)?;
        let signed = Self::signed_params(Some(credential), Vec::new(), &body);
        Ok(Self::apply_device_headers(
            client
                .post(URL_PRIV_SONG_STREAM)
                .query(&signed)
                .header("Content-Type", "application/json")
                .header("x-router", KUGOU_PRIV_SONG_STREAM_ROUTER)
                .body(body),
            &signed,
        ))
    }

    /// 请求 /v6/priv_url：默认参数与 Android 签名由通用 POST 路径补齐。
    async fn get_priv_song_url(
        &self,
        credential: &ProviderCredential,
        hash: &str,
        album_audio_id: &str,
    ) -> Result<Value, CatalogError> {
        let clienttime_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        let request = Self::priv_url_request(
            &self.client,
            credential,
            hash,
            album_audio_id,
            clienttime_ms,
        )?;
        ensure_kugou_verification_window()?;
        pace_kugou_request().await;
        let response = request.send().await.map_err(classify_request_error)?;
        classify_status(&response)?;
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        classify_business_response(&value)?;
        Ok(value)
    }

    /// 取流：先走 Lite /v5/url，拿不到地址时再用 VIP 私密取流兜底。
    ///
    /// 正常歌曲只发一次请求；只有 Lite 路径缺少可播放地址或返回会员/不可用错误时，
    /// 才追加 /v6/priv_url。两步都失败时保留 Lite 的错误语义（除非命中了人机验证）。
    async fn resolve_song_url_value(
        &self,
        credential: &ProviderCredential,
        hash: &str,
        album_id: &str,
        album_audio_id: &str,
    ) -> Result<Value, CatalogError> {
        let lite = self
            .get_lite_song_url(credential, hash, album_id, album_audio_id)
            .await;
        if lite
            .as_ref()
            .ok()
            .is_some_and(|value| extract_stream_url(value).is_some())
        {
            return lite;
        }
        match self
            .get_priv_song_url(credential, hash, album_audio_id)
            .await
        {
            Ok(value) if extract_stream_url(&value).is_some() => Ok(value),
            Ok(_) => lite,
            Err(error) if matches!(error, CatalogError::VerificationRequired(_)) => Err(error),
            Err(_) => lite,
        }
    }

    async fn search_json(
        &self,
        keyword: &str,
        limit: usize,
        credential: &ProviderCredential,
    ) -> Result<Value, CatalogError> {
        self.get_json_direct_with_headers(
            URL_SEARCH,
            Self::search_params(keyword, limit),
            Some(credential),
            &[("x-router", "complexsearch.kugou.com")],
        )
        .await
    }

    async fn user_detail_json(
        &self,
        credential: &ProviderCredential,
    ) -> Result<Value, CatalogError> {
        self.web_songinfo_json(credential, None).await
    }

    fn claim_vip_query(epoch_seconds: u64) -> Vec<(&'static str, String)> {
        let (year, month, day) =
            miliastra_kernel::date_time::utc8_date(epoch_seconds.min(i64::MAX as u64) as i64);
        vec![
            ("source_id", "90139".to_owned()),
            ("receive_day", format!("{year:04}-{month:02}-{day:02}")),
        ]
    }

    fn claim_vip_request(
        client: &Client,
        credential: &ProviderCredential,
        query: Vec<(&'static str, String)>,
    ) -> Result<reqwest::RequestBuilder, CatalogError> {
        let signed = Self::signed_params(Some(credential), query, "");
        Ok(Self::apply_device_headers(
            client
                .post(URL_YOUTH_VIP_CLAIM)
                .query(&signed)
                .header("Content-Type", "application/x-www-form-urlencoded"),
            &signed,
        ))
    }

    async fn claim_vip_once(
        &self,
        credential: &ProviderCredential,
        query: Vec<(&'static str, String)>,
    ) -> Result<Value, CatalogError> {
        let request = Self::claim_vip_request(&self.client, credential, query)?;
        ensure_kugou_verification_window()?;
        pace_kugou_request().await;
        let response = request.send().await.map_err(classify_request_error)?;
        classify_status(&response)?;
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        classify_business_response(&value)?;
        Ok(value)
    }

    fn finalize_listen_report(&self, report: KugouListenReport) -> KugouListenReport {
        if report.accepted {
            self.invalidate_account_cache();
        }
        report
    }

    fn invalidate_account_cache(&self) {
        if let Ok(mut guard) = self.account_cache.lock() {
            guard.invalidate();
        }
    }

    /// 测试版（概念版/lite）按日领取 VIP。
    pub async fn claim_vip(&self) -> Result<KugouListenReport, CatalogError> {
        let credential = self.credential()?;
        let query = Self::claim_vip_query(epoch_secs());
        let value = match self.claim_vip_once(&credential, query.clone()).await {
            Ok(value) => value,
            // token 过期/被拒时先续期再重试一次：领取 VIP 是用户显式动作，
            // 值得为一次可能的续期多花一个请求。
            Err(CatalogError::CredentialRejected(_)) => {
                let refreshed = self.refresh_token(&credential).await?;
                self.claim_vip_once(&refreshed, query).await?
            }
            Err(error) => return Err(error),
        };
        Ok(self.finalize_listen_report(parse_listen_report(&value, "酷狗已接受今日 VIP 领取请求")))
    }

    /// 测试版（概念版/lite）升级 VIP：听歌奖励升级。
    pub async fn upgrade_vip(&self) -> Result<KugouListenReport, CatalogError> {
        let credential = self.credential()?;
        let (_, userid, _) = Self::credential_fields(&credential)?;
        let query = vec![("kugouid", userid.to_owned()), ("ad_type", "1".to_owned())];
        let value = match self
            .post_json_direct(
                URL_YOUTH_VIP_UPGRADE,
                query.clone(),
                None,
                Some(&credential),
            )
            .await
        {
            Ok((value, _)) => value,
            Err(CatalogError::CredentialRejected(_)) => {
                let refreshed = self.refresh_token(&credential).await?;
                self.post_json_direct(URL_YOUTH_VIP_UPGRADE, query, None, Some(&refreshed))
                    .await?
                    .0
            }
            Err(error) => return Err(error),
        };
        Ok(self.finalize_listen_report(parse_listen_report(&value, "酷狗已接受升级请求")))
    }

    /// 请求向手机号发送登录验证码（概念版）。
    ///
    /// 这会**真实触发短信下发**，因此：
    /// - 只应在用户显式点击「发送验证码」时调用，实现里不含任何自动重试；
    /// - 冷却与频控由调用方（登录通道）负责，本方法只做一次请求；
    /// - 日志与错误里只出现打码手机号。
    pub async fn send_login_code(&self, mobile: &str) -> Result<(), CatalogError> {
        let mobile = validate_kugou_mobile(mobile)?;
        // 上游 captcha_sent.js 在请求体里发送**真实手机号**（打码只用于日志/展示），
        // 这里必须传原值，否则服务端无法确定收件号码。
        let body = serialize_kugou_body(&KugouSendMobileCodeBody {
            businessid: KUGOU_MOBILE_CODE_BUSINESS_ID,
            mobile: mobile.to_owned(),
            plat: 3,
        })?;
        // 上游 captcha_sent.js 用 cookie.mid 参与签名；这里用设备 MID，缺失回落 "-"。
        let mid = self
            .legacy_device
            .as_ref()
            .map(|device| kugou_calculate_mid(&device.guid))
            .unwrap_or_else(|| "-".to_owned());
        self.post_login_json(URL_SEND_MOBILE_CODE, &body, &mid)
            .await
            .map(|_| ())
    }

    /// 用手机号 + 验证码完成概念版登录，返回可直接持久化的凭据。
    ///
    /// 与网页扫码登录的关键差别：这条路径能拿到服务端下发的 `t1` 与 `vip_token`，
    /// 因此产出的凭据**具备自动续期能力**，不会一登录就掉线。
    pub async fn login_by_verifycode(
        &self,
        mobile: &str,
        code: &str,
    ) -> Result<ProviderCredential, CatalogError> {
        let mobile = validate_kugou_mobile(mobile)?;
        let code = code.trim();
        if code.is_empty() {
            return Err(CatalogError::InvalidResolverLocator(
                "验证码不能为空".to_owned(),
            ));
        }
        // 登录必须绑定本机设备标识，否则服务端下发的 t1 与后续续期请求的设备不一致。
        let device = self.legacy_device.clone().ok_or_else(|| {
            CatalogError::AuthRequired(
                "酷狗设备信息缺失：请在设置页填写设备 GUID、设备型号与设备 MAC 后再登录".to_owned(),
            )
        })?;
        let date_now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        let session_key = random_lowercase_string(16);
        let body =
            Self::login_by_verifycode_body(mobile, code, &device, date_now_ms, &session_key)?;
        let mid = kugou_calculate_mid(&device.guid);
        let value = self
            .post_login_json(URL_LOGIN_BY_VERIFYCODE, &body, &mid)
            .await?;
        // 登录响应不含 dfid：用既有设备注册流程换取 Lite dfid，再组装凭据。
        let lite_dfid = self.register_lite_dfid(&device).await?;
        Self::credential_from_verifycode_response(&value, &device, &session_key, &lite_dfid)
    }

    /// 用本机设备标识注册 Lite 设备并取得服务端下发的 dfid。
    async fn register_lite_dfid(
        &self,
        device: &KugouDeviceIdentity,
    ) -> Result<String, CatalogError> {
        let guid = device.guid.clone();
        let dev = device.dev.clone();
        let mac = device.mac.clone();
        // `kugou_register_device` 是阻塞实现，放到阻塞线程池避免卡住异步运行时。
        tokio::task::spawn_blocking(move || {
            let cookies = BTreeMap::from([
                ("KUGOU_API_GUID".to_owned(), guid.clone()),
                ("KUGOU_API_DEV".to_owned(), dev),
                ("KUGOU_API_MAC".to_owned(), mac),
            ]);
            kugou_register_device("", "", &cookies)
        })
        .await
        .map_err(|error| CatalogError::Transient(error.to_string()))?
    }

    /// 发送登录类请求：概念版登录接口使用专用 UA，且不携带任何已有会话凭据。
    async fn post_login_json(
        &self,
        endpoint: &str,
        body_text: &str,
        mid: &str,
    ) -> Result<Value, CatalogError> {
        let params = Self::device_params(None, KUGOU_LITE_APPID, KUGOU_LITE_CLIENTVER);
        let signed = {
            let mut params = params;
            params.insert("mid".to_owned(), mid.to_owned());
            let signature = kugou_android_signature(&params, body_text);
            params.insert("signature".to_owned(), signature);
            params
        };
        let request = self
            .client
            .post(endpoint)
            .query(&signed)
            .header("User-Agent", KUGOU_LOGIN_UA)
            .header("Accept", "*/*")
            .header(
                "dfid",
                signed.get("dfid").map(String::as_str).unwrap_or("-"),
            )
            .header(
                "clienttime",
                signed.get("clienttime").map(String::as_str).unwrap_or("0"),
            )
            .header("mid", mid)
            .header("kg-rc", "1")
            .header("kg-thash", "5d816a0")
            .header("kg-rec", "1")
            .header("kg-rf", KUGOU_KG_RFC)
            .header("support-calm", "1")
            .header("Content-Type", "application/json")
            .body(body_text.to_owned());
        // 登录接口是用户显式动作，不受 SSA 冷却影响，但仍按全局节奏节流。
        pace_kugou_request().await;
        let response = request.send().await.map_err(classify_request_error)?;
        classify_status(&response)?;
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        classify_login_response(&value)?;
        Ok(value)
    }

    /// 刷新酷狗 token，并在成功后返回新凭据。
    ///
    /// 结果分三类，调用方必须区别对待：
    /// 1. `Ok(新凭据)`：Lite 续期真正换到了新令牌，`KUGOU_API_TOKEN`/`t1` 已更新；
    /// 2. `Err(RefreshUnavailable)`：上游明确拒绝为这份凭据续期（典型是网页扫码登录
    ///    得到的凭据缺 `t1`，协议上就没有续期能力）。凭据当前仍可用，调用方应保留它
    ///    并标记需要重新登录，**不要**当成登录失败；
    /// 3. 其他 `Err`：网络、TLS、风控等真实故障，同样不得伪装成成功。
    ///
    /// 这里绝不返回「看起来成功但其实没换令牌」的结果：早期实现会在续期失败后回落
    /// `validate_web_credential` 并返回原凭据，使上层认为续期成功、把旧凭据原样写回，
    /// token 真过期时用户就毫无提示地掉登录。
    pub async fn refresh_token(
        &self,
        credential: &ProviderCredential,
    ) -> Result<ProviderCredential, CatalogError> {
        let credential = self.credential_with_device(credential);
        // 首选设备绑定的 Lite 续期（/v5/login_by_token）：它把登录会话绑定到
        // 本机设备标识，并返回供 Lite/Android 请求使用的令牌。
        if Self::has_lite_device_identity(&credential) {
            match self.refresh_login_by_token(&credential).await {
                Ok(refreshed) => return Ok(refreshed),
                Err(error @ CatalogError::VerificationRequired(_)) => return Err(error),
                // 上游明确拒绝续期：这份凭据在协议上无法续期。先确认会话本身是否
                // 仍然有效，以区分「凭据还能用、只是不能续期」和「凭据已经失效」。
                Err(error @ CatalogError::CredentialRejected(_)) => {
                    log::warn!("酷狗 Lite 登录续期被上游拒绝，检查 Web 会话是否仍有效: {error}");
                    return match self.validate_web_credential(&credential).await {
                        Ok(()) => Err(CatalogError::RefreshUnavailable {
                            reason: refresh_unavailable_reason(&credential),
                        }),
                        Err(session_error) => Err(session_error),
                    };
                }
                Err(error) => {
                    log::warn!("酷狗 Lite 登录续期失败，未替换现有凭据: {error}");
                    return Err(error);
                }
            }
        }
        // 缺少 Lite 设备标识时无法发起设备绑定续期。此时只判断会话是否仍有效：
        // 有效就明确说明「该凭据不支持长期续期」，绝不能返回原凭据冒充续期成功。
        self.validate_web_credential(&credential).await?;
        Err(CatalogError::RefreshUnavailable {
            reason: refresh_unavailable_reason(&credential),
        })
    }

    /// 解析 get_union_vip 系列响应中的 VIP 判定字段（is_vip / vip_type / vip）。
    fn vip_flags_from_union(data: &Value) -> Option<bool> {
        let is_vip = data.get("is_vip").and_then(value_u64);
        let vip_type = data
            .get("vip_type")
            .and_then(value_u64)
            .or_else(|| data.get("vip").and_then(value_u64));
        match (is_vip, vip_type) {
            (Some(value), _) => Some(value != 0),
            (None, Some(value)) => Some(value != 0),
            (None, None) => None,
        }
    }

    fn union_vip_status(data: &Value) -> UnionVipStatus {
        let mut status = UnionVipStatus::default();
        let candidate_data = [
            Some(data),
            data.get("data"),
            data.get("data").and_then(|data| data.get("data")),
        ];
        for candidate in candidate_data.into_iter().flatten() {
            let Some(list) = candidate
                .get("busi_vip")
                .and_then(Value::as_array)
                .filter(|list| !list.is_empty())
            else {
                continue;
            };
            for entry in list {
                if entry.get("is_vip").and_then(value_u64).unwrap_or(0) == 0 {
                    continue;
                }
                status.active = Some(true);
                if status.product_type.is_none() {
                    status.product_type = entry
                        .get("product_type")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                if status.expire_at_ms.is_none() {
                    status.expire_at_ms = entry
                        .get("vip_end_time")
                        .and_then(Value::as_str)
                        .and_then(parse_kugou_datetime_ms);
                }
            }
            if status.active.is_none() {
                status.active = Some(false);
            }
            return status;
        }
        status.active = candidate_data
            .into_iter()
            .flatten()
            .find_map(Self::vip_flags_from_union);
        status
    }

    pub async fn account_status(&self) -> Result<KugouAccountStatus, CatalogError> {
        let status = self.account_status_cached(false).await?;
        Ok(KugouAccountStatus {
            logged_in: status.logged_in,
            user_id: status.user_id,
            nickname: status.nickname,
            vip: status.vip,
            vip_type: status.vip_type,
            vip_expire_at_ms: status.vip_expire_at_ms,
            listen_report_available: status.logged_in,
        })
    }

    async fn account_status_cached(
        &self,
        force: bool,
    ) -> Result<crate::catalog::ProviderAccountStatus, CatalogError> {
        let (refresh_gate, cached) = {
            let guard = self
                .account_cache
                .lock()
                .map_err(|_| CatalogError::Transient("Kugou account cache poisoned".to_owned()))?;
            let cached = (!force)
                .then(|| guard.cached(VIP_CACHE_TTL, VIP_CACHE_FAILED_TTL))
                .flatten();
            (guard.refresh_gate(), cached)
        };
        if let Some(status) = cached {
            return Ok(status);
        }

        let mut waited_for_refresh = false;
        let _status_refresh = match refresh_gate.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                waited_for_refresh = true;
                refresh_gate.lock().await
            }
        };
        let (generation, cached) = {
            let guard = self
                .account_cache
                .lock()
                .map_err(|_| CatalogError::Transient("Kugou account cache poisoned".to_owned()))?;
            let cached = (!force || waited_for_refresh)
                .then(|| guard.cached(VIP_CACHE_TTL, VIP_CACHE_FAILED_TTL))
                .flatten();
            (guard.generation(), cached)
        };
        if let Some(status) = cached {
            return Ok(status);
        }

        let now = std::time::Instant::now();
        let checked_at_ms = epoch_ms();
        let result = self.query_account_status().await;
        let mut guard = self
            .account_cache
            .lock()
            .map_err(|_| CatalogError::Transient("Kugou account cache poisoned".to_owned()))?;
        match result {
            Ok(status) => {
                guard.store_if_current(generation, status.clone(), now, status.stale);
                Ok(status)
            }
            Err(error) => {
                if let Some(stale) = guard.stale_for_current(generation, &error) {
                    guard.store_if_current(generation, stale.clone(), now, true);
                    Ok(stale)
                } else if let Some(failed) =
                    guard.failed_for_current(generation, PROVIDER, checked_at_ms, &error)
                {
                    guard.store_if_current(generation, failed, now, true);
                    Err(error)
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn query_account_status(
        &self,
    ) -> Result<crate::catalog::ProviderAccountStatus, CatalogError> {
        let checked_at_ms = epoch_ms();
        let credential = self.credential()?;
        let detail = self
            .user_detail_json(&credential)
            .await
            .and_then(|value| validate_web_credential_response(&value).map(|_| value));
        let vip = self.web_union_vip_json(&credential).await;

        match (detail, vip) {
            (Ok(detail), Ok(vip)) => {
                let status = Self::account_status_from_responses(
                    &credential,
                    Some(&detail),
                    Some(&vip),
                    checked_at_ms,
                );
                Ok(Self::degraded_when_vip_unknown(status, None))
            }
            (Ok(detail), Err(error)) => {
                let status = Self::account_status_from_responses(
                    &credential,
                    Some(&detail),
                    None,
                    checked_at_ms,
                );
                Ok(Self::degraded_when_vip_unknown(status, Some(&error)))
            }
            (Err(_), Ok(vip)) => {
                let status = Self::account_status_from_responses(
                    &credential,
                    None,
                    Some(&vip),
                    checked_at_ms,
                );
                Ok(Self::degraded_when_vip_unknown(status, None))
            }
            (Err(_), Err(error)) => Err(error),
        }
    }

    fn account_status_from_responses(
        credential: &ProviderCredential,
        detail: Option<&Value>,
        vip: Option<&Value>,
        checked_at_ms: u64,
    ) -> crate::catalog::ProviderAccountStatus {
        let credential_userid = match credential {
            ProviderCredential::Kugou { userid, .. } => Some(userid.clone()),
            _ => None,
        };
        let detail_data = detail.map(response_data);
        let vip_data = vip.map(response_data);
        let union_status = vip_data.map(Self::union_vip_status).unwrap_or_default();
        let vip_type = union_status
            .product_type
            .or_else(|| {
                vip_data
                    .and_then(|data| data.get("vip_type"))
                    .and_then(value_u64)
                    .map(|value| value.to_string())
            })
            .or_else(|| match credential {
                ProviderCredential::Kugou { cookies, .. } => cookies
                    .get("vip_type")
                    .and_then(|value| value.parse::<u64>().ok())
                    .map(|value| value.to_string()),
                _ => None,
            });
        let detail_status_code = detail_data.and_then(|data| {
            data.get("error_code")
                .or_else(|| data.get("errorCode"))
                .or_else(|| data.get("err_code"))
                .and_then(value_u64)
        });
        let detail_rejected = detail.is_some_and(kugou_web_credential_is_rejected);
        crate::catalog::ProviderAccountStatus {
            provider: PROVIDER.to_owned(),
            logged_in: !detail_rejected
                && detail_status_code.is_none_or(|code| code == 0 || code == 20010),
            user_id: detail_data
                .and_then(|data| data.get("userid"))
                .and_then(value_string)
                .or(credential_userid),
            nickname: detail_data
                .and_then(|data| data.get("nickname"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            vip_known: union_status.active.is_some(),
            vip: union_status.active.unwrap_or(false),
            vip_type,
            vip_expire_at_ms: union_status.expire_at_ms.or_else(|| {
                vip_data
                    .and_then(|data| data.get("expire_time"))
                    .and_then(value_u64)
                    .map(|value| {
                        if value < 10_000_000_000 {
                            value * 1000
                        } else {
                            value
                        }
                    })
            }),
            login_method: None,
            checked_at_ms,
            stale: false,
            last_error: None,
        }
    }

    fn degraded_when_vip_unknown(
        mut status: crate::catalog::ProviderAccountStatus,
        error: Option<&CatalogError>,
    ) -> crate::catalog::ProviderAccountStatus {
        if !status.vip_known {
            status.stale = true;
            status.last_error = Some(
                error
                    .map(account_status_error_code)
                    .unwrap_or("provider_invalid_response")
                    .to_owned(),
            );
        }
        status
    }

    /// 歌词搜索的完整查询参数；上游模块标记 notSign，参数里不含 signature。
    fn lyrics_search_params(hash: &str, album_audio_id: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("album_audio_id".to_owned(), album_audio_id.to_owned()),
            ("appid".to_owned(), KUGOU_ANDROID_APPID.to_string()),
            ("clientver".to_owned(), KUGOU_ANDROID_CLIENTVER.to_string()),
            ("duration".to_owned(), "0".to_owned()),
            ("hash".to_owned(), hash.to_owned()),
            ("keyword".to_owned(), String::new()),
            ("lrctxt".to_owned(), "1".to_owned()),
            ("man".to_owned(), "no".to_owned()),
        ])
    }

    async fn lyrics_json(
        &self,
        hash: &str,
        album_audio_id: &str,
        credential: &ProviderCredential,
    ) -> Result<Value, CatalogError> {
        let result = self
            .get_json_explicit_params(
                URL_SEARCH_LYRIC,
                Self::lyrics_search_params(hash, album_audio_id),
                Some(credential),
            )
            .await?;
        let result_data = response_data(&result);
        let Some(candidate) = result_data
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|v| v.first())
        else {
            return Ok(Value::Null);
        };
        let Some(id) = candidate.get("id").and_then(value_string) else {
            return Ok(Value::Null);
        };
        let Some(accesskey) = candidate.get("accesskey").and_then(Value::as_str) else {
            return Ok(Value::Null);
        };
        self.get_json_direct(
            URL_DOWNLOAD_LYRIC,
            vec![
                ("id", id),
                ("accesskey", accesskey.to_owned()),
                ("ver", "1".to_owned()),
                ("client", "android".to_owned()),
                ("fmt", "lrc".to_owned()),
                ("charset", "utf8".to_owned()),
            ],
            Some(credential),
        )
        .await
    }
}

#[async_trait]
impl crate::catalog::KugouAccountAdapter for KugouAdapter {
    async fn refresh_token(
        &self,
        credential: &ProviderCredential,
    ) -> Result<ProviderCredential, CatalogError> {
        self.refresh_token(credential).await
    }
    async fn account_status(&self) -> Result<KugouAccountStatus, CatalogError> {
        self.account_status().await
    }
    async fn claim_vip(&self) -> Result<KugouListenReport, CatalogError> {
        self.claim_vip().await
    }
    async fn upgrade_vip(&self) -> Result<KugouListenReport, CatalogError> {
        self.upgrade_vip().await
    }
    async fn send_phone_login_code(&self, mobile: &str) -> Result<(), CatalogError> {
        self.send_login_code(mobile).await
    }
    async fn login_by_phone_code(
        &self,
        mobile: &str,
        code: &str,
    ) -> Result<ProviderCredential, CatalogError> {
        self.login_by_verifycode(mobile, code).await
    }
}

#[async_trait]
impl SourceAdapter for KugouAdapter {
    async fn validate_credential(
        &self,
        candidate: &ProviderCredential,
    ) -> Result<(), CatalogError> {
        let candidate = self.credential_with_device(candidate);
        self.validate_web_credential(&candidate).await
    }

    async fn search(
        &self,
        spec: &SearchSpec,
    ) -> Result<Vec<ProviderSearchCandidate>, CatalogError> {
        let credential = self.credential()?;
        let response = self
            .search_json(spec.keyword.trim(), spec.limit, &credential)
            .await?;
        let mut candidates = parse_search_candidates(&response)?;
        candidates.truncate(spec.limit);
        Ok(candidates)
    }

    async fn resolve(
        &self,
        key: &SongKey,
        locator: Option<&ResolverLocator>,
    ) -> Result<StreamSource, CatalogError> {
        if key.source != PROVIDER {
            return Err(CatalogError::InvalidResponse(
                "song key provider does not match Kugou adapter".to_owned(),
            ));
        }
        let (hash, album_id, album_audio_id) = resolver_parts(key, locator)?;
        let credential = self.credential()?;
        // 遵循上游 module/song_url.js 使用的测试版/lite Android 路径，
        // 拿不到地址时再由 /v6/priv_url 兜底；两种请求都不混用 Web 会话标识。
        let response = self
            .resolve_song_url_value(&credential, &hash, &album_id, &album_audio_id)
            .await?;
        let url = extract_stream_url(&response)
            .map(str::to_owned)
            .ok_or_else(|| classify_kugou_resolve_failure(&response))?;
        let url =
            Url::parse(&url).map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(CatalogError::InvalidResponse(
                "Kugou returned a non-HTTP media URL".to_owned(),
            ));
        }
        Ok(StreamSource {
            url,
            headers: BTreeMap::from([("Referer".to_owned(), "https://www.kugou.com/".to_owned())]),
            expires_at_epoch_ms: None,
        })
    }

    async fn probe_eligibility(
        &self,
        key: &SongKey,
        locator: Option<&ResolverLocator>,
    ) -> Result<PlaybackEligibility, CatalogError> {
        if key.source != PROVIDER {
            return Err(CatalogError::InvalidResponse(
                "song key provider does not match Kugou adapter".to_owned(),
            ));
        }
        // 使用与播放相同的 Lite `/v5/url` 请求进行解析，避免额外的 privilege/Web 端点，
        // 并确保探测行为与实际流 URL 契约一致。
        let _ = self.resolve(key, locator).await?;
        Ok(PlaybackEligibility::Eligible)
    }

    fn probe_unknown_candidates(&self) -> bool {
        // 搜索可能一次返回多个未知曲目。逐个解析会命中播放端点并形成请求突发，
        // 因此将权威检查延迟到选中曲目的播放请求。
        false
    }

    async fn lyrics(
        &self,
        key: &SongKey,
        locator: Option<&ResolverLocator>,
    ) -> Result<Option<TimedLyrics>, CatalogError> {
        if key.source != PROVIDER {
            return Err(CatalogError::InvalidResponse(
                "song key provider does not match Kugou adapter".to_owned(),
            ));
        }
        let (hash, _, album_audio_id) = resolver_parts(key, locator)?;
        let credential = self.credential()?;
        let response = self
            .lyrics_json(&hash, &album_audio_id, &credential)
            .await?;
        if response.is_null() {
            return Ok(None);
        }
        let data = response_data(&response);
        let content = response
            .get("decodeContent")
            .or_else(|| response.get("content"))
            .or_else(|| data.get("decodeContent"))
            .or_else(|| data.get("content"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let lyric = decode_lrc_content(content)?;
        let translation = response
            .get("decodeTrcContent")
            .or_else(|| response.get("trcContent"))
            .or_else(|| data.get("decodeTrcContent"))
            .or_else(|| data.get("trcContent"))
            .and_then(Value::as_str)
            .map(decode_lrc_content)
            .transpose()?;
        parse_lrc_pair(&lyric, translation.as_deref())
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))
    }

    async fn account_status(
        &self,
    ) -> Result<Option<crate::catalog::ProviderAccountStatus>, CatalogError> {
        self.account_status_cached(false).await.map(Some)
    }

    async fn refresh_account_status(
        &self,
    ) -> Result<Option<crate::catalog::ProviderAccountStatus>, CatalogError> {
        self.account_status_cached(true).await.map(Some)
    }

    fn invalidate_account_status(&self) {
        self.invalidate_account_cache();
    }
}

fn epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn classify_kugou_resolve_failure(response: &Value) -> CatalogError {
    let data = response_data(response);
    let vip = data
        .get("vip")
        .or_else(|| data.get("is_vip"))
        .or_else(|| response.get("vip"))
        .and_then(value_u64);
    if vip == Some(1) {
        return CatalogError::VipRequired("Kugou track requires VIP membership".to_owned());
    }
    if let Err(error) = classify_business_response(response) {
        return error;
    }
    let fail_process = kugou_fail_process_markers(response, data);
    if fail_process.iter().any(|marker| {
        let normalized = marker.replace('-', "_");
        normalized.contains("copyright")
    }) {
        return CatalogError::NoCopyright("Kugou track has no copyright".to_owned());
    }
    if fail_process
        .iter()
        .any(|marker| matches!(marker.as_str(), "pkg" | "buy"))
    {
        return CatalogError::VipRequired(
            "Kugou track requires VIP membership or purchase".to_owned(),
        );
    }
    CatalogError::Unavailable("Kugou returned no playable stream".to_owned())
}

fn kugou_fail_process_markers(response: &Value, data: &Value) -> Vec<String> {
    let mut markers = Vec::new();
    for source in [data, response] {
        match source.get("fail_process") {
            Some(Value::Array(items)) => {
                markers.extend(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|item| item.trim().to_ascii_lowercase()),
                );
            }
            Some(Value::String(text)) => {
                markers.extend(
                    text.split([',', ' ', ';'])
                        .map(|item| item.trim().to_ascii_lowercase())
                        .filter(|item| !item.is_empty()),
                );
            }
            _ => {}
        }
    }
    markers
}

/// Web songinfo 可能以 HTTP 200 JSON 返回 SSA 挑战。交由 WebView2 辅助程序完成验证，
/// 不要将其误判为凭据失效。
fn is_web_challenge_response(response: &Value) -> bool {
    let data = response_data(response);
    let code = [response, data].into_iter().find_map(|value| {
        ["errcode", "err_code", "error_code", "errorCode", "code"]
            .into_iter()
            .find_map(|field| value.get(field).and_then(value_i64))
    });
    let challenge_marker = [response, data].into_iter().any(has_web_challenge_marker);
    match code {
        // 本次请求需要验证：交回 WebView2 真实浏览器上下文完成。
        Some(20028) => true,
        // 30020 只在带挑战标记时代表挑战，否则是 Web 令牌过期。
        Some(30020) => challenge_marker,
        _ => false,
    }
}

fn has_web_challenge_marker(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.iter().any(|(key, value)| {
        let normalized = key.trim().to_ascii_lowercase().replace('_', "-");
        if !matches!(
            normalized.as_str(),
            "eventid" | "ssa-code" | "ssa-hmid" | "ssacode" | "ssahmid"
        ) {
            return false;
        }
        match value {
            Value::String(text) => !text.trim().is_empty(),
            Value::Number(_) | Value::Bool(_) => true,
            _ => false,
        }
    })
}

fn extract_stream_url(response: &Value) -> Option<&str> {
    let data = response_data(response);
    [data, response].into_iter().find_map(|value| {
        value
            .get("url")
            .and_then(first_stream_url)
            .or_else(|| value.get("backupUrl").and_then(first_stream_url))
            .or_else(|| value.get("backup_url").and_then(first_stream_url))
            .or_else(|| value.get("play_url").and_then(first_stream_url))
            .or_else(|| value.get("play_backup_url").and_then(first_stream_url))
    })
}

fn first_stream_url(value: &Value) -> Option<&str> {
    match value {
        Value::Array(items) => items
            .iter()
            .find_map(|item| item.as_str().filter(|url| !url.is_empty())),
        Value::String(text) => (!text.is_empty()).then_some(text.as_str()),
        _ => None,
    }
}

fn parse_search_candidates(response: &Value) -> Result<Vec<ProviderSearchCandidate>, CatalogError> {
    let data = response_data(response);
    let songs = data
        .get("lists")
        .or_else(|| data.get("info"))
        .or_else(|| data.pointer("/data/lists"))
        .or_else(|| data.pointer("/data/info"))
        .and_then(Value::as_array)
        .ok_or_else(|| CatalogError::InvalidResponse("Kugou search list is missing".to_owned()))?;
    Ok(songs
        .iter()
        .filter_map(|raw| {
            let hash = ["FileHash", "file_hash", "hash"]
                .iter()
                .find_map(|field| raw.get(*field).and_then(value_string))?;
            let hash = hash.trim();
            let title = [
                "OriSongName",
                "SongName",
                "songname",
                "FileName",
                "filename",
            ]
            .iter()
            .find_map(|field| raw.get(*field).and_then(value_string))?;
            let title = title.trim();
            if hash.is_empty()
                || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                || title.is_empty()
            {
                return None;
            }
            let album_id = kugou_search_identifier(
                ["AlbumID", "AlbumId", "album_id", "albumid"]
                    .iter()
                    .find_map(|field| raw.get(*field)),
            )?;
            let album_audio_id = kugou_search_identifier(
                [
                    "MixSongID",
                    "MixSongId",
                    "mixsongid",
                    "AlbumAudioID",
                    "album_audio_id",
                ]
                .iter()
                .find_map(|field| raw.get(*field)),
            )?;
            let artists = kugou_artists(raw);
            let duration_ms = ["Duration", "duration", "DurationMS", "duration_ms"]
                .iter()
                .find_map(|field| raw.get(*field))
                .and_then(value_u64)
                .map(|value| {
                    if value < 10_000 {
                        value.saturating_mul(1000)
                    } else {
                        value
                    }
                });
            let song = Song {
                key: SongKey::new(PROVIDER, hash).ok()?,
                resolver_locator: ResolverLocator::new(format!(
                    "kugou:{hash}:{album_id}:{album_audio_id}"
                ))
                .ok(),
                title: title.to_owned(),
                artists,
                album: raw
                    .get("AlbumName")
                    .or_else(|| raw.get("Album"))
                    .or_else(|| raw.get("album_name"))
                    .or_else(|| raw.get("albumname"))
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
                    .map(str::to_owned),
                duration_ms,
            };
            Some(ProviderSearchCandidate {
                song,
                eligibility: if kugou_candidate_is_vip(raw) {
                    PlaybackEligibility::VipRequired
                } else {
                    PlaybackEligibility::Unknown
                },
            })
        })
        .collect::<Vec<_>>())
}

fn kugou_artists(raw: &Value) -> Vec<String> {
    let Some(value) = ["SingerName", "singername", "Singer", "singer", "artists"]
        .iter()
        .find_map(|field| raw.get(*field))
    else {
        return Vec::new();
    };
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .or_else(|| item.get("name").and_then(Value::as_str).map(str::to_owned))
            })
            .flat_map(|text| {
                text.split(['、', '/', '&'])
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect(),
        Value::Object(object) => object
            .get("name")
            .and_then(Value::as_str)
            .map(split_kugou_artists)
            .unwrap_or_default(),
        _ => value.as_str().map(split_kugou_artists).unwrap_or_default(),
    }
}

fn split_kugou_artists(value: &str) -> Vec<String> {
    value
        .split(['、', '/', '&'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

fn kugou_candidate_is_vip(raw: &Value) -> bool {
    let trans = ["TransParam", "trans_param", "transParam"]
        .iter()
        .find_map(|field| raw.get(*field))
        .and_then(parse_kugou_trans_param);
    for value in [Some(raw), trans.as_ref()].into_iter().flatten() {
        if ["display_vip", "displayVip", "vip", "is_vip", "isVip", "VIP"]
            .iter()
            .find_map(|field| value.get(*field).and_then(value_u64))
            .is_some_and(|flag| flag != 0)
        {
            return true;
        }
        if ["pay_type", "payType", "PayType"]
            .iter()
            .find_map(|field| value.get(*field).and_then(value_u64))
            .is_some_and(|pay_type| matches!(pay_type, 1 | 3))
        {
            return true;
        }
    }
    false
}

fn parse_kugou_trans_param(value: &Value) -> Option<Value> {
    match value {
        Value::Object(_) => Some(value.clone()),
        Value::String(text) => serde_json::from_str(text).ok(),
        _ => None,
    }
}

fn resolver_parts(
    key: &SongKey,
    locator: Option<&ResolverLocator>,
) -> Result<(String, String, String), CatalogError> {
    let (hash, album_id, album_audio_id) = match locator {
        Some(locator) => {
            let mut parts = locator.as_str().split(':');
            let source = parts.next();
            let hash = parts.next();
            let album_id = parts.next();
            let album_audio_id = parts.next();
            if source != Some(PROVIDER) || parts.next().is_some() {
                return Err(CatalogError::InvalidResolverLocator(
                    "Kugou locator format is invalid".to_owned(),
                ));
            }
            (
                hash.ok_or_else(|| {
                    CatalogError::InvalidResolverLocator("Kugou locator hash is missing".to_owned())
                })?,
                album_id.ok_or_else(|| {
                    CatalogError::InvalidResolverLocator(
                        "Kugou locator album id is missing".to_owned(),
                    )
                })?,
                album_audio_id.ok_or_else(|| {
                    CatalogError::InvalidResolverLocator(
                        "Kugou locator album audio id is missing".to_owned(),
                    )
                })?,
            )
        }
        None => (key.id.as_str(), "0", "0"),
    };
    if hash.is_empty()
        || !hash.eq_ignore_ascii_case(&key.id)
        || !hash.chars().all(|character| character.is_ascii_hexdigit())
    {
        return Err(CatalogError::InvalidResolverLocator(
            "Kugou locator hash is invalid".to_owned(),
        ));
    }
    let album_id = kugou_locator_identifier(album_id, "album id")?;
    let album_audio_id = kugou_locator_identifier(album_audio_id, "album audio id")?;
    Ok((hash.to_owned(), album_id, album_audio_id))
}

fn kugou_locator_identifier(value: &str, field: &str) -> Result<String, CatalogError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok("0".to_owned());
    }
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(CatalogError::InvalidResolverLocator(format!(
            "Kugou locator {field} is invalid"
        )));
    }
    Ok(value.to_owned())
}

fn cookie_header(cookies: &BTreeMap<String, String>) -> String {
    cookies
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 通过有界的 JSON-over-stdio 协议调用仅支持 WebView2 的辅助程序。
/// 辅助程序负责浏览器会话和 SSA 验证；此函数不解析或复现挑战协议。
fn run_kugou_web_helper(
    executable: &Path,
    profile: &Path,
    timeout: Duration,
    request: &Value,
) -> Result<Value, CatalogError> {
    let input = serde_json::to_vec(request)
        .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
    let deadline = std::time::Instant::now() + timeout;
    let mut child = Command::new(executable)
        .arg("kugou")
        .arg("--kugou-web-request")
        .arg("--profile")
        .arg(profile)
        .arg("--timeout-seconds")
        .arg(timeout.as_secs().max(1).to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // 辅助程序不得将浏览器诊断信息或请求数据转发到主进程日志。
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| CatalogError::Transient(error.to_string()))?;
    let output = collect_kugou_web_helper_output(&mut child, input, deadline)?;
    let line = output
        .split(|byte| *byte == b'\n')
        .find(|line| !line.iter().all(u8::is_ascii_whitespace))
        .ok_or_else(|| {
            CatalogError::Transient("Kugou WebView2 helper returned no result".to_owned())
        })?;
    let envelope = serde_json::from_slice::<Value>(line).map_err(|_| {
        CatalogError::InvalidResponse("Kugou WebView2 helper result is invalid".to_owned())
    })?;
    if envelope.get("status").and_then(Value::as_str) == Some("success") {
        let response = envelope.get("response").cloned().ok_or_else(|| {
            CatalogError::InvalidResponse("Kugou WebView2 helper result has no response".to_owned())
        });
        if let Ok(response) = &response {
            log_kugou_web_vip_response_shape(request, response);
        }
        return response;
    }
    Err(CatalogError::Transient(
        "Kugou WebView2 request was not completed".to_owned(),
    ))
}

const KUGOU_WEB_HELPER_MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

fn read_kugou_web_helper_output(stdout: impl Read) -> Result<Vec<u8>, CatalogError> {
    let mut output = Vec::new();
    stdout
        .take((KUGOU_WEB_HELPER_MAX_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut output)
        .map_err(|error| CatalogError::Transient(error.to_string()))?;
    if output.len() > KUGOU_WEB_HELPER_MAX_RESPONSE_BYTES {
        return Err(CatalogError::InvalidResponse(
            "Kugou WebView2 helper result exceeds the size limit".to_owned(),
        ));
    }
    Ok(output)
}

fn collect_kugou_web_helper_output(
    child: &mut std::process::Child,
    input: Vec<u8>,
    deadline: std::time::Instant,
) -> Result<Vec<u8>, CatalogError> {
    let result = (|| {
        let stdout = child.stdout.take().ok_or_else(|| {
            CatalogError::Transient("Kugou WebView2 helper stdout is unavailable".to_owned())
        })?;
        let mut stdin = child.stdin.take().ok_or_else(|| {
            CatalogError::Transient("Kugou WebView2 helper stdin is unavailable".to_owned())
        })?;
        enum IoResult {
            Input(std::io::Result<()>),
            Output(Result<Vec<u8>, CatalogError>),
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let output_sender = sender.clone();
        // Drain stdout before waiting for exit or finishing stdin: either pipe can fill.
        // Avoid unbounded joins if a descendant retains a pipe beyond the deadline.
        let _reader = std::thread::Builder::new()
            .name("kugou-web-helper-stdout".to_owned())
            .spawn(move || {
                let result = read_kugou_web_helper_output(stdout);
                let _ = output_sender.send(IoResult::Output(result));
            })
            .map_err(|error| CatalogError::Transient(error.to_string()))?;
        let _writer = std::thread::Builder::new()
            .name("kugou-web-helper-stdin".to_owned())
            .spawn(move || {
                let result = stdin.write_all(&input);
                drop(stdin); // The helper reads the request through EOF.
                let _ = sender.send(IoResult::Input(result));
            })
            .map_err(|error| CatalogError::Transient(error.to_string()))?;
        let mut input_written = false;
        let mut output = None;
        loop {
            let exited = child
                .try_wait()
                .map_err(|error| CatalogError::Transient(error.to_string()))?
                .is_some();
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(CatalogError::TimedOut(
                    "Kugou WebView2 request timed out".to_owned(),
                ));
            }
            if input_written && output.is_some() {
                if exited {
                    child
                        .wait()
                        .map_err(|error| CatalogError::Transient(error.to_string()))?;
                    return Ok(output.unwrap());
                }
                std::thread::sleep(remaining.min(Duration::from_millis(25)));
                continue;
            }
            match receiver.recv_timeout(remaining.min(Duration::from_millis(25))) {
                Ok(IoResult::Input(result)) => {
                    result.map_err(|error| CatalogError::Transient(error.to_string()))?;
                    input_written = true;
                }
                Ok(IoResult::Output(result)) => output = Some(result?),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(CatalogError::Transient(
                        "Kugou WebView2 helper I/O worker stopped".to_owned(),
                    ));
                }
            }
        }
    })();
    if result.is_err() {
        // Includes stdin errors, response overflow, worker failures and deadline expiry.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn log_kugou_web_vip_response_shape(request: &Value, response: &Value) {
    if std::env::var_os("MILIASTRA_KUGOU_WEB_DIAGNOSTICS").is_none() {
        return;
    }
    let is_union_vip = request
        .get("url")
        .and_then(Value::as_str)
        .and_then(|url| Url::parse(url).ok())
        .is_some_and(|url| {
            url.host_str() == Some("kugouvip.kugou.com") && url.path() == "/v1/get_union_vip"
        });
    if !is_union_vip {
        return;
    }

    let data = response.get("data");
    let nested_data = data.and_then(|value| value.get("data"));
    let candidates = [Some(response), data, nested_data];
    let busi_vip = candidates.into_iter().flatten().find_map(|value| {
        value
            .get("busi_vip")
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
    });
    let first_busi_vip = busi_vip.and_then(|items| items.first());
    let keys = |value: Option<&Value>| {
        value
            .and_then(Value::as_object)
            .map(|object| {
                let mut keys = object.keys().map(String::as_str).collect::<Vec<_>>();
                keys.sort_unstable();
                keys.join(",")
            })
            .unwrap_or_default()
    };
    let vip_flag = candidates
        .into_iter()
        .flatten()
        .find_map(|value| value.get("is_vip").and_then(value_u64));
    let first_vip_flag = first_busi_vip.and_then(|value| value.get("is_vip").and_then(value_u64));
    let status = response.get("status").and_then(value_u64);
    let error_code = response
        .get("error_code")
        .or_else(|| response.get("errorCode"))
        .or_else(|| response.get("err_code"))
        .and_then(value_u64);
    let error_message_len = data
        .and_then(|value| value.get("errmsg"))
        .and_then(Value::as_str)
        .map(str::len);
    eprintln!(
        "[kugou-web-vip] status={status:?} error_code={error_code:?} errmsg_len={error_message_len:?} top_keys={} data_keys={} nested_data_keys={} busi_vip_count={} is_vip={:?} first_busi_is_vip={:?} first_busi_keys={}",
        keys(Some(response)),
        keys(data),
        keys(nested_data),
        busi_vip.map_or(0, |items| items.len()),
        vip_flag,
        first_vip_flag,
        keys(first_busi_vip),
    );
}

fn decode_lrc_content(content: &str) -> Result<String, CatalogError> {
    use base64::Engine;
    if content.trim().is_empty() {
        return Ok(String::new());
    }
    match base64::engine::general_purpose::STANDARD.decode(content) {
        Ok(bytes) if bytes.starts_with(b"krc1") => decode_krc_base64(content)
            .map_err(|error| CatalogError::InvalidResponse(error.to_string())),
        Ok(bytes) => String::from_utf8(bytes)
            .map_err(|error| CatalogError::InvalidResponse(error.to_string())),
        Err(_) => Ok(content.to_owned()),
    }
}

fn response_data(value: &Value) -> &Value {
    let mut current = value;
    // 少数网关会将普通载荷多层包装为 `{data:{data:...}}`。
    // 只解包有限层数且形状为对象的协议信封，避免无限遍历普通载荷中的 `data` 字段。
    for _ in 0..3 {
        let Some(data) = current.get("data") else {
            break;
        };
        if data
            .as_object()
            .is_some_and(|object| object.contains_key("data"))
        {
            current = data;
            continue;
        }
        return data;
    }
    current.get("data").unwrap_or(current)
}

fn kugou_web_credential_is_rejected(response: &Value) -> bool {
    let data = response_data(response);
    [response, data].into_iter().any(|value| {
        ["err_code", "error_code", "errorCode", "code"]
            .into_iter()
            .filter_map(|field| value.get(field))
            .filter_map(value_i64)
            .any(|code| matches!(code, 20001 | 20018 | 20019 | 20020 | 30020 | 401 | 403))
    })
}

/// 说明为什么这份酷狗凭据无法自动续期（供结构化状态与用户提示复用）。
///
/// 酷狗的长期续期依赖设备绑定的 Lite 会话令牌（`KUGOU_API_TOKEN`）与续期链字段
/// （`t1`）。网页扫码登录只会下发 Web 会话 Cookie，`KuGoo` 里的 `t1` 恒为空，
/// 也不会产生 `KUGOU_API_TOKEN`，因此这类凭据在协议上就不具备自动续期能力。
#[cfg(test)]
fn login_by_verifycode_body_for_test(
    mobile: &str,
    code: &str,
    device: &KugouDeviceIdentity,
    date_now_ms: u64,
    session_key: &str,
) -> Result<String, CatalogError> {
    KugouAdapter::login_by_verifycode_body(mobile, code, device, date_now_ms, session_key)
}

#[cfg(test)]
fn credential_from_verifycode_response_for_test(
    value: &Value,
    device: &KugouDeviceIdentity,
    session_key: &str,
    lite_dfid: &str,
) -> Result<ProviderCredential, CatalogError> {
    KugouAdapter::credential_from_verifycode_response(value, device, session_key, lite_dfid)
}

/// 校验续期响应回显的 userid 与当前账号一致。
///
/// 设备标识或会话串味时，若不校验就可能把账号 A 的凭据写成账号 B 的，后续所有
/// 请求都会打到错误账号上。上游未回显 userid（`None` 或空串）时无法判断，放行
/// 并沿用原账号——这比因缺少可选字段而拒绝整次续期更安全。
fn verify_refreshed_userid(returned: Option<&str>, current: &str) -> Result<(), CatalogError> {
    let Some(returned) = returned.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    if returned == current.trim() {
        return Ok(());
    }
    Err(CatalogError::CredentialRejected(
        "Kugou login refresh returned a different account".to_owned(),
    ))
}

/// 按上游口径打码手机号（保留前 2 位与第 11 位）。
///
/// 手机号属于用户个人数据：请求体与日志里都只能是打码形式。
fn mask_kugou_mobile(mobile: &str) -> String {
    let chars = mobile.chars().collect::<Vec<_>>();
    if chars.len() < 11 {
        return "*".repeat(chars.len().max(1));
    }
    let head = chars
        .get(..2)
        .unwrap_or_default()
        .iter()
        .collect::<String>();
    let tail = chars
        .get(10..11)
        .unwrap_or_default()
        .iter()
        .collect::<String>();
    format!("{head}*****{tail}")
}

/// 校验手机号是否为大陆 11 位手机号。
///
/// 发送验证码会真实触发短信下发，因此必须在本地严格校验，避免把畸形号码
/// 送到上游（也对应用户侧「输错号码反复发码」的体验）。
fn validate_kugou_mobile(mobile: &str) -> Result<&str, CatalogError> {
    let mobile = mobile.trim();
    let valid =
        mobile.len() == 11 && mobile.starts_with('1') && mobile.chars().all(|c| c.is_ascii_digit());
    if valid {
        Ok(mobile)
    } else {
        Err(CatalogError::InvalidResolverLocator(
            "手机号必须是 11 位数字且以 1 开头".to_owned(),
        ))
    }
}

fn refresh_unavailable_reason(credential: &ProviderCredential) -> String {
    let has_lite_token = KugouAdapter::lite_credential_token(credential).is_some();
    let has_t1 = KugouAdapter::credential_cookie_value(credential, "t1").is_some();
    if has_lite_token && has_t1 {
        // 字段齐全却被上游拒绝：属于凭据与服务端会话状态不一致，需要重新登录。
        return "kugou_refresh_rejected: 上游拒绝了支撑续期的 Lite 会话，请重新登录".to_owned();
    }
    let missing = match (has_lite_token, has_t1) {
        (false, false) => "KUGOU_API_TOKEN 与 t1",
        (false, true) => "KUGOU_API_TOKEN",
        _ => "t1",
    };
    format!(
        "kugou_web_credential_not_refreshable: 该凭据由网页扫码登录产生，缺少 {missing}，\
         协议上不支持自动续期；token 过期后需要重新登录"
    )
}

fn validate_web_credential_response(response: &Value) -> Result<(), CatalogError> {
    if !response.is_object() {
        return Err(CatalogError::InvalidResponse(
            "Kugou Web credential validation response is not an object".to_owned(),
        ));
    }
    if is_web_challenge_response(response) {
        return Err(CatalogError::VerificationRequired(
            "Kugou Web request requires human verification".to_owned(),
        ));
    }
    if kugou_web_credential_is_rejected(response) {
        return Err(CatalogError::CredentialRejected(format!(
            "Kugou Web credential was rejected (code={})",
            kugou_web_rejection_code(response)
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        )));
    }
    let status = find_kugou_business_number(response, &["status"]);
    let error_code =
        find_kugou_business_number(response, &["err_code", "error_code", "errorCode", "code"]);
    // 未携带哈希时，Web 端点会按设计返回 20010（缺少必要歌曲参数）。
    // 该响应仍能证明令牌已被接受；30020 才是明确的会话无效响应。
    if status.is_some_and(|status| status == 0)
        && error_code.is_some_and(|code| code != 20010 && code != 0)
    {
        return Err(CatalogError::InvalidResponse(
            "Kugou Web credential validation returned an unexpected error".to_owned(),
        ));
    }
    Ok(())
}

fn kugou_web_rejection_code(response: &Value) -> Option<i64> {
    let data = response_data(response);
    [response, data].into_iter().find_map(|value| {
        ["err_code", "error_code", "errorCode", "code"]
            .into_iter()
            .find_map(|field| value.get(field).and_then(value_i64))
            .filter(|code| matches!(code, 20001 | 20018 | 20019 | 20020 | 30020 | 401 | 403))
    })
}

fn value_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|value| value.try_into().ok()))
        .or_else(|| value.as_str()?.trim().parse().ok())
}

fn parse_kugou_datetime_ms(value: &str) -> Option<u64> {
    let parts = value.split(['-', ' ', ':']).collect::<Vec<_>>();
    if parts.len() != 6 {
        return None;
    }
    let year: u64 = parts[0].parse().ok()?;
    let month: u64 = parts[1].parse().ok()?;
    let day: u64 = parts[2].parse().ok()?;
    let hour: u64 = parts[3].parse().ok()?;
    let minute: u64 = parts[4].parse().ok()?;
    let second: u64 = parts[5].parse().ok()?;
    let days = days_from_civil(year, month, day)?;
    Some((days * 86_400 + hour * 3_600 + minute * 60 + second) * 1000)
}

fn days_from_civil(year: u64, month: u64, day: u64) -> Option<u64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let year = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = year / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

fn value_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_i64().map(|value| value.to_string()))
        .or_else(|| value.as_u64().map(|value| value.to_string()))
}

fn kugou_search_identifier(value: Option<&Value>) -> Option<String> {
    let Some(value) = value else {
        return Some("0".to_owned());
    };
    if value.is_null() {
        return Some("0".to_owned());
    }
    let value = value_string(value)?;
    let value = value.trim();
    if value.is_empty() {
        return Some("0".to_owned());
    }
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| value.to_owned())
}

fn value_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn classify_status(response: &reqwest::Response) -> Result<(), CatalogError> {
    if response.headers().contains_key("ssa-code") {
        return Err(kugou_verification_error("ssa-code response header"));
    }
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(CatalogError::CredentialRejected(
            "Kugou rejected credential".to_owned(),
        )),
        StatusCode::TOO_MANY_REQUESTS => Err(CatalogError::RateLimited(
            "Kugou rate limit reached".to_owned(),
        )),
        status if status.is_server_error() => Err(CatalogError::Transient(format!(
            "Kugou returned HTTP {status}"
        ))),
        status if !status.is_success() => Err(CatalogError::Unavailable(format!(
            "Kugou returned HTTP {status}"
        ))),
        _ => Ok(()),
    }
}

/// 从响应正文中取出酷狗业务错误码。
fn kugou_business_error_code(value: &Value) -> Option<i64> {
    let data = response_data(value);
    [value, data].into_iter().find_map(|candidate| {
        ["errcode", "err_code", "error_code", "errorCode", "code"]
            .into_iter()
            .find_map(|field| candidate.get(field).and_then(value_i64))
    })
}

/// 正文里的 SSA 挑战凭据（ssaCode/ssa_code），用于判定与日志。
fn kugou_business_verification_hint(value: &Value) -> Option<&str> {
    let data = response_data(value);
    [value, data].into_iter().find_map(|candidate| {
        ["ssaCode", "ssa_code"]
            .into_iter()
            .find_map(|field| candidate.get(field).and_then(Value::as_str))
            .filter(|hint| !hint.trim().is_empty())
    })
}

/// SSA 人机验证判定：错误码 20028 或返回体带 ssaCode。
/// 与普通业务失败分开处理：不重试、不换源、不重搜。
fn kugou_verification_failure(value: &Value) -> Option<CatalogError> {
    let code = kugou_business_error_code(value);
    let hint = kugou_business_verification_hint(value);
    if code != Some(KUGOU_VERIFICATION_CODE) && hint.is_none() {
        return None;
    }
    Some(kugou_verification_error(match hint {
        Some(hint) => hint,
        None => "errcode 20028",
    }))
}

/// 酷狗 youth/VIP 端点已知的业务拒绝码。
///
/// 51002 在 `ad/play_report` 与 `upgrade_vip_reward` 上都出现过，且与签名、appid、
/// 请求参数无关（已用真实凭据逐一排除），属于上游对「账号/活动资格」的业务拒绝。
/// 这里只做可读化，不尝试绕过。
fn kugou_youth_error_message(code: Option<i64>) -> Option<&'static str> {
    match code {
        Some(51002) => Some(
            "酷狗拒绝领取（业务码 51002）：账号或活动资格不满足，可能需要真实播放态或该活动未对你开放",
        ),
        Some(20018) | Some(20020) | Some(30020) => Some("酷狗登录态已失效，请重新登录后再领取"),
        Some(20001) | Some(20019) => Some("酷狗拒绝了本次请求参数，请稍后重试"),
        _ => None,
    }
}

/// 解析 youth/VIP 端点的领取结果。
///
/// 业务拒绝码必须转成可读文案：早期实现把 51002 之类的拒绝统一压成
/// "Kugou API returned an error response"，用户完全无法判断是网络问题、
/// 登录问题还是资格问题。
fn parse_listen_report(value: &Value, default_message: &str) -> KugouListenReport {
    let data = response_data(value);
    let status = [value, data]
        .into_iter()
        .find_map(|candidate| candidate.get("status").and_then(value_i64));
    let explicit_error_code = [value, data].into_iter().find_map(|candidate| {
        ["errcode", "err_code", "error_code", "errorCode"]
            .iter()
            .find_map(|field| candidate.get(*field).and_then(value_i64))
    });
    let response_code = value
        .get("code")
        .and_then(value_i64)
        .or_else(|| data.get("code").and_then(value_i64));
    let failed = status == Some(0) || explicit_error_code.is_some_and(|code| code != 0);
    let accepted = !failed && (status == Some(1) || response_code == Some(0));
    let error_code = explicit_error_code
        .filter(|code| *code != 0)
        .or_else(|| response_code.filter(|code| *code != 0));
    let vip_days = data
        .get("vip_days")
        .or_else(|| data.get("vipDays"))
        .and_then(value_u64)
        .unwrap_or(0) as u32;
    let message = if accepted {
        value
            .get("message")
            .or_else(|| data.get("message"))
            .and_then(Value::as_str)
            .unwrap_or(default_message)
            .to_owned()
    } else {
        kugou_youth_error_message(error_code)
            .map(str::to_owned)
            .unwrap_or_else(|| match error_code {
                Some(code) => format!("酷狗拒绝了本次领取（业务码 {code}）"),
                None => default_message.to_owned(),
            })
    };
    KugouListenReport {
        accepted,
        vip_days,
        message,
    }
}

/// 登录接口的业务错误分类。
///
/// 登录/发码端点复用 20018/20020 这类通用码，但在登录语境下它们的含义是
/// 「验证码过期」「验证码错误」等**用户可自助纠正**的问题，不能归成
/// 「凭据被拒绝」——那会让 UI 提示用户去重新登录，而实际上只需重新获取验证码。
fn classify_login_response(value: &Value) -> Result<(), CatalogError> {
    if let Some(error) = kugou_verification_failure(value) {
        return Err(error);
    }
    let status = find_kugou_business_number(value, &["status"]);
    let error_code = find_kugou_business_number(value, &["error_code", "err_code", "errorCode"]);
    let response_code = find_kugou_root_business_number(value, "code");
    let failed = status.is_some_and(|status| status == 0)
        || error_code.is_some_and(|code| code != 0)
        || response_code.is_some_and(|code| code != 0);
    if !failed {
        return Ok(());
    }
    let code = [error_code, response_code, status]
        .into_iter()
        .flatten()
        .find(|code| *code != 0);
    // 上游把具体原因放在 data 字符串里（如 "验证码过期"）。
    let detail = response_data(value)
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let message = match (code, detail.as_deref()) {
        (Some(20020), Some(detail)) => format!("验证码已失效（{detail}），请重新获取"),
        (Some(20001), _) => "验证码不正确，请检查后重试".to_owned(),
        (Some(20018), _) => "登录会话已失效，请重新获取验证码".to_owned(),
        (Some(code), Some(detail)) => format!("酷狗拒绝了本次登录（业务码 {code}：{detail}）"),
        (Some(code), None) => format!("酷狗拒绝了本次登录（业务码 {code}）"),
        (None, Some(detail)) => format!("酷狗拒绝了本次登录（{detail}）"),
        (None, None) => "酷狗拒绝了本次登录".to_owned(),
    };
    Err(CatalogError::InvalidResponse(message))
}

fn classify_business_response(value: &Value) -> Result<(), CatalogError> {
    if let Some(error) = kugou_verification_failure(value) {
        return Err(error);
    }
    let data = response_data(value);
    let status = find_kugou_business_number(value, &["status"])
        .or_else(|| data.get("status").and_then(value_i64));
    let error_code = find_kugou_business_number(value, &["err_code", "error_code", "errorCode"])
        .or_else(|| data.get("error_code").and_then(value_i64))
        .or_else(|| data.get("errorCode").and_then(value_i64))
        .or_else(|| data.get("err_code").and_then(value_i64));
    let response_code = find_kugou_root_business_number(value, "code");
    if status.is_some_and(|status| status == 0)
        || error_code.is_some_and(|error_code| error_code != 0)
        || response_code.is_some_and(|code| code != 0)
    {
        let code = [error_code, response_code, status]
            .into_iter()
            .flatten()
            .find(|code| *code != 0)
            .unwrap_or_default();
        if matches!(code, 20001 | 20018 | 20019 | 20020 | 30020 | 401 | 403) {
            return Err(CatalogError::CredentialRejected(
                "Kugou rejected the request credentials".to_owned(),
            ));
        }
        return Err(CatalogError::InvalidResponse(
            "Kugou API returned an error response".to_owned(),
        ));
    }
    Ok(())
}

/// 在酷狗网关使用的有限信封集合中查找协议状态/错误字段。
/// 不遍历歌曲元数据。
fn find_kugou_business_number(value: &Value, fields: &[&str]) -> Option<i64> {
    fn visit(value: &Value, fields: &[&str], depth: u8) -> Option<i64> {
        if depth > 4 {
            return None;
        }
        let object = value.as_object()?;
        if let Some(number) = fields
            .iter()
            .find_map(|field| object.get(*field).and_then(value_i64))
        {
            return Some(number);
        }
        for key in ["data", "result", "body", "response"] {
            if let Some(child) = object
                .get(key)
                .and_then(|child| visit(child, fields, depth + 1))
            {
                return Some(child);
            }
        }
        None
    }
    visit(value, fields, 0)
}

/// 部分网关信封使用 `code`，歌曲元数据也可能包含同名字段。
/// 只在根对象和一个已知响应包装层查找，绝不递归列表或任意嵌套对象。
fn find_kugou_root_business_number(value: &Value, field: &str) -> Option<i64> {
    let object = value.as_object()?;
    object.get(field).and_then(value_i64).or_else(|| {
        ["data", "result", "body", "response"]
            .iter()
            .find_map(|key| {
                object
                    .get(*key)?
                    .as_object()?
                    .get(field)
                    .and_then(value_i64)
            })
    })
}

fn classify_request_error(error: reqwest::Error) -> CatalogError {
    // 同 classify_request_error_blocking：日志路径不得携带请求 URL。
    let timed_out = error.is_timeout();
    let detail = error.without_url().to_string();
    if timed_out {
        CatalogError::TimedOut(detail)
    } else {
        CatalogError::Transient(detail)
    }
}

#[cfg(test)]
mod kugou_web_helper_tests {
    use super::{
        KUGOU_WEB_HELPER_MAX_RESPONSE_BYTES, collect_kugou_web_helper_output,
        read_kugou_web_helper_output,
    };
    use crate::catalog::CatalogError;
    use std::io::{Read, Write};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    const PAYLOAD_BYTES: usize = 512 * 1024;
    const FIXTURE_MODE: &str = "MILIASTRA_KUGOU_WEB_HELPER_TEST_MODE";

    struct Fixture(Child);

    impl Fixture {
        fn spawn(mode: &str) -> Self {
            Self(
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "kugou_web_helper_tests::subprocess_fixture",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env(FIXTURE_MODE, mode)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "Subprocess fixture invoked by the helper I/O regression tests"]
    fn subprocess_fixture() {
        let Ok(mode) = std::env::var(FIXTURE_MODE) else {
            return;
        };
        match mode.as_str() {
            "stdout-first" => {
                let mut stdout = std::io::stdout().lock();
                stdout
                    .write_all(b"{\"status\":\"success\",\"response\":\"")
                    .unwrap();
                stdout.write_all(&vec![b'x'; PAYLOAD_BYTES]).unwrap();
                stdout.write_all(b"\"}\n").unwrap();
                stdout.flush().unwrap();
                let received =
                    std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink()).unwrap();
                assert_eq!(received, PAYLOAD_BYTES as u64);
            }
            "oversized" => {
                let _ = std::io::stdout()
                    .write_all(&vec![b'x'; KUGOU_WEB_HELPER_MAX_RESPONSE_BYTES + 1]);
                std::thread::sleep(Duration::from_secs(30));
            }
            "stdin-closed" => {
                // Only this isolated fixture owns the process stdin; close it to force BrokenPipe.
                #[cfg(windows)]
                {
                    use std::os::windows::io::{AsRawHandle, FromRawHandle};
                    unsafe {
                        drop(std::fs::File::from_raw_handle(
                            std::io::stdin().as_raw_handle(),
                        ));
                    }
                }
                #[cfg(unix)]
                {
                    use std::os::fd::{AsRawFd, FromRawFd};
                    unsafe {
                        drop(std::fs::File::from_raw_fd(std::io::stdin().as_raw_fd()));
                    }
                }
                std::thread::sleep(Duration::from_secs(30));
            }
            "sleep" => std::thread::sleep(Duration::from_secs(30)),
            "exit" => {}
            _ => panic!("unknown helper fixture mode"),
        }
        std::process::exit(0);
    }

    #[test]
    fn helper_drains_stdout_while_writing_stdin() {
        let mut fixture = Fixture::spawn("stdout-first");
        let output = collect_kugou_web_helper_output(
            &mut fixture.0,
            vec![b'y'; PAYLOAD_BYTES],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        let line = output
            .split(|byte| *byte == b'\n')
            .find(|line| line.starts_with(b"{"))
            .unwrap();
        let prefix = b"{\"status\":\"success\",\"response\":\"";
        assert!(line.starts_with(prefix));
        assert_eq!(
            &line[prefix.len()..prefix.len() + PAYLOAD_BYTES],
            vec![b'x'; PAYLOAD_BYTES]
        );
        assert!(line.ends_with(b"\"}"));
        assert!(fixture.0.try_wait().unwrap().unwrap().success());
    }

    #[test]
    fn helper_rejects_oversized_stdout_and_reaps_child() {
        let mut fixture = Fixture::spawn("oversized");
        let result = collect_kugou_web_helper_output(
            &mut fixture.0,
            Vec::new(),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(
            matches!(result, Err(CatalogError::InvalidResponse(_))),
            "{result:?}"
        );
        assert!(fixture.0.try_wait().unwrap().is_some());
    }

    #[test]
    fn helper_deadline_covers_blocked_stdin_and_reaps_child() {
        let mut fixture = Fixture::spawn("sleep");
        let started = Instant::now();
        let result = collect_kugou_web_helper_output(
            &mut fixture.0,
            vec![b'x'; PAYLOAD_BYTES],
            started + Duration::from_millis(500),
        );
        assert!(
            matches!(result, Err(CatalogError::TimedOut(_))),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(fixture.0.try_wait().unwrap().is_some());
    }

    #[test]
    fn helper_stdin_write_error_reaps_live_child() {
        let mut fixture = Fixture::spawn("stdin-closed");
        let result = collect_kugou_web_helper_output(
            &mut fixture.0,
            vec![b'x'; PAYLOAD_BYTES],
            Instant::now() + Duration::from_secs(5),
        );
        assert!(
            matches!(result, Err(CatalogError::Transient(_))),
            "{result:?}"
        );
        assert!(fixture.0.try_wait().unwrap().is_some());
    }

    #[test]
    fn helper_deadline_covers_exit_and_stdout_eof_independently() {
        for child_exited in [true, false] {
            let mut exited = Fixture::spawn("exit");
            // Child::wait closes its stdin; retain it for the subsequent I/O call.
            let stdin = exited.0.stdin.take();
            exited.0.wait().unwrap();
            exited.0.stdin = stdin;
            let mut live = Fixture::spawn("sleep");
            // Keep libtest's unused startup pipe open so it cannot cause BrokenPipe.
            let _live_stdout = if child_exited {
                None
            } else {
                live.0.stdout.take()
            };
            // Model both inherited stdout after exit and stdout EOF before exit.
            let child = if child_exited {
                exited.0.stdout = live.0.stdout.take();
                &mut exited.0
            } else {
                live.0.stdout = exited.0.stdout.take();
                &mut live.0
            };
            let started = Instant::now();
            let result = collect_kugou_web_helper_output(
                child,
                Vec::new(),
                started + Duration::from_millis(500),
            );
            assert!(
                matches!(result, Err(CatalogError::TimedOut(_))),
                "{result:?}"
            );
            assert!(started.elapsed() < Duration::from_secs(3));
            assert!(child.try_wait().unwrap().is_some());
        }
    }

    #[test]
    fn helper_response_limit_is_inclusive() {
        assert_eq!(
            read_kugou_web_helper_output(
                std::io::repeat(b'x').take(KUGOU_WEB_HELPER_MAX_RESPONSE_BYTES as u64)
            )
            .unwrap()
            .len(),
            KUGOU_WEB_HELPER_MAX_RESPONSE_BYTES,
        );
        assert!(matches!(
            read_kugou_web_helper_output(
                std::io::repeat(b'x').take((KUGOU_WEB_HELPER_MAX_RESPONSE_BYTES + 1) as u64)
            ),
            Err(CatalogError::InvalidResponse(_)),
        ));
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use serde_json::json;
    use std::collections::BTreeMap;

    use super::{
        KugouListenReport, classify_business_response, classify_kugou_resolve_failure,
        decode_lrc_content, ensure_kugou_verification_window, extract_stream_url,
        is_web_challenge_response, kugou_android_signature, kugou_calculate_mid,
        kugou_lite_sign_key, kugou_normalize_guid, kugou_verification_lock,
        load_legacy_device_identity, parse_kugou_datetime_ms, parse_listen_report,
        parse_search_candidates, resolver_parts, validate_web_credential_response,
    };
    use crate::catalog::CatalogError;
    use crate::credentials::ProviderCredential;
    use crate::domain::{ResolverLocator, SongKey};

    #[test]
    fn mid_calculation_is_decimal() {
        let mid = kugou_calculate_mid("test-guid-123");
        assert!(!mid.is_empty());
        assert!(mid.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn uuidv4_guid_is_normalized_once_before_mid_calculation() {
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let normalized = kugou_normalize_guid(uuid);
        assert_eq!(normalized.len(), 32);
        assert!(normalized.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let expected =
            u128::from_str_radix(&format!("{:x}", md5::compute(normalized.as_bytes())), 16)
                .unwrap()
                .to_string();
        assert_eq!(kugou_calculate_mid(&normalized), expected);
        assert_ne!(kugou_calculate_mid(&normalized), kugou_calculate_mid(uuid));
        assert_eq!(kugou_normalize_guid("device-guid"), "device-guid");
    }

    #[test]
    fn android_signature_sorts_params_and_includes_body() {
        let params = BTreeMap::from([
            ("appid".to_owned(), "3116".to_owned()),
            ("clientver".to_owned(), "11440".to_owned()),
            ("clienttime".to_owned(), "1700000000".to_owned()),
            ("dfid".to_owned(), "dfid".to_owned()),
            ("mid".to_owned(), "123".to_owned()),
            ("uuid".to_owned(), "-".to_owned()),
            ("token".to_owned(), "tok".to_owned()),
            ("userid".to_owned(), "42".to_owned()),
            ("keyword".to_owned(), "海阔天空".to_owned()),
        ]);
        assert_eq!(
            kugou_android_signature(&params, "{}"),
            "6805e7e467eb0f16c702de7388a3431a"
        );
    }

    #[test]
    fn lite_song_url_key_matches_upstream_sign_key_contract() {
        assert_eq!(
            kugou_lite_sign_key("abcdef0123456789", "123456", "42"),
            "36bcafbf94d27e9684ac89f531c3acba"
        );
    }

    #[test]
    fn lite_song_url_params_match_upstream_playback_contract() {
        let credential = ProviderCredential::Kugou {
            token: "tok".to_owned(),
            userid: "42".to_owned(),
            dfid: "dfid".to_owned(),
            cookies: BTreeMap::from([("KUGOU_API_MID".to_owned(), "123456".to_owned())]),
        };
        let params =
            super::KugouAdapter::lite_song_url_params(&credential, "ABCDEF0123456789", "7", "88")
                .unwrap();
        assert_eq!(
            params.get("hash").map(String::as_str),
            Some("abcdef0123456789")
        );
        assert_eq!(params.get("album_id").map(String::as_str), Some("7"));
        assert_eq!(params.get("album_audio_id").map(String::as_str), Some("88"));
        assert_eq!(params.get("clientver").map(String::as_str), Some("11430"));
        assert_eq!(params.get("pid").map(String::as_str), Some("411"));
        assert_eq!(params.get("page_id").map(String::as_str), Some("967177915"));
        assert_eq!(
            params.get("ppage_id").map(String::as_str),
            Some("356753938,823673182,967485191")
        );
        assert_eq!(
            params.get("key").map(String::as_str),
            Some("36bcafbf94d27e9684ac89f531c3acba")
        );
        assert_eq!(params.get("signature").map(String::len), Some(32));
    }

    #[test]
    fn claim_vip_request_uses_daily_claim_endpoint_with_utc8_date() {
        let client = reqwest::Client::builder()
            .http1_only()
            .build()
            .expect("client");
        let credential = ProviderCredential::Kugou {
            token: "web-token".to_owned(),
            userid: "123".to_owned(),
            dfid: "web-dfid".to_owned(),
            cookies: BTreeMap::from([
                ("KUGOU_API_DFID".to_owned(), "lite-dfid".to_owned()),
                ("KUGOU_API_MID".to_owned(), "987654321".to_owned()),
                ("KUGOU_API_TOKEN".to_owned(), "lite-token".to_owned()),
            ]),
        };
        let query = super::KugouAdapter::claim_vip_query(1_709_136_000);
        let query_map = query.iter().cloned().collect::<BTreeMap<_, _>>();
        assert_eq!(
            query_map.get("source_id").map(String::as_str),
            Some("90139")
        );
        assert_eq!(
            query_map.get("receive_day").map(String::as_str),
            Some("2024-02-29")
        );

        let request = super::KugouAdapter::claim_vip_request(&client, &credential, query)
            .expect("request")
            .build()
            .expect("built request");
        assert_eq!(request.method(), reqwest::Method::POST);
        assert_eq!(request.url().host_str(), Some("gateway.kugou.com"));
        assert_eq!(
            request.url().path(),
            "/youth/v1/recharge/receive_vip_listen_song"
        );
        assert_eq!(
            request
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/x-www-form-urlencoded")
        );
        assert!(!request.headers().contains_key(reqwest::header::COOKIE));
        assert!(request.body().is_none());

        let params = request
            .url()
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(params.get("source_id").map(String::as_str), Some("90139"));
        assert_eq!(
            params.get("receive_day").map(String::as_str),
            Some("2024-02-29")
        );
        assert_eq!(params.get("appid").map(String::as_str), Some("3116"));
        assert_eq!(params.get("clientver").map(String::as_str), Some("11440"));
        assert_eq!(params.get("dfid").map(String::as_str), Some("lite-dfid"));
        assert_eq!(params.get("mid").map(String::as_str), Some("987654321"));
        assert_eq!(params.get("token").map(String::as_str), Some("lite-token"));
        assert_eq!(params.get("userid").map(String::as_str), Some("123"));
        let signature = params.get("signature").cloned().expect("signature");
        let mut unsigned = params;
        unsigned.remove("signature");
        assert_eq!(signature, super::kugou_android_signature(&unsigned, ""));
        assert_eq!(
            super::URL_YOUTH_VIP_UPGRADE,
            "https://gateway.kugou.com/youth/v1/listen_song/upgrade_vip_reward"
        );
    }

    #[test]
    fn listen_report_accepts_status_success_and_nested_code() {
        let success = parse_listen_report(
            &json!({
                "status": 1,
                "error_code": 0,
                "data": {"vip_days": 1, "message": "领取成功"}
            }),
            "默认文案",
        );
        assert!(success.accepted);
        assert_eq!(success.vip_days, 1);
        assert_eq!(success.message, "领取成功");

        let nested = parse_listen_report(
            &json!({
                "data": {"code": 0, "vipDays": 30, "message": "领取成功"}
            }),
            "默认文案",
        );
        assert!(nested.accepted);
        assert_eq!(nested.vip_days, 30);
        assert_eq!(nested.message, "领取成功");

        let rejected = parse_listen_report(&json!({"status": 0, "error_code": 51002}), "默认文案");
        assert!(!rejected.accepted);
        assert!(rejected.message.contains("51002"), "{}", rejected.message);

        let error_with_success_status =
            parse_listen_report(&json!({"status": 1, "error_code": 51002}), "默认文案");
        assert!(!error_with_success_status.accepted);

        let empty = parse_listen_report(&json!({}), "默认文案");
        assert!(!empty.accepted);
        assert_eq!(empty.message, "默认文案");
    }

    #[test]
    fn accepted_listen_report_invalidates_account_cache() {
        let adapter = super::KugouAdapter::new(
            crate::credentials::CredentialStore::memory(),
            std::time::Duration::from_secs(1),
        )
        .expect("adapter");
        let before = adapter
            .account_cache
            .lock()
            .expect("account cache")
            .generation();

        let rejected = adapter.finalize_listen_report(KugouListenReport {
            accepted: false,
            vip_days: 0,
            message: "拒绝".to_owned(),
        });
        assert!(!rejected.accepted);
        assert_eq!(
            adapter
                .account_cache
                .lock()
                .expect("account cache")
                .generation(),
            before
        );

        let accepted = adapter.finalize_listen_report(KugouListenReport {
            accepted: true,
            vip_days: 1,
            message: "成功".to_owned(),
        });
        assert!(accepted.accepted);
        assert_eq!(
            adapter
                .account_cache
                .lock()
                .expect("account cache")
                .generation(),
            before.wrapping_add(1)
        );
    }

    #[test]
    fn search_preserves_kugou_playback_and_vip_identifiers() {
        let parsed = parse_search_candidates(&json!({"data": {"lists": [{
            "FileHash": "ABCDEF0123456789",
            "OriSongName": "测试歌曲",
            "SingerName": "歌手甲、歌手乙",
            "AlbumID": 42,
            "MixSongID": 314159,
            "AlbumName": "测试专辑",
            "Duration": 180
        }]}}))
        .unwrap();

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].song.key.id, "ABCDEF0123456789");
        assert_eq!(parsed[0].song.artists, ["歌手甲", "歌手乙"]);
        assert_eq!(parsed[0].song.duration_ms, Some(180_000));
        assert_eq!(
            parsed[0].song.resolver_locator.as_ref().unwrap().as_str(),
            "kugou:ABCDEF0123456789:42:314159"
        );
    }

    #[test]
    fn search_accepts_lists_shape_and_mix_song_id() {
        let parsed = parse_search_candidates(&json!({"data": {"lists": [{
            "FileHash": "0123456789ABCDEF",
            "OriSongName": "另一首歌",
            "SingerName": "歌手",
            "AlbumID": "7",
            "MixSongID": "88",
            "Duration": 180
        }]}}))
        .unwrap();

        assert_eq!(parsed[0].song.duration_ms, Some(180_000));
        assert_eq!(
            parsed[0].song.resolver_locator.as_ref().unwrap().as_str(),
            "kugou:0123456789ABCDEF:7:88"
        );
    }

    #[test]
    fn search_accepts_lowercase_protocol_aliases_and_structured_trans_param() {
        let parsed = parse_search_candidates(&json!({
            "data": {"info": [{
                "hash": "ABCDEF0123456789",
                "songname": "别名歌曲",
                "singername": [{"name": "歌手甲"}, {"name": "歌手乙"}],
                "album_id": "9",
                "album_audio_id": 77,
                "album_name": "别名专辑",
                "duration_ms": 181000,
                "trans_param": {"PayType": 3}
            }]}
        }))
        .unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].song.artists, ["歌手甲", "歌手乙"]);
        assert_eq!(parsed[0].song.album.as_deref(), Some("别名专辑"));
        assert_eq!(parsed[0].song.duration_ms, Some(181_000));
        assert_eq!(
            parsed[0].song.resolver_locator.as_ref().unwrap().as_str(),
            "kugou:ABCDEF0123456789:9:77"
        );
        assert!(matches!(
            parsed[0].eligibility,
            crate::catalog::PlaybackEligibility::VipRequired
        ));
    }

    #[test]
    fn search_drops_candidates_with_malformed_kugou_identifiers() {
        let parsed = parse_search_candidates(&json!({"data": {"lists": [
            {
                "FileHash": "0123456789ABCDEF",
                "OriSongName": "缺省标识歌曲",
                "SingerName": "歌手"
            },
            {
                "FileHash": "0011223344556677",
                "OriSongName": "空白标识歌曲",
                "SingerName": "歌手",
                "AlbumID": "  ",
                "MixSongID": ""
            },
            {
                "FileHash": "ABCDEF0123456789",
                "OriSongName": "坏专辑标识歌曲",
                "SingerName": "歌手",
                "AlbumID": "pending",
                "MixSongID": "88"
            },
            {
                "FileHash": "1122334455667788",
                "OriSongName": "坏音频标识歌曲",
                "SingerName": "歌手",
                "AlbumID": "7",
                "MixSongID": "pending"
            },
            {
                "FileHash": "not-a-kugou-hash",
                "OriSongName": "坏 Hash 歌曲",
                "SingerName": "歌手",
                "AlbumID": "7",
                "MixSongID": "88"
            }
        ]}}))
        .unwrap();

        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0].song.resolver_locator.as_ref().unwrap().as_str(),
            "kugou:0123456789ABCDEF:0:0"
        );
        assert_eq!(
            parsed[1].song.resolver_locator.as_ref().unwrap().as_str(),
            "kugou:0011223344556677:0:0"
        );
    }

    #[test]
    fn stream_url_accepts_new_array_shape() {
        assert_eq!(
            extract_stream_url(
                &json!({"url": ["http://cdn.example/1.mp3", "http://cdn.example/2.mp3"]})
            ),
            Some("http://cdn.example/1.mp3")
        );
        assert_eq!(
            extract_stream_url(&json!({"backupUrl": ["http://cdn.example/bak.mp3"]})),
            Some("http://cdn.example/bak.mp3")
        );
        assert_eq!(
            extract_stream_url(&json!({
                "url": [],
                "backupUrl": ["http://cdn.example/fallback.mp3"]
            })),
            Some("http://cdn.example/fallback.mp3")
        );
        assert_eq!(extract_stream_url(&json!({"url": []})), None);
        assert_eq!(extract_stream_url(&json!({"data": {"status": 1}})), None);
    }

    #[test]
    fn resolver_requires_current_strict_locator_contract() {
        let key = SongKey::new("kugou", "ABCDEF0123456789").unwrap();
        let locator = ResolverLocator::new("kugou:ABCDEF0123456789:42:314159").unwrap();
        assert_eq!(
            resolver_parts(&key, Some(&locator)).unwrap(),
            (
                "ABCDEF0123456789".to_owned(),
                "42".to_owned(),
                "314159".to_owned()
            )
        );

        let empty_album = ResolverLocator::new("kugou:ABCDEF0123456789::314159").unwrap();
        assert_eq!(
            resolver_parts(&key, Some(&empty_album)).unwrap(),
            (
                "ABCDEF0123456789".to_owned(),
                "0".to_owned(),
                "314159".to_owned()
            )
        );

        let empty_album_audio = ResolverLocator::new("kugou:ABCDEF0123456789:42:").unwrap();
        assert_eq!(
            resolver_parts(&key, Some(&empty_album_audio)).unwrap(),
            (
                "ABCDEF0123456789".to_owned(),
                "42".to_owned(),
                "0".to_owned()
            )
        );

        let legacy = ResolverLocator::new("kugou:v1:ABCDEF0123456789:42").unwrap();
        assert!(matches!(
            resolver_parts(&key, Some(&legacy)),
            Err(CatalogError::InvalidResolverLocator(_))
        ));
    }

    #[test]
    fn lyrics_decode_base64_and_keep_decoded_text() {
        let lyric = "[00:01.00]测试歌词";
        let encoded = base64::engine::general_purpose::STANDARD.encode(lyric);
        assert_eq!(decode_lrc_content(&encoded).unwrap(), lyric);
        assert_eq!(decode_lrc_content(lyric).unwrap(), lyric);
    }

    #[test]
    fn login_by_token_body_binds_the_device_identity() {
        let credential = ProviderCredential::Kugou {
            token: "web-token".to_owned(),
            userid: "123".to_owned(),
            dfid: "web-dfid".to_owned(),
            cookies: BTreeMap::from([
                ("KUGOU_API_GUID".to_owned(), "guid-value".to_owned()),
                ("KUGOU_API_MAC".to_owned(), "mac-value".to_owned()),
                ("KUGOU_API_DEV".to_owned(), "dev-value".to_owned()),
                ("KUGOU_API_DFID".to_owned(), "lite-dfid".to_owned()),
                ("t1".to_owned(), "previous-t1".to_owned()),
            ]),
        };
        let session_key = "0123456789abcdef";
        let date_now_ms = 1_700_000_000_000_u64;
        let body = super::KugouAdapter::login_by_token_body(&credential, date_now_ms, session_key)
            .expect("login body");
        let value: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(value["plat"], 1);
        assert_eq!(value["dfid"], "lite-dfid");
        assert_eq!(value["dev"], "dev-value");
        assert_eq!(value["userid"], "123");
        assert_eq!(value["clienttime_ms"], date_now_ms);
        assert_eq!(value["t3"], super::KUGOU_LOGIN_T3);
        // p3 使用固定 Lite 密钥，可解回 clienttime/token。
        let p3 = super::aes_cbc_decrypt_hex(
            value["p3"].as_str().unwrap(),
            super::KUGOU_LITE_LOGIN_TOKEN_KEY,
            super::KUGOU_LITE_LOGIN_TOKEN_IV,
        )
        .expect("p3 ciphertext");
        assert_eq!(
            String::from_utf8(p3).unwrap(),
            format!(
                "{{\"clienttime\":{},\"token\":\"web-token\"}}",
                date_now_ms / 1000
            )
        );
        // t2 把登录会话绑定到 GUID/MAC/DEV 与时间戳。
        let t2 = super::aes_cbc_decrypt_hex(
            value["t2"].as_str().unwrap(),
            super::KUGOU_LITE_LOGIN_T2_KEY,
            super::KUGOU_LITE_LOGIN_T2_IV,
        )
        .expect("t2 ciphertext");
        assert_eq!(
            String::from_utf8(t2).unwrap(),
            format!(
                "guid-value|{}|mac-value|dev-value|{date_now_ms}",
                super::KUGOU_LOGIN_T2_CONST
            )
        );
        // t1 串接上一次的 t1 值。
        let t1 = super::aes_cbc_decrypt_hex(
            value["t1"].as_str().unwrap(),
            super::KUGOU_LITE_LOGIN_T1_KEY,
            super::KUGOU_LITE_LOGIN_T1_IV,
        )
        .expect("t1 ciphertext");
        assert_eq!(
            String::from_utf8(t1).unwrap(),
            format!("previous-t1|{date_now_ms}")
        );
        // params 是本次会话密钥对 "{}" 的加密结果，密钥随 pk 上报。
        let derived = super::kugou_md5_hex(session_key);
        let params = super::aes_cbc_decrypt_hex(
            value["params"].as_str().unwrap(),
            &derived[..32],
            &derived[16..32],
        )
        .expect("params ciphertext");
        assert_eq!(params, b"{}");
        // pk 是裸 RSA（无随机填充），因此同输入必须得到同一密文。
        let pk = value["pk"].as_str().unwrap();
        assert_eq!(pk.len(), 256);
        assert_eq!(
            pk,
            super::rsa_raw_encrypt_hex(
                format!("{{\"clienttime_ms\":{date_now_ms},\"key\":\"{session_key}\"}}").as_bytes(),
                super::KUGOU_LITE_RSA_PUBLIC_KEY,
            )
            .expect("raw rsa")
        );
    }

    #[test]
    fn priv_url_body_carries_vip_credentials_and_standard_key() {
        let credential = ProviderCredential::Kugou {
            token: "web-token".to_owned(),
            userid: "123".to_owned(),
            dfid: "web-dfid".to_owned(),
            cookies: BTreeMap::from([
                ("KUGOU_API_MID".to_owned(), "987654321".to_owned()),
                ("vip_token".to_owned(), "vip-token".to_owned()),
                ("vip_type".to_owned(), "6".to_owned()),
            ]),
        };
        let body =
            super::KugouAdapter::priv_url_body(&credential, "ABCDEF", "88", 1_700_000_000_000)
                .expect("priv url body");
        let value: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(value["behavior"], "play");
        assert_eq!(value["area_code"], "1");
        assert_eq!(value["vip"], 6);
        assert_eq!(value["userid"], "123");
        assert_eq!(value["resource"]["hash"], "ABCDEF");
        assert_eq!(value["resource"]["album_audio_id"], "88");
        assert_eq!(value["resource"]["collect_list_id"], "3");
        assert_eq!(value["resource"]["type"], "audio");
        assert_eq!(value["tracker_param"]["viptoken"], "vip-token");
        assert_eq!(value["tracker_param"]["priv_vip_type"], "6");
        assert_eq!(value["tracker_param"]["pid"], "411");
        assert_eq!(
            value["tracker_param"]["key"],
            super::kugou_stream_key("ABCDEF", "987654321", "123", 1005)
        );
        // key 使用标准版 appid，与概念版取流 key 不同。
        assert_ne!(
            value["tracker_param"]["key"],
            super::kugou_stream_key("ABCDEF", "987654321", "123", 3116)
        );
        assert_eq!(
            super::URL_PRIV_SONG_STREAM,
            "https://gateway.kugou.com/v6/priv_url"
        );
        assert_eq!(super::KUGOU_PRIV_SONG_STREAM_ROUTER, "tracker.kugou.com");
    }

    #[test]
    fn priv_url_request_uses_gateway_tracker_router_and_no_web_cookie() {
        let client = reqwest::Client::builder()
            .http1_only()
            .build()
            .expect("client");
        let credential = ProviderCredential::Kugou {
            token: "web-token".to_owned(),
            userid: "123".to_owned(),
            dfid: "web-dfid".to_owned(),
            cookies: BTreeMap::from([
                ("KUGOU_API_MID".to_owned(), "987654321".to_owned()),
                ("KUGOU_API_DFID".to_owned(), "lite-dfid".to_owned()),
                ("KUGOU_API_TOKEN".to_owned(), "lite-token".to_owned()),
                ("mid".to_owned(), "web-mid".to_owned()),
            ]),
        };
        let request =
            super::KugouAdapter::priv_url_request(&client, &credential, "ABCDEF", "88", 123)
                .expect("request")
                .build()
                .expect("built request");
        assert_eq!(request.method(), reqwest::Method::POST);
        assert_eq!(request.url().host_str(), Some("gateway.kugou.com"));
        assert_eq!(request.url().path(), "/v6/priv_url");
        assert_eq!(
            request
                .headers()
                .get("x-router")
                .and_then(|value| value.to_str().ok()),
            Some("tracker.kugou.com")
        );
        assert!(!request.headers().contains_key(reqwest::header::COOKIE));
        let query = request
            .url()
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(query.get("appid").map(String::as_str), Some("3116"));
        assert_eq!(query.get("clientver").map(String::as_str), Some("11440"));
        assert_eq!(query.get("dfid").map(String::as_str), Some("lite-dfid"));
        assert_eq!(query.get("mid").map(String::as_str), Some("987654321"));
        assert_eq!(query.get("token").map(String::as_str), Some("lite-token"));
        assert_eq!(query.get("userid").map(String::as_str), Some("123"));
        let signature = query.get("signature").cloned().expect("signature");
        let mut unsigned = query;
        unsigned.remove("signature");
        let body = super::KugouAdapter::priv_url_body(&credential, "ABCDEF", "88", 123)
            .expect("priv url body");
        assert_eq!(signature, super::kugou_android_signature(&unsigned, &body));
    }

    #[test]
    fn lite_stream_params_prefer_the_refreshed_device_token() {
        let credential = ProviderCredential::Kugou {
            token: "web-token".to_owned(),
            userid: "123".to_owned(),
            dfid: "web-dfid".to_owned(),
            cookies: BTreeMap::from([(
                super::KUGOU_LITE_TOKEN_COOKIE.to_owned(),
                "lite-token".to_owned(),
            )]),
        };
        let params = super::KugouAdapter::lite_song_url_params(&credential, "ABCDEF", "7", "88")
            .expect("lite params");
        assert_eq!(params.get("token").map(String::as_str), Some("lite-token"));
    }

    #[tokio::test]
    async fn consecutive_kugou_requests_are_paced_apart() {
        let start = std::time::Instant::now();
        super::pace_kugou_request().await;
        super::pace_kugou_request().await;
        assert!(
            start.elapsed() >= super::KUGOU_MIN_REQUEST_INTERVAL,
            "second request must wait for the pacing interval"
        );
    }

    #[test]
    fn search_request_matches_the_current_concept_client_shape() {
        assert!(super::URL_SEARCH.ends_with("/v2/search/song"));
        let params = super::KugouAdapter::search_params("晴天", 12)
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        assert_eq!(params.get("clientver").map(String::as_str), Some("201"));
        assert_eq!(params.get("privilegefilter").map(String::as_str), Some("0"));
        assert_eq!(params.get("area_code").map(String::as_str), Some("1"));
        assert_eq!(params.get("dopicfull").map(String::as_str), Some("1"));
        assert_eq!(params.get("iscorrection").map(String::as_str), Some("1"));
        assert_eq!(
            params.get("platform").map(String::as_str),
            Some("AndroidFilter")
        );
        assert_eq!(params.get("pagesize").map(String::as_str), Some("12"));
        assert!(!params.contains_key("albumhide"));
        assert!(!params.contains_key("nocollect"));
    }

    #[test]
    fn lyrics_search_uses_standard_client_parameters() {
        let params = super::KugouAdapter::lyrics_search_params("ABCDEF", "88");
        assert_eq!(params.get("appid").map(String::as_str), Some("1005"));
        assert_eq!(params.get("clientver").map(String::as_str), Some("20489"));
    }

    #[test]
    fn web_cookie_header_keeps_its_session_and_lite_requests_carry_no_cookie() {
        let credential = ProviderCredential::Kugou {
            token: "token-secret".to_owned(),
            userid: "123".to_owned(),
            dfid: "web-dfid-field".to_owned(),
            cookies: BTreeMap::from([
                (
                    "KuGoo".to_owned(),
                    "t=token-secret&KugooID=123&ct=1700000000".to_owned(),
                ),
                ("dfid".to_owned(), "web-dfid-cookie".to_owned()),
                ("KUGOU_API_DFID".to_owned(), "lite-dfid".to_owned()),
                ("mid".to_owned(), "web-mid".to_owned()),
                ("kg_mid".to_owned(), "web-kg-mid".to_owned()),
            ]),
        };
        let web = super::KugouAdapter::web_credential_cookie_header(&credential);
        assert!(web.contains("KuGoo=t=token-secret&KugooID=123&ct=1700000000"));
        assert!(web.contains("dfid=web-dfid-cookie"));
        assert!(!web.contains("dfid=lite-dfid"));
        assert!(!web.contains("KUGOU_API_DFID=lite-dfid"));

        // Lite/Android 请求的 token、userid、dfid、mid 全部走查询参数与设备头，
        // 不再携带任何浏览器 Cookie，避免 SSA 读到两个设备会话。
        let params =
            super::KugouAdapter::lite_song_url_params(&credential, "ABCDEF0123456789", "7", "88")
                .expect("lite playback params");
        assert_eq!(params.get("dfid").map(String::as_str), Some("lite-dfid"));
        assert_eq!(
            params.get("token").map(String::as_str),
            Some("token-secret")
        );
        assert_eq!(params.get("userid").map(String::as_str), Some("123"));
        assert!(!params.contains_key("Cookie"));
    }

    #[test]
    fn union_vip_params_use_android_lite_signature_and_no_web_cookie() {
        let credential = ProviderCredential::Kugou {
            token: "token-secret".to_owned(),
            userid: "123".to_owned(),
            dfid: "web-dfid-field".to_owned(),
            cookies: BTreeMap::from([
                ("dfid".to_owned(), "web-dfid-cookie".to_owned()),
                ("KUGOU_API_DFID".to_owned(), "lite-dfid".to_owned()),
                ("KUGOU_API_MID".to_owned(), "987654321".to_owned()),
                ("KUGOU_API_TOKEN".to_owned(), "lite-token".to_owned()),
                ("mid".to_owned(), "web-mid".to_owned()),
            ]),
        };

        let params = super::KugouAdapter::union_vip_params(&credential).unwrap();
        assert_eq!(params.get("appid").map(String::as_str), Some("3116"));
        assert_eq!(params.get("clientver").map(String::as_str), Some("11440"));
        assert_eq!(params.get("token").map(String::as_str), Some("lite-token"));
        assert_eq!(params.get("userid").map(String::as_str), Some("123"));
        assert_eq!(params.get("dfid").map(String::as_str), Some("lite-dfid"));
        assert_eq!(params.get("mid").map(String::as_str), Some("987654321"));
        assert_eq!(params.get("uuid").map(String::as_str), Some("-"));
        assert_eq!(params.get("busi_type").map(String::as_str), Some("concept"));
        assert_eq!(
            params.get("opt_product_types").map(String::as_str),
            Some("dvip,qvip")
        );
        assert_eq!(params.get("product_type").map(String::as_str), Some("svip"));
        assert!(!params.contains_key("srcappid"));
        assert!(!params.contains_key("platid"));

        let mut unsigned = params.clone();
        let signature = unsigned.remove("signature").expect("Android signature");
        assert_eq!(signature, super::kugou_android_signature(&unsigned, ""));

        let client = reqwest::Client::builder()
            .http1_only()
            .build()
            .expect("client");
        let request = super::KugouAdapter::union_vip_request(&client, &credential)
            .expect("request")
            .build()
            .expect("built request");
        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(request.url().host_str(), Some("kugouvip.kugou.com"));
        assert_eq!(request.url().path(), "/v1/get_union_vip");
        assert!(!request.headers().contains_key(reqwest::header::COOKIE));
    }

    #[test]
    fn lyrics_search_query_omits_signature() {
        let params = super::KugouAdapter::lyrics_search_params("ABCDEF0123456789", "42");
        assert!(!params.contains_key("signature"));
        // 参数集合与上游 search_lyric.js 的 dataMap 一致。
        assert_eq!(params.len(), 8);
        assert_eq!(params.get("album_audio_id").map(String::as_str), Some("42"));
        assert_eq!(
            params.get("hash").map(String::as_str),
            Some("ABCDEF0123456789")
        );
        assert_eq!(params.get("man").map(String::as_str), Some("no"));
    }

    #[test]
    fn web_chain_clienttime_is_epoch_seconds() {
        let credential = ProviderCredential::Kugou {
            token: "token-secret".to_owned(),
            userid: "123".to_owned(),
            dfid: "web-dfid-field".to_owned(),
            cookies: BTreeMap::new(),
        };
        let params = super::KugouAdapter::web_songinfo_params(&credential, None).unwrap();
        let clienttime = params.get("clienttime").expect("web clienttime");
        // 秒级时间戳当前为 10 位数字；毫秒级为 13 位。
        assert!(clienttime.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(clienttime.len(), 10);
        let parsed = clienttime.parse::<u64>().unwrap();
        assert!(parsed.abs_diff(super::epoch_secs()) <= 60);
    }

    #[test]
    fn web_validation_accepts_missing_song_error_but_rejects_expired_session() {
        assert!(
            validate_web_credential_response(&json!({
                "status": 0,
                "err_code": 20010,
                "error": "missing hash"
            }))
            .is_ok()
        );
        assert!(matches!(
            validate_web_credential_response(&json!({
                "status": 0,
                "err_code": 30020,
                "error": "token invalid"
            })),
            Err(CatalogError::CredentialRejected(_))
        ));
        assert!(matches!(
            validate_web_credential_response(&json!({
                "status": 0,
                "err_code": 30020,
                "data": {"SSA-CODE": "challenge-id", "SSA-HMID": "hmid"}
            })),
            Err(CatalogError::VerificationRequired(_))
        ));
        assert!(matches!(
            validate_web_credential_response(&json!({
                "status": 0,
                "err_code": 30020,
                "data": {"SSA-HMID": "hmid"}
            })),
            Err(CatalogError::VerificationRequired(_))
        ));
    }

    #[test]
    fn web_challenge_json_is_detected_without_misclassifying_normal_errors() {
        assert!(is_web_challenge_response(&json!({
            "err_code": 30020,
            "data": {"eventid": "challenge-id"}
        })));
        assert!(is_web_challenge_response(&json!({
            "err_code": 30020,
            "data": {"SSA-CODE": "challenge-id", "SSA-HMID": "hmid"}
        })));
        assert!(is_web_challenge_response(&json!({
            "err_code": 30020,
            "data": {"ssa_hmid": "hmid"}
        })));
        assert!(is_web_challenge_response(&json!({
            "data": {"error_code": 20028, "ssaCode": "challenge-id"}
        })));
        assert!(!is_web_challenge_response(&json!({
            "err_code": 30020,
            "error": "expired session"
        })));
        assert!(!is_web_challenge_response(&json!({
            "err_code": 20010,
            "data": {"eventid": "request-id"}
        })));
        // 20028 即使没有 eventid 也代表挑战，交回真实浏览器处理。
        assert!(is_web_challenge_response(&json!({
            "errcode": 20028,
            "status": 0,
            "error": "本次请求需要验证"
        })));
    }

    #[test]
    fn verification_challenges_are_classified_and_pause_kugou_requests() {
        *kugou_verification_lock() = None;
        // 20028 与 ssaCode 都按人机验证处理，并且是不可重试的平台故障。
        let challenge = classify_business_response(&json!({
            "errcode": 20028,
            "status": 0,
            "error": "本次请求需要验证"
        }))
        .expect_err("20028 must be a verification failure");
        assert!(matches!(challenge, CatalogError::VerificationRequired(_)));
        let failure = challenge.as_failure(Some("kugou"));
        assert_eq!(failure.code, "provider_verification_required");
        assert!(!failure.retryable);
        // 挑战之后进入冷静期：后续请求直接短路，不再打扰酷狗。
        assert!(ensure_kugou_verification_window().is_err());
        // 冷静期到期后自动恢复。
        *kugou_verification_lock() =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
        assert!(ensure_kugou_verification_window().is_ok());
        // ssaCode 存在时即使没有错误码也按挑战处理。
        assert!(matches!(
            classify_business_response(&json!({"data": {"ssaCode": "gz_tx_event"}})),
            Err(CatalogError::VerificationRequired(_))
        ));
        // 普通业务错误仍然按原分类处理。
        assert!(matches!(
            classify_business_response(&json!({"status": 0, "error_code": 20018})),
            Err(CatalogError::CredentialRejected(_))
        ));
        *kugou_verification_lock() = None;
    }

    #[test]
    fn credential_mid_prefers_server_cookie_over_dfid() {
        let credential = ProviderCredential::Kugou {
            token: "token".to_owned(),
            userid: "123".to_owned(),
            dfid: "dfid-is-not-mid".to_owned(),
            cookies: BTreeMap::from([
                ("mid".to_owned(), "987654321".to_owned()),
                ("KugouGUID".to_owned(), "guid".to_owned()),
            ]),
        };
        assert_eq!(
            super::KugouAdapter::credential_mid(Some(&credential)),
            "987654321"
        );
    }

    #[test]
    fn credential_mid_falls_back_to_api_guid() {
        let credential = ProviderCredential::Kugou {
            token: "token".to_owned(),
            userid: "123".to_owned(),
            dfid: "dfid".to_owned(),
            cookies: BTreeMap::from([(
                "KUGOU_API_GUID".to_owned(),
                "550e8400-e29b-41d4-a716-446655440000".to_owned(),
            )]),
        };
        let normalized = kugou_normalize_guid(
            credential
                .cookies()
                .get("KUGOU_API_GUID")
                .expect("api guid"),
        );
        assert_eq!(
            super::KugouAdapter::credential_mid(Some(&credential)),
            kugou_calculate_mid(&normalized)
        );
    }

    #[test]
    fn business_response_rejects_kugou_error_envelopes() {
        assert!(classify_business_response(&json!({"status": 1, "data": {}})).is_ok());
        assert!(matches!(
            classify_business_response(&json!({"status": 0, "error_code": 20018})),
            Err(CatalogError::CredentialRejected(_))
        ));
        assert!(matches!(
            classify_business_response(&json!({"data": {"error_code": 1234}})),
            Err(CatalogError::InvalidResponse(_))
        ));
        assert!(matches!(
            classify_business_response(&json!({"data": {"errorCode": "20018"}})),
            Err(CatalogError::CredentialRejected(_))
        ));
        assert!(matches!(
            classify_business_response(&json!({"code": 20018, "data": {}})),
            Err(CatalogError::CredentialRejected(_))
        ));
        assert!(
            classify_business_response(&json!({
                "data": {"lists": [{"code": 20018}]}
            }))
            .is_ok()
        );
    }

    #[test]
    fn resolve_failure_preserves_vip_and_auth_classification() {
        assert!(matches!(
            classify_kugou_resolve_failure(&json!({"data": {"vip": 1}})),
            CatalogError::VipRequired(_)
        ));
        assert!(matches!(
            classify_kugou_resolve_failure(&json!({
                "status": 0,
                "error_code": 20018
            })),
            CatalogError::CredentialRejected(_)
        ));
        assert!(matches!(
            classify_kugou_resolve_failure(&json!({"data": {}})),
            CatalogError::Unavailable(_)
        ));
        assert!(matches!(
            classify_kugou_resolve_failure(&json!({
                "status": 2,
                "priv_status": 0,
                "fail_process": ["pkg", "buy"]
            })),
            CatalogError::VipRequired(_)
        ));
        assert!(matches!(
            classify_kugou_resolve_failure(&json!({
                "status": 1,
                "error_code": 0,
                "data": {
                    "status": 2,
                    "priv_status": 0,
                    "fail_process": ["pkg", "buy"]
                }
            })),
            CatalogError::VipRequired(_)
        ));
        assert!(matches!(
            classify_kugou_resolve_failure(&json!({
                "status": 2,
                "priv_status": 0,
                "fail_process": ["no_copyright"]
            })),
            CatalogError::NoCopyright(_)
        ));
        assert!(matches!(
            classify_kugou_resolve_failure(&json!({
                "status": 2,
                "priv_status": 0,
                "fail_process": ["copyright"]
            })),
            CatalogError::NoCopyright(_)
        ));
        assert!(matches!(
            classify_kugou_resolve_failure(&json!({
                "status": 2,
                "priv_status": 0
            })),
            CatalogError::Unavailable(_)
        ));
    }

    #[test]
    fn legacy_device_identity_is_normalized_without_rewriting_disk_shape() {
        let directory =
            std::env::temp_dir().join(format!("miliastra-kugou-device-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("kugou-device.json");
        let original_guid = "550e8400-e29b-41d4-a716-446655440000";
        std::fs::write(
            &path,
            serde_json::json!({
                "guid": original_guid,
                "dev": "device-id",
                "mac": "aa:bb:cc:dd:ee:ff"
            })
            .to_string(),
        )
        .unwrap();
        let store = crate::credentials::CredentialStore::open(directory.clone()).unwrap();
        let loaded = load_legacy_device_identity(&store).unwrap();
        assert_eq!(loaded.guid, kugou_normalize_guid(original_guid));
        assert_eq!(loaded.dev, "DEVICE-ID");
        assert_eq!(loaded.mac, "AA:BB:CC:DD:EE:FF");
        let persisted = std::fs::read_to_string(&path).unwrap();
        assert!(persisted.contains(original_guid));
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn adapter_instantiation_without_base_url() {
        assert!(
            super::KugouAdapter::new(
                crate::credentials::CredentialStore::memory(),
                std::time::Duration::from_secs(1),
            )
            .is_ok()
        );
    }

    #[test]
    fn account_status_reads_sanitized_identity_and_vip_fields() {
        let detail_value = json!({
            "data": {
                "userid": "123",
                "nickname": "测试账号",
                "is_vip": 1
            }
        });
        let vip_value = json!({
            "data": {
                "vip_type": "年费",
                "expire_time": 1_735_689_600u64
            }
        });
        let detail = super::response_data(&detail_value);
        let vip = super::response_data(&vip_value);
        assert_eq!(detail["userid"], "123");
        assert_eq!(detail["nickname"], "测试账号");
        assert_eq!(vip["vip_type"], "年费");
        assert_eq!(vip["expire_time"], 1_735_689_600u64);
    }

    #[test]
    fn vip_result_is_kept_when_kugou_detail_request_failed() {
        let credential = ProviderCredential::Kugou {
            token: "token".to_owned(),
            userid: "123".to_owned(),
            dfid: "device".to_owned(),
            cookies: BTreeMap::new(),
        };
        let vip = json!({
            "data": {
                "busi_vip": [{
                    "is_vip": 1,
                    "product_type": "svip",
                    "vip_end_time": "2026-09-12 02:08:52"
                }]
            }
        });

        let status =
            super::KugouAdapter::account_status_from_responses(&credential, None, Some(&vip), 42);

        assert!(status.logged_in);
        assert_eq!(status.user_id.as_deref(), Some("123"));
        assert!(status.vip_known);
        assert!(status.vip);
        assert_eq!(status.vip_type.as_deref(), Some("svip"));
        assert_eq!(status.checked_at_ms, 42);
    }

    #[test]
    fn listen_report_accepts_nested_code_and_vip_days() {
        let value = json!({"data": {"code": 0, "vipDays": 30, "message": "领取成功"}});
        let data = super::response_data(&value);
        assert_eq!(data["code"], 0);
        assert_eq!(data["vipDays"], 30);
    }

    #[test]
    fn union_vip_status_prefers_busi_vip_over_top_level() {
        let value = json!({
            "is_vip": 0,
            "vip_type": 0,
            "busi_vip": [
                {
                    "is_vip": 1,
                    "is_paid_vip": 1,
                    "product_type": "svip",
                    "vip_end_time": "2026-09-12 02:08:52",
                    "busi_type": "concept"
                },
                {
                    "is_vip": 1,
                    "is_paid_vip": 0,
                    "product_type": "tvip",
                    "vip_end_time": "2026-09-12 01:37:19",
                    "busi_type": "concept"
                }
            ]
        });
        let status = super::KugouAdapter::union_vip_status(&value);
        assert_eq!(status.active, Some(true));
        assert_eq!(status.product_type.as_deref(), Some("svip"));
        assert_eq!(
            status.expire_at_ms,
            Some(parse_kugou_datetime_ms("2026-09-12 02:08:52").unwrap())
        );
    }

    #[test]
    fn union_vip_status_marks_inactive_when_busi_vip_present_but_all_inactive() {
        let value = json!({
            "is_vip": 1,
            "busi_vip": [{"is_vip": 0, "product_type": "svip", "vip_end_time": ""}]
        });
        let status = super::KugouAdapter::union_vip_status(&value);
        assert_eq!(status.active, Some(false));
    }

    #[test]
    fn union_vip_status_falls_back_to_top_level_without_busi_vip() {
        let active = super::KugouAdapter::union_vip_status(&json!({"is_vip": 1}));
        assert_eq!(active.active, Some(true));
        let inactive = super::KugouAdapter::union_vip_status(&json!({"vip_type": 0}));
        assert_eq!(inactive.active, Some(false));
        let unknown = super::KugouAdapter::union_vip_status(&json!({"error": 1}));
        assert_eq!(unknown.active, None);

        let empty_busi_vip = super::KugouAdapter::union_vip_status(&json!({
            "is_vip": 1,
            "busi_vip": []
        }));
        assert_eq!(empty_busi_vip.active, Some(true));
    }

    #[test]
    fn union_vip_status_reads_android_lite_envelope_fixture() {
        let response = json!({
            "status": 1,
            "error_code": 0,
            "data": {
                "is_vip": 0,
                "vip_type": 0,
                "busi_vip": [
                    {
                        "is_vip": 1,
                        "is_paid_vip": 0,
                        "product_type": "svip",
                        "vip_end_time": "2026-09-12 02:08:52"
                    },
                    {
                        "is_vip": 0,
                        "product_type": "tvip",
                        "vip_end_time": ""
                    }
                ]
            }
        });
        let status = super::KugouAdapter::union_vip_status(super::response_data(&response));

        assert_eq!(status.active, Some(true));
        assert_eq!(status.product_type.as_deref(), Some("svip"));
        assert_eq!(
            status.expire_at_ms,
            Some(parse_kugou_datetime_ms("2026-09-12 02:08:52").unwrap())
        );
    }

    #[test]
    fn kugou_datetime_is_parsed_to_epoch_ms() {
        assert_eq!(parse_kugou_datetime_ms("1970-01-01 00:00:00"), Some(0));
        assert_eq!(
            parse_kugou_datetime_ms("2026-09-12 02:08:52"),
            Some(1_789_178_932_000)
        );
        assert_eq!(parse_kugou_datetime_ms(""), None);
        assert_eq!(parse_kugou_datetime_ms("2026-09-12"), None);
    }
}

/// 登录续期端点的回归测试。
///
/// 背景：`login.user.kugou.com` 的证书只覆盖 `*.kugou.com`，而通配符不匹配
/// `login.user.` 这个两级子域，直连该主机时严格 TLS 校验必然失败，续期在传输层
/// 就中断（用户可见后果是刷新静默失效、token 过期即掉登录）。
#[cfg(test)]
mod login_refresh_endpoint_tests {
    use super::{KUGOU_LOGIN_ROUTER, URL_LOGIN_BY_TOKEN};

    #[test]
    fn login_refresh_uses_gateway_with_router_header_over_https() {
        assert!(
            URL_LOGIN_BY_TOKEN.starts_with("https://"),
            "续期端点必须使用 HTTPS，不得明文传输登录凭据: {URL_LOGIN_BY_TOKEN}"
        );
        assert!(
            !URL_LOGIN_BY_TOKEN.contains("login.user.kugou.com"),
            "不得直连证书不覆盖的 login.user.kugou.com: {URL_LOGIN_BY_TOKEN}"
        );
        // 网关主机名只有一层子域，`*.kugou.com` 可以覆盖，严格校验可通过。
        assert!(
            URL_LOGIN_BY_TOKEN.starts_with("https://gateway.kugou.com/"),
            "续期请求必须经证书合法的网关发出: {URL_LOGIN_BY_TOKEN}"
        );
        assert_eq!(KUGOU_LOGIN_ROUTER, "login.user.kugou.com");
    }
}

/// 概念版（lite）手机号验证码登录的纯函数测试。
///
/// 全部离线：不发送真实短信、不调用真实登录接口。真机验证由
/// `examples/kugou_phone_login.rs` 手动驱动。
#[cfg(test)]
mod phone_login_tests {
    use super::{
        KUGOU_LOGIN_PLAT, KugouDeviceIdentity, classify_login_response,
        credential_from_verifycode_response_for_test, login_by_verifycode_body_for_test,
        mask_kugou_mobile, validate_kugou_mobile, verify_refreshed_userid,
    };
    use crate::catalog::CatalogError;
    use serde_json::json;

    fn device() -> KugouDeviceIdentity {
        KugouDeviceIdentity {
            guid: "a1b2c3d4e5f60718293a4b5c6d7e8f90".to_owned(),
            dev: "TESTDEV".to_owned(),
            mac: "AA:BB:CC:DD:EE:FF".to_owned(),
        }
    }

    #[test]
    fn mobile_is_masked_for_display_but_not_for_the_wire() {
        // 打码口径沿用上游：保留前 2 位与第 11 位。
        assert_eq!(mask_kugou_mobile("13800138000"), "13*****0");
        assert_eq!(mask_kugou_mobile("1"), "*");
        assert_eq!(mask_kugou_mobile(""), "*");
    }

    #[test]
    fn mobile_validation_rejects_malformed_numbers_before_any_sms_is_sent() {
        // 发码会真实下发短信，本地必须先挡住畸形号码。
        assert_eq!(validate_kugou_mobile("13800138000").unwrap(), "13800138000");
        assert_eq!(
            validate_kugou_mobile(" 13800138000 ").unwrap(),
            "13800138000"
        );
        for bad in [
            "",
            "1",
            "1312353398",
            "138001380001",
            "23123533987",
            "1312353398a",
            "-",
            "abcdefghijk",
        ] {
            assert!(
                validate_kugou_mobile(bad).is_err(),
                "{bad:?} 不应通过手机号校验"
            );
        }
    }

    #[test]
    fn verifycode_body_carries_lite_identity_and_self_minted_t1() {
        let body = login_by_verifycode_body_for_test(
            "13800138000",
            "000000",
            &device(),
            1_700_000_000_000,
            "abcdefghijklmnop",
        )
        .expect("body");
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();

        assert_eq!(value["plat"], json!(KUGOU_LOGIN_PLAT));
        assert_eq!(value["support_multi"], json!(1));
        // 请求体里的 mobile 是打码形式（真实号码在加密的 params 里）。
        assert_eq!(value["mobile"], json!("13*****0"));
        assert_eq!(value["dev"], json!("TESTDEV"));
        assert_eq!(value["gitversion"], json!("5f0b7c4"));
        // t1/t2/pk/params/key 都必须非空，且 t1 不能是占位值。
        for field in ["t1", "t2", "pk", "params", "key"] {
            let text = value[field].as_str().unwrap_or_default();
            assert!(!text.is_empty(), "{field} 不能为空");
        }
        assert_ne!(value["t1"], json!("0"));
        assert_ne!(value["t2"], json!("0"));
        // 明文手机号绝不能出现在请求体里。
        assert!(
            !body.contains("13800138000"),
            "请求体不得包含明文手机号: {body}"
        );
    }

    #[test]
    fn verifycode_body_is_deterministic_for_the_same_inputs() {
        // 相同时间戳与会话密钥必须产生完全相同的请求体，否则签名与解密无法复现。
        let build = || {
            login_by_verifycode_body_for_test(
                "13800138000",
                "000000",
                &device(),
                1_700_000_000_000,
                "abcdefghijklmnop",
            )
            .unwrap()
        };
        assert_eq!(build(), build());
    }

    #[test]
    fn verifycode_response_requires_t1_so_we_never_store_an_unrefreshable_credential() {
        // 只有 token/userid 没有 t1：必须报错，不能再产出一份「登录即不可续期」的凭据。
        let value = json!({
            "status": 1,
            "error_code": 0,
            "data": {"token": "tok-123456", "userid": "42"}
        });
        let result = credential_from_verifycode_response_for_test(
            &value,
            &device(),
            "abcdefghijklmnop",
            "lite-dfid",
        );
        assert!(
            matches!(result, Err(CatalogError::RefreshUnavailable { .. })),
            "{result:?}"
        );
    }

    #[test]
    fn verifycode_response_assembles_a_refreshable_credential() {
        let value = json!({
            "status": 1,
            "error_code": 0,
            "data": {
                "token": "tok-123456",
                "userid": "42",
                "t1": "real-t1",
                "vip_token": "real-vip",
                "vip_type": "1"
            }
        });
        let credential = credential_from_verifycode_response_for_test(
            &value,
            &device(),
            "abcdefghijklmnop",
            "lite-dfid",
        )
        .expect("credential");
        let (token, userid, dfid) = credential.kugou_fields().unwrap();
        assert_eq!(token, "tok-123456");
        assert_eq!(userid, "42");
        // dfid 来自设备注册，凭据保存校验要求它非空。
        assert_eq!(dfid, "lite-dfid");
        let cookies = credential.cookies();
        // 关键：续期所需字段必须齐全，这样 needs_reauth 才不会在导入时被置位。
        assert_eq!(cookies.get("t1").map(String::as_str), Some("real-t1"));
        assert_eq!(
            cookies.get("KUGOU_API_TOKEN").map(String::as_str),
            Some("tok-123456")
        );
        assert_eq!(
            cookies.get("vip_token").map(String::as_str),
            Some("real-vip")
        );
        assert_eq!(
            cookies.get("KUGOU_API_DEV").map(String::as_str),
            Some("TESTDEV")
        );
        // 保存校验会拒绝非白名单 Cookie，这里先确保组装结果本身合法。
        let saved = crate::credentials::validate_for_test(&credential);
        assert!(saved.is_ok(), "组装出的凭据必须能通过保存校验: {saved:?}");
    }

    #[test]
    fn refresh_rejects_a_response_for_a_different_account() {
        // 上游回显同一账号：放行。
        assert!(verify_refreshed_userid(Some("42"), "42").is_ok());
        // 前后空白不算差异。
        assert!(verify_refreshed_userid(Some(" 42 "), "42").is_ok());
        // 上游未回显 userid：无法判断，放行并沿用原账号。
        assert!(verify_refreshed_userid(None, "42").is_ok());
        assert!(verify_refreshed_userid(Some(""), "42").is_ok());
        assert!(verify_refreshed_userid(Some("   "), "42").is_ok());
        // 回显了**另一个**账号：必须拒绝，否则会把 A 的凭据写成 B 的。
        let error = verify_refreshed_userid(Some("99"), "42").unwrap_err();
        assert!(
            matches!(error, CatalogError::CredentialRejected(_)),
            "{error:?}"
        );
        assert!(!error.to_string().contains("99"), "错误文本不得回显账号");
    }

    #[test]
    fn login_errors_are_readable_and_never_leak_credentials() {
        // 20020 在登录语境下是「验证码过期」，不能当成「凭据被拒」。
        let expired = json!({"data": "验证码过期", "status": 0, "error_code": 20020});
        let error = classify_login_response(&expired).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("验证码已失效"), "{text}");
        assert!(!text.contains("http"), "错误文本不得包含 URL: {text}");

        // 成功响应不应报错。
        assert!(
            classify_login_response(&json!({"status": 1, "error_code": 0, "data": {}})).is_ok()
        );
    }
}

/// B18-P1-1 回归：请求失败文本不得携带 URL / 查询参数（token、signature 等）。
#[cfg(test)]
mod request_error_redaction_tests {
    use super::{classify_request_error, classify_request_error_blocking};
    use crate::catalog::request_error_probe::assert_classified_error_is_redacted;

    #[test]
    fn classified_request_errors_never_carry_the_request_url() {
        // 两条分类路径（async 与 blocking 客户端）都必须剥离 URL。
        assert_classified_error_is_redacted(classify_request_error);
        assert_classified_error_is_redacted(classify_request_error_blocking);
    }
}
