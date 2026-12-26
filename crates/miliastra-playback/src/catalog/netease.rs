//! 精简的原生网易云音乐适配器。

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes::Aes128;
use async_trait::async_trait;
use base64::Engine;
use cbc::Encryptor;
use cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use num_bigint::BigUint;
use rand::{Rng, distributions::Alphanumeric};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use url::Url;

use crate::catalog::ImportedPlaylist;
use crate::catalog::playlist_import::{resolve_share_url, response_json};
use crate::catalog::{
    AccountStatusCache, CatalogError, PlaybackEligibility, ProviderAccountStatus,
    ProviderSearchCandidate, SourceAdapter,
};
use crate::credentials::{CredentialStore, ProviderCredential};
use crate::domain::{ResolverLocator, SearchSpec, Song, SongKey, StreamSource};
use crate::lyrics::{TimedLyrics, parse_lrc_pair};
use crate::model::{PlayableTrack, TrackKey, TrackMetadata, TrackRef};

const SEARCH_URL: &str = "https://music.163.com/api/search/get";
const SONG_DETAIL_URL: &str = "https://music.163.com/api/v3/song/detail";
const PROVIDER: &str = "netease";
// 解析链路升级到 v1（level 制），参考 NeteaseCloudMusicApiEnhanced/api-enhanced
// main 分支 module/song_url_v1.js：不再用 br，改用 level + encodeType。
const MEDIA_URL_V1: &str = "https://music.163.com/weapi/song/enhance/player/url/v1";
// 旧 v0 端点，仅作为 v1 请求失败时的单次 fallback。
const MEDIA_URL_V0: &str = "https://music.163.com/weapi/song/enhance/player/url";
const LYRICS_URL: &str = "https://music.163.com/api/song/lyric";
/// 账号状态接口（weapi）。返回 profile（昵称/ID/VIP 类型）。
const ACCOUNT_URL: &str = "https://music.163.com/weapi/nuser/account/get";
/// 黑胶 VIP 信息接口（weapi）。返回 musicPackage/associator 的 expireTime。
/// 参考实现 main 分支 module/vip_info_v2.js 用 client/vip/info，字段结构一致。
const VIP_INFO_URL: &str = "https://music.163.com/api/music-vip-membership/client/vip/info";

// ===== 网易云 weapi 加密 =====
// 参考 feeluown-netease：AES-128-CBC 双重加密 + RSA 裸模幂（无填充）。
const WEAPI_AES_IV: &[u8; 16] = b"0102030405060708";
const WEAPI_FIRST_KEY: &[u8; 16] = b"0CoJUm6Qyw8W8jud";
const WEAPI_RSA_E: &str = "010001";
const WEAPI_RSA_N: &str = "00e0b509f6259df8642dbc35662901477df22677ec152b5ff68ace615bb7b725152b3ab17a876aea8a5aa76d2e417629ec4ee341f56135fccf695280104e0312ecbda92557c93870114af6c9d05c4f7f0c3685b7a46bee255932575cce10b424d813cfe4875d3e82047b97ddef52741d546b8e289dc6935b3ece0462db0a22b8e7";

/// AES-128-CBC 加密（PKCS7 填充，固定 IV），返回 base64。
fn netease_import_track(raw: &Value) -> Result<PlayableTrack, CatalogError> {
    let id = raw
        .get("id")
        .map(Value::to_string)
        .map(|value| value.trim_matches('"').to_owned())
        .filter(|value| !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()))
        .ok_or_else(|| CatalogError::InvalidResponse("网易云曲目包含无效标识".to_owned()))?;
    let title = raw
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| CatalogError::InvalidResponse("网易云曲目缺少名称".to_owned()))?;
    let artists = raw
        .get("ar")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("name").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(PlayableTrack {
        track_ref: TrackRef {
            key: TrackKey::new(crate::catalog::ProviderId::Netease, id)
                .map_err(|_| CatalogError::InvalidResponse("网易云曲目标识无效".to_owned()))?,
            resolver_locator: None,
        },
        metadata: TrackMetadata {
            title: title.to_owned(),
            artists,
            album: raw
                .pointer("/al/name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            duration_ms: raw.get("dt").and_then(Value::as_u64),
        },
    })
}

#[cfg(test)]
mod playlist_import_tests {
    use super::*;

    #[test]
    fn maps_netease_song_detail_fields_without_expiring_playback_urls() {
        let track = netease_import_track(&serde_json::json!({
            "id": 412187499,
            "name": "网易云曲目",
            "ar": [{"name":"歌手"}],
            "al": {"name":"专辑"},
            "dt": 263837,
            "url": "https://expired.invalid/audio",
        }))
        .unwrap();
        assert_eq!(track.track_ref.key.id, "412187499");
        assert_eq!(track.track_ref.resolver_locator, None);
        assert_eq!(track.metadata.duration_ms, Some(263_837));
        assert_eq!(track.metadata.album.as_deref(), Some("专辑"));
    }
}

fn weapi_aes_encrypt_base64(text: &str, key: &[u8]) -> Result<String, CatalogError> {
    let encryptor = Encryptor::<Aes128>::new_from_slices(key, WEAPI_AES_IV)
        .map_err(|error| CatalogError::InvalidResponse(format!("weapi AES 初始化失败: {error}")))?;
    let mut buffer = text.as_bytes().to_vec();
    let position = buffer.len();
    buffer.resize(position + 16, 0);
    let encrypted = encryptor
        .encrypt_padded_mut::<Pkcs7>(&mut buffer, position)
        .map_err(|error| CatalogError::InvalidResponse(format!("weapi AES 加密失败: {error}")))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(encrypted))
}

/// RSA 裸模幂（无 PKCS#1 填充）：m = 反转后的密钥字节（大端），
/// c = m^e mod n，输出 256 位 hex 补零。
fn weapi_rsa_encrypt(second_key: &str) -> Result<String, CatalogError> {
    let exponent = BigUint::parse_bytes(WEAPI_RSA_E.as_bytes(), 16)
        .ok_or_else(|| CatalogError::InvalidResponse("weapi RSA 指数解析失败".to_owned()))?;
    let modulus = BigUint::parse_bytes(WEAPI_RSA_N.as_bytes(), 16)
        .ok_or_else(|| CatalogError::InvalidResponse("weapi RSA 模数解析失败".to_owned()))?;
    let reversed = second_key.chars().rev().collect::<String>();
    let message = BigUint::from_bytes_be(reversed.as_bytes());
    let encrypted = message.modpow(&exponent, &modulus);
    Ok(format!("{encrypted:0256x}"))
}

/// 构造 weapi 请求体：{params, encSecKey}。
fn weapi_encrypt(data: &Value) -> Result<BTreeMap<String, String>, CatalogError> {
    let text = data.to_string();
    let second_key = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(16)
        .map(char::from)
        .collect::<String>()
        .to_ascii_lowercase();
    let first_pass = weapi_aes_encrypt_base64(&text, WEAPI_FIRST_KEY)?;
    let params = weapi_aes_encrypt_base64(&first_pass, second_key.as_bytes())?;
    Ok(BTreeMap::from([
        ("params".to_owned(), params),
        ("encSecKey".to_owned(), weapi_rsa_encrypt(&second_key)?),
    ]))
}

#[derive(Clone)]
pub struct NeteaseAdapter {
    client: Client,
    credentials: CredentialStore,
    search_url: Url,
    song_detail_url: Url,
    source_timeout: Duration,
    media_url_v1: Url,
    media_url_v0: Url,
    lyrics_url: Url,
    account_url: Url,
    vip_url: Url,
    /// 账号状态采用 24 小时乐观缓存，避免轮询频繁打账号接口。
    account_cache: std::sync::Arc<std::sync::Mutex<AccountStatusCache>>,
}

/// 网易账号状态缓存有效期（查询成功时）。
const ACCOUNT_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// 查询失败（未登录/风控/超时）时的短缓存。
const ACCOUNT_CACHE_FAILED_TTL: Duration = Duration::from_secs(15 * 60);

impl NeteaseAdapter {
    pub fn new(credentials: CredentialStore, timeout: Duration) -> Result<Self, CatalogError> {
        let client = Client::builder()
            .timeout(timeout)
            .user_agent("miliastra-wonderland-music/0.1")
            .build()
            .map_err(|error| CatalogError::Transient(error.to_string()))?;
        Ok(Self {
            client,
            credentials,
            search_url: Url::parse(SEARCH_URL)
                .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            song_detail_url: Url::parse(SONG_DETAIL_URL)
                .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            source_timeout: timeout,
            media_url_v1: Url::parse(MEDIA_URL_V1)
                .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            media_url_v0: Url::parse(MEDIA_URL_V0)
                .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            lyrics_url: Url::parse(LYRICS_URL)
                .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            account_url: Url::parse(ACCOUNT_URL)
                .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            vip_url: Url::parse(VIP_INFO_URL)
                .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            account_cache: std::sync::Arc::new(
                std::sync::Mutex::new(AccountStatusCache::default()),
            ),
        })
    }

    pub async fn import_playlist(&self, input: &str) -> Result<ImportedPlaylist, CatalogError> {
        let id = resolve_share_url(input, PROVIDER).await?;
        let detail_url = Url::parse("https://music.163.com/api/v6/playlist/detail")
            .map_err(|_| CatalogError::InvalidResponse("网易云歌单接口地址无效".to_owned()))?;
        let mut detail_request = self
            .client
            .get(detail_url)
            .query(&[("id", id.as_str()), ("n", "1000")])
            .header("Referer", "https://music.163.com/")
            .header("User-Agent", "Mozilla/5.0");
        if let Ok(Some(credential)) = self.credentials.get(PROVIDER) {
            detail_request = detail_request.header("Cookie", cookie_header(credential.cookies()));
        }
        let detail = detail_request
            .send()
            .await
            .map_err(|_| CatalogError::Transient("网易云歌单读取失败".to_owned()))?;
        if !detail.status().is_success() {
            return Err(CatalogError::Transient("网易云歌单读取失败".to_owned()));
        }
        let detail = response_json(detail, "网易云").await?;
        if detail.get("code").and_then(Value::as_i64) != Some(200) {
            return Err(CatalogError::Unavailable(
                "网易云歌单不可用或需要登录".to_owned(),
            ));
        }
        let playlist = detail
            .get("playlist")
            .filter(|value| !value.is_null())
            .ok_or_else(|| CatalogError::Unavailable("网易云歌单不存在".to_owned()))?;
        let title = playlist
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| CatalogError::InvalidResponse("网易云歌单缺少名称".to_owned()))?
            .to_owned();
        let creator = playlist
            .pointer("/creator/nickname")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let raw_ids = playlist
            .get("trackIds")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                CatalogError::InvalidResponse("网易云歌单缺少完整曲目标识".to_owned())
            })?;
        if raw_ids.len() > 3000 {
            return Err(CatalogError::InvalidResponse(
                "网易云歌单超过单次导入上限 3000 首".to_owned(),
            ));
        }
        if playlist
            .get("trackCount")
            .and_then(Value::as_u64)
            .is_some_and(|count| count as usize != raw_ids.len())
        {
            return Err(CatalogError::InvalidResponse(
                "网易云歌单曲目标识不完整，未导入任何内容".to_owned(),
            ));
        }
        let mut ids = Vec::with_capacity(raw_ids.len());
        for entry in raw_ids {
            let raw = entry.get("id").map(Value::to_string).ok_or_else(|| {
                CatalogError::InvalidResponse("网易云歌单包含无效曲目标识".to_owned())
            })?;
            let id = raw.trim_matches('"');
            if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_digit()) {
                return Err(CatalogError::InvalidResponse(
                    "网易云歌单包含无效曲目标识".to_owned(),
                ));
            }
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_owned());
            }
        }
        let tracks = self.netease_playlist_tracks(&ids).await?;
        Ok(ImportedPlaylist {
            provider: PROVIDER.to_owned(),
            id,
            title,
            creator,
            tracks,
        })
    }

    async fn song_details(
        &self,
        batch: &[String],
        credential: Option<&ProviderCredential>,
    ) -> Result<Value, CatalogError> {
        let encoded = serde_json::to_string(
            &batch
                .iter()
                .map(|id| serde_json::json!({"id": id}))
                .collect::<Vec<_>>(),
        )
        .map_err(|_| CatalogError::InvalidResponse("网易云曲目标识编码失败".to_owned()))?;
        let mut request = self
            .client
            .post(self.song_detail_url.clone())
            .header("Referer", "https://music.163.com/")
            .header("User-Agent", "Mozilla/5.0")
            .form(&[("c", encoded.as_str()), ("csrf_token", "")]);
        if let Some(credential) = credential {
            request = request.header("Cookie", cookie_header(credential.cookies()));
        }
        let response = request
            .send()
            .await
            .map_err(|_| CatalogError::Transient("网易云曲目详情读取失败".to_owned()))?;
        if !response.status().is_success() {
            return Err(CatalogError::Transient("网易云曲目详情读取失败".to_owned()));
        }
        let response = response_json(response, "网易云").await?;
        if response.get("code").and_then(Value::as_i64) != Some(200) {
            return Err(CatalogError::Unavailable("网易云曲目详情不可用".to_owned()));
        }
        Ok(response)
    }

    async fn netease_playlist_tracks(
        &self,
        ids: &[String],
    ) -> Result<Vec<PlayableTrack>, CatalogError> {
        let mut tracks = Vec::with_capacity(ids.len());
        let batch_count = ids.len().div_ceil(300);
        for (batch_index, batch) in ids.chunks(300).enumerate() {
            let credential = self.credentials.get(PROVIDER).ok().flatten();
            let response = self.song_details(batch, credential.as_ref()).await?;
            let songs = response
                .get("songs")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    CatalogError::InvalidResponse("网易云曲目详情缺少歌曲列表".to_owned())
                })?;
            let mapped = songs
                .iter()
                .map(netease_import_track)
                .collect::<Result<Vec<_>, _>>()?;
            tracks.extend(mapped);
            if batch_index + 1 < batch_count {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        if tracks.len() != ids.len() {
            return Err(CatalogError::InvalidResponse(
                "网易云曲目详情不完整，未导入任何内容".to_owned(),
            ));
        }
        let mut by_id = tracks
            .into_iter()
            .map(|track| (track.track_ref.key.id.clone(), track))
            .collect::<std::collections::HashMap<_, _>>();
        ids.iter()
            .map(|id| {
                by_id.remove(id).ok_or_else(|| {
                    CatalogError::InvalidResponse("网易云曲目详情缺少歌曲".to_owned())
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub fn with_lyrics_endpoint(mut self, lyrics_url: Url) -> Self {
        self.lyrics_url = lyrics_url;
        self
    }

    #[cfg(test)]
    fn with_media_endpoints(mut self, media_url_v1: Url, media_url_v0: Url) -> Self {
        self.media_url_v1 = media_url_v1;
        self.media_url_v0 = media_url_v0;
        self
    }

    fn credential(&self) -> Result<ProviderCredential, CatalogError> {
        self.credentials
            .get("netease")
            .map_err(|error| CatalogError::AuthRequired(error.to_string()))?
            .ok_or_else(|| CatalogError::AuthRequired("NetEase credential_required".to_owned()))
    }

    async fn search_json(
        &self,
        credential: &ProviderCredential,
        keyword: &str,
        limit: usize,
    ) -> Result<Value, CatalogError> {
        let response = self
            .client
            .get(self.search_url.clone())
            .query(&[
                ("s", keyword),
                ("type", "1"),
                ("offset", "0"),
                ("total", "true"),
                ("limit", &limit.min(10).to_string()),
            ])
            .header("Cookie", cookie_header(credential.cookies()))
            .header("Referer", "https://music.163.com/")
            .send()
            .await
            .map_err(classify_request_error)?;
        classify_status(&response)?;
        response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))
    }

    async fn resolve_json(&self, id: &str) -> Result<Value, CatalogError> {
        let credential = self.credential()?;
        // v1 请求体 1:1 抄参考实现 module/song_url_v1.js：level 制 + encodeType。
        // 首选 exhigh；无 VIP 时服务端自动回退到可用 level。
        let csrf_token = || {
            credential
                .cookies()
                .get("__csrf")
                .cloned()
                .unwrap_or_default()
        };
        let params_v1 = serde_json::json!({
            "ids": format!("[{id}]"),
            "level": "exhigh",
            "encodeType": "flac",
            "csrf_token": csrf_token(),
        });
        match self
            .post_media_url(&self.media_url_v1, &params_v1, &credential)
            .await
        {
            Ok(value) => Ok(value),
            Err(v1_error) => {
                // 单次 fallback 到旧 v0（br 制），避免接口回退导致整体不可用；
                // v0 也失败时报 v1 的原始错误，不再叠加更多链路。
                let params_v0 = serde_json::json!({
                    "ids": format!("[{id}]"),
                    "br": 320000,
                    "csrf_token": csrf_token(),
                });
                self.post_media_url(&self.media_url_v0, &params_v0, &credential)
                    .await
                    .map_err(|_| v1_error)
            }
        }
    }

    async fn post_media_url(
        &self,
        url: &Url,
        params: &Value,
        credential: &ProviderCredential,
    ) -> Result<Value, CatalogError> {
        let payload = weapi_encrypt(params)?;
        let response = self
            .client
            .post(url.clone())
            .form(&payload)
            .header("Cookie", weapi_cookie_header(credential.cookies()))
            .header("Referer", "https://music.163.com/")
            .send()
            .await
            .map_err(classify_request_error)?;
        classify_status(&response)?;
        response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))
    }

    async fn lyrics_json(&self, id: &str) -> Result<Value, CatalogError> {
        let credential = self.credential()?;
        let response = self
            .client
            .get(self.lyrics_url.clone())
            .query(&[("id", id), ("lv", "-1"), ("kv", "1"), ("tv", "-1")])
            .header("Cookie", cookie_header(credential.cookies()))
            .header("Referer", "https://music.163.com/")
            .send()
            .await
            .map_err(classify_request_error)?;
        classify_status(&response)?;
        response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))
    }

    /// 查询账号状态（weapi /nuser/account/get）。未登录返回 logged_in=false。
    async fn account_status_cached(
        &self,
        force: bool,
    ) -> Result<Option<ProviderAccountStatus>, CatalogError> {
        let (refresh_gate, cached) = {
            let guard = self.account_cache.lock().map_err(|_| {
                CatalogError::Transient("NetEase account cache poisoned".to_owned())
            })?;
            let cached = (!force)
                .then(|| guard.cached(ACCOUNT_CACHE_TTL, ACCOUNT_CACHE_FAILED_TTL))
                .flatten();
            (guard.refresh_gate(), cached)
        };
        if let Some(status) = cached {
            return Ok(Some(status));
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
            let guard = self.account_cache.lock().map_err(|_| {
                CatalogError::Transient("NetEase account cache poisoned".to_owned())
            })?;
            let cached = (!force || waited_for_refresh)
                .then(|| guard.cached(ACCOUNT_CACHE_TTL, ACCOUNT_CACHE_FAILED_TTL))
                .flatten();
            (guard.generation(), cached)
        };
        if let Some(status) = cached {
            return Ok(Some(status));
        }

        let now = std::time::Instant::now();
        let checked_at_ms = epoch_ms();
        let result = self.account_status_uncached().await;
        let mut guard = self
            .account_cache
            .lock()
            .map_err(|_| CatalogError::Transient("NetEase account cache poisoned".to_owned()))?;
        match result {
            Ok(Some(status)) => {
                guard.store_if_current(generation, status.clone(), now, false);
                Ok(Some(status))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                if let Some(stale) = guard.stale_for_current(generation, &error) {
                    guard.store_if_current(generation, stale.clone(), now, true);
                    Ok(Some(stale))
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

    async fn account_status_uncached(&self) -> Result<Option<ProviderAccountStatus>, CatalogError> {
        let checked_at_ms = epoch_ms();
        let Ok(credential) = self.credential() else {
            return Ok(Some(ProviderAccountStatus {
                provider: PROVIDER.to_owned(),
                logged_in: false,
                checked_at_ms,
                ..ProviderAccountStatus::default()
            }));
        };
        let payload = weapi_encrypt(&serde_json::json!({}))?;
        let response = self
            .client
            .post(self.account_url.clone())
            .form(&payload)
            .header("Cookie", weapi_cookie_header(credential.cookies()))
            .header("Referer", "https://music.163.com/")
            .send()
            .await
            .map_err(classify_request_error)?;
        classify_status(&response)?;
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        let code = value.get("code").and_then(Value::as_i64);
        if code.is_some_and(|code| code == 301 || code == 400 || code == 401) {
            return Ok(Some(ProviderAccountStatus {
                provider: PROVIDER.to_owned(),
                logged_in: false,
                checked_at_ms,
                ..ProviderAccountStatus::default()
            }));
        }
        // 已登录但响应缺少 profile（风控/限流瞬时响应）：视为查询失败，
        // 走失败缓存（60 秒后重试），避免把空状态当成功缓存 5 分钟。
        let Some(profile) = value.get("profile").filter(|v| v.is_object()) else {
            return Err(CatalogError::InvalidResponse(
                "NetEase account response is missing profile".to_owned(),
            ));
        };
        let vip_type = profile
            .get("vipType")
            .or_else(|| profile.get("newVipType"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        // 黑胶 VIP 到期时间（weapi /api/music-vip-membership/client/vip/info）。
        // 查询失败不阻塞账号状态，到期时间保持未知。
        let vip_expire_at_ms = self
            .vip_expire_at_ms(&credential, profile.get("userId"))
            .await;
        Ok(Some(ProviderAccountStatus {
            provider: PROVIDER.to_owned(),
            logged_in: true,
            user_id: profile
                .get("userId")
                .and_then(Value::as_i64)
                .map(|id| id.to_string()),
            nickname: profile
                .get("nickname")
                .and_then(Value::as_str)
                .map(str::to_owned),
            vip_known: true,
            vip: vip_type != 0,
            vip_type: Some(vip_type.to_string()),
            vip_expire_at_ms,
            login_method: None,
            checked_at_ms,
            stale: false,
            last_error: None,
        }))
    }

    /// 查询黑胶 VIP 到期时间（musicPackage/associator 的 expireTime）。
    async fn vip_expire_at_ms(
        &self,
        credential: &ProviderCredential,
        user_id: Option<&Value>,
    ) -> Option<u64> {
        let user_id = user_id.and_then(Value::as_i64)?;
        let payload = weapi_encrypt(&serde_json::json!({ "userId": user_id.to_string() })).ok()?;
        let response = self
            .client
            .post(self.vip_url.clone())
            .form(&payload)
            .header("Cookie", weapi_cookie_header(credential.cookies()))
            .header("Referer", "https://music.163.com/")
            .send()
            .await
            .ok()?;
        let value = response.json::<Value>().await.ok()?;
        value
            .get("data")
            .and_then(|data| data.get("musicPackage").or_else(|| data.get("associator")))
            .and_then(|package| package.get("expireTime"))
            .and_then(Value::as_i64)
            .filter(|expire| *expire > 0)
            .map(|expire| expire as u64)
    }

    /// 登录阶段必须确认候选 cookie 对账号接口有效。搜索接口可匿名使用，不能
    /// 作为登录成功的依据。
    async fn validate_account_credential(
        &self,
        credential: &ProviderCredential,
    ) -> Result<(), CatalogError> {
        let payload = weapi_encrypt(&serde_json::json!({}))?;
        let response = self
            .client
            .post(self.account_url.clone())
            .form(&payload)
            .header("Cookie", weapi_cookie_header(credential.cookies()))
            .header("Referer", "https://music.163.com/")
            .send()
            .await
            .map_err(classify_request_error)?;
        classify_status(&response)?;
        let value = response
            .json::<Value>()
            .await
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
        if value
            .get("code")
            .and_then(Value::as_i64)
            .is_some_and(|code| matches!(code, 301 | 400 | 401))
        {
            return Err(CatalogError::CredentialRejected(
                "NetEase account session is not authenticated".to_owned(),
            ));
        }
        let Some(profile) = value.get("profile").filter(|value| value.is_object()) else {
            return Err(CatalogError::InvalidResponse(
                "NetEase credential validation response is missing profile".to_owned(),
            ));
        };
        if profile
            .get("userId")
            .and_then(Value::as_i64)
            .is_none_or(|user_id| user_id <= 0)
        {
            return Err(CatalogError::CredentialRejected(
                "NetEase account session has no user id".to_owned(),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl SourceAdapter for NeteaseAdapter {
    async fn import_playlist(&self, input: &str) -> Result<ImportedPlaylist, CatalogError> {
        NeteaseAdapter::import_playlist(self, input).await
    }

    async fn validate_credential(
        &self,
        candidate: &ProviderCredential,
    ) -> Result<(), CatalogError> {
        if candidate.provider() != PROVIDER {
            return Err(CatalogError::InvalidResponse(
                "NetEase candidate provider does not match adapter".to_owned(),
            ));
        }
        self.validate_account_credential(candidate).await
    }

    async fn search(
        &self,
        spec: &SearchSpec,
    ) -> Result<Vec<ProviderSearchCandidate>, CatalogError> {
        let started = tokio::time::Instant::now();
        // 搜索与详情共用同一账号快照，避免切换账号时混用权限。
        let credential = self.credential()?;
        let response = self
            .search_json(&credential, spec.keyword.trim(), spec.limit)
            .await?;
        let songs = search_songs(&response)?;
        let mut ids = Vec::new();
        for song in songs {
            if let Some(id) = ambiguous_search_id(song) {
                let id = id.to_string();
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        // 外层对整次搜索计时。可选的详情校验必须给原有候选留出返回时间。
        let budget = self.source_timeout.saturating_sub(started.elapsed()) / 2;
        let details = if ids.is_empty() || budget.is_zero() {
            None
        } else {
            tokio::time::timeout(
                budget.min(Duration::from_secs(3)),
                self.song_details(&ids, Some(&credential)),
            )
            .await
            .ok()
            .and_then(Result::ok)
        };
        parse_search_candidates(songs, details.as_ref())
    }

    async fn resolve(
        &self,
        key: &SongKey,
        locator: Option<&ResolverLocator>,
    ) -> Result<StreamSource, CatalogError> {
        if key.source != PROVIDER {
            return Err(CatalogError::InvalidResponse(
                "song key provider does not match NetEase adapter".to_owned(),
            ));
        }
        let id = netease_resolver_id(key, locator)?;
        let response = self.resolve_json(&id).await?;
        if response
            .get("code")
            .and_then(Value::as_i64)
            .is_some_and(|code| code == 301 || code == 401)
        {
            return Err(CatalogError::AuthRequired(
                "NetEase account requires login or refreshed credentials".to_owned(),
            ));
        }
        let (url, expiry_seconds) = match netease_media_url(&response) {
            Ok(media) => media,
            Err(error) => return Err(classify_netease_resolve_failure(&response, error)),
        };
        Ok(StreamSource {
            url,
            // 响应 URL 自带签名令牌；绝不向提供商指定的 CDN 转发账号 Cookie。
            headers: BTreeMap::from([("Referer".to_owned(), "https://music.163.com/".to_owned())]),
            expires_at_epoch_ms: expiry_seconds.and_then(|seconds| {
                std::time::SystemTime::now()
                    .checked_add(Duration::from_secs(seconds))
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_millis() as u64)
            }),
        })
    }

    async fn lyrics(
        &self,
        key: &SongKey,
        locator: Option<&ResolverLocator>,
    ) -> Result<Option<TimedLyrics>, CatalogError> {
        if key.source != PROVIDER {
            return Err(CatalogError::InvalidResponse(
                "song key provider does not match NetEase adapter".to_owned(),
            ));
        }
        let id = netease_resolver_id(key, locator)?;
        let response = self.lyrics_json(&id).await?;
        if response
            .get("code")
            .and_then(as_i64)
            .is_some_and(|code| code == 301 || code == 401)
        {
            return Err(CatalogError::AuthRequired(
                "NetEase lyric request requires login".to_owned(),
            ));
        }
        let primary = response
            .pointer("/lrc/lyric")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let translation = response
            .pointer("/tlyric/lyric")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty());
        parse_lrc_pair(primary, translation)
            .map_err(|error| CatalogError::InvalidResponse(error.to_string()))
    }

    async fn account_status(&self) -> Result<Option<ProviderAccountStatus>, CatalogError> {
        self.account_status_cached(false).await
    }

    async fn refresh_account_status(&self) -> Result<Option<ProviderAccountStatus>, CatalogError> {
        self.account_status_cached(true).await
    }

    fn invalidate_account_status(&self) {
        if let Ok(mut guard) = self.account_cache.lock() {
            guard.invalidate();
        }
    }
}

/// 网易播放 URL 获取失败时的分类：仅返回试听流（freeTrialInfo）视为版权受限；
/// 其余保持原错误（探测层按初始标注确认不可用）。
fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn classify_netease_resolve_failure(response: &Value, error: CatalogError) -> CatalogError {
    let preview_only = response
        .pointer("/data/0")
        .and_then(|item| item.get("freeTrialInfo"))
        .is_some_and(|value| !value.is_null());
    if preview_only {
        return CatalogError::NoCopyright("NetEase track only offers a preview stream".to_owned());
    }
    match error {
        CatalogError::Unavailable(message) => {
            CatalogError::NoCopyright(format!("NetEase track has no copyright: {message}"))
        }
        other => other,
    }
}

fn netease_resolver_id(
    key: &SongKey,
    locator: Option<&ResolverLocator>,
) -> Result<String, CatalogError> {
    let id = match locator {
        Some(locator) => locator
            .as_str()
            .strip_prefix("netease:v1:")
            .ok_or_else(|| {
                CatalogError::InvalidResolverLocator(
                    "NetEase locator has an unsupported version".to_owned(),
                )
            })?,
        None => &key.id,
    };
    if id.is_empty() || !id.chars().all(|character| character.is_ascii_digit()) {
        return Err(CatalogError::InvalidResolverLocator(
            "NetEase locator must contain a numeric song id".to_owned(),
        ));
    }
    if id != key.id {
        return Err(CatalogError::ResolverLocatorTrackMismatch {
            requested_id: key.id.clone(),
            locator_id: id.to_owned(),
        });
    }
    Ok(id.to_owned())
}

fn netease_media_url(response: &Value) -> Result<(Url, Option<u64>), CatalogError> {
    let item = response.pointer("/data/0").ok_or_else(|| {
        CatalogError::InvalidResponse("NetEase media response is missing data".to_owned())
    })?;
    if item
        .get("freeTrialInfo")
        .is_some_and(|value| !value.is_null())
    {
        return Err(CatalogError::Unavailable(
            "NetEase only returned a preview stream".to_owned(),
        ));
    }
    let media_url = item
        .get("url")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            CatalogError::Unavailable("NetEase returned no playable URL for this track".to_owned())
        })?;
    let url =
        Url::parse(media_url).map_err(|error| CatalogError::InvalidResponse(error.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(CatalogError::InvalidResponse(
            "NetEase returned a non-HTTP media URL".to_owned(),
        ));
    }
    Ok((url, item.get("expi").and_then(Value::as_u64)))
}

fn search_songs(response: &Value) -> Result<&[Value], CatalogError> {
    let songs = response
        .pointer("/result/songs")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CatalogError::InvalidResponse("NetEase search list is missing".to_owned())
        })?;
    Ok(&songs[..songs.len().min(10)])
}

fn restricted_song(value: &Value) -> bool {
    let trial = &value["freeTrialPrivilege"];
    !value["freeTrialInfo"].is_null()
        || (!trial.is_null() && !trial.is_object())
        || ["resConsumable", "userConsumable"]
            .iter()
            .any(|field| trial.get(field).is_some_and(|v| v.as_bool() != Some(false)))
        || [
            "listenType",
            "cannotListenReason",
            "playReason",
            "freeLimitTagType",
        ]
        .iter()
        .any(|field| !trial[field].is_null())
        || !value["noCopyrightRcmd"].is_null()
        || value.get("payed").is_some_and(|v| as_i64(v) != Some(0))
        || value
            .get("playMaxbr")
            .is_some_and(|v| !matches!(as_i64(v), Some(1..)))
}

// 旧搜索的 -1 可能与详情权限不一致，其他负状态及明确限制仍然不可用。
fn ambiguous_search_id(raw: &Value) -> Option<i64> {
    let privilege = &raw["privilege"];
    let fee = raw.get("fee").and_then(as_i64)?;
    if raw.get("status").and_then(as_i64) != Some(-1)
        || !matches!(fee, 0 | 1 | 8)
        || restricted_song(raw)
        || (!privilege.is_null() && !privilege.is_object())
        || privilege.get("fee").is_some_and(|v| as_i64(v) != Some(fee))
        || restricted_song(privilege)
        || privilege.get("st").is_some_and(|v| as_i64(v) != Some(0))
        || privilege
            .get("pl")
            .is_some_and(|v| !matches!(as_i64(v), Some(1..)))
        || privilege.get("cp").is_some_and(|v| as_i64(v) != Some(1))
    {
        return None;
    }
    raw.get("id").and_then(as_i64).filter(|id| *id > 0)
}

fn unique_detail(rows: &Value, id: i64) -> Option<&Value> {
    let mut matching = rows
        .as_array()?
        .iter()
        .filter(|row| row.get("id").and_then(as_i64) == Some(id));
    let row = matching.next()?;
    matching.next().is_none().then_some(row)
}

fn confirmed_eligibility(raw: &Value, details: &Value) -> Option<PlaybackEligibility> {
    let id = ambiguous_search_id(raw)?;
    let song = unique_detail(details.get("songs")?, id)?;
    let rights = unique_detail(details.get("privileges")?, id)?;
    let fee = raw.get("fee").and_then(as_i64)?;
    // songs[].st 也可能是 -1，播放权限以同 ID 的 privileges 为准。
    if rights.get("st").and_then(as_i64)? != 0
        || rights.get("pl").and_then(as_i64)? <= 0
        || rights.get("cp").and_then(as_i64)? != 1
        || [song, rights].iter().any(|row| {
            restricted_song(row) || row.get("fee").is_some_and(|v| as_i64(v) != Some(fee))
        })
    {
        return None;
    }
    Some(if fee == 1 {
        PlaybackEligibility::VipRequired
    } else {
        PlaybackEligibility::Eligible
    })
}

fn parse_search_candidates(
    songs: &[Value],
    details: Option<&Value>,
) -> Result<Vec<ProviderSearchCandidate>, CatalogError> {
    let mut candidates = Vec::new();
    for raw in songs {
        let Some(id) = raw.get("id").and_then(as_i64).filter(|id| *id > 0) else {
            continue;
        };
        let title = raw
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if title.is_empty() {
            continue;
        }
        let artists = raw
            .get("artists")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("name").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let album = raw
            .pointer("/album/name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let duration_ms = raw
            .get("duration")
            .and_then(Value::as_u64)
            .or_else(|| raw.get("dt").and_then(Value::as_u64));
        let song = Song {
            key: SongKey::new("netease", id.to_string())
                .map_err(|error| CatalogError::InvalidResponse(error.to_string()))?,
            resolver_locator: ResolverLocator::new(format!("netease:v1:{id}")).ok(),
            title,
            artists,
            album,
            duration_ms,
        };
        let mut eligibility = netease_eligibility(raw);
        if eligibility == PlaybackEligibility::Ineligible {
            let Some(confirmed) = details.and_then(|d| confirmed_eligibility(raw, d)) else {
                continue;
            };
            eligibility = confirmed;
        }
        candidates.push(ProviderSearchCandidate { song, eligibility });
        if candidates.len() == 5 {
            break;
        }
    }
    Ok(candidates)
}

pub(crate) fn netease_eligibility(raw: &Value) -> PlaybackEligibility {
    if raw
        .get("status")
        .and_then(as_i64)
        .is_some_and(|value| value < 0)
    {
        return PlaybackEligibility::Ineligible;
    }
    if raw
        .pointer("/privilege/st")
        .and_then(as_i64)
        .is_some_and(|value| value < 0)
    {
        return PlaybackEligibility::Ineligible;
    }
    let fee = raw.get("fee").and_then(as_i64);
    let status = raw.get("status").and_then(as_i64);
    let copyright = raw.get("copyrightId").and_then(as_i64);
    match (fee, status, copyright) {
        (Some(0), Some(0), Some(value)) if value > 0 => PlaybackEligibility::Eligible,
        (Some(1), _, _) => PlaybackEligibility::VipRequired,
        _ => PlaybackEligibility::Unknown,
    }
}

fn as_i64(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

fn cookie_header(cookies: &BTreeMap<String, String>) -> String {
    cookies
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// weapi 请求的风控 cookie：参考实现 util/request.js 的 weapi 路径不注入
/// x-os header，而是在 cookie 里补齐 pc 客户端标识。取值 1:1 抄 main 分支
/// osMap.pc（os/appver/osver/channel）；用户 cookie 已有的键不覆盖。
fn weapi_cookie_header(cookies: &BTreeMap<String, String>) -> String {
    let mut merged = cookies.clone();
    let defaults = [
        ("os", "pc"),
        ("appver", "3.1.17.204416"),
        (
            "osver",
            "Microsoft-Windows-10-Professional-build-19045-64bit",
        ),
        ("channel", "netease"),
    ];
    for (key, value) in defaults {
        merged
            .entry(key.to_owned())
            .or_insert_with(|| value.to_owned());
    }
    cookie_header(&merged)
}

fn classify_status(response: &reqwest::Response) -> Result<(), CatalogError> {
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(CatalogError::AuthRequired(
            "provider rejected credentials".to_owned(),
        )),
        StatusCode::TOO_MANY_REQUESTS => {
            Err(CatalogError::RateLimited("NetEase rate limit".to_owned()))
        }
        status if status.is_server_error() => {
            Err(CatalogError::Transient(format!("provider HTTP {status}")))
        }
        status if !status.is_success() => Err(CatalogError::InvalidResponse(format!(
            "provider HTTP {status}"
        ))),
        _ => Ok(()),
    }
}

fn classify_request_error(error: reqwest::Error) -> CatalogError {
    // 隐私红线：Display 会附上完整请求 URL（查询串含 key / csrf 等），而 CatalogError
    // 会经 `#[error(transparent)]` 进日志；取文本前必须剥离 URL。
    let timed_out = error.is_timeout();
    let detail = error.without_url().to_string();
    if timed_out {
        CatalogError::TimedOut(detail)
    } else {
        CatalogError::Transient(detail)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::{
        NeteaseAdapter, confirmed_eligibility, netease_eligibility, netease_media_url,
        netease_resolver_id, parse_search_candidates, search_songs,
    };
    use crate::catalog::SourceAdapter;
    use crate::catalog::{CatalogError, PlaybackEligibility};
    use crate::credentials::{CredentialStore, ProviderCredential};
    use crate::domain::{ResolverLocator, SearchSpec, SongKey};
    use serde_json::json;
    use url::Url;

    fn fixture_server(body: String) -> (Url, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = [0_u8; 16 * 1024];
            let size = stream.read(&mut request).unwrap();
            sender
                .send(String::from_utf8_lossy(&request[..size]).into_owned())
                .unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        (
            Url::parse(&format!("http://{address}/song/lyric")).unwrap(),
            receiver,
        )
    }

    fn credentials() -> CredentialStore {
        let store = CredentialStore::memory();
        store
            .save(
                "netease",
                ProviderCredential::Netease {
                    cookies: BTreeMap::from([(String::from("MUSIC_U"), String::from("secret"))]),
                },
            )
            .unwrap();
        store
    }

    /// 顺序响应多个连接的测试服务器：每个连接按序消费一条 (状态码, body)，
    /// 同时把原始请求文本发回 channel 供断言。
    fn sequence_server(responses: Vec<(u16, String)>) -> (String, mpsc::Receiver<String>) {
        sequence_server_with_hook(responses, || {})
    }

    fn sequence_server_with_hook(
        responses: Vec<(u16, String)>,
        before_first_response: impl FnOnce() + Send + 'static,
    ) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut hook = Some(before_first_response);
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut request = [0_u8; 64 * 1024];
                let size = stream.read(&mut request).unwrap();
                sender
                    .send(String::from_utf8_lossy(&request[..size]).into_owned())
                    .unwrap();
                if let Some(hook) = hook.take() {
                    hook();
                }
                let reason = if status == 200 { "OK" } else { "Error" };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (format!("http://{address}"), receiver)
    }

    #[test]
    fn weapi_encryption_matches_reference_vectors() {
        // 参考实现（feeluown-netease / Node crypto）生成的期望值：
        // text={"ids":"[42]","br":320000,"csrf_token":"token"}，second_key=1234567890abcdef
        let text = r#"{"ids":"[42]","br":320000,"csrf_token":"token"}"#;
        let second_key = "1234567890abcdef";
        let first_pass = super::weapi_aes_encrypt_base64(text, super::WEAPI_FIRST_KEY).unwrap();
        assert_eq!(
            first_pass,
            "KWxUcxtHzWTJ54oXtah+UUsdY6jYhIc8X2U0MjR58DkeUILbKW4A5mZ7klw+Q0nA"
        );
        let params = super::weapi_aes_encrypt_base64(&first_pass, second_key.as_bytes()).unwrap();
        assert_eq!(
            params,
            "47V96V0k548QH7Q38d7j7KspR6S6rWt45b/f0ZvmqP47Ap+vUFNOrRVML7AG8ONES1fZ8jy70gAgzRZYzW4a7cg3KPg4yP9EcMA1eI0Ovyw="
        );
        assert_eq!(
            super::weapi_rsa_encrypt(second_key).unwrap(),
            "bc05a756cb87b1a2674efda9e90a27d641dcbbe2e6b7be3b61193e47315c298183d409578ac80502bd441d82bf1611d6d9238bcaf64794d096417b726373fdd8cf4a9e9d31d198d6d785ffa3d0a2e8c621b4d6c019fabe0ca6f3a815d9f2a4875a0bcab968f331f394566e1162603ed1dd002aa89b47fd8dcbc77d2c6976efed"
        );
    }

    #[test]
    fn netease_resolver_rejects_a_locator_for_another_track() {
        let key = SongKey::new("netease", "42").unwrap();
        let locator = ResolverLocator::new("netease:v1:43").unwrap();

        assert!(matches!(
            netease_resolver_id(&key, Some(&locator)),
            Err(CatalogError::ResolverLocatorTrackMismatch { .. })
        ));
    }

    #[test]
    fn netease_media_url_requires_a_nonempty_http_url() {
        let playable = netease_media_url(
            &json!({"data":[{"url":"https://m8.music.126.net/song.mp3","expi":120}]}),
        )
        .unwrap();
        assert_eq!(playable.0.as_str(), "https://m8.music.126.net/song.mp3");
        assert_eq!(playable.1, Some(120));

        assert!(matches!(
            netease_media_url(&json!({"data":[{"url":""}]})),
            Err(CatalogError::Unavailable(_))
        ));
        assert!(matches!(
            netease_media_url(&json!({"data":[{"url":"ftp://example.test/song.mp3"}]})),
            Err(CatalogError::InvalidResponse(_))
        ));
        assert!(matches!(
            netease_media_url(&json!({"data":[{
                "url":"https://m8.music.126.net/preview.mp3",
                "freeTrialInfo":{"start":0,"end":30}
            }]})),
            Err(CatalogError::Unavailable(_))
        ));
    }

    #[test]
    fn netease_rights_metadata_preserves_unknown_membership_cases() {
        assert_eq!(
            netease_eligibility(&json!({"fee":0,"status":1,"copyrightId":5003})),
            PlaybackEligibility::Unknown
        );
        assert_eq!(
            netease_eligibility(&json!({"fee":0,"status":0,"copyrightId":5003})),
            PlaybackEligibility::Eligible
        );
        assert_eq!(
            netease_eligibility(&json!({"fee":1,"status":0,"copyrightId":5003})),
            PlaybackEligibility::VipRequired
        );
        assert_eq!(
            netease_eligibility(&json!({"fee":"0","status":"0","copyrightId":"5003"})),
            PlaybackEligibility::Eligible
        );
    }

    #[test]
    fn netease_search_keeps_at_most_five_candidates() {
        let songs = (1..=10)
            .map(|id| {
                json!({
                    "id": id,
                    "name": format!("Song {id}"),
                    "artists": [{"name":"Artist"}],
                    "album": {"name":"Album"},
                    "dt": 180000,
                    "fee": 0,
                    "status": 0,
                    "copyrightId": 5003
                })
            })
            .collect::<Vec<_>>();
        let parsed = parse_search_candidates(&songs, None).unwrap();
        assert_eq!(parsed.len(), 5);
    }

    #[test]
    fn netease_search_accepts_numeric_string_ids_without_refill_requests() {
        let response = json!({"result":{"songs":[{
            "id":"42", "name":"Song", "artists":[], "fee":"0",
            "status":"0", "copyrightId":"5003"
        }]}});
        let parsed = parse_search_candidates(search_songs(&response).unwrap(), None).unwrap();

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].song.key.id, "42");
        assert_eq!(parsed[0].eligibility, PlaybackEligibility::Eligible);
    }

    fn search_fixture(base: &str) -> (NeteaseAdapter, SearchSpec) {
        let mut adapter = NeteaseAdapter::new(credentials(), Duration::from_secs(3)).unwrap();
        adapter.search_url = Url::parse(&format!("{base}/search")).unwrap();
        adapter.song_detail_url = Url::parse(&format!("{base}/detail")).unwrap();
        let spec = SearchSpec {
            keyword: "DummyTitle-XX Example".into(),
            sources: vec![],
            limit: 10,
        };
        (adapter, spec)
    }

    #[tokio::test]
    async fn netease_search_keeps_account_snapshot_for_vip_batch_and_matches_collaboration() {
        let songs = (1..=10)
            .map(|id| {
                json!({
                    "id":id, "name":"DummyTitle", "status":-1, "privilege":null,
                    "fee":if id == 1 {8} else {1},
                    "artists":[{"name":"OtherArtist"},{"name":"XX Example"}]
                })
            })
            .collect::<Vec<_>>();
        let details = json!({"code":200,
        "songs":[{"id":1,"fee":8,"st":-1},{"id":2,"fee":1},{"id":3,"fee":1}],
        "privileges":[
            {"id":2,"fee":1,"st":0,"pl":0,"cp":0},
            {"id":"1","fee":8,"st":0,"pl":320000,"cp":1,"payed":0,
             "playMaxbr":999000,"flag":5,"freeTrialPrivilege":{
                "resConsumable":false,"userConsumable":false,"listenType":null,
                "cannotListenReason":null,"playReason":null,"freeLimitTagType":null}},
            {"id":3,"fee":1,"st":0,"pl":128000,"cp":1}
        ]});
        let store = credentials();
        let switched = store.clone();
        let (base, requests) = sequence_server_with_hook(
            vec![
                (200, json!({"result":{"songs":songs}}).to_string()),
                (200, details.to_string()),
            ],
            move || {
                switched
                    .save(
                        "netease",
                        ProviderCredential::Netease {
                            cookies: BTreeMap::from([(
                                "MUSIC_U".into(),
                                "dummy-other-account".into(),
                            )]),
                        },
                    )
                    .unwrap();
            },
        );
        let (mut adapter, spec) = search_fixture(&base);
        adapter.credentials = store;
        let candidates = adapter.search(&spec).await.unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].song.key.id, "1");
        assert_eq!(candidates[0].eligibility, PlaybackEligibility::Eligible);
        let song = &candidates[0].song;
        assert_eq!(
            crate::keyword_match_score(&spec.keyword, &song.title, &song.artists),
            0.6
        );
        assert_eq!(candidates[1].song.key.id, "3");
        assert_eq!(candidates[1].eligibility, PlaybackEligibility::VipRequired);
        let search = requests.recv().unwrap();
        assert!(search.starts_with("GET /search?"));
        let request = requests.recv().unwrap();
        assert!(request.starts_with("POST /detail "));
        for http in [&search, &request] {
            assert!(
                http.lines()
                    .any(|line| line.eq_ignore_ascii_case("cookie: MUSIC_U=secret"))
            );
            assert!(!http.contains("dummy-other-account"));
        }
        let body = request.split_once("\r\n\r\n").unwrap().1;
        let form = url::form_urlencoded::parse(body.as_bytes()).collect::<BTreeMap<_, _>>();
        let ids: Vec<serde_json::Value> = serde_json::from_str(&form["c"]).unwrap();
        assert_eq!(
            ids,
            (1..=10)
                .map(|id| json!({"id":id.to_string()}))
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn netease_search_still_requires_credentials() {
        let (mut adapter, spec) = search_fixture("http://127.0.0.1:0");
        adapter.credentials = CredentialStore::memory();
        assert!(matches!(
            adapter.search(&spec).await,
            Err(CatalogError::AuthRequired(_))
        ));
    }

    #[test]
    fn netease_recovery_requires_unique_matching_unrestricted_rights() {
        let raw = json!({"id":"42","status":"-1","fee":8});
        let details = json!({"songs":[{"id":42,"fee":8}],
            "privileges":[{"id":42,"st":0,"pl":320000,"cp":1,"fee":8}]});
        assert_eq!(
            confirmed_eligibility(&raw, &details),
            Some(PlaybackEligibility::Eligible)
        );
        for patch in [
            json!({"status":-2}),
            json!({"fee":4}),
            json!({"privilege":{"st":-1}}),
            json!({"privilege":{"pl":0}}),
            json!({"privilege":{"cp":0}}),
            json!({"privilege":{"fee":4}}),
            json!({"privilege":{"payed":1}}),
            json!({"privilege":{"playMaxbr":0}}),
            json!({"freeTrialInfo":{}}),
            json!({"freeTrialPrivilege":{"listenType":1}}),
            json!({"noCopyrightRcmd":{"type":1}}),
        ] {
            let mut restricted = raw.clone();
            restricted
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            assert_eq!(
                confirmed_eligibility(&restricted, &details),
                None,
                "{patch}"
            );
        }
        for (path, value) in [
            ("/songs/0/id", json!(43)),
            ("/songs/0/fee", json!(4)),
            ("/privileges/0/id", json!(43)),
            ("/privileges/0/fee", json!(1)),
            ("/privileges/0/st", json!(-1)),
            ("/privileges/0/pl", json!(0)),
            ("/privileges/0/cp", json!(0)),
            ("/privileges/0/cp", json!(null)),
        ] {
            let mut invalid = details.clone();
            *invalid.pointer_mut(path).unwrap() = value;
            assert_eq!(confirmed_eligibility(&raw, &invalid), None, "{path}");
        }
        let mut trial = details.clone();
        trial["privileges"][0]["freeTrialPrivilege"] = json!({"resConsumable":true});
        assert_eq!(confirmed_eligibility(&raw, &trial), None);
        let mut duplicate = details.clone();
        duplicate["privileges"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":42,"st":-1}));
        assert_eq!(confirmed_eligibility(&raw, &duplicate), None);
    }

    #[tokio::test]
    async fn netease_detail_failure_preserves_normal_search_candidates() {
        let response = json!({"result":{"songs":[
            {"id":1,"name":"DummyTitle","status":-1,"fee":8},
            {"id":2,"name":"OtherTitle","status":0,"fee":1}
        ]}});
        for failure in [
            (503, String::new()),
            (200, "invalid".into()),
            (200, json!({"code":403}).to_string()),
        ] {
            let (base, requests) = sequence_server(vec![(200, response.to_string()), failure]);
            let (adapter, spec) = search_fixture(&base);
            let candidates = adapter.search(&spec).await.unwrap();
            assert_eq!(requests.try_iter().count(), 2);
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].song.key.id, "2");
            assert_eq!(candidates[0].eligibility, PlaybackEligibility::VipRequired);
        }
    }

    #[tokio::test]
    async fn netease_lyrics_uses_the_song_lyric_query_and_prefers_translation() {
        let body = json!({
            "code": 200,
            "lrc": {"lyric": "[00:01.00]original"},
            "tlyric": {"lyric": "[00:01.00]translated"}
        })
        .to_string();
        let (endpoint, request) = fixture_server(body);
        let adapter = NeteaseAdapter::new(credentials(), Duration::from_secs(2))
            .unwrap()
            .with_lyrics_endpoint(endpoint);
        let key = SongKey::new("netease", "42").unwrap();
        let locator = ResolverLocator::new("netease:v1:42").unwrap();

        let lyrics = adapter.lyrics(&key, Some(&locator)).await.unwrap().unwrap();

        assert_eq!(lyrics.line_at_ms(1_000), Some("translated"));
        let request = request.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(request.contains("/song/lyric?id=42&lv=-1&kv=1&tv=-1"));
        assert!(request.to_ascii_lowercase().contains("cookie:"));
    }

    fn media_adapter(base: &str) -> NeteaseAdapter {
        NeteaseAdapter::new(credentials(), Duration::from_secs(2))
            .unwrap()
            .with_media_endpoints(
                Url::parse(&format!("{base}/weapi/song/enhance/player/url/v1")).unwrap(),
                Url::parse(&format!("{base}/weapi/song/enhance/player/url")).unwrap(),
            )
    }

    #[tokio::test]
    async fn netease_resolve_uses_v1_level_and_cookie_risk_headers() {
        let body =
            json!({"code":200,"data":[{"url":"https://m8.music.126.net/song.flac","expi":120}]})
                .to_string();
        let (base, requests) = sequence_server(vec![(200, body)]);
        let adapter = media_adapter(&base);
        let key = SongKey::new("netease", "42").unwrap();

        let source = adapter.resolve(&key, None).await.unwrap();

        assert_eq!(source.url.as_str(), "https://m8.music.126.net/song.flac");
        let request = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(request.contains("/weapi/song/enhance/player/url/v1"));
        // 风控字段走 cookie 注入（os/appver 等），不再用 x-os header。
        let lower = request.to_ascii_lowercase();
        assert!(lower.contains("os=pc"));
        assert!(lower.contains("appver=3.1.17.204416"));
        assert!(lower.contains("channel=netease"));
        assert!(lower.contains("music_u=secret"));
        assert!(!lower.contains("x-os:"));
    }

    #[tokio::test]
    async fn netease_resolve_falls_back_to_v0_once_when_v1_fails() {
        let ok =
            json!({"code":200,"data":[{"url":"https://m8.music.126.net/song.mp3","expi":120}]})
                .to_string();
        let (base, requests) = sequence_server(vec![(500, "{}".to_owned()), (200, ok)]);
        let adapter = media_adapter(&base);
        let key = SongKey::new("netease", "42").unwrap();

        let source = adapter.resolve(&key, None).await.unwrap();

        assert_eq!(source.url.as_str(), "https://m8.music.126.net/song.mp3");
        let first = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(first.contains("/weapi/song/enhance/player/url/v1"));
        assert!(second.contains("/weapi/song/enhance/player/url HTTP"));
    }

    #[tokio::test]
    async fn netease_resolve_reports_v1_error_when_both_versions_fail() {
        let (base, _requests) =
            sequence_server(vec![(500, "{}".to_owned()), (500, "{}".to_owned())]);
        let adapter = media_adapter(&base);
        let key = SongKey::new("netease", "42").unwrap();

        let error = adapter.resolve(&key, None).await.unwrap_err();

        assert!(matches!(error, CatalogError::Transient(_)));
    }
}

/// B18-P1-1 回归：请求失败文本不得携带 URL / 查询参数。
#[cfg(test)]
mod request_error_redaction_tests {
    use super::classify_request_error;
    use crate::catalog::request_error_probe::assert_classified_error_is_redacted;

    #[test]
    fn classified_request_errors_never_carry_the_request_url() {
        assert_classified_error_is_redacted(classify_request_error);
    }
}
