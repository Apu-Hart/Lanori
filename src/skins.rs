use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{FutureExt, future::{BoxFuture, WeakShared}};
use image::{ImageFormat, RgbaImage};
use reqwest::{Client, Url};
use rand_core::{OsRng, TryRngCore};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const LIMIT: usize = 4 * 1024 * 1024;
const LITTLE: &str = "https://littleskin.cn";
const MAX_LITTLE_PAGE: u32 = 1000;
pub(crate) const METADATA_TTL: Duration = Duration::from_secs(60);
static LITTLE_RATE: Mutex<LittleRate> = Mutex::new(LittleRate {
    cooldown: None, strikes: 0, epoch: 0, probes: 0,
});
static LITTLE_PROBE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

struct LittleRate {
    cooldown: Option<(Instant, Duration)>,
    strikes: u8,
    epoch: u64,
    probes: u8,
}

impl LittleRate {
    fn remaining(&self, now: Instant) -> Duration {
        self.cooldown.map_or(Duration::ZERO, |(at, delay)| delay.saturating_sub(now.saturating_duration_since(at)))
    }

    fn limited(&mut self, server: Option<Duration>, now: Instant) -> Duration {
        let remaining = self.remaining(now);
        if remaining.is_zero() {
            self.epoch = self.epoch.wrapping_add(1);
            self.strikes = self.strikes.saturating_add(1);
        }
        let delay = server.unwrap_or_else(|| {
            let jitter = u64::from(OsRng.try_next_u32().unwrap_or_default() % 400);
            Duration::from_millis((1600 * (1_u64 << self.strikes.saturating_sub(1).min(4)) + jitter).min(25_000))
        }).max(remaining);
        self.cooldown = Some((now, delay));
        self.probes = 2;
        delay
    }
}

static NETWORK_SLOTS: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(9));

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    LittleSkin,
    Minecraft,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize)]
pub enum Model {
    Classic,
    Slim,
}

#[derive(Clone, Debug)]
pub struct Listing {
    pub title: String,
    pub asset: Asset,
    pub model_hint: Option<Model>,
    pub hd_hint: Option<bool>,
    pub texture_hash: Option<String>,
    pub uploader: Option<String>,
    pub uploaded: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Asset {
    LittleSkin(u64),
    Minecraft(Url, Model),
}

#[derive(Clone, Debug)]
pub struct Skin {
    pub title: String,
    pub model: Model,
    pub uncertain: bool,
    pub hd: bool,
    pub texture_hash: Option<String>,
    pub uploader: Option<String>,
    pub uploaded: Option<String>,
    pub png: Arc<[u8]>,
    pub pixels: Arc<RgbaImage>,
    pub(crate) texture: Arc<crate::renderer::skin::SkinTexture>,
    pub(crate) identity: Option<TextureIdentity>,
}

#[derive(Clone, Debug)]
pub struct SearchPage {
    pub items: Vec<Listing>,
    pub next: Pagination,
    pub filtered: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pagination {
    More(u32),
    End,
    ClientLimit,
}

#[derive(Clone, Copy, Debug)]
pub enum CatalogError {
    Resource(ResourceError),
    Profile(&'static str),
}

impl CatalogError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Resource(error) => error.message(),
            Self::Profile(message) => message,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceError {
    Unavailable,
    Timeout,
    Cancelled,
    RateLimited,
    Missing,
    Restricted,
    NotSkin,
    Unsupported,
    InvalidPng,
    InvalidResponse,
}

impl ResourceError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Unavailable => "皮肤来源暂时无法响应",
            Self::Timeout => "皮肤请求超时",
            Self::Cancelled => "皮肤查询已取消",
            Self::RateLimited => "请求过于频繁，请稍后再试",
            Self::Missing => "皮肤资源已不存在",
            Self::Restricted => "此皮肤未开放下载",
            Self::NotSkin => "此材质不是玩家皮肤",
            Self::Unsupported => "此皮肤的材质尺寸或数据量不受支持",
            Self::InvalidPng => "皮肤不是有效的 PNG",
            Self::InvalidResponse => "皮肤来源返回的数据无法识别",
        }
    }

    pub fn transient(self) -> bool {
        matches!(self, Self::Unavailable | Self::Timeout | Self::RateLimited)
    }

    pub fn retry_delay(self, attempts: u8) -> Duration {
        let delay = Duration::from_millis(500 * (1_u64 << attempts.min(5)));
        if self == Self::RateLimited {
            delay.max(little_cooldown())
        } else {
            delay
        }
    }

    pub fn exclude(self) -> bool {
        matches!(self, Self::Missing | Self::Restricted | Self::NotSkin | Self::Unsupported | Self::InvalidPng)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaterialOrigin {
    Original,
    Adapted,
    Repost,
    Unset,
}

async fn request(url: Url) -> Result<(reqwest::Response, tokio::sync::SemaphorePermit<'static>), ResourceError> {
    static CLIENT: OnceLock<Result<Client, reqwest::Error>> = OnceLock::new();
    let little = is_little_url(&url);
    let probe_epoch = if little {
        let rate = LITTLE_RATE.lock().expect("LittleSkin request budget");
        if !rate.remaining(Instant::now()).is_zero() {
            return Err(ResourceError::RateLimited);
        }
        (rate.probes > 0).then_some(rate.epoch)
    } else {
        None
    };
    let _probe = if probe_epoch.is_some() {
        Some(LITTLE_PROBE.acquire().await.map_err(|_| ResourceError::Cancelled)?)
    } else {
        None
    };
    let permit = NETWORK_SLOTS.acquire().await.map_err(|_| ResourceError::Cancelled)?;
    if little && !little_cooldown().is_zero() {
        return Err(ResourceError::RateLimited);
    }
    let client = CLIENT
        .get_or_init(|| {
            Client::builder()
                .user_agent(concat!("Lanori/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .build()
        })
        .as_ref()
        .map_err(|_| ResourceError::Unavailable)?;
    if crate::renderer::diagnostics::perf_enabled() {
        let path = url.path();
        let route = if path == "/skinlib/list" { "catalog" }
            else if path.starts_with("/skinlib/info/") { "info" }
            else if path.starts_with("/raw/") { "png" }
            else if path.ends_with("/source") { "source" }
            else { "other" };
        crate::renderer::diagnostics::record_event("skin_http_request", serde_json::json!({
            "route": route,
            "resource": little.then(|| path.split('/').find_map(|segment| segment.parse::<u64>().ok())).flatten(),
        }));
    }
    let response = client.get(url).send().await.map_err(request_error)?;
    if little {
        let status = response.status().as_u16();
        let mut rate = LITTLE_RATE.lock().expect("LittleSkin request budget");
        if status == 429 {
            let server = response.headers().get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()).and_then(retry_after);
            let previous_epoch = rate.epoch;
            let delay = rate.limited(server, Instant::now());
            let epoch = rate.epoch;
            drop(rate);
            if epoch != previous_epoch {
                crate::logging!("Skin", @DEBUG "LittleSkin returned HTTP 429; retry after {} ms (server: {})",
                    delay.as_millis(), server.is_some());
            }
            if crate::renderer::diagnostics::perf_enabled() {
                crate::renderer::diagnostics::record_event("skin_http_cooldown", serde_json::json!({
                    "status": status, "retry_ms": delay.as_millis(), "server_retry_after": server.is_some(),
                    "epoch": epoch,
                }));
            }
        } else if probe_epoch == Some(rate.epoch) && rate.remaining(Instant::now()).is_zero()
            && (status == 200 || status == 204 || status == 404 || status == 410)
        {
            rate.probes = rate.probes.saturating_sub(1);
            if rate.probes == 0 {
                rate.strikes = 0;
                rate.cooldown = None;
            }
        }
    }
    Ok((response, permit))
}

pub(crate) fn little_cooldown() -> Duration {
    LITTLE_RATE.lock().expect("LittleSkin request budget").remaining(Instant::now())
}

pub(crate) fn little_recovering() -> bool {
    LITTLE_RATE.lock().expect("LittleSkin request budget").probes > 0
}

fn request_error(error: reqwest::Error) -> ResourceError {
    if error.is_timeout() { ResourceError::Timeout } else { ResourceError::Unavailable }
}

fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let value = value.trim();
    let time = chrono::DateTime::parse_from_rfc2822(value).map(|time| time.with_timezone(&chrono::Utc))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(value, "%A, %d-%b-%y %H:%M:%S GMT").map(|t| t.and_utc()))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(value, "%a %b %e %H:%M:%S %Y").map(|t| t.and_utc()))
        .ok()?;
    Some((time - chrono::Utc::now()).to_std().unwrap_or_default())
}

fn check_status(response: &reqwest::Response) -> Result<(), ResourceError> {
    match response.status().as_u16() {
        200 => Ok(()),
        204 | 404 | 410 => Err(ResourceError::Missing),
        403 if response.headers().contains_key("cf-mitigated")
            || response.headers().get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|mime| mime.starts_with("text/html")) =>
        {
            Err(ResourceError::Unavailable)
        }
        401 | 403 => Err(ResourceError::Restricted),
        408 => Err(ResourceError::Timeout),
        429 => Err(ResourceError::RateLimited),
        500..=599 => Err(ResourceError::Unavailable),
        _ => Err(ResourceError::InvalidResponse),
    }
}

async fn get(url: Url, limit: usize) -> Result<Vec<u8>, ResourceError> {
    let (response, _permit) = request(url).await?;
    check_status(&response)?;
    read_body(response, limit).await
}

async fn read_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, ResourceError> {
    if response.content_length().is_some_and(|size| size > limit as u64) {
        return Err(ResourceError::Unsupported);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if chunk.len() > limit - bytes.len() {
            return Err(ResourceError::Unsupported);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn json<T: serde::de::DeserializeOwned>(url: Url) -> Result<T, ResourceError> {
    serde_json::from_slice(&get(url, 256 * 1024).await?).map_err(|_| ResourceError::InvalidResponse)
}

pub async fn material_origin(tid: u64) -> Result<Option<MaterialOrigin>, ResourceError> {
    #[derive(Deserialize)]
    struct SourceReply {
        code: i64,
        source: Option<i64>,
    }
    let (response, permit) = request(little_url(&format!("/texture/{tid}/source"))).await?;
    let ambiguous = response.status().as_u16() == 404
        && response.headers().get(reqwest::header::CONTENT_TYPE)
            .and_then(|mime| mime.to_str().ok())
            .is_some_and(|mime| mime.starts_with("application/json"));
    if !ambiguous {
        check_status(&response)?;
    }
    let body = read_body(response, 256 * 1024).await?;
    drop(permit);
    let reply: SourceReply = serde_json::from_slice(&body).map_err(|_| ResourceError::InvalidResponse)?;
    if ambiguous && reply.code == 1 {
        // LittleSkin returns the same response for missing textures and unset sources, handle both separately (・ω・)
        little_details(tid).await?;
        return Ok(Some(MaterialOrigin::Unset));
    }
    if ambiguous || reply.code != 0 {
        return Err(ResourceError::InvalidResponse);
    }
    Ok(match reply.source {
        Some(0) => Some(MaterialOrigin::Original),
        Some(1) => Some(MaterialOrigin::Adapted),
        Some(2) => Some(MaterialOrigin::Repost),
        _ => None,
    })
}

#[cfg(feature = "ui-acceptance")]
fn local_test_origin() -> Option<&'static Url> {
    static ORIGIN: OnceLock<Option<Url>> = OnceLock::new();
    ORIGIN.get_or_init(|| {
        let url = Url::parse(&std::env::var("TERRALINK_TEST_LITTLE_URL").ok()?).ok()?;
        (url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some()
            && url.username().is_empty() && url.password().is_none() && url.path() == "/"
            && url.query().is_none() && url.fragment().is_none()).then_some(url)
    }).as_ref()
}

fn is_little_url(url: &Url) -> bool {
    #[cfg(feature = "ui-acceptance")]
    if local_test_origin().is_some_and(|test| url.origin() == test.origin()) {
        return true;
    }
    url.host_str() == Some("littleskin.cn")
}

fn little_url(path: &str) -> Url {
    #[cfg(feature = "ui-acceptance")]
    if let Some(origin) = local_test_origin() {
        return origin.join(path).expect("fixed skin route");
    }
    endpoint(&format!("{LITTLE}{path}"))
}

fn endpoint(value: &str) -> Url {
    Url::parse(value).expect("fixed skin service endpoint")
}

#[derive(Deserialize)]
struct LittlePage {
    data: Vec<LittleItem>,
    next_page_url: Option<String>,
    current_page: u32,
}

#[derive(Deserialize)]
struct LittleItem {
    tid: u64,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    public: bool,
    nickname: Option<String>,
    uploader: Option<u64>,
    upload_at: Option<String>,
    hd: Option<bool>,
    hash: Option<String>,
}

#[derive(Deserialize)]
struct LittleDetails {
    tid: u64,
    public: bool,
    protected: bool,
    upload_at: Option<String>,
    hd: Option<bool>,
    hash: Option<String>,
    #[serde(rename = "type")]
    kind: String,
}

struct DownloadMetadata {
    uploaded: Option<String>,
    hd: Option<bool>,
    hash: Option<String>,
    model: Model,
}

type CheckedDetails = (Instant, Arc<DownloadMetadata>);
type FetchDetails = BoxFuture<'static, Result<CheckedDetails, ResourceError>>;

#[derive(Default)]
struct DetailsCache {
    active: HashMap<u64, WeakShared<FetchDetails>>,
    recent: VecDeque<(u64, CheckedDetails)>,
}

static DETAILS: LazyLock<Mutex<DetailsCache>> = LazyLock::new(|| Mutex::new(DetailsCache::default()));

async fn little_details(tid: u64) -> Result<CheckedDetails, ResourceError> {
    lookup_details(tid, async move {
        let details: LittleDetails = json(little_url(&format!("/skinlib/info/{tid}"))).await?;
        if details.tid != tid {
            return Err(ResourceError::InvalidResponse);
        }
        if !details.public || details.protected {
            return Err(ResourceError::Restricted);
        }
        Ok(DownloadMetadata {
            model: little_model(&details.kind).ok_or(ResourceError::NotSkin)?,
            uploaded: optional_label(details.upload_at.filter(|date| date.len() <= 128)),
            hd: details.hd,
            hash: little_hash(details.hash),
        })
    }).await
}

async fn lookup_details(
    tid: u64,
    fetch: impl Future<Output = Result<DownloadMetadata, ResourceError>> + Send + 'static,
) -> Result<CheckedDetails, ResourceError> {
    let (request, kind) = {
        let mut cache = DETAILS.lock().expect("skin metadata cache");
        cache.recent.retain(|(_, (at, _))| at.elapsed() < METADATA_TTL);
        if let Some(position) = cache.recent.iter().position(|(key, _)| *key == tid) {
            let entry = cache.recent.remove(position).expect("cached metadata index");
            let details = entry.1.clone();
            cache.recent.push_front(entry);
            drop(cache);
            record_details_lookup(tid, "cache");
            return Ok(details);
        }
        cache.active.retain(|_, request| request.upgrade().is_some());
        if let Some(request) = cache.active.get(&tid).and_then(WeakShared::upgrade) {
            (request, "shared")
        } else {
            let request = async move {
                let metadata = fetch.await?;
                let details = (Instant::now(), Arc::new(metadata));
                let mut cache = DETAILS.lock().expect("skin metadata cache");
                cache.recent.push_front((tid, details.clone()));
                cache.recent.truncate(96);
                Ok(details)
            }.boxed().shared();
            cache.active.insert(tid, request.downgrade().expect("unpolled skin metadata request"));
            (request, "network")
        }
    };
    record_details_lookup(tid, kind);
    request.await
}

fn record_details_lookup(tid: u64, kind: &str) {
    if crate::renderer::diagnostics::perf_enabled() {
        crate::renderer::diagnostics::record_event("skin_info_lookup", serde_json::json!({
            "resource": tid, "kind": kind,
        }));
    }
}

fn little_model(kind: &str) -> Option<Model> {
    match kind {
        "steve" => Some(Model::Classic),
        "alex" => Some(Model::Slim),
        _ => None,
    }
}

fn pagination(page: u32, next: Option<&str>) -> Result<Pagination, ResourceError> {
    let Some(next) = next else { return Ok(Pagination::End); };
    let url = Url::parse(next).map_err(|_| ResourceError::InvalidResponse)?;
    let mut pages = url.query_pairs().filter(|(key, _)| key == "page");
    if url.scheme() != "https" || url.host_str() != Some("littleskin.cn") || url.port().is_some()
        || !url.username().is_empty() || url.password().is_some() || url.path() != "/skinlib/list"
        || pages.next().and_then(|(_, value)| value.parse::<u32>().ok()) != page.checked_add(1)
        || pages.next().is_some()
    {
        return Err(ResourceError::InvalidResponse);
    }
    Ok(if page >= MAX_LITTLE_PAGE { Pagination::ClientLimit } else { Pagination::More(page + 1) })
}

pub async fn search(source: Source, keyword: &str, page: u32) -> Result<SearchPage, CatalogError> {
    let keyword = keyword.trim();
    match source {
        Source::LittleSkin => {
            let mut url = little_url("/skinlib/list");
            url.query_pairs_mut()
                .append_pair("page", &page.to_string())
                .append_pair("keyword", keyword);
            let result: LittlePage = json(url).await.map_err(CatalogError::Resource)?;
            if result.current_page != page {
                return Err(CatalogError::Resource(ResourceError::InvalidResponse));
            }
            let next = pagination(page, result.next_page_url.as_deref()).map_err(CatalogError::Resource)?;
            let count = result.data.len();
            let items: Vec<_> = result
                .data
                .into_iter()
                .filter(|item| item.public && item.tid != 0 && little_model(&item.kind).is_some())
                .map(|item| Listing {
                    title: label(&item.name),
                    asset: Asset::LittleSkin(item.tid),
                    model_hint: little_model(&item.kind),
                    hd_hint: item.hd,
                    texture_hash: little_hash(item.hash),
                    uploader: optional_label(item.nickname)
                        .or_else(|| item.uploader.map(|id| id.to_string())),
                    uploaded: optional_label(item.upload_at),
                })
                .collect();
            Ok(SearchPage {
                filtered: count - items.len(),
                items,
                next,
            })
        }
        Source::Minecraft => Ok(SearchPage {
            items: vec![minecraft(keyword).await.map_err(CatalogError::Profile)?],
            next: Pagination::End,
            filtered: 0,
        }),
    }
}

#[derive(Deserialize)]
struct Profile {
    id: String,
    name: String,
    #[serde(default)]
    properties: Vec<Property>,
}

#[derive(Deserialize)]
struct Property {
    name: String,
    value: String,
}

#[derive(Deserialize)]
struct Textures {
    #[serde(rename = "profileId")]
    profile_id: String,
    textures: MinecraftTextures,
}

#[derive(Deserialize)]
struct MinecraftTextures {
    #[serde(rename = "SKIN")]
    skin: Option<MinecraftSkin>,
}

#[derive(Deserialize)]
struct MinecraftSkin {
    url: String,
    metadata: Option<MinecraftMetadata>,
}

#[derive(Deserialize)]
struct MinecraftMetadata {
    model: Option<String>,
}

fn uuid(value: &str) -> Option<String> {
    let digits: String = value.chars().filter(|&c| c != '-').collect();
    (digits.len() == 32 && digits.bytes().all(|c| c.is_ascii_hexdigit()))
        .then(|| digits.to_ascii_lowercase())
}

async fn minecraft(keyword: &str) -> Result<Listing, &'static str> {
    let id = if let Some(id) = uuid(keyword) {
        id
    } else {
        if !(1..=16).contains(&keyword.len())
            || !keyword
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err("请输入 Java 版玩家名或 UUID");
        }
        let profile: Profile = json(endpoint(&format!(
            "https://api.mojang.com/users/profiles/minecraft/{keyword}"
        ))).await.map_err(ResourceError::message)?;
        uuid(&profile.id).ok_or("玩家 UUID 无效")?
    };
    let profile: Profile = json(endpoint(&format!(
        "https://sessionserver.mojang.com/session/minecraft/profile/{id}"
    ))).await.map_err(ResourceError::message)?;
    let property = profile
        .properties
        .into_iter()
        .find(|p| p.name == "textures")
        .ok_or("此玩家没有公开皮肤")?;
    let decoded = STANDARD
        .decode(property.value)
        .map_err(|_| "皮肤资料无法识别")?;
    let details: Textures = serde_json::from_slice(&decoded).map_err(|_| "皮肤资料无法识别")?;
    if uuid(&profile.id).as_deref() != Some(&id)
        || uuid(&details.profile_id).as_deref() != Some(&id)
    {
        return Err("皮肤资料与玩家不匹配");
    }
    let skin = details.textures.skin.ok_or("此玩家没有公开自定义皮肤")?;
    let url = texture_url(&skin.url)?;
    let model = if skin.metadata.and_then(|m| m.model).as_deref() == Some("slim") {
        Model::Slim
    } else {
        Model::Classic
    };
    Ok(Listing {
        title: label(&profile.name),
        asset: Asset::Minecraft(url, model),
        model_hint: Some(model),
        hd_hint: None,
        texture_hash: None,
        uploader: None,
        uploaded: None,
    })
}

fn texture_url(raw: &str) -> Result<Url, &'static str> {
    let url = Url::parse(raw).map_err(|_| "皮肤地址无效")?;
    let hash = url.path().strip_prefix("/texture/").unwrap_or_default();
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str() != Some("textures.minecraft.net")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !(32..=64).contains(&hash.len())
        || !hash.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err("皮肤地址无效");
    }
    Ok(endpoint(&format!(
        "https://textures.minecraft.net/texture/{hash}"
    )))
}

fn optional_label(value: Option<String>) -> Option<String> {
    value
        .filter(|name| !name.trim().is_empty())
        .map(|name| label(&name))
}

fn little_hash(hash: Option<String>) -> Option<String> {
    hash.filter(|value| matches!(value.len(), 32 | 40 | 64)
        && value.bytes().all(|ch| ch.is_ascii_hexdigit()))
        .map(|value| value.to_ascii_lowercase())
}

pub(crate) struct Download {
    pub item: Listing,
    pub(crate) checked_at: Option<Instant>,
    url: Url,
}

impl Download {
    pub async fn png(&self) -> Result<Vec<u8>, ResourceError> {
        let started = Instant::now();
        let png = get(self.url.clone(), LIMIT).await?;
        crate::renderer::diagnostics::record_event("skin_download_ready",
            serde_json::json!({ "us": started.elapsed().as_micros() }));
        Ok(png)
    }

    #[cfg(test)]
    pub fn decode(self, png: Vec<u8>) -> Result<Skin, ResourceError> {
        let model = self.item.model_hint;
        from_png(self.item, model, png.into(), None)
    }
}

pub(crate) async fn prepare_download(mut item: Listing) -> Result<Download, ResourceError> {
    let (url, model, checked_at) = match item.asset {
        Asset::Minecraft(ref url, model) => (url.clone(), model, None),
        Asset::LittleSkin(id) => {
            let (checked_at, details) = little_details(id).await?;
            item.uploaded = details.uploaded.clone().or(item.uploaded);
            item.hd_hint = details.hd.or(item.hd_hint);
            item.texture_hash.clone_from(&details.hash);
            (little_url(&format!("/raw/{id}")), details.model, Some(checked_at))
        }
    };
    item.model_hint = Some(model);
    Ok(Download { item, url, checked_at })
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TextureIdentity {
    pub(crate) pixels: [u8; 32],
    raw: Option<[u8; 32]>,
    model: Model,
}

impl TextureIdentity {
    pub(crate) fn matches_download(self, hash: Option<&str>, model: Option<Model>) -> bool {
        let (Some(raw), Some(hash)) = (self.raw, hash) else {
            return false;
        };
        let mut declared = [0; 32];
        model == Some(self.model) && hex::decode_to_slice(hash, &mut declared).is_ok() && raw == declared
    }

    fn from_decoded(
        rgba: &RgbaImage, png: &[u8], declared: Option<&str>,
        model: Model, known: Option<Self>,
    ) -> Self {
        let raw = declared.and_then(|hash| {
            let mut expected = [0; 32];
            hex::decode_to_slice(hash, &mut expected).ok()?;
            (Sha256::digest(png)[..] == expected).then_some(expected)
        });
        let pixels = known.filter(|entry| raw.is_some() && entry.raw == raw && entry.model == model)
            .map_or_else(|| {
                let mut digest = Sha256::new();
                digest.update(rgba.width().to_le_bytes());
                digest.update(rgba.height().to_le_bytes());
                digest.update([match model { Model::Classic => 0, Model::Slim => 1 }]);
                digest.update(rgba.as_raw());
                digest.finalize().into()
            }, |entry| entry.pixels);
        Self { pixels, raw, model }
    }
}

pub(crate) fn from_png(
    item: Listing, model: Option<Model>, png: Arc<[u8]>, known: Option<TextureIdentity>,
) -> Result<Skin, ResourceError> {
    let started = std::time::Instant::now();
    let mut pixels = decode(&png)?;
    crate::renderer::diagnostics::record_event("skin_png_decoded",
        serde_json::json!({ "us": started.elapsed().as_micros() }));
    let hd = pixels.width() > 64 && item.hd_hint != Some(false)
        && matches!(item.asset, Asset::LittleSkin(_));
    let legacy = pixels.width() != pixels.height();
    let resolved_model = if legacy { Model::Classic }
        else { model.unwrap_or_else(|| detect_model(&pixels)) };
    let uncertain = !legacy && model.is_none() && resolved_model == Model::Classic;
    let identity = matches!(item.asset, Asset::LittleSkin(_)).then(|| {
        let started = Instant::now();
        let result = TextureIdentity::from_decoded(
            &pixels, &png, item.texture_hash.as_deref(), model.unwrap_or(resolved_model), known,
        );
        if crate::renderer::diagnostics::perf_enabled() {
            crate::renderer::diagnostics::record_event("skin_fingerprint", serde_json::json!({
                "us": started.elapsed().as_micros(), "width": pixels.width(), "height": pixels.height(),
            }));
        }
        result
    });
    if legacy {
        clear_opaque_legacy_hat(&mut pixels);
    }
    Ok(Skin {
        title: item.title,
        model: resolved_model,
        uncertain,
        hd,
        texture_hash: item.texture_hash,
        uploader: item.uploader,
        uploaded: item.uploaded,
        png,
        pixels: Arc::new(pixels),
        texture: Arc::default(),
        identity,
    })
}

fn decode(png: &[u8]) -> Result<RgbaImage, ResourceError> {
    if png.len() > LIMIT
        || png.len() < 33
        || !png.starts_with(b"\x89PNG\r\n\x1a\n")
        || &png[12..16] != b"IHDR"
    {
        return Err(ResourceError::InvalidPng);
    }
    let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
    if !(64..=1024).contains(&width)
        || !width.is_multiple_of(64)
        || (height != width && height != width / 2)
    {
        return Err(ResourceError::Unsupported);
    }
    image::load_from_memory_with_format(png, ImageFormat::Png)
        .map(|image| image.to_rgba8())
        .map_err(|_| ResourceError::InvalidPng)
}

fn clear_opaque_legacy_hat(pixels: &mut RgbaImage) {
    let center = pixels.width() / 2;
    let fully_opaque = pixels
        .enumerate_pixels()
        .filter(|(x, _, _)| *x >= center)
        .all(|(_, _, texel)| texel[3] >= 128);
    if fully_opaque {
        for (x, y, texel) in pixels.enumerate_pixels_mut() {
            if x >= center && y < center / 2 {
                texel[3] = 0;
            }
        }
    }
}

fn detect_model(pixels: &RgbaImage) -> Model {
    let scale = pixels.width() / 64;
    if pixels.height() != pixels.width() {
        return Model::Classic;
    }
    let empty = |x, y| {
        (y * scale..(y + 12) * scale)
            .all(|row| (x * scale..(x + 2) * scale).all(|col| pixels.get_pixel(col, row)[3] == 0))
    };
    if empty(54, 20) && empty(46, 52) {
        Model::Slim
    } else {
        Model::Classic
    }
}

fn label(value: &str) -> String {
    let name: String = value
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    if name.trim().is_empty() {
        "未命名皮肤".into()
    } else {
        name.trim().into()
    }
}

pub fn filename(title: &str) -> String {
    let safe: String = title
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .take(48)
        .collect();
    let trimmed = safe.trim();
    if trimmed.is_empty() {
        "Lanori-皮肤.png".into()
    } else {
        format!("Lanori-{trimmed}.png")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, codecs::png::PngEncoder};

    #[test]
    fn rate_budget_retains_server_deadline_and_escalates_without_a_header() {
        let now = Instant::now();
        let mut rate = LittleRate { cooldown: None, strikes: 0, epoch: 0, probes: 0 };
        assert_eq!(rate.limited(Some(Duration::from_secs(3)), now), Duration::from_secs(3));
        assert_eq!(rate.epoch, 1);
        assert_eq!(rate.probes, 2);
        assert_eq!(rate.limited(Some(Duration::from_secs(1)), now + Duration::from_secs(1)), Duration::from_secs(2));
        assert_eq!(rate.epoch, 1);
        let delay = rate.limited(None, now + Duration::from_secs(3));
        assert!((Duration::from_millis(3200)..Duration::from_millis(3600)).contains(&delay));
        assert_eq!(rate.epoch, 2);
        let date = (chrono::Utc::now() + chrono::Duration::seconds(9)).format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        assert!((Duration::from_secs(7)..=Duration::from_secs(9)).contains(&retry_after(&date).unwrap()));
        assert_eq!(retry_after(" 12 "), Some(Duration::from_secs(12)));
    }

    #[test]
    fn png_layout_and_filename_are_constrained() {
        let encode = |w, h| {
            let mut bytes = vec![];
            PngEncoder::new(&mut bytes)
                .write_image(
                    &vec![255; (w * h * 4) as usize],
                    w,
                    h,
                    image::ColorType::Rgba8,
                )
                .unwrap();
            bytes
        };
        assert!(decode(&encode(64, 32)).is_ok());
        assert!(decode(&encode(128, 128)).is_ok());
        assert!(decode(&encode(64, 63)).is_err());
        assert!(decode(b"broken").is_err());
        assert_eq!(filename("../CON:skin"), "Lanori-CONskin.png");
    }

    #[test]
    fn minecraft_texture_host_and_scheme_are_bound() {
        let suffix = "a".repeat(64);
        assert!(
            texture_url(&format!("http://textures.minecraft.net/texture/{suffix}"))
                .unwrap()
                .scheme()
                == "https"
        );
        assert!(
            texture_url(&format!(
                "https://textures.minecraft.net.example/texture/{suffix}"
            ))
            .is_err()
        );
    }

    #[test]
    fn content_identity_ignores_png_compression_and_respects_every_pixel_and_model() {
        use image::ImageEncoder;
        use image::codecs::png::{CompressionType, FilterType, PngEncoder};

        let patterned = RgbaImage::from_fn(64, 64, |x, y| image::Rgba([
            (x * y) as u8, (x + y) as u8, 40, 255,
        ]));
        let encode = |rgba: &RgbaImage, compress, filter| {
            let mut png = Vec::new();
            PngEncoder::new_with_quality(&mut png, compress, filter)
                .write_image(rgba.as_raw(), rgba.width(), rgba.height(), image::ColorType::Rgba8)
                .unwrap();
            png
        };
        let png = encode(&patterned, CompressionType::Fast, FilterType::NoFilter);
        let compressed = encode(&patterned, CompressionType::Best, FilterType::Paeth);
        assert_ne!(png, compressed);
        let original = TextureIdentity::from_decoded(
            &decode(&png).unwrap(), &png, Some(&hex::encode(Sha256::digest(&png))),
            Model::Classic, None,
        );
        assert!(original.raw.is_some());
        let identify = |pixels: &RgbaImage, model| {
            TextureIdentity::from_decoded(pixels, &compressed, None, model, Some(original)).pixels
        };
        assert_eq!(original.pixels, identify(&decode(&compressed).unwrap(), Model::Classic));
        assert_ne!(original.pixels, identify(&patterned, Model::Slim));

        let mut outer = patterned.clone();
        outer.get_pixel_mut(62, 62).0[3] = 254;
        assert_ne!(original.pixels, identify(&outer, Model::Classic));
        let hd = image::imageops::resize(&patterned, 128, 128, image::imageops::FilterType::Nearest);
        assert_ne!(original.pixels, identify(&hd, Model::Classic));
    }

    #[test]
    fn opaque_legacy_hat_is_cleared_only_in_preview() {
        let mut pixels = RgbaImage::from_pixel(64, 32, image::Rgba([20, 30, 40, 255]));
        clear_opaque_legacy_hat(&mut pixels);
        assert_eq!(pixels.get_pixel(40, 8)[3], 0);
        assert_eq!(pixels.get_pixel(40, 24)[3], 255);
        let mut explicit = RgbaImage::from_pixel(64, 32, image::Rgba([20, 30, 40, 255]));
        explicit.put_pixel(40, 0, image::Rgba([0; 4]));
        clear_opaque_legacy_hat(&mut explicit);
        assert_eq!(explicit.get_pixel(40, 8)[3], 255);
    }

    #[test]
    fn transparent_arm_margins_select_slim() {
        let mut image = RgbaImage::from_pixel(64, 64, image::Rgba([20, 30, 40, 255]));
        assert_eq!(detect_model(&image), Model::Classic);
        for (x, y) in [(54, 20), (46, 52)] {
            for row in y..y + 12 {
                for col in x..x + 2 {
                    image.put_pixel(col, row, image::Rgba([0; 4]));
                }
            }
        }
        assert_eq!(detect_model(&image), Model::Slim);
    }

    #[test]
    fn pagination_validates_destination_sequence_and_client_limit() {
        let url = "https://littleskin.cn/skinlib/list?page=2";
        assert_eq!(pagination(1, Some(url)), Ok(Pagination::More(2)));
        assert_eq!(pagination(2, None), Ok(Pagination::End));
        assert_eq!(pagination(3, Some(url)), Err(ResourceError::InvalidResponse));
        assert_eq!(pagination(1, Some("https://example.com/skinlib/list?page=2")), Err(ResourceError::InvalidResponse));
        assert_eq!(pagination(1, Some("https://littleskin.cn/skinlib/list?page=2&page=2")), Err(ResourceError::InvalidResponse));
        assert_eq!(pagination(1000, Some("https://littleskin.cn/skinlib/list?page=1001")), Ok(Pagination::ClientLimit));
    }

    #[tokio::test]
    async fn shared_details_survive_one_waiter_leaving_and_share_errors() {
        const TID: u64 = u64::MAX;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ready = Arc::new(tokio::sync::Notify::new());
        let mut primary = Box::pin(lookup_details(TID, {
            let attempts = attempts.clone();
            let ready = ready.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                ready.notified().await;
                Err(ResourceError::Timeout)
            }
        }));
        assert!(futures::poll!(primary.as_mut()).is_pending());
        let mut joined = Box::pin(lookup_details(TID, async {
            panic!("the second caller must reuse the pending request");
        }));
        assert!(futures::poll!(joined.as_mut()).is_pending());
        drop(primary);
        ready.notify_one();
        assert!(matches!(joined.await, Err(ResourceError::Timeout)));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn checked_details_are_reused_until_the_original_check_expires() {
        const TID: u64 = u64::MAX - 1;
        let (at, first) = lookup_details(TID, async {
            Ok(DownloadMetadata { uploaded: None, hd: Some(false), hash: None, model: Model::Classic })
        }).await.unwrap();
        let (cached_at, cached) = lookup_details(TID, async {
            panic!("a fresh check must serve both consumers");
        }).await.unwrap();
        assert_eq!(cached_at, at);
        assert!(Arc::ptr_eq(&first, &cached));

        {
            let mut cache = DETAILS.lock().unwrap();
            let entry = cache.recent.iter_mut().find(|(tid, _)| *tid == TID).unwrap();
            entry.1.0 -= METADATA_TTL;
        }

        let (new_at, new) = lookup_details(TID, async {
            Ok(DownloadMetadata { uploaded: None, hd: Some(true), hash: None, model: Model::Slim })
        }).await.unwrap();
        assert!(new_at >= at);
        assert!(!Arc::ptr_eq(&first, &new));
        assert_eq!(new.model, Model::Slim);
    }

    #[tokio::test]
    async fn skin_http_errors_are_classified_and_later_responses_recover() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/skin", server.local_addr().unwrap())).unwrap();
        let cases = [
            ("408 Request Timeout", ResourceError::Timeout),
            ("429 Too Many Requests", ResourceError::RateLimited),
            ("503 Service Unavailable", ResourceError::Unavailable),
            ("404 Not Found", ResourceError::Missing),
        ];
        let worker = tokio::spawn(async move {
            for status in cases.map(|(status, _)| status).into_iter().chain(["200 OK"]) {
                let (mut socket, _) = server.accept().await.unwrap();
                let mut request = [0; 4096];
                assert!(socket.read(&mut request).await.unwrap() > 0);
                let response = format!("HTTP/1.1 {status}\r\nRetry-After: 3\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{{}}");
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        for (_, error) in cases {
            assert_eq!(get(url.clone(), 128).await, Err(error));
        }
        assert_eq!(get(url, 128).await.unwrap(), b"{}");
        worker.await.unwrap();
        assert_eq!(retry_after("3"), Some(Duration::from_secs(3)));
        assert_eq!(little_model("cape"), None);
    }

    #[tokio::test]
    #[ignore = "queries public skin sources"]
    async fn public_sources_supply_decodable_png() {
        async fn load(item: Listing) -> Result<Skin, ResourceError> {
            let download = prepare_download(item).await?;
            let png = download.png().await?;
            download.decode(png)
        }
        let mc = search(Source::Minecraft, "Notch", 1).await
            .unwrap().items.pop().unwrap();
        assert!(!load(mc).await.unwrap().png.is_empty());
        let list = search(Source::LittleSkin, "Steve", 1).await.unwrap();
        for item in list.items.into_iter().take(4) {
            if load(item).await.is_ok() {
                return;
            }
        }
        panic!("public search returned no decodable skin");
    }
}
