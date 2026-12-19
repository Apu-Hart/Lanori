use std::collections::{HashMap, HashSet, VecDeque};
use std::cell::Cell;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use iced::widget::{
    Space, button, column, container, image, keyed_column, row, scrollable, stack, text, text_input,
};
use iced::advanced::text::{self as paragraph, Paragraph as _, Renderer as _};
use iced::advanced::{Layout, Widget, layout, renderer, widget::{Tree, tree}};
use iced::alignment;
use iced::{Alignment, Border, Color, Element, Length, Pixels, Point, Rectangle, Renderer, Size, Task, Theme, mouse};
use unicode_segmentation::UnicodeSegmentation;
use iced::futures::SinkExt;
use rand_chacha::ChaCha8Rng;
use rand_core::{RngCore, SeedableRng};
use tokio::sync::Semaphore;

use crate::platform::skin_files;
use crate::renderer::skin;
use crate::skins::{self, Asset, CatalogError, Listing, MaterialOrigin, Model, Pagination, ResourceError, SearchPage, Skin, Source, TextureIdentity};

use super::icons::{IconKind, button_icon, icon_canvas};
use super::theme::{
    TAB_INDICATOR_DURATION, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, glass_input_style, primary_button_style, tab_indicator,
    glass_button_style, icon_button_style, skin_row_button_style, WARNING,
};
use super::toast::{ToastKind, ToastQueue};
use super::{Message, dialog, motion};

mod dedup;
use dedup::{Fingerprint, Textures};

const ROW_HEIGHT: f32 = 52.0;
const OVERSCAN: usize = 3;
const THUMB_LIMIT: usize = 96;
const ORIGINAL_LIMIT: usize = 96;
const ORIGINAL_BUDGET: usize = 8 * 1024 * 1024;
const INACTIVE_CACHE_LIMIT: usize = 24;
const INACTIVE_ORIGINAL_BUDGET: usize = 2 * 1024 * 1024;
const SESSION_TEXTURE_LIMIT: usize = 20_000;
const STAGING_BUDGET: Duration = Duration::from_secs(5);
const SLIDE_DURATION: Duration = Duration::from_millis(220);
const TEXTURE_FADE: Duration = Duration::from_millis(140);
const LITTLE_SEARCH_DEBOUNCE_MS: u64 = 240;
const MINECRAFT_SEARCH_DEBOUNCE_MS: u64 = 450;
const THUMB_JOBS: usize = 3;
const ORIGIN_JOBS: usize = 4;
const VISIBLE_ORIGIN_JOBS: usize = 2;
const ORIGIN_LIMIT: usize = 144;
const ORIGIN_BADGE_WIDTH: f32 = 76.0;
const EMPTY_PAGE_BUDGET: u8 = 3;
const AUTO_RETRIES: u8 = 3;
const THUMB_FAILURE_LIMIT: usize = 192;
const NEGATIVE_TTL: Duration = Duration::from_secs(600);
static THUMB_SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let limit = THUMB_JOBS;
    #[cfg(feature = "ui-acceptance")]
    let limit = if super::acceptance::scroll_fixture_enabled() { test_thumb_slots() } else { limit };
    Arc::new(Semaphore::new(limit))
});

#[cfg(feature = "ui-acceptance")]
fn test_thumb_slots() -> usize {
    std::env::var("TERRALINK_TEST_THUMB_SLOTS").ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| matches!(value, 2 | 3 | 4 | 6))
        .unwrap_or(THUMB_JOBS)
}
static SELECTED_SLOT: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));
static CATALOG_SLOT: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

#[derive(Clone, Debug)]
pub enum SkinMessage {
    Enter,
    Leave,
    Source(Source),
    Query(String),
    Focus(bool),
    Search,
    Debounced(u64),
    Scroll(u64, f32, scrollable::Viewport),
    ScrollForward(u64),
    Results(u64, u32, Result<SearchPage, CatalogError>),
    CatalogFinished(u64, Pagination),
    RetryReady(u64, Instant),
    Pick(Asset),
    Back,
    Metadata(u64, u64, bool, Listing),
    Loaded(u64, u64, Asset, bool, Result<Preview, ResourceError>),
    Origin(u64, u64, Asset, Result<Option<MaterialOrigin>, ResourceError>),
    Save,
    Saved(Result<Option<bool>, &'static str>),
}

#[derive(Clone, Debug)]
pub struct Preview(PreviewData);

#[derive(Clone, Debug)]
enum PreviewData {
    Decoded { original: Original, skin: Skin, image: Option<image::Handle> },
    Cached { image: image::Handle, hash: String, checked_at: Instant, identity: TextureIdentity },
}

#[derive(Clone, Debug)]
struct Original {
    asset: Asset,
    texture_hash: Option<String>,
    checked_at: Option<Instant>,
    png: Arc<[u8]>,
    identity: Option<TextureIdentity>,
}

fn cache_fresh(checked_at: Option<Instant>) -> bool {
    checked_at.is_none_or(|at| at.elapsed() < skins::METADATA_TTL)
}

fn little_id(asset: &Asset) -> Option<u64> {
    match asset {
        Asset::LittleSkin(tid) => Some(*tid),
        Asset::Minecraft(..) => None,
    }
}

fn usable_hash(item: &Listing, hash: Option<&str>) -> bool {
    item.texture_hash.as_deref().is_none_or(|expected| hash == Some(expected))
}

impl Preview {
    fn from_skin(listing: Listing, skin: Skin, make_thumb: bool, checked_at: Option<Instant>) -> Self {
        let image = make_thumb.then(|| skin::thumbnail(&skin));
        let original = Original {
            asset: listing.asset, texture_hash: listing.texture_hash,
            checked_at, png: Arc::clone(&skin.png), identity: skin.identity,
        };
        Self(PreviewData::Decoded { original, skin, image })
    }
}

struct Thumbnail {
    asset: Asset,
    image: image::Handle,
    texture_hash: Option<String>,
    checked_at: Option<Instant>,
    identity: Option<TextureIdentity>,
}

#[derive(Clone, Copy)]
struct Retry {
    reason: ResourceError,
    failed_at: Instant,
    attempts: u8,
    delay: Duration,
}

impl Retry {
    fn record(reason: ResourceError, previous: Option<Self>) -> Self {
        let attempts = previous.map_or(0, |retry| retry.attempts.saturating_add(1));
        Self { reason, failed_at: Instant::now(), attempts, delay: reason.retry_delay(attempts) }
    }

    fn ready_at(self) -> Option<Instant> {
        (self.reason.transient() && self.attempts < AUTO_RETRIES)
            .then(|| self.failed_at.checked_add(self.delay))
            .flatten()
    }

    fn ready(self, now: Instant) -> bool {
        self.ready_at().is_some_and(|at| now >= at)
    }
}

type OriginResult = Result<Option<MaterialOrigin>, ResourceError>;

enum OriginState {
    NotRequested,
    Loading,
    Known(MaterialOrigin),
    Unknown,
    Unavailable(ResourceError),
}

impl OriginState {
    fn material(&self) -> Option<MaterialOrigin> {
        match self {
            Self::Known(origin) => Some(*origin),
            _ => None,
        }
    }

    fn detail(self) -> Element<'static, Message> {
        let label = match self {
            Self::Known(origin) => return origin_badge(origin),
            Self::NotRequested => "—",
            Self::Loading => "正在查询",
            Self::Unknown => "来源未知",
            Self::Unavailable(ResourceError::Missing) => "资源已不存在",
            Self::Unavailable(_) => "暂时无法查询",
        };
        text(label).size(14).color(TEXT_MUTED).into()
    }
}

struct Request {
    id: u64,
    started: Instant,
    _handle: iced::task::Handle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadKind {
    Detail,
    Required,
    Prefetch,
}

fn make_room_for_visible(
    running: &mut HashMap<Asset, Request>,
    ordered: &[&Listing],
    slots: usize,
    missing: usize,
) {
    let free = slots.saturating_sub(running.len());
    let to_replace = missing.saturating_sub(free);
    if to_replace == 0 {
        return;
    }
    // Nearby downloads stay useful after a small scroll, only a jump
    // past the planned window cancels an older request to free a slot
    let movable: Vec<_> = running.keys()
        .filter(|asset| !ordered.iter().any(|item| &item.asset == *asset))
        .take(to_replace)
        .cloned()
        .collect();
    for asset in movable {
        running.remove(&asset);
    }
}

fn ready_jobs(
    rows: &[&Listing],
    urgent: usize,
    slots: usize,
    running: &HashMap<Asset, Request>,
    mut needs_load: impl FnMut(&Listing) -> bool,
) -> Vec<Listing> {
    let mut jobs: Vec<Listing> = Vec::new();
    for (index, &item) in rows.iter().enumerate() {
        let limit = if index < urgent { slots } else { slots.saturating_sub(1) };
        if running.len() + jobs.len() >= limit {
            break;
        }
        if !running.contains_key(&item.asset)
            && !jobs.iter().any(|job| job.asset == item.asset)
            && needs_load(item)
        {
            jobs.push(item.clone());
        }
    }
    jobs
}

#[derive(Default)]
struct Catalog {
    list: Vec<Listing>,
    seen: HashSet<Asset>,
    anchor_shift: f32,
    next_page: Option<u32>,
    pagination: Option<Pagination>,
    prefetched_page: Option<(u32, SearchPage)>,
    empty_pages: u8,
    first: usize,
    visible: usize,
    last_scroll: Option<(Instant, f32)>,
    navigation_range: Option<(f32, f32)>,
    error: Option<CatalogError>,
    retry: Option<Retry>,
    textures: Textures,
    stage: Option<Staging>,
    rng: Option<ChaCha8Rng>,
    recommendation_pages: Option<RecommendationPages>,
}

struct Staging {
    before: usize,
    publish: bool,
    ready: HashMap<Asset, (Fingerprint, Instant)>,
    started: Option<Instant>,
    stats: PageStats,
}

struct RecommendationPages {
    pool: Vec<u32>,
    sampled: Vec<u32>,
    resume: Option<u32>,
    ceiling: u32,
}

impl RecommendationPages {
    fn new(rng: &mut ChaCha8Rng) -> Self {
        let mut pool: Vec<_> = (0..4).map(|band| 1 + band * 8 + rng.next_u32() % 8).collect();
        for i in (1..pool.len()).rev() {
            let j = rng.next_u32() as usize % (i + 1);
            pool.swap(i, j);
        }
        Self { pool, sampled: Vec::with_capacity(4), resume: None, ceiling: u32::MAX }
    }

    fn take_sample(&mut self) -> Option<u32> {
        while let Some(page) = self.pool.pop() {
            if page <= self.ceiling {
                self.sampled.push(page);
                return Some(page);
            }
        }
        None
    }

    fn after(&mut self, page: u32, next: Pagination, empty: bool) -> Pagination {
        match next {
            Pagination::More(next) => {
                self.resume = Some(self.resume.map_or(next, |current| current.max(next)));
            }
            Pagination::End => {
                let ceiling = if empty { page.saturating_sub(1) } else { page };
                self.ceiling = self.ceiling.min(ceiling);
            }
            Pagination::ClientLimit => return next,
        }
        if let Some(sample) = self.take_sample() {
            return Pagination::More(sample);
        }
        if let Some(mut resume) = self.resume.take() {
            while self.sampled.contains(&resume) {
                resume += 1;
            }
            if resume <= self.ceiling {
                return Pagination::More(resume);
            }
        }
        Pagination::End
    }
}

#[derive(Default)]
struct PageStats {
    duplicates: usize,
    skipped: usize,
}

#[derive(Default)]
struct SourceSession {
    query: String,
    searched: String,
    catalog: Catalog,
    selected: Option<Listing>,
    detail_open: bool,
    detail_error: Option<&'static str>,
}

#[derive(Default)]
pub(super) struct SkinBrowser {
    source: Source,
    active: bool,
    query: String,
    searched: String,
    catalog: Catalog,
    recommendations: Option<Catalog>,
    other_source: Option<SourceSession>,
    originals: VecDeque<Original>,
    thumbs: VecDeque<Thumbnail>,
    failed_thumbs: VecDeque<(Asset, Retry)>,
    excluded: VecDeque<(Asset, Instant)>,
    origins: VecDeque<(Asset, OriginResult, Instant)>,
    origin_jobs: HashMap<Asset, Request>,
    request_id: u64,
    revision: u64,
    list_generation: u64,
    viewport_height: f32,
    scroll_direction: f32,
    scroll_speed: Option<(Instant, f32)>,
    load_time: Option<f32>,
    focused: bool,
    source_motion: Option<(Instant, f32)>,
    debounce: Option<iced::task::Handle>,
    query_generation: u64,
    pending: bool,
    refresh_rows: Vec<Listing>,
    retry_task: Option<(Instant, iced::task::Handle)>,
    thumbnails_running: HashMap<Asset, Request>,
    detail_job: Option<Asset>,
    selected_task: Option<Request>,
    catalog_task: Option<iced::task::Handle>,
    saving: bool,
    selected: Option<Listing>,
    skin: Option<Skin>,
    warm_detail: Option<(Asset, Skin, Option<Instant>)>,
    detail_checked_at: Option<Instant>,
    texture_arrived: Option<Instant>,
    detail_error: Option<&'static str>,
    detail_clicked: Cell<Option<Instant>>,
    detail_open: bool,
    transition: Option<(Instant, f32)>,
    #[cfg(feature = "ui-acceptance")]
    fixture_catalog: bool,
}

impl SkinBrowser {
    fn fixture_active(&self) -> bool {
        #[cfg(feature = "ui-acceptance")]
        return self.source == Source::LittleSkin && self.fixture_catalog;
        #[cfg(not(feature = "ui-acceptance"))]
        false
    }

    fn dedup_enabled(&self) -> bool {
        if self.source != Source::LittleSkin {
            return false;
        }
        #[cfg(feature = "ui-acceptance")]
        if self.fixture_catalog {
            return super::acceptance::dedup_fixture_enabled();
        }
        true
    }

    fn deferred_fixture(&self, _asset: &Asset) -> bool {
        #[cfg(feature = "ui-acceptance")]
        return self.fixture_active() && !self.dedup_enabled()
            && *_asset == Asset::LittleSkin(super::acceptance::FIXTURE_BASE + 5);
        #[cfg(not(feature = "ui-acceptance"))]
        false
    }

    pub fn update(
        &mut self,
        message: SkinMessage,
        animate: bool,
        toasts: &mut ToastQueue,
    ) -> Task<Message> {
        if !self.active && !matches!(message, SkinMessage::Enter | SkinMessage::Saved(_)) {
            return Task::none();
        }
        match message {
            SkinMessage::Enter if !self.active => {
                self.active = true;
                super::record_event("skin_enter", serde_json::json!({}));
                return self.resume_browse();
            }
            SkinMessage::Leave if self.active => {
                self.active = false;
                self.suspend_browse();
                self.trim_inactive_cache();
            }
            SkinMessage::Source(source) if self.active && source != self.source => {
                let now = Instant::now();
                let from = self.source_position(now);
                self.suspend_browse();
                self.skin = None;
                self.warm_detail = None;
                self.detail_checked_at = None;
                self.source = source;
                let other = self.other_source.take().unwrap_or_default();
                self.other_source = Some(SourceSession {
                    query: std::mem::replace(&mut self.query, other.query),
                    searched: std::mem::replace(&mut self.searched, other.searched),
                    catalog: std::mem::replace(&mut self.catalog, other.catalog),
                    selected: std::mem::replace(&mut self.selected, other.selected),
                    detail_open: std::mem::replace(&mut self.detail_open, other.detail_open),
                    detail_error: std::mem::replace(&mut self.detail_error, other.detail_error),
                });
                self.load_time = None;
                self.source_motion = animate.then_some((now, from));
                return self.resume_browse();
            }
            SkinMessage::Query(query) => {
                let query = query.chars().take(80).collect::<String>();
                if query == self.query {
                    return Task::none();
                }
                let was_current = self.query.trim() == self.searched;
                self.query = query;
                self.cancel_debounce();
                if self.query.trim() == self.searched {
                    return self.next_work();
                }
                if was_current {
                    self.invalidate_requests();
                }
                let millis = if self.source == Source::LittleSkin {
                    LITTLE_SEARCH_DEBOUNCE_MS
                } else {
                    MINECRAFT_SEARCH_DEBOUNCE_MS
                };
                return self.wait_to_search(millis);
            }
            SkinMessage::Focus(focused) => self.focused = focused,
            SkinMessage::Search if !ime_composing() => {
                if self.source == Source::LittleSkin && self.query.trim() == self.searched
                    && !self.pending && skins::little_cooldown().is_zero()
                    && self.catalog.retry.is_some_and(|retry| retry.reason.transient() && retry.ready_at().is_none())
                {
                    self.catalog.retry = None;
                    self.catalog.error = None;
                    return self.next_work();
                }
                if self.source == Source::LittleSkin && !self.searched.is_empty()
                    && self.query.trim() == self.searched && !self.pending
                    && self.catalog.stage.is_none()
                {
                    let rows = self.catalog.list.iter().skip(self.catalog.first)
                        .take(self.catalog.visible.max(8)).cloned().collect();
                    let task = self.refresh();
                    self.refresh_rows = rows;
                    return task;
                }
                return self.submit_search();
            }
            SkinMessage::Debounced(generation)
                if self.active && generation == self.query_generation =>
            {
                return if ime_composing() {
                    self.wait_to_search(160)
                } else {
                    self.submit_search()
                };
            }
            SkinMessage::Scroll(generation, shift, viewport)
                if self.active && generation == self.list_generation && shift == self.catalog.anchor_shift =>
            {
                let offset = viewport.absolute_offset().y;
                let height = viewport.bounds().height;
                let resized = std::mem::replace(&mut self.viewport_height, height) != height;
                let direction = self.scroll_direction;
                let now = Instant::now();
                let previous = self.catalog.last_scroll.map_or(0.0, |(_, y)| y);
                let delta = offset - previous;
                let (target, velocity) = viewport.vertical_motion();
                let intended_delta = target - offset;
                if delta.abs() > 0.5 || intended_delta.abs() > ROW_HEIGHT / 4.0 {
                    let measured = self.catalog.last_scroll.map_or(0.0, |(at, _)| {
                        delta.abs() / now.duration_since(at).as_secs_f32().max(0.016)
                    });
                    self.scroll_speed = Some((now, measured.max(velocity.abs())));
                    self.scroll_direction = if intended_delta.abs() > ROW_HEIGHT / 4.0 {
                        intended_delta.signum()
                    } else {
                        delta.signum()
                    };
                }
                self.catalog.last_scroll = Some((now, offset));
                self.catalog.navigation_range = viewport.vertical_navigation_range();
                let first = (offset / ROW_HEIGHT).floor().max(0.0) as usize;
                let visible = ((height + offset.rem_euclid(ROW_HEIGHT)) / ROW_HEIGHT)
                    .ceil()
                    .max(1.0) as usize;
                if super::perf_enabled() {
                    let visible_ids: Vec<_> = self.catalog.list.iter().skip(first).take(visible)
                        .filter_map(|item| match item.asset {
                            Asset::LittleSkin(tid) => Some(tid),
                            Asset::Minecraft(..) => None,
                        })
                        .collect();
                    let content_height = viewport.content_bounds().height;
                    let thumb = viewport.vertical_thumb().map(|thumb| [thumb.x, thumb.y, thumb.height]);
                    super::record_event(
                        "skin_viewport",
                        serde_json::json!({
                            "offset": offset, "height": height,
                            "direction": self.scroll_direction, "rows": self.catalog.list.len(),
                            "prefetch_rows": self.prefetch_rows(visible, now),
                            "target": target, "velocity": velocity, "content_height": content_height,
                            "max_offset": (content_height - height).max(0.0),
                            "thumb": thumb, "thumb_bottom": thumb.map(|[_, top, size]| top + size),
                            "track_bottom": viewport.bounds().y + height,
                            "navigation_range": viewport.vertical_navigation_range(),
                            "dragging": viewport.vertical_dragging(),
                            "anchor_row": first, "visible_ids": visible_ids,
                            "anchor_inset": offset.rem_euclid(ROW_HEIGHT), "anchor_shift": shift,
                        }),
                    );
                }
                let window_changed = self.catalog.first != first || self.catalog.visible != visible;
                self.catalog.first = first;
                self.catalog.visible = visible;
                if (offset / ROW_HEIGHT).floor() != (previous / ROW_HEIGHT).floor() {
                    let old_first = (previous / ROW_HEIGHT).floor().max(0.0) as usize;
                    let now = Instant::now();
                    self.failed_thumbs.retain(|(asset, retry)| {
                        !retry.reason.transient() || retry.attempts < AUTO_RETRIES
                            || now.saturating_duration_since(retry.failed_at) < retry.delay
                            || !self.catalog.list.iter().skip(first).take(visible).any(|item| item.asset == *asset)
                            || self.catalog.list.iter().skip(old_first).take(visible).any(|item| item.asset == *asset)
                    });
                    if super::perf_enabled() {
                        let entering = (first..first + visible).filter(|index|
                            *index < old_first || *index >= old_first + visible);
                        let (origins, thumbnails, total) = entering.filter_map(|index| self.catalog.list.get(index))
                            .fold((0, 0, 0), |(origins, thumbnails, total), item| (
                                origins + usize::from(self.origin(&item.asset).material().is_some()),
                                thumbnails + usize::from(self.thumbnail(item).is_some()),
                                total + 1,
                            ));
                        if total > 0 {
                            super::record_event("skin_origin_window", serde_json::json!({
                                "hits": origins, "thumbnail_hits": thumbnails, "entering": total,
                            }));
                        }
                    }
                    self.touch_visible();
                }
                return if window_changed || resized || direction != self.scroll_direction {
                    self.next_work()
                } else {
                    Task::none()
                };
            }
            SkinMessage::ScrollForward(generation)
                if generation == self.list_generation && self.active && !self.detail_open
                    && self.query.trim() == self.searched =>
            {
                if let Some(stage) = &mut self.catalog.stage {
                    stage.publish = true;
                } else if let Some((page, results)) = self.catalog.prefetched_page.take() {
                    self.append_page(page, results);
                    if self.catalog.pagination == Some(Pagination::ClientLimit) {
                        toasts.push("已达到浏览页数上限，可缩小搜索范围", ToastKind::Info, None);
                    }
                } else {
                    self.catalog.empty_pages = 0;
                    if let Some(retry) = self.catalog.retry
                        && retry.reason.transient() && retry.attempts >= AUTO_RETRIES
                        && retry.failed_at.elapsed() >= retry.delay
                    {
                        self.catalog.retry = None;
                        self.catalog.error = None;
                    }
                }
            }
            SkinMessage::RetryReady(revision, at)
                if revision == self.revision && self.retry_task.as_ref().is_some_and(|(due, _)| *due == at) =>
            {
                self.retry_task = None;
            }
            SkinMessage::Results(revision, page, result)
                if revision == self.revision && self.pending && self.catalog.next_page == Some(page) =>
            {
                self.pending = false;
                self.catalog_task = None;
                match result {
                    Ok(mut results) => {
                        self.refresh_rows.clear();
                        self.catalog.error = None;
                        self.catalog.retry = None;
                        if let Some(pages) = &mut self.catalog.recommendation_pages {
                            let empty = results.items.is_empty() && results.filtered == 0;
                            results.next = pages.after(page, results.next, empty);
                            if page > 1 && empty && results.next == Pagination::End && self.catalog.list.is_empty() {
                                return self.search(1);
                            }
                        }
                        let now = Instant::now();
                        let rotating = self.rotating();
                        if rotating {
                            let rng = self.catalog.rng.get_or_insert_with(ChaCha8Rng::from_os_rng);
                            for i in (1..results.items.len()).rev() {
                                let index = rng.next_u32() as usize % (i + 1);
                                results.items.swap(index, i);
                            }
                        }
                        if self.dedup_enabled() {
                            self.stage_page(page, results, now);
                            return self.next_work();
                        }
                        let adds_rows = results.items.iter().any(|item| {
                            self.available_row(item, now)
                                && !self.catalog.seen.contains(&item.asset)
                        });
                        if self.catalog.list.len() as f32 * ROW_HEIGHT > self.viewport_height && adds_rows {
                            // Adopt the next page only while scrolling down to keep scrollbar geometry stable
                            super::record_event("skin_page_prefetched", serde_json::json!({
                                "page": page, "items": results.items.len(), "next": format!("{:?}", results.next),
                                "rows": self.catalog.list.len(),
                            }));
                            self.catalog.prefetched_page = Some((page, results));
                        } else {
                            self.append_page(page, results);
                            match self.catalog.pagination {
                                Some(Pagination::End) if self.catalog.list.is_empty() =>
                                    toasts.push("没找到皮肤", ToastKind::Info, None),
                                Some(Pagination::ClientLimit) =>
                                    toasts.push("已达到浏览页数上限，可缩小搜索范围", ToastKind::Info, None),
                                _ => {}
                            }
                        }
                    }
                    Err(CatalogError::Resource(ResourceError::Cancelled)) => {}
                    Err(error) => {
                        let first_failure = self.catalog.error.is_none();
                        self.catalog.error = Some(error);
                        if let CatalogError::Resource(reason) = error {
                            self.catalog.retry = Some(Retry::record(reason, self.catalog.retry));
                        }
                        let limited = matches!(error, CatalogError::Resource(ResourceError::RateLimited));
                        if limited && self.catalog.retry.is_some_and(|retry| retry.ready_at().is_none()) {
                            toasts.push(error.message(), ToastKind::Warning, None);
                        } else if first_failure && !limited {
                            toasts.push(error.message(), ToastKind::Error, None);
                        }
                    }
                }
                return self.next_work();
            }
            SkinMessage::CatalogFinished(revision, next) if revision == self.revision && self.active => {
                match next {
                    Pagination::End if self.catalog.list.is_empty() =>
                        toasts.push("没找到皮肤", ToastKind::Info, None),
                    Pagination::ClientLimit =>
                        toasts.push("已达到浏览页数上限，可缩小搜索范围", ToastKind::Info, None),
                    _ => {}
                }
            }
            SkinMessage::Pick(asset) if !self.detail_open => {
                if let Some(item) = self.catalog.list.iter().find(|item| item.asset == asset).cloned() {
                    self.set_detail(true, animate);
                    self.selected = Some(item.clone());
                    self.skin = None;
                    self.texture_arrived = None;
                    self.detail_error = None;
                    self.detail_clicked.set(Some(Instant::now()));
                    super::record_event("skin_detail_clicked", serde_json::json!({}));
                    let asset = item.asset.clone();
                    if let Some((previous, mut skin, checked_at)) = self.warm_detail.take()
                        && previous == asset && cache_fresh(checked_at)
                        && usable_hash(&item, skin.texture_hash.as_deref())
                    {
                        super::record_event("skin_detail_model_reused", serde_json::json!({}));
                        skin.title.clone_from(&item.title);
                        skin.uploader.clone_from(&item.uploader);
                        skin.uploaded.clone_from(&item.uploaded);
                        self.show_detail_skin(skin, checked_at, animate);
                    } else if self.thumbnails_running.contains_key(&asset) {
                        self.detail_job = Some(asset);
                    } else {
                        let load = self.load_selected(item);
                        let origin = self.next_work();
                        return Task::batch([load, origin]);
                    }
                }
            }
            SkinMessage::Back if self.detail_open => {
                self.warm_detail = self.selected.as_ref().zip(self.skin.as_ref())
                    .map(|(item, skin)| (item.asset.clone(), skin.clone(), self.detail_checked_at));
                self.set_detail(false, animate);
                self.selected_task = None;
                self.detail_job = None;
                self.texture_arrived = None;
                if self.transition.is_none() {
                    self.skin = None;
                    self.selected = None;
                }
                if self.debounce.is_none() && self.query.trim() != self.searched {
                    return self.submit_search();
                }
                return self.next_work();
            }
            SkinMessage::Metadata(revision, id, background, metadata)
                if revision == self.revision && self.request_matches(&metadata.asset, id, background) =>
            {
                let row = self.catalog.list.iter_mut().chain(
                    self.catalog.prefetched_page.iter_mut().flat_map(|(_, page)| page.items.iter_mut())
                ).find(|item| item.asset == metadata.asset);
                if row.as_ref().is_some_and(|item|
                    item.texture_hash.is_some() && item.texture_hash != metadata.texture_hash)
                {
                    self.origins.retain(|(key, _, _)| *key != metadata.asset);
                    self.origin_jobs.remove(&metadata.asset);
                    if let Some(stage) = &mut self.catalog.stage {
                        stage.ready.remove(&metadata.asset);
                    }
                }
                self.catalog.textures.update_metadata(&metadata);
                self.thumbs.retain(|thumb| thumb.asset != metadata.asset
                    || thumb.texture_hash == metadata.texture_hash);
                self.originals.retain(|source| source.asset != metadata.asset
                    || source.texture_hash == metadata.texture_hash);
                if self.warm_detail.as_ref().is_some_and(|(asset, skin, _)| {
                    *asset == metadata.asset && skin.texture_hash != metadata.texture_hash
                }) {
                    self.warm_detail = None;
                }
                if let Some(item) = row {
                    *item = metadata.clone();
                }
                if self.selected.as_ref().is_some_and(|item| item.asset == metadata.asset) {
                    self.selected = Some(metadata);
                }
            }
            SkinMessage::Loaded(revision, id, asset, background, result)
                if revision == self.revision && self.request_matches(&asset, id, background) =>
            {
                if background {
                    if let Some(request) = self.thumbnails_running.remove(&asset)
                        && !matches!(result, Err(ResourceError::Cancelled))
                    {
                        self.note_load_time(request.started);
                    }
                } else {
                    self.detail_job = None;
                    self.selected_task = None;
                }
                let current = self.detail_open
                    && self.selected.as_ref().is_some_and(|item| item.asset == asset);
                match result {
                    Ok(Preview(PreviewData::Decoded { original, skin, image })) => {
                        let checked_at = original.checked_at;
                        self.failed_thumbs.retain(|(key, _)| key != &asset);
                        let display_preview = original.identity.is_none_or(|identity| {
                            self.verify_texture(&asset, identity, checked_at.unwrap_or_else(Instant::now))
                        });
                        if display_preview {
                            if let Some(image) = image {
                                self.store_thumb(asset.clone(), image, original.texture_hash.clone(), checked_at, original.identity);
                            }
                            self.store_original(original);
                        }
                        if current {
                            self.show_detail_skin(skin, checked_at, animate);
                        }
                    }
                    Ok(Preview(PreviewData::Cached { image, hash, checked_at, identity })) => {
                        self.failed_thumbs.retain(|(key, _)| key != &asset);
                        if self.verify_texture(&asset, identity, checked_at) {
                            if let Some(original) = self.originals.iter_mut().find(|original| original.asset == asset) {
                                original.checked_at = Some(checked_at);
                            }
                            self.store_thumb(asset.clone(), image, Some(hash), Some(checked_at), Some(identity));
                            super::record_event("skin_thumb_reused", serde_json::json!({}));
                        }
                        if current && let Some(item) = self.selected.clone() {
                            let load = self.load_selected(item);
                            return Task::batch([load, self.next_work()]);
                        }
                    }
                    Err(ResourceError::Cancelled) if current && background => {
                        if let Some(item) = self.selected.clone() {
                            let load = self.load_selected(item);
                            return Task::batch([load, self.next_work()]);
                        }
                    }
                    Err(error) => {
                        if error.exclude() {
                            self.exclude(&asset);
                        } else if error != ResourceError::Cancelled {
                            let prior = self.thumb_failure(&asset);
                            self.failed_thumbs.retain(|(key, _)| key != &asset);
                            let retry = Retry::record(error, prior);
                            if retry.ready_at().is_none() {
                                self.catalog.textures.forget_alternative(&asset);
                            }
                            self.failed_thumbs.push_front((asset, retry));
                            self.failed_thumbs.truncate(THUMB_FAILURE_LIMIT);
                        }
                        if current {
                            self.detail_job = None;
                            self.detail_error = Some(error.message());
                            if error != ResourceError::RateLimited {
                                toasts.push(error.message(), ToastKind::Error, None);
                            }
                        }
                    }
                }
            }
            SkinMessage::Origin(revision, id, asset, result)
                if revision == self.revision
                    && self.origin_jobs.get(&asset).is_some_and(|job| job.id == id) =>
            {
                self.origin_jobs.remove(&asset);
                let ttl = match result {
                    Ok(Some(MaterialOrigin::Unset)) => skins::METADATA_TTL,
                    Ok(Some(_)) | Ok(None) | Err(ResourceError::Missing) => NEGATIVE_TTL,
                    Err(ResourceError::RateLimited) => ResourceError::RateLimited.retry_delay(0),
                    Err(_) => Duration::from_secs(15),
                };
                self.origins.retain(|(key, _, _)| *key != asset);
                let now = Instant::now();
                let due = now.checked_add(ttl).unwrap_or_else(|| now + NEGATIVE_TTL);
                if super::perf_enabled() {
                    let visible = self.catalog.list.iter().skip(self.catalog.first).take(self.catalog.visible.max(1));
                    let (completed, total) = visible.filter(|item| matches!(item.asset, Asset::LittleSkin(_)))
                        .fold((0, 0), |(done, count), item| {
                            let cached = item.asset == asset || self.origins.iter()
                                .any(|(key, _, until)| *key == item.asset && *until > now);
                            (done + usize::from(cached), count + 1)
                        });
                    super::record_event("skin_origin_result", serde_json::json!({
                        "result": format!("{result:?}"), "visible_complete": completed, "visible_total": total,
                        "resource": little_id(&asset), "visible": self.row_visible(&asset),
                    }));
                }
                if let Ok(Some(origin)) = result {
                    self.catalog.textures.classify(&asset, origin);
                }
                self.origins.push_front((asset, result, due));
                self.origins.truncate(ORIGIN_LIMIT);
            }
            SkinMessage::Save if self.detail_open && !self.saving => {
                if let Some(skin) = &self.skin {
                    self.saving = true;
                    let filename = skins::filename(&skin.title);
                    let png = skin.png.clone();
                    return blocking(
                        move || skin_files::save_png(&filename, &png),
                        SkinMessage::Saved,
                    );
                }
            }
            SkinMessage::Saved(result) => {
                self.saving = false;
                match result {
                    Ok(Some(true)) => toasts.push("皮肤已保存", ToastKind::Success, None),
                    Ok(Some(false)) => {
                        toasts.push("皮肤已保存，无法打开文件夹", ToastKind::Info, None)
                    }
                    Ok(None) => {}
                    Err(error) => toasts.push(error, ToastKind::Error, None),
                }
            }
            _ => {}
        }
        self.next_work()
    }

    fn show_detail_skin(&mut self, skin: Skin, checked_at: Option<Instant>, animate: bool) {
        self.texture_arrived = animate.then(Instant::now);
        if super::perf_enabled() {
            super::record_event("skin_detail_texture", serde_json::json!({
                "width": skin.pixels.width(), "height": skin.pixels.height(),
            }));
        }
        self.skin = Some(skin);
        self.detail_checked_at = checked_at;
        self.detail_job = None;
    }

    fn rotating(&self) -> bool {
        self.source == Source::LittleSkin && self.searched.is_empty()
            && (!self.fixture_active() || self.dedup_enabled())
    }

    fn available_row(&self, item: &Listing, now: Instant) -> bool {
        !self.excluded.iter().any(|(asset, until)| *asset == item.asset && *until > now)
    }

    fn stage_page(&mut self, page: u32, mut results: SearchPage, now: Instant) {
        let mut stats = PageStats::default();
        let mut seen = HashSet::new();
        results.items.retain(|item| {
            if self.catalog.seen.contains(&item.asset) || !seen.insert(item.asset.clone()) {
                stats.duplicates += 1;
                return false;
            }
            if !self.available_row(item, now) {
                stats.skipped += 1;
                return false;
            }
            true
        });
        let before = self.catalog.list.len();
        let publish = results.items.is_empty() || before as f32 * ROW_HEIGHT <= self.viewport_height;
        let ready = results.items.iter().filter_map(|item| {
            let thumb = self.thumbnail(item).filter(|thumb| cache_fresh(thumb.checked_at))?;
            Some((item.asset.clone(), (thumb.identity?.pixels, thumb.checked_at.unwrap_or(now))))
        }).collect();
        super::record_event("skin_page_prefetched", serde_json::json!({
            "page": page, "items": results.items.len(), "rows": before,
            "next": format!("{:?}", results.next),
        }));
        self.catalog.stage = Some(Staging { before, publish, ready, started: None, stats });
        self.catalog.prefetched_page = Some((page, results));
    }

    fn publish_ready(&mut self, now: Instant) -> Option<Pagination> {
        let mut stage = self.catalog.stage.take()?;
        stage.publish |= self.catalog.list.len() as f32 * ROW_HEIGHT <= self.viewport_height;
        if !stage.publish || self.detail_open {
            self.catalog.stage = Some(stage);
            return None;
        }
        let (page, mut results) = self.catalog.prefetched_page.take().expect("staged catalog page");
        let started = Instant::now();
        let before = self.catalog.list.len();
        let cooldown = !self.fixture_active() && !skins::little_cooldown().is_zero();
        let expired = if cooldown {
            stage.started = None;
            false
        } else {
            now >= *stage.started.get_or_insert(now) + STAGING_BUDGET
        };
        let mut waiting = Vec::with_capacity(results.items.len());
        for item in results.items.drain(..) {
            if self.catalog.seen.len() >= SESSION_TEXTURE_LIMIT {
                results.next = Pagination::ClientLimit;
                waiting.clear();
                break;
            }
            if !self.available_row(&item, now)
                || self.thumb_failure(&item.asset).is_some_and(|retry| retry.ready_at().is_none())
            {
                stage.stats.skipped += 1;
                continue;
            }
            let ready = stage.ready.get(&item.asset).copied()
                .filter(|(_, checked)| now.saturating_duration_since(*checked) < skins::METADATA_TTL);
            let Some((identity, checked)) = ready else {
                stage.ready.remove(&item.asset);
                if expired && !self.thumbnails_running.contains_key(&item.asset) {
                    stage.stats.skipped += 1;
                } else {
                    waiting.push(item);
                }
                continue;
            };
            stage.ready.remove(&item.asset);
            let origin = self.origin(&item.asset).material();
            self.catalog.seen.insert(item.asset.clone());
            if !self.catalog.textures.admit(&mut self.catalog.list, item, identity, origin, checked) {
                stage.stats.duplicates += 1;
            }
        }
        if super::perf_enabled() && (before != self.catalog.list.len() || waiting.is_empty()) {
            super::record_event("skin_rows_published", serde_json::json!({
                "page": page, "before": before, "rows": self.catalog.list.len(),
                "waiting": waiting.len(), "us": started.elapsed().as_micros(),
            }));
        }
        if waiting.is_empty() {
            self.finish_page(page, stage.before, results.next, results.filtered, stage.stats);
            Some(results.next)
        } else {
            results.items = waiting;
            self.catalog.stage = Some(stage);
            self.catalog.prefetched_page = Some((page, results));
            None
        }
    }

    fn append_page(&mut self, page: u32, results: SearchPage) {
        let now = Instant::now();
        let before = self.catalog.list.len();
        let mut stats = PageStats::default();
        self.excluded.retain(|(_, until)| *until > now);
        for item in results.items {
            if !self.available_row(&item, now) {
                stats.skipped += 1;
            } else if self.catalog.seen.insert(item.asset.clone()) {
                self.catalog.list.push(item);
            } else {
                stats.duplicates += 1;
            }
        }
        self.finish_page(page, before, results.next, results.filtered, stats);
    }

    fn finish_page(&mut self, page: u32, before: usize, next: Pagination, filtered: usize, stats: PageStats) {
        self.catalog.pagination = Some(next);
        self.catalog.next_page = match next { Pagination::More(page) => Some(page), _ => None };
        let after = self.catalog.list.len();
        self.catalog.empty_pages = if after == before { self.catalog.empty_pages.saturating_add(1) } else { 0 };
        if super::perf_enabled() {
            let ids: Vec<_> = self.catalog.list[before.min(after)..].iter()
                .filter_map(|row| little_id(&row.asset)).collect();
            super::record_event("skin_page_append", serde_json::json!({
                "page": page, "before": before, "after": after,
                "offset": self.catalog.last_scroll.map_or(0.0, |(_, y)| y),
                "next": format!("{next:?}"), "filtered": filtered, "ids": ids,
                "duplicate": stats.duplicates, "excluded_or_recent": stats.skipped,
            }));
        }
    }

    fn exclude(&mut self, asset: &Asset) {
        if self.warm_detail.as_ref().is_some_and(|(previous, _, _)| previous == asset) {
            self.warm_detail = None;
        }
        self.excluded.retain(|(key, _)| key != asset);
        self.excluded.push_front((asset.clone(), Instant::now() + NEGATIVE_TTL));
        self.excluded.truncate(192);
        self.failed_thumbs.retain(|(key, _)| key != asset);
        self.thumbs.retain(|thumb| &thumb.asset != asset);
        self.originals.retain(|source| &source.asset != asset);
        self.origin_jobs.remove(asset);
        self.origins.retain(|(key, _, _)| key != asset);
        if !self.catalog.textures.invalidate(asset)
            && let Some(index) = self.catalog.list.iter().position(|item| &item.asset == asset)
        {
            self.remove_row(index);
        }
    }

    fn remove_row(&mut self, index: usize) {
        let before = self.catalog.last_scroll.map_or(0.0, |(_, offset)| offset);
        let item = self.catalog.list.remove(index);
        self.catalog.textures.remove(&item.asset, index);
        if let Some(stage) = &mut self.catalog.stage
            && index < stage.before
        {
            stage.before -= 1;
        }
        if index < self.catalog.first {
            self.catalog.anchor_shift -= ROW_HEIGHT;
            self.catalog.first -= 1;
            if let Some((start, end)) = &mut self.catalog.navigation_range {
                *start -= ROW_HEIGHT;
                *end -= ROW_HEIGHT;
            }
            if let Some((_, offset)) = &mut self.catalog.last_scroll {
                *offset = (*offset - ROW_HEIGHT).max(0.0);
            }
        }
        if super::perf_enabled() {
            super::record_event("skin_row_excluded", serde_json::json!({
                "index": index, "rows": self.catalog.list.len(), "offset_before": before,
                "anchor_shift": self.catalog.anchor_shift,
            }));
        }
    }

    fn verify_texture(&mut self, asset: &Asset, identity: TextureIdentity, checked_at: Instant) -> bool {
        if let Some(stage) = &mut self.catalog.stage
            && self.catalog.prefetched_page.as_ref().is_some_and(|(_, page)| {
                page.items.iter().any(|item| &item.asset == asset)
            })
        {
            stage.ready.insert(asset.clone(), (identity.pixels, checked_at));
        }
        self.catalog.textures.checked(asset, identity.pixels, checked_at)
    }

    fn row_visible(&self, asset: &Asset) -> bool {
        self.catalog.list.iter().skip(self.catalog.first).take(self.catalog.visible.max(1)).any(|item| &item.asset == asset)
    }

    fn store_thumb(
        &mut self, asset: Asset, image: image::Handle, texture_hash: Option<String>,
        checked_at: Option<Instant>, identity: Option<TextureIdentity>,
    ) {
        self.thumbs.retain(|thumb| thumb.asset != asset);
        let traced = super::perf_enabled().then(|| (little_id(&asset), self.row_visible(&asset)));
        self.thumbs.push_front(Thumbnail { asset, image, texture_hash, checked_at, identity });
        if let Some((resource, in_viewport)) = traced {
            let visible = self.catalog.list.iter().skip(self.catalog.first).take(self.catalog.visible.max(1));
            let (ready, shown) = visible.fold((0, 0), |(ready, shown), item| {
                (ready + usize::from(self.thumbs.iter().any(|thumb| thumb.asset == item.asset)), shown + 1)
            });
            super::record_event("skin_thumb_ready", serde_json::json!({
                "visible_ready": ready, "visible_total": shown,
                "resource": resource, "visible": in_viewport,
            }));
        }
        let limit = THUMB_LIMIT.max(self.catalog.visible + 2 * OVERSCAN + 1);
        while self.thumbs.len() > limit {
            let Some(evict) = self.thumbs.iter().rposition(|thumb| !self.protected(&thumb.asset)) else {
                break;
            };
            self.thumbs.remove(evict);
        }
    }

    fn store_original(&mut self, original: Original) {
        self.originals.retain(|item| item.asset != original.asset);
        self.originals.push_front(original);
        let mut bytes: usize = self.originals.iter().map(|item| item.png.len()).sum();
        while bytes > ORIGINAL_BUDGET || self.originals.len() > ORIGINAL_LIMIT {
            let evict = self.originals.iter().rposition(|item| !self.protected(&item.asset))
                .unwrap_or(self.originals.len() - 1);
            if let Some(item) = self.originals.remove(evict) {
                bytes -= item.png.len();
            }
        }
    }

    fn protected(&self, asset: &Asset) -> bool {
        if self.selected.as_ref().is_some_and(|item| &item.asset == asset) {
            return true;
        }
        let start = self.catalog.first.saturating_sub(OVERSCAN).min(self.catalog.list.len());
        let end = (self.catalog.first + self.catalog.visible.max(1) + OVERSCAN).min(self.catalog.list.len());
        self.catalog.list[start..end].iter().any(|item| &item.asset == asset)
    }

    fn touch_visible(&mut self) {
        let start = self.catalog.first.min(self.catalog.list.len());
        let end = (start + self.catalog.visible).min(self.catalog.list.len());
        for row in &self.catalog.list[start..end] {
            if let Some(index) = self.origins.iter().position(|(asset, _, _)| *asset == row.asset)
                && let Some(entry) = self.origins.remove(index)
            {
                self.origins.push_front(entry);
            }
            if let Some(index) = self.thumbs.iter().position(|thumb| thumb.asset == row.asset)
                && let Some(thumb) = self.thumbs.remove(index)
            {
                self.thumbs.push_front(thumb);
            }
            if let Some(index) = self.originals.iter().position(|original| original.asset == row.asset)
                && let Some(original) = self.originals.remove(index)
            {
                self.originals.push_front(original);
            }
        }
    }

    fn request_matches(&self, asset: &Asset, id: u64, background: bool) -> bool {
        let request = if background {
            self.thumbnails_running.get(asset)
        } else if self.detail_job.as_ref() == Some(asset) {
            self.selected_task.as_ref()
        } else {
            None
        };
        request.is_some_and(|request| request.id == id)
    }

    fn origin(&self, asset: &Asset) -> OriginState {
        let now = Instant::now();
        if let Some((_, result, _)) = self.origins.iter().find(|(key, _, until)| key == asset && now < *until) {
            return match *result {
                Ok(Some(origin)) => OriginState::Known(origin),
                Ok(None) => OriginState::Unknown,
                Err(error) => OriginState::Unavailable(error),
            };
        }
        if self.origin_jobs.contains_key(asset) {
            OriginState::Loading
        } else {
            OriginState::NotRequested
        }
    }

    #[cfg(feature = "ui-acceptance")]
    pub(super) fn capture_pick(&self, index: usize) -> SkinMessage {
        SkinMessage::Pick(self.catalog.list.get(index).map_or(Asset::LittleSkin(0), |item| item.asset.clone()))
    }

    #[cfg(feature = "ui-acceptance")]
    pub(super) fn capture_items(&self) -> (usize, usize) {
        (self.catalog.list.len(), self.thumbs.len())
    }

    #[cfg(feature = "ui-acceptance")]
    pub(super) fn capture_offset(&self) -> f32 {
        self.catalog.last_scroll.map_or(0.0, |(_, offset)| offset)
    }

    #[cfg(feature = "ui-acceptance")]
    pub(super) fn capture_has_texture(&self) -> bool {
        self.skin.is_some()
    }

    #[cfg(feature = "ui-acceptance")]
    pub(super) fn capture_fixtures(&mut self) -> Task<Message> {
        self.cancel_debounce();
        self.invalidate_requests();
        self.fixture_catalog = true;
        self.list_generation = self.list_generation.wrapping_add(1);
        self.catalog = Catalog::default();
        self.catalog.list = (0..84).map(super::acceptance::fixture_listing).collect();
        self.query.clear();
        self.searched.clear();
        self.catalog.seen.clear();
        self.failed_thumbs.clear();
        self.catalog.first = 0;
        self.catalog.visible = 0;
        self.pending = false;
        self.catalog.pagination = None;
        self.selected = None;
        self.skin = None;
        self.detail_open = false;
        self.transition = None;
        Task::batch([super::acceptance::scroll_skins(0.0), self.next_work()])
    }

    pub fn detail_open(&self) -> bool {
        self.detail_open
    }

    pub fn transitioning(&self) -> bool {
        (self.active && self.pending && self.catalog.list.is_empty())
            || (self.active && self.detail_open && self.detail_job.is_some())
            || self.transition.is_some()
            || self.texture_arrived.is_some_and(|at| at.elapsed() < TEXTURE_FADE)
            || self.source_motion.is_some()

    }

    pub fn advance(&mut self, now: Instant) {
        for (transition, duration) in [
            (&mut self.transition, SLIDE_DURATION),
            (&mut self.source_motion, TAB_INDICATOR_DURATION),
        ] {
            if transition.is_some_and(|(start, _)| now.saturating_duration_since(start) >= duration)
            {
                *transition = None;
            }
        }
        if !self.detail_open && self.transition.is_none() {
            self.skin = None;
            self.selected = None;
        }
    }

    fn source_position(&self, now: Instant) -> f32 {
        position(
            self.source_motion,
            f32::from(self.source == Source::Minecraft),
            now,
            TAB_INDICATOR_DURATION,
        )
    }

    fn detail_progress(&self, now: Instant) -> f32 {
        let target = f32::from(self.detail_open);
        self.transition.map_or(target, |(start, from)| {
            let t = motion::ease_out(motion::progress(start, now, SLIDE_DURATION));
            from + (target - from) * t
        })
    }

    fn set_detail(&mut self, open: bool, animate: bool) {
        let now = Instant::now();
        let from = self.detail_progress(now);
        self.pause_preview();
        self.detail_open = open;
        self.transition = animate.then_some((now, from));
    }

    pub fn pause_preview(&self) {
        if let Some(skin) = &self.skin {
            skin.texture.pause();
        }
    }

    fn resume_browse(&mut self) -> Task<Message> {
        if self.detail_open {
            if self.detail_error.is_none() && self.skin.is_none()
                && self.selected_task.is_none()
                && let Some(item) = self.selected.clone()
            {
                let load = self.load_selected(item);
                return Task::batch([load, self.next_work()]);
            }
            return self.next_work();
        }
        if self.query.trim() != self.searched {
            return self.submit_search();
        }
        if self.source == Source::LittleSkin && self.searched.is_empty()
            && self.catalog.rng.is_none() && self.catalog.list.is_empty()
            && self.catalog.pagination.is_none() && self.catalog.next_page.is_none()
            && self.catalog.prefetched_page.is_none()
        {
            #[cfg(feature = "ui-acceptance")]
            if super::acceptance::scroll_fixture_enabled() {
                self.fixture_catalog = true;
                if !self.dedup_enabled() {
                    return self.search(1);
                }
            }
            return self.refresh();
        }
        self.next_work()
    }

    fn suspend_browse(&mut self) {
        self.pause_preview();
        self.cancel_debounce();
        self.invalidate_requests();
        self.list_generation = self.list_generation.wrapping_add(1);
        self.focused = false;
        self.source_motion = None;
        self.transition = None;
        self.scroll_speed = None;
        self.scroll_direction = 0.0;
        self.texture_arrived = None;
        self.detail_clicked.set(None);
        if !self.detail_open {
            self.skin = None;
            self.warm_detail = None;
            self.detail_checked_at = None;
            self.selected = None;
            self.detail_error = None;
        }
        // Pause dedup waits when leaving the page, resume unverified items on return
        if let Some(stage) = &mut self.catalog.stage {
            stage.started = None;
        }
        self.touch_visible();
    }

    fn trim_inactive_cache(&mut self) {
        self.thumbs.truncate(INACTIVE_CACHE_LIMIT);
        self.originals.truncate(INACTIVE_CACHE_LIMIT);
        let mut remaining = INACTIVE_ORIGINAL_BUDGET;
        self.originals.retain(|original| {
            let size = original.png.len();
            if size > remaining {
                return false;
            }
            remaining -= size;
            true
        });
        if super::perf_enabled() {
            super::record_event("skin_inactive_cache", serde_json::json!({
                "thumbs": self.thumbs.len(),
                "originals": self.originals.len(),
                "original_bytes": INACTIVE_ORIGINAL_BUDGET - remaining,
            }));
        }
    }

    fn wait_to_search(&mut self, millis: u64) -> Task<Message> {
        let generation = self.query_generation;
        let (task, handle) = Task::perform(
            tokio::time::sleep(Duration::from_millis(millis)),
            move |()| Message::Skin(SkinMessage::Debounced(generation)),
        )
        .abortable();
        self.debounce = Some(handle.abort_on_drop());
        task
    }

    fn cancel_debounce(&mut self) {
        self.debounce = None;
        self.query_generation = self.query_generation.wrapping_add(1);
    }

    fn invalidate_requests(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.catalog_task = None;
        self.pending = false;
        self.refresh_rows.clear();
        self.retry_task = None;
        self.selected_task = None;
        self.detail_job = None;
        self.thumbnails_running.clear();
        self.origin_jobs.clear();
    }

    fn submit_search(&mut self) -> Task<Message> {
        let keyword = self.query.trim().to_owned();
        if self.source == Source::LittleSkin {
            if keyword == self.searched {
                self.cancel_debounce();
                return self.next_work();
            }
            if self.searched.is_empty() {
                if let Some(stage) = &mut self.catalog.stage {
                    stage.started = None;
                }
                self.recommendations = Some(std::mem::take(&mut self.catalog));
            } else if keyword.is_empty() && let Some(saved) = self.recommendations.take() {
                self.searched.clear();
                self.reset_browse();
                self.catalog = saved;
                return self.resume_browse();
            }
        }
        self.searched = keyword;
        self.refresh()
    }

    fn reset_browse(&mut self) {
        self.cancel_debounce();
        self.invalidate_requests();
        self.list_generation = self.list_generation.wrapping_add(1);
        self.failed_thumbs.clear();
        self.scroll_direction = 0.0;
        self.scroll_speed = None;
        self.load_time = None;
        self.detail_open = false;
        self.transition = None;
        self.skin = None;
        self.warm_detail = None;
        self.selected = None;
        self.detail_error = None;
    }

    fn refresh(&mut self) -> Task<Message> {
        self.reset_browse();
        self.catalog = Catalog::default();
        if self.source == Source::Minecraft && self.searched.is_empty() {
            return Task::none();
        }
        let mut page = 1;
        if self.rotating() {
            let mut rng = ChaCha8Rng::from_os_rng();
            if !self.fixture_active() {
                let mut pages = RecommendationPages::new(&mut rng);
                page = pages.take_sample().expect("initial recommendation page");
                self.catalog.recommendation_pages = Some(pages);
            }
            self.catalog.rng = Some(rng);
        }
        self.search(page)
    }

    fn search(&mut self, page: u32) -> Task<Message> {
        self.catalog.next_page = Some(page);
        if self.source == Source::LittleSkin && !self.fixture_active() && !skins::little_cooldown().is_zero() {
            return self.next_work();
        }
        self.pending = true;
        if super::perf_enabled() {
            super::record_event("skin_page_request", serde_json::json!({
                "page": page, "rows": self.catalog.list.len(),
                "offset": self.catalog.last_scroll.map_or(0.0, |(_, y)| y),
            }));
        }
        let source = self.source;
        let keyword = self.searched.clone();
        let revision = self.revision;
        #[cfg(feature = "ui-acceptance")]
        let fixture = self.fixture_active() && super::acceptance::scroll_fixture_enabled();
        let (task, handle) = Task::perform(
            async move {
                let _permit = CATALOG_SLOT.clone().acquire_owned().await.map_err(|_| CatalogError::Resource(ResourceError::Cancelled))?;
                #[cfg(feature = "ui-acceptance")]
                if fixture {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    return Ok(super::acceptance::scroll_fixture_page(page, &keyword));
                }
                skins::search(source, &keyword, page).await
            },
            move |result| Message::Skin(SkinMessage::Results(revision, page, result)),
        )
        .abortable();
        self.catalog_task = Some(handle.abort_on_drop());
        task
    }

    fn load_selected(&mut self, item: Listing) -> Task<Message> {
        self.detail_job = Some(item.asset.clone());
        self.request_id = self.request_id.wrapping_add(1);
        let id = self.request_id;
        let (task, handle) = self.load(item, LoadKind::Detail, id).abortable();
        self.selected_task = Some(Request { id, started: Instant::now(), _handle: handle.abort_on_drop() });
        task
    }

    fn load(&self, item: Listing, kind: LoadKind, id: u64) -> Task<Message> {
        let background = kind != LoadKind::Detail;
        let asset = item.asset.clone();
        let revision = self.revision;
        let fixture = self.fixture_active();
        let saved = self.originals.iter().find(|original| {
            original.asset == item.asset && usable_hash(&item, original.texture_hash.as_deref())
        }).cloned();
        let known = saved.as_ref().and_then(|original| original.identity)
            .or_else(|| item.texture_hash.as_ref().and_then(|hash| {
                self.originals.iter().find(|original| original.texture_hash.as_ref() == Some(hash))
                    .and_then(|original| original.identity)
            }));
        let thumb = self.thumbnail(&item);
        let make_thumb = thumb.is_none() || thumb.is_some_and(|thumb| !cache_fresh(thumb.checked_at));
        let cached_hash = thumb.and_then(|thumb| thumb.texture_hash.clone());
        let cached_image = thumb.and_then(|thumb| Some((thumb.image.clone(), thumb.identity?)));
        let slots = if background { THUMB_SLOTS.clone() } else { SELECTED_SLOT.clone() };
        Task::run(iced::stream::channel(2, move |mut output| async move {
            let result = async {
                let permit = slots.acquire_owned().await.map_err(|_| ResourceError::Unavailable)?;
                #[cfg(feature = "ui-acceptance")]
                if fixture && super::acceptance::final_skin_fixture()
                    && !background && asset == Asset::LittleSkin(super::acceptance::DEDUP_ORIGINAL)
                {
                    return Err(ResourceError::Missing);
                }
                if let Some(original) = saved.as_ref().filter(|original| cache_fresh(original.checked_at)) {
                    let original = original.clone();
                    if !background {
                        super::record_event("skin_detail_cache_hit", serde_json::json!({}));
                    }
                    return tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        let mut item = item;
                        item.texture_hash.clone_from(&original.texture_hash);
                        let model = item.model_hint;
                        let skin = skins::from_png(item.clone(), model, original.png, known)?;
                        Ok(Preview::from_skin(item, skin, make_thumb, original.checked_at))
                    }).await.unwrap_or(Err(ResourceError::Unavailable));
                }
                #[cfg(feature = "ui-acceptance")]
                if fixture {
                    if super::acceptance::scroll_fixture_enabled() {
                        let slow = super::acceptance::final_skin_fixture()
                            && super::acceptance::dedup_fixture_enabled()
                            && asset == Asset::LittleSkin(super::acceptance::FIXTURE_BASE + 4);
                        tokio::time::sleep(Duration::from_millis(if slow { 2800 } else { 150 })).await;
                    }
                    if !background && asset == Asset::LittleSkin(super::acceptance::FIXTURE_BASE + 5) {
                        tokio::time::sleep(Duration::from_millis(540)).await;
                    }
                    return tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        let skin = super::acceptance::fixture_skin(item.clone()).map_err(|_| ResourceError::InvalidPng)?;
                        Ok(Preview::from_skin(item, skin, make_thumb, Some(Instant::now())))
                    }).await.unwrap_or(Err(ResourceError::Unavailable));
                }
                let _ = fixture;
                let download = retry_transient(|| skins::prepare_download(item.clone())).await?;
                let listing = download.item.clone();
                let checked_at = download.checked_at;
                output.send(SkinMessage::Metadata(revision, id, background, listing.clone()))
                    .await.map_err(|_| ResourceError::Unavailable)?;
                if background && let Some(checked_at) = checked_at
                    && let Some((image, identity)) = cached_image
                    && let Some(hash) = &listing.texture_hash
                    && identity.matches_download(Some(hash), listing.model_hint)
                {
                    return Ok(Preview(PreviewData::Cached { image, hash: hash.clone(), checked_at, identity }));
                }
                if kind == LoadKind::Prefetch && listing.hd_hint != Some(false) {
                    return Err(ResourceError::Cancelled);
                }
                let same_hash = |hash: &Option<String>| listing.texture_hash.is_some() && *hash == listing.texture_hash;
                let png = if let Some(original) = saved.filter(|original| same_hash(&original.texture_hash)) {
                    original.png
                } else {
                    retry_transient(|| download.png()).await?.into()
                };
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let skin = skins::from_png(listing.clone(), listing.model_hint, png, known)?;
                    let make_thumb = make_thumb || listing.texture_hash != cached_hash;
                    Ok(Preview::from_skin(listing, skin, make_thumb, checked_at))
                }).await.unwrap_or(Err(ResourceError::Unavailable))
            }.await;
            let _ = output.send(SkinMessage::Loaded(revision, id, asset, background, result)).await;
        }), Message::Skin)
    }

    fn note_load_time(&mut self, started: Instant) {
        let sample = started.elapsed().as_secs_f32().clamp(0.05, 5.0);
        self.load_time = Some(self.load_time.map_or(sample, |recent| recent * 0.8 + sample * 0.2));
    }

    fn prefetch_rows(&self, visible: usize, now: Instant) -> usize {
        let speed = self.scroll_speed
            .filter(|(at, _)| now.duration_since(*at) < Duration::from_millis(350))
            .map_or(0.0, |(_, speed)| speed);
        let latency = self.load_time.unwrap_or(0.35);
        let recovering = self.source == Source::LittleSkin && skins::little_recovering();
        let travel = speed * latency / (visible.max(1) as f32 * ROW_HEIGHT);
        let span = if recovering || latency >= 1.0 {
            1.0
        } else {
            (1.0 + travel).clamp(1.5, 2.0)
        };
        let average_png = self.originals.iter().map(|original| original.png.len()).sum::<usize>()
            / self.originals.len().max(1);
        let budget_rows = (ORIGINAL_BUDGET / 4) / average_png.max(8 * 1024);
        ((visible as f32 * span).ceil() as usize).min(budget_rows).min(THUMB_LIMIT / 2)
    }

    fn next_work(&mut self) -> Task<Message> {
        if !self.active || self.query.trim() != self.searched {
            return Task::none();
        }
        let mut tasks = Vec::new();
        let now = Instant::now();
        let old_len = self.catalog.list.len();
        if let Some(next @ (Pagination::End | Pagination::ClientLimit)) = self.publish_ready(now) {
            tasks.push(Task::done(Message::Skin(SkinMessage::CatalogFinished(self.revision, next))));
        }
        if !self.detail_open && self.transition.is_none() {
            let start = self.catalog.first.saturating_sub(OVERSCAN);
            let end = (self.catalog.first + self.catalog.visible.max(8) + OVERSCAN).min(old_len);
            let protected = start..end;
            for (old, new) in self.catalog.textures.replace(&mut self.catalog.list, protected.clone(), now) {
                if super::perf_enabled() {
                    super::record_event("skin_duplicate_replaced", serde_json::json!({
                        "old": little_id(&old), "new": little_id(&new),
                    }));
                }
            }
            for index in self.catalog.textures.retired(protected) {
                self.remove_row(index);
            }
        }
        let cooldown = if self.source == Source::LittleSkin && !self.fixture_active() {
            skins::little_cooldown()
        } else {
            Duration::ZERO
        };
        let mut retry_at = (!cooldown.is_zero()).then(|| {
            let due = now + cooldown.min(Duration::from_secs(60));
            self.retry_task.as_ref().map(|(at, _)| *at)
                .filter(|at| *at > now && at.saturating_duration_since(due).max(due.saturating_duration_since(*at)) < Duration::from_millis(20))
                .unwrap_or(due)
        });
        if !self.detail_open && let Some(due) = self.catalog.stage.as_ref()
            .and_then(|stage| stage.started.map(|at| at + STAGING_BUDGET)).filter(|at| *at > now)
        {
            retry_at = Some(retry_at.map_or(due, |at| at.min(due)));
        }
        if self.detail_open && self.skin.is_none() && self.detail_error.is_some()
            && self.selected_task.is_none() && self.detail_job.is_none()
            && let Some(item) = self.selected.clone()
            && let Some(due) = self.thumb_failure(&item.asset).and_then(Retry::ready_at)
        {
            if cooldown.is_zero() && due <= now {
                self.detail_error = None;
                tasks.push(self.load_selected(item));
            } else if due > now {
                retry_at = Some(retry_at.map_or(due, |at| at.min(due)));
            }
        }
        let visible = if self.catalog.visible == 0 { 8 } else { self.catalog.visible };
        let first = self.catalog.first.min(self.catalog.list.len());
        let last = (first + visible).min(self.catalog.list.len());
        let prefetch = self.prefetch_rows(visible, now);
        let forward = self.scroll_direction >= 0.0;
        let behind = if forward { visible } else { prefetch };
        let ahead = if forward { prefetch } else { visible };
        let start = first.saturating_sub(behind);
        let end = (last + ahead).min(self.catalog.list.len());
        let selected = self.selected.as_ref().filter(|_| self.detail_open);

        let hold_start = first.saturating_sub(visible * 4);
        let hold_end = (last + visible * 4).min(self.catalog.list.len());
        let staged = self.catalog.prefetched_page.as_ref().into_iter()
            .flat_map(|(_, page)| page.items.iter());
        let retain = |asset: &Asset| {
            selected.is_some_and(|item| &item.asset == asset)
                || (!self.detail_open && (
                    self.catalog.list[hold_start..hold_end].iter().any(|item| &item.asset == asset)
                    || (hold_end == self.catalog.list.len() && staged.clone().any(|item| &item.asset == asset))
                ))
        };
        let before = self.origin_jobs.len();
        self.origin_jobs.retain(|asset, _| retain(asset) || (!self.detail_open && (
            self.catalog.textures.has_alternative(asset)
            || self.catalog.textures.unresolved(&self.catalog.list).any(|item| &item.asset == asset)
        )));
        if super::perf_enabled() && before != self.origin_jobs.len() {
            super::record_event("skin_origin_cancel", serde_json::json!({
                "count": before - self.origin_jobs.len(),
            }));
        }
        let before = self.thumbnails_running.len();
        self.thumbnails_running.retain(|asset, _| retain(asset) || (!self.detail_open
            && self.catalog.textures.rechecks(now).any(|row| &row.asset == asset)));
        if super::perf_enabled() && before != self.thumbnails_running.len() {
            super::record_event("skin_thumb_cancel", serde_json::json!({
                "count": before - self.thumbnails_running.len(),
            }));
        }

        if cooldown.is_zero() {
            let mut rows = Vec::new();
            let publishing = self.catalog.stage.as_ref().is_some_and(|stage| stage.publish);
            let staged: Vec<_> = staged.filter(|item| {
                !self.catalog.seen.contains(&item.asset) && self.available_row(item, now)
            }).take(ahead.max(visible)).collect();
            let urgent = if let Some(item) = selected {
                rows.push(item);
                1
            } else {
                rows.extend(&self.catalog.list[first..last]);
                let needed = if publishing { visible.saturating_sub(rows.len()) } else { 0 };
                rows.extend(staged.iter().copied().take(needed));
                let urgent = rows.len();
                if !forward {
                    rows.extend(self.catalog.list[start..first].iter().rev());
                }
                rows.extend(&self.catalog.list[last..end]);
                if forward || publishing {
                    let take = if publishing { ahead.max(visible) } else { ahead.saturating_sub(end - last) };
                    rows.extend(staged.iter().copied().skip(needed).take(take));
                }
                if forward {
                    rows.extend(self.catalog.list[start..first].iter().rev());
                }
                urgent
            };

            let rechecks: Vec<_> = if self.detail_open {
                Vec::new()
            } else {
                self.catalog.textures.rechecks(now).take(4).collect()
            };
            rows.extend(rechecks.iter().copied());
            let thumbnail_slots = THUMB_JOBS;
            #[cfg(feature = "ui-acceptance")]
            let thumbnail_slots = if self.fixture_active() { test_thumb_slots() } else { thumbnail_slots };

            let urgent_rows = &rows[..urgent];
            let needs_preview = |item: &Listing| {
                self.needs_thumbnail(item)
                    && self.thumb_failure(&item.asset).is_none_or(|retry| retry.ready(now))
            };
            let urgent_pending = urgent_rows.iter().any(|item| needs_preview(item));
            let missing = if self.detail_open {
                0
            } else {
                urgent_rows.iter().filter(|item| {
                    needs_preview(item) && !self.thumbnails_running.contains_key(&item.asset)
                }).take(thumbnail_slots).count()
            };
            make_room_for_visible(&mut self.thumbnails_running, &rows, thumbnail_slots, missing);
            let required = |item: &Listing| {
                urgent_rows.iter().chain(&rechecks).any(|row| row.asset == item.asset)
                    || (publishing && staged.iter().any(|row| row.asset == item.asset))
            };
            let previews = if self.detail_open {
                Vec::new()
            } else {
                ready_jobs(&rows, urgent, thumbnail_slots, &self.thumbnails_running, |item| {
                    if !self.needs_thumbnail(item) || (!required(item)
                        && !self.fixture_active() && item.hd_hint != Some(false))
                    {
                        return false;
                    }
                    let Some(retry) = self.thumb_failure(&item.asset) else { return true; };
                    if retry.ready(now) {
                        return true;
                    }
                    if let Some(at) = retry.ready_at() {
                        retry_at = Some(retry_at.map_or(at, |due: Instant| due.min(at)));
                    }
                    false
                }).into_iter().map(|item| {
                    let kind = if required(&item) || self.fixture_active() {
                        LoadKind::Required
                    } else {
                        LoadKind::Prefetch
                    };
                    (item, kind)
                }).collect()
            };
            if !self.detail_open && !urgent_pending {
                rows.extend(self.catalog.textures.unresolved(&self.catalog.list).take(16));
            }
            let origin_rows = if urgent_pending { &rows[..urgent] } else { &rows[..] };
            let origins = self.plan_origins(origin_rows, urgent, urgent_pending, now, &mut retry_at);
            for (item, kind) in previews {
                self.request_id = self.request_id.wrapping_add(1);
                let id = self.request_id;
                let (task, handle) = self.load(item.clone(), kind, id).abortable();
                self.thumbnails_running.insert(item.asset, Request { id, started: now, _handle: handle.abort_on_drop() });
                tasks.push(task);
            }
            tasks.extend(self.load_origins(origins, now));
        }

        if !self.detail_open && !self.pending && self.catalog.prefetched_page.is_none()
            && self.catalog.empty_pages < EMPTY_PAGE_BUDGET
            && self.catalog.list.len().saturating_sub(last) <= visible.max(prefetch)
            && let Some(page) = self.catalog.next_page
        {
            if cooldown.is_zero()
                && (self.catalog.error.is_none() || self.catalog.retry.is_some_and(|retry| retry.ready(now)))
            {
                tasks.push(self.search(page));
            } else if let Some(at) = self.catalog.retry.and_then(Retry::ready_at).filter(|at| *at > now) {
                retry_at = Some(retry_at.map_or(at, |due| due.min(at)));
            }
        }
        if self.retry_task.as_ref().map(|(at, _)| *at) != retry_at {
            self.retry_task = None;
            if let Some(at) = retry_at {
                let revision = self.revision;
                let (task, handle) = Task::perform(
                    async move { tokio::time::sleep_until(at.into()).await },
                    move |()| Message::Skin(SkinMessage::RetryReady(revision, at)),
                ).abortable();
                self.retry_task = Some((at, handle.abort_on_drop()));
                tasks.push(task);
            }
        }
        if super::perf_enabled() {
            let (uploads, upload_us) = iced_wgpu::take_raster_upload_stats();
            super::record_event("skin_ui_work", serde_json::json!({
                "us": now.elapsed().as_micros(), "messages_scheduled": tasks.len(),
                "background_jobs": self.thumbnails_running.len() + self.origin_jobs.len(), "catalog_pending": self.pending,
                "thumbnails_uploaded": uploads, "upload_encode_us": upload_us,
                "cooldown_ms": cooldown.as_millis(),
            }));
        }
        Task::batch(tasks)
    }

    fn plan_origins(
        &self, rows: &[&Listing], urgent: usize, thumbnails_pending: bool, now: Instant, retry_at: &mut Option<Instant>,
    ) -> Vec<Listing> {
        if self.fixture_active() && !self.origin_fixture() {
            return Vec::new();
        }
        let jobs = ORIGIN_JOBS;
        #[cfg(feature = "ui-acceptance")]
        let jobs = if self.origin_fixture() {
            std::env::var("TERRALINK_TEST_ORIGIN_SLOTS").ok()
                .and_then(|value| value.parse().ok())
                .filter(|value| matches!(value, 2 | 4 | 6))
                .unwrap_or(jobs)
        } else { jobs };
        let jobs = if thumbnails_pending { jobs.min(VISIBLE_ORIGIN_JOBS) } else { jobs };
        ready_jobs(rows, urgent, jobs + usize::from(self.detail_open), &self.origin_jobs, |item| {
            if little_id(&item.asset).is_none() {
                return false;
            }
            let cached = self.origins.iter().find(|(key, _, until)| *key == item.asset && now < *until);
            if let Some((_, Err(ResourceError::RateLimited), until)) = cached
                && rows[..urgent].iter().any(|row| row.asset == item.asset)
            {
                *retry_at = Some(retry_at.map_or(*until, |due| due.min(*until)));
            }
            cached.is_none()
        })
    }

    fn origin_fixture(&self) -> bool {
        #[cfg(feature = "ui-acceptance")]
        return self.fixture_active() && super::acceptance::scroll_fixture_enabled();
        #[cfg(not(feature = "ui-acceptance"))]
        false
    }

    fn load_origins(&mut self, items: Vec<Listing>, now: Instant) -> Vec<Task<Message>> {
        #[cfg(feature = "ui-acceptance")]
        let fixture = self.origin_fixture();
        let mut tasks = Vec::new();
        for item in items {
            let Asset::LittleSkin(tid) = item.asset else { continue };
            self.request_id = self.request_id.wrapping_add(1);
            let id = self.request_id;
            let revision = self.revision;
            let asset = item.asset.clone();
            let request = async move {
                #[cfg(feature = "ui-acceptance")]
                if fixture {
                    if super::acceptance::dedup_fixture_enabled() {
                        if tid == super::acceptance::DEDUP_ORIGINAL {
                            tokio::time::sleep(Duration::from_millis(820)).await;
                            return Ok(Some(MaterialOrigin::Original));
                        }
                        if tid == super::acceptance::FIXTURE_BASE {
                            return Ok(Some(MaterialOrigin::Repost));
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(240)).await;
                    let origin = match (tid - super::acceptance::FIXTURE_BASE) % 3 {
                        0 => MaterialOrigin::Original,
                        1 => MaterialOrigin::Adapted,
                        _ => MaterialOrigin::Unset,
                    };
                    return Ok(Some(origin));
                }
                retry_transient(|| skins::material_origin(tid)).await
            };
            let (task, handle) = Task::perform(request, move |result| {
                Message::Skin(SkinMessage::Origin(revision, id, asset.clone(), result))
            }).abortable();
            self.origin_jobs.insert(item.asset, Request { id, started: now, _handle: handle.abort_on_drop() });
            tasks.push(task);
        }
        tasks
    }

    fn needs_thumbnail(&self, item: &Listing) -> bool {
        !self.deferred_fixture(&item.asset)
            && !self.catalog.textures.unavailable(&item.asset)
            && !self.catalog.stage.as_ref().is_some_and(|stage| stage.ready.contains_key(&item.asset))
            && !self.thumbnail(item).is_some_and(|thumb| cache_fresh(thumb.checked_at))
    }

    fn thumb_failure(&self, asset: &Asset) -> Option<Retry> {
        self.failed_thumbs.iter().find_map(|(key, retry)| (key == asset).then_some(*retry))
    }

    fn thumbnail(&self, item: &Listing) -> Option<&Thumbnail> {
        self.thumbs.iter().find(|thumb| thumb.asset == item.asset
            && usable_hash(item, thumb.texture_hash.as_deref()))
    }

    pub fn view(
        &self,
        width: f32,
        height: f32,
        animate: bool,
        active: bool,
        glass: Color,
    ) -> Element<'_, Message> {
        let progress = if animate {
            self.detail_progress(Instant::now())
        } else {
            f32::from(self.detail_open)
        };
        let composited = !matches!(crate::renderer::diagnostics::detect_render_backend(),
            crate::renderer::diagnostics::RenderBackendStatus::TinySkiaFallback { .. });
        let list_opacity = if composited { 1.0 - progress } else { f32::from(progress < 0.5) };
        let detail_opacity = if composited { progress } else { f32::from(progress >= 0.5) };
        let browse = dialog::inert(
            container(self.browse(width, animate && active))
                .center_x(Length::Fill)
                .height(Length::Fill)
                .into(),
            self.detail_open || self.transition.is_some(),
        );
        let mut pages = stack![dialog::morph(
            browse, 1.0 - 0.024 * progress, list_opacity, Color::TRANSPARENT,
        )];
        if (self.detail_open || self.transition.is_some())
            && let Some(item) = self.selected.as_ref()
        {
            let detail = self.detail(item, width, height, animate, animate && active && self.detail_open, glass);
            if let Some(clicked) = self.detail_clicked.take() {
                super::record_event("skin_detail_layout_ready", serde_json::json!({
                    "us": clicked.elapsed().as_micros(),
                }));
            }
            pages = pages.push(dialog::morph(
                dialog::inert(detail, !self.detail_open),
                0.957 + 0.043 * progress, detail_opacity, Color::TRANSPARENT,
            ));
        }
        container(pages.width(Length::Fill).height(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .clip(true)
            .into()
    }

    fn listing_row<'a>(&'a self, item: &'a Listing, verified: bool) -> Element<'a, Message> {
        let thumbnail = self.thumbnail(item);
        let picture: Element<'_, Message> = if let Some(thumb) = thumbnail {
            image(thumb.image.clone())
                .width(44)
                .height(44)
                .filter_method(image::FilterMethod::Nearest)
                .into()
        } else {
            let kind = if self.thumb_failure(&item.asset).is_some() { IconKind::Refresh } else { IconKind::Skin };
            icon_canvas(kind, 15.0, Color { a: 0.42, ..TEXT_MUTED })
        };
        let mut name = row![Ellipsized {
            value: &item.title,
            size: Pixels(14.0),
            color: TEXT_PRIMARY,
            align: alignment::Horizontal::Left,
        }.element()].spacing(6).align_y(Alignment::Center);
        if matches!(item.asset, Asset::LittleSkin(_)) {
            let badge: Element<'_, Message> = self.origin(&item.asset).material().map_or_else(
                || Space::with_width(ORIGIN_BADGE_WIDTH).into(),
                |origin| container(origin_badge(origin)).width(ORIGIN_BADGE_WIDTH).into(),
            );
            name = name.push(badge);
        }
        let date = text(item.uploaded.as_deref().unwrap_or(""))
            .size(11).height(15).color(TEXT_MUTED).wrapping(text::Wrapping::None);
        let title = column![name, date].spacing(2).width(Length::FillPortion(4));
        let uploader = Ellipsized {
            value: item.uploader.as_deref().unwrap_or(""),
            size: Pixels(12.0),
            color: TEXT_SECONDARY,
            align: alignment::Horizontal::Right,
        }.element();
        let entry = button(
            row![
                container(picture).center(44),
                container(title).clip(true),
                container(uploader).width(Length::FillPortion(2))
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .height(ROW_HEIGHT - 2.0)
        .padding([2, 9])
        .style(skin_row_button_style)
        .on_press_maybe(verified.then(|| Message::Skin(SkinMessage::Pick(item.asset.clone()))));
        entry.into()
    }

    fn browse(&self, width: f32, animate: bool) -> Element<'_, Message> {
        let now = Instant::now();
        let source_position = if animate {
            self.source_position(now)
        } else {
            f32::from(self.source == Source::Minecraft)
        };
        let tab_width = 128.0;
        let tab_gap = 12.0;
        let option = |label, source| {
            let emphasis = if source == Source::Minecraft { source_position } else { 1.0 - source_position };
            button(container(text(label).size(13)).center(Length::Fill))
                .width(tab_width)
                .height(32)
                .padding([4, 8])
                .style(move |theme: &Theme, status| {
                    let accent = theme.palette().primary;
                    let color = super::appearance::mix(TEXT_SECONDARY.scale_alpha(0.83), accent, emphasis);
                    button::Style {
                        text_color: if status == button::Status::Hovered {
                            super::appearance::mix(color, TEXT_PRIMARY, 0.28)
                        } else {
                            color
                        },
                        ..Default::default()
                    }
                })
                .on_press(Message::Skin(SkinMessage::Source(source)))
        };
        let selector = stack![
            row![
                option("LittleSkin皮肤站", Source::LittleSkin),
                option("正版皮肤", Source::Minecraft),
            ].spacing(tab_gap),
            tab_indicator(tab_width / 2.0 + (tab_width + tab_gap) * source_position, 31.0),
        ].width(2.0 * tab_width + tab_gap).height(35);

        let little = self.source == Source::LittleSkin;
        let search_width = (width - 80.0).clamp(200.0, 380.0);
        let input = text_input(
            if little {
                "搜索皮肤"
            } else {
                "输入正版玩家名称"
            },
            &self.query,
        )
        .width(search_width)
        .id(text_input::Id::new("skin-query"))
        .size(14)
        .padding([8, 12])
        .animate_focus(animate)
        .style(glass_input_style)
        .on_input(|query| Message::Skin(SkinMessage::Query(query)))
        .on_submit(Message::Skin(SkinMessage::Search));
        let search = dialog::watch_focus(input.into(), |focused| {
            Message::Skin(SkinMessage::Focus(focused))
        });

        let start = self.catalog.first.saturating_sub(OVERSCAN).min(self.catalog.list.len());
        let visible = if self.catalog.visible == 0 { 8 } else { self.catalog.visible };
        let end = (self.catalog.first + visible + OVERSCAN).min(self.catalog.list.len());
        let panel_width = (width * 0.81).clamp(300.0, 1140.0);
        let mut entries = keyed_column![].width(Length::Fill);
        for item in &self.catalog.list[start..end] {
            let entry = self.listing_row(item, true);
            let key = match item.asset {
                Asset::LittleSkin(tid) => Some(tid),
                Asset::Minecraft(..) => None,
            };
            entries = entries.push((self.list_generation, key), container(entry).height(ROW_HEIGHT));
        }
        let rows = column![
            Space::with_height(ROW_HEIGHT * start as f32),
            entries,
            Space::with_height(ROW_HEIGHT * (self.catalog.list.len() - end) as f32),
        ].width(Length::Fill);
        let generation = self.list_generation;
        let shift = self.catalog.anchor_shift;
        let results = super::scroll::vertical(rows, Length::Fill, animate)
            .id(scrollable::Id::new("skin-list"))
            .scroll_keys(!self.focused)
            .content_anchor(
                generation,
                shift,
                self.catalog.last_scroll.map_or(0.0, |(_, y)| y),
                self.catalog.navigation_range,
            )
            .on_scroll(move |view| Message::Skin(SkinMessage::Scroll(generation, shift, view)));
        let results = if self.source == Source::LittleSkin { results.local_vertical_rail() } else { results };
        let results = if self.catalog.prefetched_page.is_some() || self.catalog.empty_pages >= EMPTY_PAGE_BUDGET
            || self.catalog.retry.is_some_and(|retry| retry.reason.transient()
                && retry.attempts >= AUTO_RETRIES)
        {
            results.on_scroll_forward(move || Message::Skin(SkinMessage::ScrollForward(generation)))
        } else {
            results
        };
        let mut results = stack![results].width(Length::Fill).height(Length::Fill);
        let staged = self.catalog.prefetched_page.as_ref().filter(|_| {
            self.catalog.stage.as_ref().is_some_and(|stage| stage.publish) && self.catalog.first == 0
                && self.catalog.list.len() < visible
        });
        if staged.is_some() || !self.refresh_rows.is_empty() {
            let items = staged.map_or(self.refresh_rows.as_slice(), |(_, page)| page.items.as_slice());
            let mut seen_textures = HashSet::new();
            let mut pending = column![].width(Length::Fill);
            for item in items.iter()
                .filter(|item| item.texture_hash.as_ref().is_none_or(|hash| seen_textures.insert((hash, item.model_hint))))
                .take(visible.saturating_sub(self.catalog.list.len()))
            {
                pending = pending.push(container(self.listing_row(item, false)).height(ROW_HEIGHT));
            }
            results = results.push(dialog::inert(container(pending).width(Length::Fill).padding(iced::Padding {
                top: self.catalog.list.len() as f32 * ROW_HEIGHT, right: 16.0, ..iced::Padding::ZERO
            }).into(), true));
        } else if self.pending && self.catalog.list.is_empty() {
            results = results.push(container(super::loader::view(animate)).center(Length::Fill));
        }
        container(
            column![
                container(selector).center_x(Length::Fill),
                container(search).center_x(Length::Fill),
                results,
            ]
            .spacing(12)
            .height(Length::Fill),
        )
        .max_width(panel_width)
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(iced::Padding {
            top: 7.0,
            bottom: 9.0,
            left: 13.0,
            right: 13.0,
        })
        .into()
    }

    fn detail<'a>(&'a self, item: &'a Listing, width: f32, height: f32, motion: bool, animate: bool, glass_tint: Color) -> Element<'a, Message> {
        let stacked = width < 525.0;
        let canvas_height = ((height - 174.0) * if stacked { 0.62 } else { 0.83 })
            .clamp(185.0, 620.0);
        let content_width = (width * 0.82).clamp(240.0, 1100.0);
        let back = button(button_icon(IconKind::Back, 18.0))
            .padding(7)
            .style(icon_button_style)
            .on_press(Message::Skin(SkinMessage::Back));
        let preview: Element<'_, Message> = if let Some(skin) = &self.skin {
            let progress = self.texture_arrived.map_or(1.0, |at| {
                motion::ease_out(motion::progress(at, Instant::now(), TEXTURE_FADE))
            });
            dialog::morph(skin::view(skin, animate, canvas_height, progress),
                0.959 + 0.041 * progress, progress, Color::TRANSPARENT)
        } else if let Some(error) = self.detail_error {
            container(text(error).size(14).color(TEXT_MUTED))
                .center_x(Length::Fill).center_y(canvas_height).into()
        } else {
            container(super::loader::view(motion && self.detail_open))
                .center_x(Length::Fill).center_y(canvas_height).into()
        };
        let preview = container(preview).padding([4, 8]).style(|theme: &iced::Theme| {
            let palette = theme.palette();
            container::Style {
                background: Some(Color { a: 0.38, ..palette.background }.into()),
                border: Border {
                    radius: 23.0.into(), width: 1.0,
                    color: Color { a: 0.19, ..palette.primary },
                },
                ..Default::default()
            }
        });
        let current = self.skin.as_ref();
        let field = |label: &'static str, value: String, muted: bool| {
            row![
                text(label).size(12).color(TEXT_MUTED).width(68),
                text(value).size(if muted { 12 } else { 14 })
                    .wrapping(text::Wrapping::WordOrGlyph)
                    .color(if muted { TEXT_MUTED } else { TEXT_PRIMARY }),
            ].align_y(Alignment::Center).spacing(7)
        };
        let mut fields = column![field("名称", item.title.clone(), false)].spacing(10);
        if let Some(date) = current.and_then(|skin| skin.uploaded.as_ref()).or(item.uploaded.as_ref()) {
            fields = fields.push(field("上传时间", date.clone(), true));
        }
        if matches!(item.asset, Asset::Minecraft(..)) {
            fields = fields.push(field("所属玩家", item.title.clone(), false));
        } else if let Some(uploader) = current.and_then(|skin| skin.uploader.as_ref()).or(item.uploader.as_ref()) {
            fields = fields.push(field("上传者", uploader.clone(), false));
        }
        let model = current.filter(|skin| !skin.uncertain).map(|skin| skin.model).or(item.model_hint);
        let model = match model {
            Some(Model::Classic) => "Steve",
            Some(Model::Slim) => "Alex",
            None => "未知",
        };
        fields = fields.push(field("适用模型", model.into(), false));
        let link = match item.asset {
            Asset::LittleSkin(tid) if tid != 0 => {
                fields = fields.push(row![
                    text("材质来源").size(12).color(TEXT_MUTED).width(68),
                    self.origin(&item.asset).detail(),
                ].spacing(7).align_y(Alignment::Center));
                fields = fields.push(field("TID", tid.to_string(), false));
                Some(format!("https://littleskin.cn/skinlib/show/{tid}"))
            }
            _ => None,
        };
        let action = |icon, label| row![icon_canvas(icon, 15.0, TEXT_PRIMARY), text(label).size(13)]
            .spacing(5).align_y(Alignment::Center);
        let download = button(container(action(IconKind::Download,
                if self.saving { "正在保存" } else { "下载皮肤源文件" })).center(Length::Fill))
            .width(Length::FillPortion(1)).height(47).padding(4).style(primary_button_style)
            .on_press_maybe((self.skin.is_some() && !self.saving).then_some(Message::Skin(SkinMessage::Save)));
        let mut actions = row![download].spacing(8);
        if let Some(url) = link {
            actions = actions.push(button(container(action(IconKind::External, "查看源贴")).center(Length::Fill))
                .width(Length::FillPortion(1)).height(47).padding(4).style(glass_button_style)
                .on_press(Message::OpenExternalUrl(url)));
        }
        fields = fields.push(container(actions).padding([7, 0]));
        let content: Element<'_, Message> = if stacked {
            column![preview, fields].spacing(14).align_x(Alignment::Center).into()
        } else {
            row![
                container(preview).width(Length::FillPortion(5)),
                container(fields).width(Length::FillPortion(4)),
            ]
            .spacing((width * 0.029).clamp(14.0, 39.0))
            .align_y(Alignment::Center)
            .into()
        };
        let content = container(content).width(Length::Fill).max_width(content_width);
        let content = dialog::responsive(content.into(), motion);
        let body: Element<'_, Message> = if stacked || height < 505.0 {
            super::scroll::vertical(container(content).center_x(Length::Fill), Length::Fill, motion).into()
        } else {
            container(content).center(Length::Fill).into()
        };
        let mut header = row![back, Space::with_width(Length::Fill)].align_y(Alignment::Center);
        if current.is_some_and(|skin| skin.hd) {
            let warning_width = (width * 0.57).clamp(166.0, 350.0);
            let warning_height = if warning_width < 240.0 { 65.0 } else { 49.0 };
            let glass = crate::renderer::glass_shader::skin_notice_glass(
                warning_width, warning_height, glass_tint,
            );
            let note = container(row![
                icon_canvas(IconKind::About, 17.0, WARNING),
                text("该材质为高清材质，需要在游戏安装\"万用皮肤补丁\"才能正常显示")
                    .size(12).color(TEXT_PRIMARY),
            ].spacing(8).align_y(Alignment::Center)).padding([6, 10]).center(Length::Fill);
            header = header.push(stack![glass, note].width(warning_width).height(warning_height));
        }
        container(column![header, body].spacing(7).height(Length::Fill))
        .padding([8, 14])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }
}

type LineParagraph = <Renderer as paragraph::Renderer>::Paragraph;

#[derive(Default)]
struct LineLayout {
    value: String,
    width: f32,
    font: Option<iced::Font>,
    paragraph: LineParagraph,
}

struct Ellipsized<'a> {
    value: &'a str,
    size: Pixels,
    color: Color,
    align: alignment::Horizontal,
}

impl<'a> Ellipsized<'a> {
    fn element(self) -> Element<'a, Message> {
        Element::new(self)
    }

    fn fit(&self, font: iced::Font, width: f32) -> LineParagraph {
        let shape = |content: &str| LineParagraph::with_text(paragraph::Text {
            content,
            bounds: Size::INFINITY,
            size: self.size,
            line_height: paragraph::LineHeight::default(),
            font,
            horizontal_alignment: self.align,
            vertical_alignment: alignment::Vertical::Top,
            shaping: paragraph::Shaping::Advanced,
            wrapping: paragraph::Wrapping::None,
        });
        let full = shape(self.value);
        if full.min_width() <= width {
            return full;
        }

        let mut best = shape("…");
        if best.min_width() > width {
            return shape("");
        }
        let ends: Vec<_> = self.value.grapheme_indices(true).map(|(index, _)| index).collect();
        let (mut low, mut high) = (1, ends.len());
        while low < high {
            let middle = low + (high - low) / 2;
            let candidate = format!("{}…", self.value[..ends[middle]].trim_end());
            let measured = shape(&candidate);
            if measured.min_width() <= width {
                best = measured;
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        best
    }
}

impl Widget<Message, Theme, Renderer> for Ellipsized<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<LineLayout>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(LineLayout::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(&self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        let max_width = limits.max().width;
        let font = renderer.default_font();
        let state = tree.state.downcast_mut::<LineLayout>();
        if state.width != max_width || state.font != Some(font) || state.value != self.value {
            state.paragraph = self.fit(font, max_width);
            self.value.clone_into(&mut state.value);
            state.width = max_width;
            state.font = Some(font);
        }
        let line_height = paragraph::LineHeight::default().to_absolute(self.size).0;
        layout::Node::new(limits.resolve(
            Length::Fill, Length::Shrink, Size::new(state.paragraph.min_width(), line_height),
        ))
    }

    fn draw(&self, tree: &Tree, renderer: &mut Renderer, _theme: &Theme,
        _style: &renderer::Style, layout: Layout<'_>, _cursor: mouse::Cursor, viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        let x = match self.align {
            alignment::Horizontal::Left => bounds.x,
            alignment::Horizontal::Right => bounds.x + bounds.width,
            alignment::Horizontal::Center => bounds.center_x(),
        };
        let state = tree.state.downcast_ref::<LineLayout>();
        renderer.fill_paragraph(&state.paragraph, Point::new(x, bounds.y), self.color, clip);
    }
}

fn origin_badge(origin: MaterialOrigin) -> Element<'static, Message> {
    let (label, background) = match origin {
        MaterialOrigin::Original => ("原创", Color::from_rgb8(28, 116, 74)),
        MaterialOrigin::Adapted | MaterialOrigin::Repost => ("转载", Color::from_rgb8(72, 82, 95)),
        MaterialOrigin::Unset => ("未设置来源", Color::from_rgb8(121, 99, 54)),
    };
    container(text(label).size(11).color(Color::WHITE).wrapping(text::Wrapping::None))
        .padding([2, 7])
        .style(move |_| container::Style {
            background: Some(background.into()),
            border: Border::default().rounded(999.0),
            ..Default::default()
        })
        .into()
}

async fn retry_transient<T, F: Future<Output = Result<T, ResourceError>>>(
    mut request: impl FnMut() -> F,
) -> Result<T, ResourceError> {
    match request().await {
        Err(ResourceError::Unavailable | ResourceError::Timeout) => {
            tokio::time::sleep(Duration::from_millis(280)).await;
            request().await
        }
        result => result,
    }
}

#[cfg(windows)]
pub(super) fn ime_composing() -> bool {
    use std::ffi::c_void;
    use winapi::shared::windef::HWND;
    use winapi::um::winuser::GetFocus;

    #[cfg_attr(target_env = "gnu", link(name = "winapi_imm32"))]
    #[cfg_attr(not(target_env = "gnu"), link(name = "imm32"))]
    unsafe extern "system" {
        fn ImmGetContext(window: HWND) -> *mut c_void;
        fn ImmReleaseContext(window: HWND, context: *mut c_void) -> i32;
        fn ImmGetCompositionStringW(
            context: *mut c_void,
            index: u32,
            buffer: *mut c_void,
            len: u32,
        ) -> i32;
    }
    const GCS_COMPSTR: u32 = 0x0008;
    unsafe {
        let window = GetFocus();
        if window.is_null() {
            return false;
        }
        let context = ImmGetContext(window);
        if context.is_null() {
            return false;
        }
        let composing = ImmGetCompositionStringW(context, GCS_COMPSTR, std::ptr::null_mut(), 0) > 0;
        ImmReleaseContext(window, context);
        composing
    }
}

#[cfg(not(windows))]
pub(super) fn ime_composing() -> bool {
    false
}

fn position(
    transition: Option<(Instant, f32)>,
    target: f32,
    now: Instant,
    duration: Duration,
) -> f32 {
    transition.map_or(target, |(start, from)| {
        let t = motion::ease_out(motion::progress(start, now, duration));
        from + (target - from) * t
    })
}

fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, &'static str> + Send + 'static,
    complete: impl Fn(Result<T, &'static str>) -> SkinMessage + Send + 'static,
) -> Task<Message> {
    Task::perform(
        async move {
            tokio::task::spawn_blocking(work)
                .await
                .unwrap_or(Err("皮肤操作中断"))
        },
        move |result| Message::Skin(complete(result)),
    )
}

#[cfg(test)]
mod stability_tests {
    use super::*;

    fn item(tid: u64) -> Listing {
        Listing {
            title: format!("样本 {tid}"), asset: Asset::LittleSkin(tid), model_hint: Some(Model::Classic),
            hd_hint: Some(false), texture_hash: None, uploader: None, uploaded: None,
        }
    }

    #[test]
    fn a_filtered_run_resumes_on_forward_input_and_reaches_real_end() {
        let mut browser = SkinBrowser { active: true, ..Default::default() };
        let mut toasts = ToastQueue::default();
        for page in 1..=3 {
            let result = SearchPage { items: vec![], filtered: 20, next: Pagination::More(page + 1) };
            browser.append_page(page, result);
        }
        assert_eq!(browser.catalog.empty_pages, EMPTY_PAGE_BUDGET);
        assert_eq!(browser.catalog.next_page, Some(4));
        let _ = browser.next_work();
        assert!(!browser.pending);

        let _ = browser.update(SkinMessage::ScrollForward(browser.list_generation), false, &mut toasts);
        assert!(browser.pending);
        let result = SearchPage { items: vec![item(8), item(8)], filtered: 0, next: Pagination::End };
        let _ = browser.update(SkinMessage::Results(browser.revision, 4, Ok(result)), false, &mut toasts);
        assert!(!browser.pending);
        assert!(browser.catalog.list.is_empty());
        browser.catalog.stage.as_mut().unwrap().ready.insert(Asset::LittleSkin(8), ([8; 32], Instant::now()));
        assert_eq!(browser.publish_ready(Instant::now()), Some(Pagination::End));
        assert_eq!(browser.catalog.list.len(), 1);
        assert_eq!(browser.catalog.pagination, Some(Pagination::End));
    }

    #[tokio::test]
    async fn transient_catalog_failure_keeps_rows_and_query_revert_keeps_viewport() {
        let mut browser = SkinBrowser {
            active: true,
            pending: true,
            catalog: Catalog {
                next_page: Some(2), pagination: Some(Pagination::More(2)),
                list: vec![item(8)], seen: HashSet::from([Asset::LittleSkin(8)]),
                last_scroll: Some((Instant::now(), 30.0)), ..Default::default()
            },
            ..Default::default()
        };
        let mut toasts = ToastQueue::default();
        let revision = browser.revision;
        let _ = browser.update(
            SkinMessage::Results(revision, 2, Err(CatalogError::Resource(ResourceError::Timeout))),
            false, &mut toasts,
        );
        assert_eq!(browser.catalog.next_page, Some(2));
        assert!(!browser.pending);
        assert!(browser.retry_task.is_some());
        let _ = browser.update(SkinMessage::Query("other".into()), false, &mut toasts);
        let _ = browser.update(SkinMessage::Results(revision, 2, Ok(SearchPage {
            items: vec![item(14)], filtered: 0, next: Pagination::End,
        })), false, &mut toasts);
        let _ = browser.update(SkinMessage::Query(String::new()), false, &mut toasts);
        assert_eq!(browser.catalog.list[0].asset, Asset::LittleSkin(8));
        assert_eq!(browser.catalog.list.len(), 1);
        assert_eq!(browser.catalog.last_scroll.unwrap().1, 30.0);
        browser.catalog.retry.as_mut().unwrap().failed_at -= Duration::from_secs(1);
        let _ = browser.next_work();
        assert!(browser.pending);
    }

    #[test]
    fn blank_search_restores_the_same_recommendations_and_offset() {
        let mut browser = SkinBrowser {
            query: "test".into(),
            catalog: Catalog {
                list: vec![item(8), item(5), item(9)],
                pagination: Some(Pagination::End),
                last_scroll: Some((Instant::now(), 35.0)),
                ..Default::default()
            },
            ..Default::default()
        };
        let _ = browser.submit_search();
        assert!(browser.catalog.list.is_empty());
        browser.query.clear();
        let _ = browser.submit_search();
        assert_eq!(browser.catalog.list.iter().map(|row| little_id(&row.asset)).collect::<Vec<_>>(),
            vec![Some(8), Some(5), Some(9)]);
        assert_eq!(browser.catalog.last_scroll.unwrap().1, 35.0);
    }

    #[test]
    fn prepared_rows_overtake_one_slow_candidate_without_reordering_existing_rows() {
        let now = Instant::now();
        let mut browser = SkinBrowser::default();
        browser.stage_page(1, SearchPage {
            items: vec![item(1), item(2), item(3)], next: Pagination::End, filtered: 0,
        }, now);
        let ready = &mut browser.catalog.stage.as_mut().unwrap().ready;
        ready.insert(Asset::LittleSkin(2), ([2; 32], now));
        ready.insert(Asset::LittleSkin(3), ([3; 32], now));
        assert_eq!(browser.publish_ready(now), None);
        assert_eq!(browser.catalog.list[0].asset, Asset::LittleSkin(2));
        browser.catalog.stage.as_mut().unwrap().ready.insert(Asset::LittleSkin(1), ([1; 32], now));
        assert_eq!(browser.publish_ready(now), Some(Pagination::End));
        assert_eq!(browser.catalog.list.iter().map(|row| row.asset.clone()).collect::<Vec<_>>(),
            vec![Asset::LittleSkin(2), Asset::LittleSkin(3), Asset::LittleSkin(1)]);
    }

    #[test]
    fn recommendation_pool_samples_distinct_bands_and_resumes_forward() {
        let mut rng = ChaCha8Rng::seed_from_u64(9);
        let mut pages = RecommendationPages::new(&mut rng);
        let mut page = pages.take_sample().unwrap();
        let mut sampled = Vec::new();
        for _ in 0..4 {
            sampled.push(page);
            let Pagination::More(next) = pages.after(page, Pagination::More(page + 1), false)
                else { panic!("expected another page"); };
            page = next;
        }
        let mut bands: Vec<_> = sampled.iter().map(|page| (page - 1) / 8).collect();
        bands.sort_unstable();
        assert_eq!(bands, vec![0, 1, 2, 3]);
        assert_eq!(page, sampled.iter().max().unwrap() + 1);
    }

    #[test]
    fn prefetch_reserves_a_slot_for_rows_entering_the_viewport() {
        let rows = [item(1), item(2), item(3), item(3), item(4)];
        let refs = rows.iter().collect::<Vec<_>>();
        let (_, handle) = Task::<Message>::none().abortable();
        let running = HashMap::from([(
            rows[0].asset.clone(),
            Request { id: 1, started: Instant::now(), _handle: handle },
        )]);
        let planned = ready_jobs(&refs, 2, 4, &running, |_| true);
        assert_eq!(planned.iter().map(|row| little_id(&row.asset)).collect::<Vec<_>>(),
            vec![Some(2), Some(3)]);
        let urgent = ready_jobs(&refs, 5, 4, &running, |_| true);
        assert_eq!(urgent.iter().map(|row| little_id(&row.asset)).collect::<Vec<_>>(),
            vec![Some(2), Some(3), Some(4)]);
    }

    #[test]
    fn a_large_scroll_makes_room_for_visible_thumbnails_without_cancelling_nearby_work() {
        let rows = [item(1), item(2), item(3)];
        let ordered = rows.iter().collect::<Vec<_>>();
        let mut running = [2, 8, 9].into_iter().map(|tid| {
            let (_, handle) = Task::<Message>::none().abortable();
            (Asset::LittleSkin(tid), Request { id: tid, started: Instant::now(), _handle: handle })
        }).collect();

        make_room_for_visible(&mut running, &ordered, 3, 2);
        assert!(running.contains_key(&rows[1].asset));
        assert_eq!(running.len(), 1);
    }

    #[test]
    fn prefetch_accounts_for_speed_response_time_and_png_budget() {
        let now = Instant::now();
        let mut browser = SkinBrowser::default();
        assert_eq!(browser.prefetch_rows(8, now), 12);
        browser.scroll_speed = Some((now, 2500.0));
        assert_eq!(browser.prefetch_rows(8, now), 16);
        browser.load_time = Some(1.3);
        assert_eq!(browser.prefetch_rows(8, now), 8);
        browser.originals.push_front(Original {
            asset: Asset::LittleSkin(7), texture_hash: None, checked_at: None,
            png: vec![0; 1024 * 1024].into(), identity: None,
        });
        assert_eq!(browser.prefetch_rows(8, now), 2);
    }

    #[test]
    fn staged_page_can_prepare_previews_before_rows_append() {
        let mut browser = SkinBrowser {
            active: true,
            catalog: Catalog {
                visible: 1, list: vec![item(1)], seen: HashSet::from([Asset::LittleSkin(1)]),
                prefetched_page: Some((2, SearchPage {
                    items: vec![item(1), item(3), item(3), item(4)],
                    next: Pagination::End, filtered: 0,
                })), ..Default::default()
            },
            ..Default::default()
        };
        let _ = browser.next_work();
        assert!(browser.thumbnails_running.contains_key(&Asset::LittleSkin(3)));
        assert!(!browser.origin_jobs.contains_key(&Asset::LittleSkin(3)));
        assert_eq!(browser.catalog.list.len(), 1);
    }

    #[test]
    fn thumbnail_backoff_has_a_budget_and_only_permanent_errors_are_excluded() {
        let mut retry = Retry::record(ResourceError::RateLimited, None);
        assert!(!retry.ready(Instant::now()));
        assert!(retry.ready(retry.ready_at().unwrap()));
        for _ in 0..AUTO_RETRIES {
            retry = Retry::record(ResourceError::Unavailable, Some(retry));
        }
        assert!(retry.ready_at().is_none());
        assert!(!ResourceError::Timeout.exclude());
        assert!(ResourceError::Missing.exclude());
        assert!(ResourceError::NotSkin.exclude());
    }
}
