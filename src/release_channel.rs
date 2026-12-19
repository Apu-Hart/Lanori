use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use reqwest::{Client, Url};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

#[cfg(windows)]
pub mod install;

const MAX_FEED: usize = 256 * 1024;
const MAX_BINARY: u64 = 160 * 1024 * 1024;
pub const VERSION: &str = env!("TERRACOTTA_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i64)]
pub enum Policy {
    #[default]
    All,
    Important,
    Off,
}

impl Policy {
    pub fn from_sql(value: i64) -> Self {
        match value {
            1 => Self::Important,
            2 => Self::Off,
            _ => Self::All,
        }
    }

    pub fn permits(self, level: Level) -> bool {
        self == Self::All || self == Self::Important && level != Level::Normal
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Normal,
    Important,
    Security,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 4]);

impl Version {
    pub fn parse(value: &str) -> Option<Self> {
        let number = |part: &str| {
            (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                .then(|| part.parse::<u32>().ok()).flatten()
        };
        let (base, fix) = match value.split_once("-fix") {
            Some((base, fix)) => (base, number(fix)?),
            None => (value, 0),
        };
        let mut parts = base.split('.');
        let version = [
            number(parts.next()?)?,
            number(parts.next()?)?,
            number(parts.next()?)?,
            fix,
        ];
        parts.next().is_none().then_some(Self(version))
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Update {
    pub version: String,
    pub level: Level,
    pub platform: String,
    pub min_windows_build: u32,
    pub notes: String,
    pub download: String,
    pub mirror: Option<String>,
    pub size: u64,
    pub sha256: String,
    pub published_at: u64,
}

#[derive(Clone, Debug)]
pub struct Offered {
    pub update: Update,
    pub signed: Vec<u8>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Announcement {
    pub id: String,
    #[serde(default)]
    pub revision: u32,
    pub title: String,
    pub body: String,
    pub level: Level,
    pub starts_at: u64,
    pub expires_at: u64,
    pub min_version: Option<String>,
    pub max_version: Option<String>,
}

impl Announcement {
    pub fn receipt_key(&self) -> String {
        if self.revision == 0 {
            self.id.clone()
        } else {
            format!("{}:{}", self.id, self.revision)
        }
    }

    fn applies(&self, current: Version, now: u64) -> bool {
        let within = |bound: &Option<String>, lower| {
            bound.as_ref().is_none_or(|bound| {
                Version::parse(bound)
                    .is_some_and(|v| if lower { current >= v } else { current <= v })
            })
        };
        !self.id.is_empty()
            && self.id.len() <= 96
            && self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && valid_text(&self.title, 250)
            && valid_text(&self.body, 36_000)
            && (self.starts_at..self.expires_at).contains(&now)
            && within(&self.min_version, true)
            && within(&self.max_version, false)
    }
}

fn valid_text(value: &str, limit: usize) -> bool {
    !value.trim().is_empty()
        && value.len() <= limit
        && value
            .chars()
            .all(|c| !c.is_control() || "\n\t\r".contains(c))
}

#[derive(Clone, Debug)]
pub struct Channel {
    root: Option<Url>,
    downloads: Option<Url>,
    announcements: Option<Url>,
    github_announcements: Option<Url>,
    github: Option<GitHub>,
    key: VerifyingKey,
    client: Client,
}

#[derive(Clone, Debug)]
struct GitHub {
    latest: Url,
    assets: Url,
    announcement_feed: Url,
}

// The 0.4.8 updater checks the exact GitHub filename before fetching the bridge.
fn installer_name(version: &str) -> String {
    let brand = if matches!(version, "0.4.8" | "0.4.9") { "TerraLink" } else { "Lanori" };
    format!("{brand}-{version}-win-x64.exe")
}

impl GitHub {
    fn new(repository: &str) -> Result<Self, String> {
        let Some((owner, name)) = repository.split_once('/') else {
            return Err("GitHub 仓库格式无效".into());
        };
        if [owner, name].iter().any(|part| {
            part.is_empty() || matches!(*part, "." | "..") || !part.bytes().all(|b| {
                b.is_ascii_alphanumeric() || b"._-".contains(&b)
            })
        }) {
            return Err("GitHub 仓库格式无效".into());
        }
        Ok(Self {
            latest: Url::parse(&format!("https://api.github.com/repos/{repository}/releases/latest"))
                .map_err(|_| "GitHub 版本地址无效")?,
            assets: Url::parse(&format!("https://github.com/{repository}/releases/download/"))
                .map_err(|_| "GitHub 文件地址无效")?,
            announcement_feed: Url::parse(&format!(
                "https://api.github.com/repos/{repository}/contents/announcements.json?ref=terralink-feeds"
            )).map_err(|_| "GitHub 公告地址无效")?,
        })
    }
}

#[derive(Clone)]
struct GitHubMetadata {
    url: Url,
    etag: reqwest::header::HeaderValue,
    body: Vec<u8>,
}

static GITHUB_METADATA: parking_lot::Mutex<Option<GitHubMetadata>> = parking_lot::Mutex::new(None);

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<GitHubAsset>,
    body: Option<String>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    state: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    payload: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Feed {
    Update {
        schema: u8,
        update: Option<Update>,
    },
    Announcements {
        schema: u8,
        announcements: Vec<Announcement>,
    },
}

impl Channel {
    pub fn configured() -> Result<Option<Self>, String> {
        #[cfg(feature = "ui-acceptance")]
        if crate::paths::active_data_dir_override().is_some()
            && let (Ok(root), Ok(key)) = (
                std::env::var("TL_TEST_RELEASE_ORIGIN"),
                std::env::var("TL_TEST_RELEASE_KEY"),
            )
        {
            return Self::new(Some(&root), Some(&root), Some(&root), &key, true).map(Some);
        }
        let Some(key) = option_env!("TERRALINK_RELEASE_PUBLIC_KEY").filter(|key| !key.is_empty()) else {
            return Ok(None);
        };
        let present = |value: &&str| !value.is_empty();
        let root = option_env!("TERRALINK_RELEASE_ORIGIN").filter(present);
        let announcements = option_env!("TERRALINK_ANNOUNCEMENT_ORIGIN").filter(present).or(root);
        let github = option_env!("TERRALINK_GITHUB_REPOSITORY").filter(present);
        if root.is_none() && announcements.is_none() && github.is_none() {
            return Ok(None);
        }
        let mut channel = Self::new(root,
            option_env!("TERRALINK_DOWNLOAD_ORIGIN").filter(present).or(root),
            announcements, key, false)?;
        channel.github = github.map(GitHub::new).transpose()?;
        if option_env!("TERRALINK_GITHUB_ANNOUNCEMENTS") == Some("true") {
            channel.github_announcements = channel.github.as_ref().map(|github| github.announcement_feed.clone());
        }
        Ok(Some(channel))
    }

    fn new(
        root: Option<&str>, downloads: Option<&str>, announcements: Option<&str>, key: &str, local: bool,
    ) -> Result<Self, String> {
        let url = |raw: &str| {
            let u = Url::parse(raw).map_err(|_| "发布源地址无效")?;
            let allowed = if local {
                u.scheme() == "http" && u.host_str() == Some("127.0.0.1")
            } else {
                u.scheme() == "https" && u.host_str().is_some()
            };
            if !allowed || !plain_url(&u) || u.query().is_some() || !u.path().ends_with('/') {
                return Err("发布源地址不符合要求");
            }
            Ok(u)
        };
        let key = VerifyingKey::from_bytes(&decode_hex(key)?).map_err(|_| "发布公钥无效")?;
        let mut client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(600))
            .user_agent("Lanori-Release");
        if local {
            client = client.no_proxy();
        }
        let client = client.build().map_err(|e| e.to_string())?;
        Ok(Self {
            root: root.map(url).transpose()?,
            downloads: downloads.map(url).transpose()?,
            announcements: announcements.map(url).transpose()?,
            github_announcements: None,
            github: None,
            key,
            client,
        })
    }

    fn verify<T: DeserializeOwned>(&self, raw: &[u8]) -> Result<T, String> {
        if raw.len() > MAX_FEED {
            return Err("发布清单超出大小限制".into());
        }
        let envelope: Envelope = serde_json::from_slice(raw).map_err(|_| "发布清单格式无效")?;
        let payload = STANDARD
            .decode(envelope.payload)
            .map_err(|_| "签名内容编码无效")?;
        let signature = Signature::from_bytes(&decode_hex(&envelope.signature)?);
        self.key
            .verify_strict(&payload, &signature)
            .map_err(|_| "发布清单签名未通过")?;
        serde_json::from_slice(&payload).map_err(|_| "已签名清单内容无效".into())
    }

    async fn request(&self, url: Url, github_asset: bool) -> Result<Vec<u8>, String> {
        tokio::time::timeout(Duration::from_secs(15), async {
            feed_bytes(self.response(url, github_asset).await?).await
        })
        .await
        .map_err(|_| "发布接口请求超时")?
    }

    async fn response(&self, url: Url, github_asset: bool) -> Result<reqwest::Response, String> {
        let get = |url: Url| {
            let announcement_api = url.host_str() == Some("api.github.com")
                && url.path().ends_with("/contents/announcements.json");
            let mut request = self.client.get(url).header("Accept-Encoding", "identity");
            if announcement_api {
                request = request.header("Accept", "application/vnd.github.raw+json")
                    .header("Cache-Control", "no-cache");
            }
            request.send()
        };
        let mut response = get(url).await.map_err(|error| network_error(&error))?;
        // Allow one redirect to GitHub's official asset host, keep all other sources direct
        if github_asset && matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            let redirect = response.headers().get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| Url::parse(value).ok())
                .filter(|url| {
                    url.scheme() == "https" && url.port_or_known_default() == Some(443)
                        && plain_url(url)
                        && matches!(url.host_str(), Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com"))
                })
                .ok_or("GitHub 资产跳转地址无效")?;
            response = get(redirect).await.map_err(|error| format!("GitHub 资产：{}", network_error(&error)))?;
        }
        if !response.status().is_success() {
            return Err(format!("发布接口返回 HTTP {}", response.status().as_u16()));
        }
        Ok(response)
    }

    pub async fn latest(&self) -> Result<Option<Offered>, String> {
        if let Some(github) = &self.github {
            match self.latest_github(github).await {
                Ok(offer) => return Ok(offer),
                Err(error) if self.root.is_none() => return Err(error),
                Err(error) => crate::logging!("release", @WARN "GitHub release request failed: {}", diagnostic_code(&error)),
            }
        }
        let root = self.root.as_ref().ok_or("尚未配置正式更新源")?;
        let url = root.join("update.json").map_err(|_| "更新接口地址无效")?;
        let result = async { self.offer(self.request(url, false).await?) }.await;
        if self.github.is_some() {
            match &result {
                Ok(_) => crate::logging!("release", "Update mirror succeeded"),
                Err(error) => crate::logging!("release", @WARN "Mirror update request failed: {}", diagnostic_code(error)),
            }
        }
        result
    }

    async fn github_metadata(&self, url: &Url) -> Result<(Vec<u8>, Option<reqwest::header::HeaderValue>), String> {
        use reqwest::header::{ETAG, IF_NONE_MATCH};

        let cached = GITHUB_METADATA.lock().clone().filter(|cache| cache.url == *url);
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut request = self.client.get(url.clone())
                .header("Accept-Encoding", "identity")
                .header("Cache-Control", "no-cache");
            if let Some(cache) = &cached {
                request = request.header(IF_NONE_MATCH, cache.etag.clone());
            }
            let response = request.send().await.map_err(|error| network_error(&error))?;
            let status = response.status();
            if status == reqwest::StatusCode::NOT_MODIFIED {
                return cached.map(|cache| (cache.body, Some(cache.etag)))
                    .ok_or_else(|| "GitHub 返回了无缓存的版本响应".into());
            }
            if !status.is_success() {
                return Err(format!("GitHub 版本接口返回 HTTP {status}"));
            }
            let etag = response.headers().get(ETAG).cloned();
            let body = feed_bytes(response).await?;
            Ok((body, etag))
        }).await.map_err(|_| "GitHub 版本接口请求超时")?
    }

    async fn latest_github(&self, github: &GitHub) -> Result<Option<Offered>, String> {
        let (api, etag) = self.github_metadata(&github.latest).await?;
        let release: GitHubRelease = serde_json::from_slice(&api).map_err(|_| "GitHub 版本格式无效")?;
        let tag_version = release.tag_name.strip_prefix('v').unwrap_or(&release.tag_name);
        if release.draft || release.prerelease || Version::parse(tag_version).is_none() {
            return Err("GitHub 未返回可用的正式版本".into());
        }
        let signed = if let Some(asset) = release.assets.iter()
            .find(|asset| asset.name == "update.json" && asset.state == "uploaded")
        {
            let expected = github.assets.join(&format!("{}/update.json", release.tag_name))
                .map_err(|_| "GitHub 清单地址无效")?;
            if asset.browser_download_url != expected.as_str() {
                return Err("GitHub 清单地址与正式发行不符".into());
            }
            self.request(expected, true).await?
        } else {
            let signed = release.body.as_deref()
                .and_then(|body| body.trim_end().rsplit_once("\n<!-- terralink-update-v1\n"))
                .and_then(|(_, block)| block.strip_suffix("\n-->"))
                .ok_or("GitHub 发行缺少签名清单")?;
            signed.as_bytes().to_vec()
        };
        let offer = self.offer_for(signed, Some(tag_version))?;
        if let Some(offer) = &offer {
            let filename = installer_name(&offer.update.version);
            let expected = github.assets.join(&format!("{}/{filename}", release.tag_name))
                .map_err(|_| "GitHub 下载地址无效")?;
            let uploaded = release.assets.iter().any(|asset| asset.name == filename
                && asset.browser_download_url == expected.as_str()
                && asset.state == "uploaded" && asset.size == offer.update.size);
            if !uploaded || offer.update.download != expected.as_str() {
                return Err("GitHub 发行缺少清单对应的 Windows x64 文件".into());
            }
        }
        *GITHUB_METADATA.lock() = etag.map(|etag| GitHubMetadata { url: github.latest.clone(), etag, body: api });
        Ok(offer)
    }

    pub fn offer(&self, signed: Vec<u8>) -> Result<Option<Offered>, String> {
        self.offer_for(signed, None)
    }

    fn offer_for(&self, signed: Vec<u8>, expected: Option<&str>) -> Result<Option<Offered>, String> {
        let Feed::Update { schema: 1, update } = self.verify(&signed)? else {
            return Err("更新清单类型或版本无效".into());
        };
        let Some(update) = update else {
            return Ok(None);
        };
        if expected.is_some_and(|version| version != update.version) {
            return Err("GitHub 版本与签名清单不符".into());
        }
        let current = Version::parse(VERSION).ok_or("本机版本格式无效")?;
        let version = Version::parse(&update.version).ok_or("更新版本格式无效")?;
        if version <= current {
            return Ok(None);
        }
        self.validate(&update)?;
        Ok(Some(Offered { update, signed }))
    }

    pub fn installed_offer(&self, signed: &[u8]) -> Result<Update, String> {
        let Feed::Update {
            schema: 1,
            update: Some(update),
        } = self.verify(signed)?
        else {
            return Err("更新交接清单无效".into());
        };
        if update.version != VERSION {
            return Err("更新目标与当前程序版本不符".into());
        }
        self.validate(&update)?;
        Ok(update)
    }

    fn validate(&self, update: &Update) -> Result<(), String> {
        if !cfg!(all(windows, target_arch = "x86_64"))
            || update.platform != "windows-x64"
            || update.min_windows_build > windows_build()
        {
            return Err("此更新与当前系统不兼容".into());
        }
        if update.size == 0
            || update.size > MAX_BINARY
            || !valid_text(&update.notes, 64_000)
            || update.published_at == 0
            || update.published_at > crate::session::now_unix_secs() + 300
        {
            return Err("更新清单字段无效".into());
        }
        let _ = decode_hex::<32>(&update.sha256)?;
        self.download_url(update)?;
        if let Some(mirror) = &update.mirror
            && self.downloads.is_some()
        {
            self.signed_mirror_url(update, mirror)?;
        }
        Ok(())
    }

    fn mirror_url(&self, raw: &str) -> Result<Url, String> {
        let origin = self.downloads.as_ref().ok_or("尚未配置备用下载源")?;
        let url = Url::parse(raw).map_err(|_| "下载地址无效")?;
        if !plain_url(&url)
            || url.query().is_some()
            || url.origin() != origin.origin()
            || !url.path().starts_with(origin.path())
        {
            return Err("下载地址超出已授权范围".into());
        }
        Ok(url)
    }

    fn signed_mirror_url(&self, update: &Update, raw: &str) -> Result<Url, String> {
        const LEGACY: &str = "https://terralink-distribution.yunye-update.workers.dev/releases/";
        const CURRENT: &str = "https://wihe.dpdns.org/releases/";
        if matches!(update.version.as_str(), "0.4.8" | "0.4.9")
            && self.downloads.as_ref().is_some_and(|origin| origin.as_str() == CURRENT)
        {
            let version = &update.version;
            let path = format!("{version}/{}", installer_name(version));
            // The bridge manifest must retain the old URL for v0.4.8.
            if raw.strip_prefix(LEGACY) == Some(path.as_str()) {
                return self.mirror_url(&format!("{CURRENT}{path}"));
            }
        }
        self.mirror_url(raw)
    }

    fn download_url(&self, update: &Update) -> Result<(Url, bool), String> {
        if let Some(github) = &self.github {
            let tag = format!("{}/{}", update.version, installer_name(&update.version));
            let tagged = format!("v{tag}");
            for name in [tag, tagged] {
                let expected = github.assets.join(&name).map_err(|_| "GitHub 下载地址无效")?;
                if expected.as_str() == update.download {
                    return Ok((expected, true));
                }
            }
        }
        self.mirror_url(&update.download).map(|url| (url, false))
    }

    pub async fn announcements(&self) -> Result<Vec<Announcement>, String> {
        if let Some(origin) = &self.announcements {
            let url = origin.join("announcements.json").map_err(|_| "公告接口地址无效")?;
            match self.fetch_announcements(url, "primary").await {
                Ok(announcements) => return Ok(announcements),
                Err(error) if self.github_announcements.is_none() => return Err(error),
                Err(error) => crate::logging!("release", @WARN "Primary announcement request failed: {}", diagnostic_code(&error)),
            }
        }
        match &self.github_announcements {
            Some(url) => {
                let result = self.fetch_announcements(url.clone(), "github").await;
                if self.announcements.is_some() && result.is_ok() {
                    crate::logging!("release", "Announcement mirror succeeded");
                }
                result
            }
            None => Ok(Vec::new()),
        }
    }

    async fn fetch_announcements(&self, url: Url, source: &'static str) -> Result<Vec<Announcement>, String> {
        use crate::renderer::diagnostics::record_event;
        let started = std::time::Instant::now();
        crate::logging!("release", @DEBUG "Announcement request started");
        record_event("announcement_request", serde_json::json!({ "source": source }));
        let response = self.request(url, false).await;
        record_event("announcement_response", serde_json::json!({
            "source": source, "elapsed_ms": started.elapsed().as_secs_f64() * 1000.0,
            "ok": response.is_ok(),
        }));
        let signed = response?;
        crate::logging!("release", @DEBUG "Announcement response received in {} ms", started.elapsed().as_millis());
        let verification = self.verify(&signed);
        record_event("announcement_verification", serde_json::json!({
            "source": source, "elapsed_ms": started.elapsed().as_secs_f64() * 1000.0,
            "ok": verification.is_ok(),
        }));
        let Feed::Announcements {
            schema: 1,
            announcements,
        } = verification?
        else {
            return Err("公告清单类型或版本无效".into());
        };
        crate::logging!("release", @DEBUG "Announcement signature verified in {} ms", started.elapsed().as_millis());
        if announcements.len() > 64 {
            return Err("公告数量超出限制".into());
        }
        let now = crate::session::now_unix_secs();
        let current = Version::parse(VERSION).ok_or("本机版本格式无效")?;
        let mut seen = std::collections::HashSet::new();
        Ok(announcements
            .into_iter()
            .filter(|entry| entry.applies(current, now) && seen.insert(entry.id.clone()))
            .collect())
    }

    pub async fn download(
        &self,
        update: &Update,
        path: &Path,
        progress: &AtomicU64,
    ) -> Result<(), String> {
        let (url, github_asset) = self.download_url(update)?;
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(io_error)?;
        let result = self.download_from(update, url, github_asset, file.try_clone().map_err(io_error)?, progress).await;
        let Some(mirror) = update.mirror.as_deref().filter(|_| result.is_err() && self.downloads.is_some()) else {
            return result;
        };
        crate::logging!("Release", @WARN "Primary download failed; trying the signed mirror");
        progress.store(0, Ordering::Relaxed);
        file.set_len(0).map_err(io_error)?;
        file.seek(SeekFrom::Start(0)).map_err(io_error)?;
        let result = self.download_from(update, self.signed_mirror_url(update, mirror)?, false, file, progress).await;
        match &result {
            Ok(()) => crate::logging!("release", "Download mirror succeeded"),
            Err(error) => crate::logging!("release", @WARN "Mirror download failed: {}", diagnostic_code(error)),
        }
        result
    }

    async fn download_from(
        &self,
        update: &Update,
        url: Url,
        github_asset: bool,
        mut file: std::fs::File,
        progress: &AtomicU64,
    ) -> Result<(), String> {
        let mut response = self.response(url, github_asset).await?;
        if response.content_length().is_some_and(|n| n != update.size) {
            return Err("更新下载长度不符".into());
        }
        let mut data = Vec::with_capacity(512 * 1024);
        let mut digest = Sha256::new();
        let mut written = 0;
        while let Some(chunk) = tokio::time::timeout(Duration::from_secs(20), response.chunk())
            .await
            .map_err(|_| "更新下载等待超时")?
            .map_err(|_| "更新下载中断")?
        {
            written += chunk.len() as u64;
            if written > update.size {
                return Err("更新下载长度不符".into());
            }
            digest.update(&chunk);
            data.extend_from_slice(&chunk);
            if data.len() >= 512 * 1024 {
                (file, data) = write_chunk(file, data).await?;
            }
            progress.store(written, Ordering::Relaxed);
        }
        if written != update.size || digest.finalize()[..] != decode_hex::<32>(&update.sha256)? {
            return Err("更新长度或 SHA-256 不匹配".into());
        }
        let (file, _) = write_chunk(file, data).await?;
        tokio::task::spawn_blocking(move || file.sync_all())
            .await
            .map_err(|e| e.to_string())?
            .map_err(io_error)
    }
}

fn network_error(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        return "发布接口连接超时";
    }
    let mut cause = std::error::Error::source(error);
    while let Some(current) = cause {
        if let Some(error) = current.downcast_ref::<rustls::Error>() {
            return if matches!(error, rustls::Error::InvalidCertificate(_)) {
                "发布接口 HTTPS 证书校验失败"
            } else { "发布接口 TLS 握手失败" };
        }
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            if matches!(io.raw_os_error(), Some(11001..=11004)) {
                return "发布接口 DNS 解析失败";
            }
            if matches!(io.kind(), std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::NetworkUnreachable | std::io::ErrorKind::HostUnreachable)
            {
                return "发布接口 TCP 连接失败";
            }
            if matches!(io.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::UnexpectedEof) {
                return "发布接口连接中途关闭";
            }
        }
        cause = current.source();
    }
    if error.is_connect() { "发布接口无法连接" } else { "发布接口传输失败" }
}

pub(crate) fn diagnostic_code(error: &str) -> String {
    let status = error.strip_prefix("发布接口返回 HTTP ")
        .or_else(|| error.strip_prefix("GitHub 版本接口返回 HTTP "))
        .and_then(|rest| rest.get(..3)).filter(|code| code.bytes().all(|byte| byte.is_ascii_digit()));
    if let Some(status) = status {
        return format!("http_status={status}");
    }
    let code = if error.contains("超时") {
        "timeout"
    } else if error.contains("DNS 解析失败") {
        "dns"
    } else if error.contains("TCP 连接失败") {
        "tcp_connect"
    } else if error.contains("HTTPS 证书校验失败") {
        "tls_certificate"
    } else if error.contains("TLS 握手失败") {
        "tls_handshake"
    } else if error.contains("签名未通过") {
        "ed25519_signature"
    } else if error.contains("SHA-256") || error.contains("哈希") {
        "sha256_mismatch"
    } else if error.contains("格式") || error.contains("清单类型") || error.contains("清单超出") {
        "response_format"
    } else if error.contains("回滚") || error.contains("已恢复旧版") {
        "rollback"
    } else if error.contains("安装") {
        "install"
    } else if error.contains("下载") {
        "download"
    } else { "connection" };
    code.into()
}

async fn feed_bytes(mut response: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "发布清单未能读取")? {
        if bytes.len() + chunk.len() > MAX_FEED {
            return Err("发布清单超出大小限制".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn write_chunk(
    mut file: std::fs::File,
    mut data: Vec<u8>,
) -> Result<(std::fs::File, Vec<u8>), String> {
    tokio::task::spawn_blocking(move || {
        file.write_all(&data).map_err(io_error)?;
        data.clear();
        Ok((file, data))
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn verify_file(path: &Path, update: &Update) -> Result<(), String> {
    let mut file = std::fs::File::open(path).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.len() != update.size {
        return Err("更新文件长度不符".into());
    }
    let mut digest = Sha256::new();
    let mut buffer = [0; 65536];
    let mut size = 0;
    loop {
        let n = file.read(&mut buffer).map_err(io_error)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > update.size {
            return Err("更新文件长度不符".into());
        }
        digest.update(&buffer[..n]);
    }
    if size != update.size || digest.finalize()[..] != decode_hex::<32>(&update.sha256)? {
        return Err("更新文件 SHA-256 不符".into());
    }
    Ok(())
}

fn plain_url(url: &Url) -> bool {
    url.username().is_empty() && url.password().is_none() && url.fragment().is_none()
}

fn decode_hex<const N: usize>(text: &str) -> Result<[u8; N], String> {
    let mut value = [0; N];
    hex::decode_to_slice(text, &mut value).map_err(|_| "发布数据的十六进制字段无效")?;
    Ok(value)
}

pub fn io_error(error: io::Error) -> String {
    error.to_string()
}

#[cfg(windows)]
fn windows_build() -> u32 {
    use winapi::um::winnt::OSVERSIONINFOW;
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OSVERSIONINFOW) -> i32;
    }
    // SAFETY: `RtlGetVersion` expects a writable version struct with `dwOSVersionInfoSize` initialized
    unsafe {
        let mut info: OSVERSIONINFOW = std::mem::zeroed();
        info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
        if RtlGetVersion(&mut info) == 0 {
            info.dwBuildNumber
        } else {
            0
        }
    }
}

#[cfg(not(windows))]
fn windows_build() -> u32 {
    0
}

#[cfg(test)]
mod announcement_tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpListener, task::JoinHandle};

    #[test]
    fn brand_transition_checks_exact_signed_installer_urls() {
        let key = SigningKey::from_bytes(&[42; 32]);
        let public = hex::encode(key.verifying_key().as_bytes());
        let mut channel = Channel::new(None, Some("https://wihe.dpdns.org/releases/"), None, &public, false).unwrap();
        channel.github = Some(GitHub::new("Apu-Hart/TerraLink").unwrap());
        let sign = |version: &str, name: &str, host: &str| {
            let payload = serde_json::to_vec(&json!({
                "schema": 1, "kind": "update",
                "update": {
                    "version": version, "level": "normal", "platform": "windows-x64",
                    "min_windows_build": 1, "notes": "fixture", "size": 1024,
                    "sha256": "aa".repeat(32), "published_at": crate::session::now_unix_secs(),
                    "download": format!("https://{host}/Apu-Hart/TerraLink/releases/download/v{version}/{name}"),
                    "mirror": format!("https://{}/{version}/{name}", if version == "0.4.10" {
                        "wihe.dpdns.org/releases"
                    } else { "terralink-distribution.yunye-update.workers.dev/releases" })
                }
            })).unwrap();
            serde_json::to_vec(&json!({"payload": STANDARD.encode(&payload),
                "signature": hex::encode(key.sign(&payload).to_bytes())})).unwrap()
        };
        let previous = sign("0.4.8", "TerraLink-0.4.8-win-x64.exe", "github.com");
        assert!(channel.installed_offer(&previous).is_ok());
        assert!(channel.offer(previous).unwrap().is_none());
        for (version, brand) in [("0.4.9", "TerraLink"), ("0.4.10", "Lanori")] {
            let name = format!("{brand}-{version}-win-x64.exe");
            let offer = channel.offer(sign(version, &name, "github.com")).unwrap().unwrap();
            let update = offer.update;
            assert_eq!(channel.signed_mirror_url(&update, update.mirror.as_ref().unwrap()).unwrap().as_str(),
                format!("https://wihe.dpdns.org/releases/{version}/{name}"));
            assert!(channel.offer(sign(version, &name, "example.org")).is_err());
            assert!(channel.offer(sign(version, "unexpected.exe", "github.com")).is_err());
        }
        assert!(channel.offer(sign("0.4.10", "TerraLink-0.4.10-win-x64.exe", "github.com")).is_err());
    }

    async fn serve_notice(status: u16, body: Vec<u8>) -> (Url, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert_ne!(socket.read(&mut request).await.unwrap(), 0);
            let header = format!("HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
        });
        (origin, task)
    }

    fn signed_notice(key: &SigningKey, present: bool) -> Vec<u8> {
        let now = crate::session::now_unix_secs();
        let mut notices = Vec::new();
        if present {
            notices.push(json!({
                "id": "fixture", "revision": 1, "title": "Announcement", "body": "Verified feed",
                "level": "normal", "starts_at": now - 1, "expires_at": now + 60,
            }));
        }
        let payload = serde_json::to_vec(&json!({
            "schema": 1, "kind": "announcements", "announcements": notices,
        })).unwrap();
        serde_json::to_vec(&json!({
            "payload": STANDARD.encode(&payload), "signature": hex::encode(key.sign(&payload).to_bytes()),
        })).unwrap()
    }

    #[tokio::test]
    async fn announcement_fallback_validates_each_source_and_stops_on_success() {
        let key = SigningKey::from_bytes(&[42; 32]);
        let public = hex::encode(key.verifying_key().as_bytes());
        let valid = signed_notice(&key, true);
        let invalid = signed_notice(&SigningKey::from_bytes(&[17; 32]), true);

        for (status, body) in [(503, Vec::new()), (200, invalid.clone())] {
            let (primary, primary_task) = serve_notice(status, body).await;
            let (mirror, mirror_task) = serve_notice(200, valid.clone()).await;
            let mut channel = Channel::new(None, None, Some(primary.as_str()), &public, true).unwrap();
            channel.github_announcements = Some(mirror.join("announcements.json").unwrap());
            assert_eq!(channel.announcements().await.unwrap()[0].id, "fixture");
            primary_task.await.unwrap();
            mirror_task.await.unwrap();
        }

        let (primary, primary_task) = serve_notice(200, signed_notice(&key, false)).await;
        let (unused, unused_task) = serve_notice(200, valid).await;
        let mut channel = Channel::new(None, None, Some(primary.as_str()), &public, true).unwrap();
        channel.github_announcements = Some(unused.join("announcements.json").unwrap());
        assert!(channel.announcements().await.unwrap().is_empty());
        primary_task.await.unwrap();
        assert!(!unused_task.is_finished());
        unused_task.abort();

        let (primary, primary_task) = serve_notice(503, Vec::new()).await;
        let (mirror, mirror_task) = serve_notice(200, invalid).await;
        channel.announcements = Some(primary);
        channel.github_announcements = Some(mirror.join("announcements.json").unwrap());
        assert!(channel.announcements().await.unwrap_err().contains("签名未通过"));
        primary_task.await.unwrap();
        mirror_task.await.unwrap();
    }
}
