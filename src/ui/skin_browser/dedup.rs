
use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::time::Instant;

use crate::skins::{Asset, Listing, METADATA_TTL, MaterialOrigin};

pub(super) type Fingerprint = [u8; 32];

const ALTERNATIVE_LIMIT: usize = 96;

struct Row {
    index: usize,
    unavailable: bool,
    origin: Option<MaterialOrigin>,
    checked: Instant,
}

struct Alternative {
    fingerprint: Fingerprint,
    item: Listing,
    origin: Option<MaterialOrigin>,
    checked: Instant,
}

#[derive(Default)]
pub(super) struct Textures {
    rows: HashMap<Fingerprint, Row>,
    invalid: usize,
    assets: HashMap<Asset, Fingerprint>,
    alternatives: VecDeque<Alternative>,
}

impl Textures {
    pub(super) fn admit(
        &mut self, rows: &mut Vec<Listing>, item: Listing,
        fingerprint: Fingerprint, origin: Option<MaterialOrigin>, checked: Instant,
    ) -> bool {
        if self.rows.contains_key(&fingerprint) {
            self.store_alternative(Alternative { fingerprint, item, origin, checked });
            return false;
        }
        self.rows.insert(fingerprint, Row { index: rows.len(), unavailable: false, origin, checked });
        self.assets.insert(item.asset.clone(), fingerprint);
        rows.push(item);
        true
    }

    fn store_alternative(&mut self, choice: Alternative) {
        if let Some(index) = self.alternatives.iter().position(|old| old.item.asset == choice.item.asset) {
            self.alternatives.remove(index);
        }
        self.alternatives.push_back(choice);
        if self.alternatives.len() > ALTERNATIVE_LIMIT {
            self.alternatives.pop_front();
        }
    }

    pub(super) fn invalidate(&mut self, asset: &Asset) -> bool {
        self.forget_alternative(asset);
        let Some(row) = self.assets.get(asset).and_then(|key| self.rows.get_mut(key)) else {
            return false;
        };
        if !std::mem::replace(&mut row.unavailable, true) {
            self.invalid += 1;
        }
        true
    }

    pub(super) fn unavailable(&self, asset: &Asset) -> bool {
        self.assets.get(asset).and_then(|key| self.rows.get(key)).is_some_and(|row| row.unavailable)
    }

    pub(super) fn update_metadata(&mut self, item: &Listing) {
        if let Some(choice) = self.alternatives.iter_mut().find(|choice| choice.item.asset == item.asset) {
            if choice.item.texture_hash != item.texture_hash {
                choice.origin = None;
            }
            choice.item = item.clone();
        }
    }

    pub(super) fn checked(&mut self, asset: &Asset, identity: Fingerprint, checked: Instant) -> bool {
        if let Some(index) = self.alternatives.iter().position(|choice| &choice.item.asset == asset) {
            if self.alternatives[index].fingerprint != identity {
                self.alternatives.remove(index);
            } else {
                self.alternatives[index].checked = checked;
            }
        }
        let Some(old) = self.assets.get(asset).copied() else { return true; };
        if old == identity {
            let row = self.rows.get_mut(&old).expect("indexed texture");
            row.checked = checked;
            if std::mem::take(&mut row.unavailable) {
                self.invalid -= 1;
            }
            return true;
        }
        if self.rows.contains_key(&identity) {
            self.invalidate(asset);
            return false;
        }
        let row = self.rows.remove(&old).expect("indexed texture");
        self.alternatives.retain(|choice| choice.fingerprint != old);
        if row.unavailable {
            self.invalid -= 1;
        }
        self.rows.insert(identity, Row { checked, origin: None, unavailable: false, ..row });
        self.assets.insert(asset.clone(), identity);
        true
    }

    pub(super) fn rechecks(&self, now: Instant) -> impl Iterator<Item = &Listing> {
        self.alternatives.iter().filter(move |choice| {
            !fresh(choice.checked, now)
                && self.rows.get(&choice.fingerprint).is_some_and(|row| row.unavailable)
        }).map(|choice| &choice.item)
    }

    pub(super) fn retired(&self, protected: Range<usize>) -> Vec<usize> {
        if self.invalid == 0 {
            return Vec::new();
        }
        let mut indices: Vec<_> = self.rows.iter().filter_map(|(key, row)| {
            (row.unavailable && !protected.contains(&row.index)
                && !self.alternatives.iter().any(|choice| choice.fingerprint == *key))
                .then_some(row.index)
        }).collect();
        indices.sort_unstable_by(|a, b| b.cmp(a));
        indices
    }

    pub(super) fn classify(&mut self, asset: &Asset, origin: MaterialOrigin) {
        if let Some(row) = self.assets.get(asset).and_then(|key| self.rows.get_mut(key)) {
            row.origin = Some(origin);
        }
        if let Some(choice) = self.alternatives.iter_mut().find(|choice| &choice.item.asset == asset) {
            choice.origin = Some(origin);
        }
    }

    pub(super) fn has_alternative(&self, asset: &Asset) -> bool {
        self.alternatives.iter().any(|choice| &choice.item.asset == asset)
    }

    pub(super) fn unresolved<'a>(
        &'a self, list: &'a [Listing],
    ) -> impl Iterator<Item = &'a Listing> + 'a {
        self.alternatives.iter().flat_map(move |choice| {
            let current = self.rows.get(&choice.fingerprint)
                .filter(|row| row.origin.is_none()).map(|row| &list[row.index]);
            current.into_iter().chain((choice.origin.is_none()).then_some(&choice.item))
        })
    }

    pub(super) fn remove(&mut self, asset: &Asset, index: usize) {
        self.alternatives.retain(|choice| &choice.item.asset != asset);
        if let Some(key) = self.assets.remove(asset) {
            if self.rows.remove(&key).is_some_and(|row| row.unavailable) {
                self.invalid -= 1;
            }
            self.alternatives.retain(|choice| choice.fingerprint != key);
        }
        for row in self.rows.values_mut().filter(|row| row.index > index) {
            row.index -= 1;
        }
    }

    pub(super) fn forget_alternative(&mut self, asset: &Asset) {
        self.alternatives.retain(|choice| &choice.item.asset != asset);
    }

    pub(super) fn replace(
        &mut self, list: &mut [Listing], protected: Range<usize>, now: Instant,
    ) -> Vec<(Asset, Asset)> {
        let mut candidates: HashMap<Fingerprint, usize> = HashMap::new();
        for (index, choice) in self.alternatives.iter().enumerate() {
            let Some(row) = self.rows.get(&choice.fingerprint) else { continue; };
            if protected.contains(&row.index) || !fresh(choice.checked, now) {
                continue;
            }
            let better = row.origin.zip(choice.origin).is_some_and(|(current, alternative)|
                rank(&choice.item, Some(alternative)) < rank(&list[row.index], Some(current)));
            if row.unavailable || better {
                let best = candidates.entry(choice.fingerprint).or_insert(index);
                let previous = &self.alternatives[*best];
                if rank(&choice.item, choice.origin) < rank(&previous.item, previous.origin) {
                    *best = index;
                }
            }
        }
        let mut choices: Vec<_> = candidates.into_values().collect();
        choices.sort_unstable_by(|a, b| b.cmp(a));
        let mut replaced = Vec::new();
        let mut backups = Vec::new();
        for index in choices {
            let choice = self.alternatives.remove(index).expect("replacement index");
            let row = self.rows.get_mut(&choice.fingerprint).expect("replacement group");
            let new = choice.item.asset.clone();
            let old = std::mem::replace(&mut list[row.index], choice.item);
            self.assets.remove(&old.asset);
            self.assets.insert(new.clone(), choice.fingerprint);
            replaced.push((old.asset.clone(), new));
            if !row.unavailable {
                backups.push(Alternative {
                    fingerprint: choice.fingerprint, item: old, origin: row.origin, checked: row.checked,
                });
            }
            row.origin = choice.origin;
            row.checked = choice.checked;
            if std::mem::take(&mut row.unavailable) {
                self.invalid -= 1;
            }
        }
        for backup in backups {
            self.store_alternative(backup);
        }
        replaced
    }
}

fn fresh(checked: Instant, now: Instant) -> bool {
    now.saturating_duration_since(checked) < METADATA_TTL
}

fn rank(item: &Listing, origin: Option<MaterialOrigin>) -> (Reverse<u8>, i64, u64) {
    let quality = match origin {
        Some(MaterialOrigin::Original) => 3,
        Some(MaterialOrigin::Repost | MaterialOrigin::Adapted) => 2,
        Some(MaterialOrigin::Unset) => 1,
        None => 0,
    };
    let uploaded = item.uploaded.as_deref().and_then(|value| {
        chrono::DateTime::parse_from_rfc3339(value).ok().map(|time| time.timestamp())
            .or_else(|| chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")
                .ok().map(|time| time.and_utc().timestamp()))
    });
    let tid = match item.asset {
        Asset::LittleSkin(tid) => tid,
        Asset::Minecraft(..) => u64::MAX,
    };
    (Reverse(quality), uploaded.unwrap_or(i64::MAX), tid)
}


#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, uploaded: &str) -> Listing {
        Listing {
            asset: Asset::LittleSkin(id),
            title: format!("title {id}"),
            model_hint: None,
            hd_hint: None,
            texture_hash: None,
            uploader: Some(format!("author {id}")),
            uploaded: Some(uploaded.into()),
        }
    }

    #[test]
    fn late_original_replaces_all_metadata_in_place_when_offscreen() {
        let mut textures = Textures::default();
        let mut list = Vec::new();
        let now = Instant::now();
        let first = item(7, "2021-01-01 00:00:00");
        let second = item(9, "2020-05-07T02:00:00+08:00");
        assert!(textures.admit(&mut list, first.clone(), [3; 32], Some(MaterialOrigin::Repost), now));
        assert!(!textures.admit(&mut list, second.clone(), [3; 32], None, now));
        assert!(textures.replace(&mut list, 1..1, now).is_empty());
        textures.classify(&second.asset, MaterialOrigin::Original);
        assert!(textures.replace(&mut list, 0..1, now).is_empty());
        assert_eq!(textures.replace(&mut list, 1..1, now), vec![(first.asset, second.asset.clone())]);
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].title.as_str(), list[0].uploader.as_deref(), list[0].uploaded.as_deref()),
            (second.title.as_str(), second.uploader.as_deref(), second.uploaded.as_deref()));
    }

    #[test]
    fn confirmed_origins_rank_before_upload_age_and_ties_use_tid() {
        let original = Some(MaterialOrigin::Original);
        assert!(rank(&item(10, "2024-01-02T00:00:00Z"), original)
            < rank(&item(2, "2020-01-01T00:00:00Z"), Some(MaterialOrigin::Repost)));
        assert!(rank(&item(8, "2024-01-01T05:00:00+05:00"), original)
            < rank(&item(10, "2024-01-01T00:00:00Z"), original));
        assert!(rank(&item(10, "2023-01-01 00:00:00"), original)
            < rank(&item(2, "2024-01-01 00:00:00"), original));
    }

    #[test]
    fn invalid_original_uses_fresh_repost_and_protects_visible_slot() {
        let now = Instant::now();
        let mut textures = Textures::default();
        let mut list = Vec::new();
        let repost = item(1, "2020-01-02 00:00:00");
        let original = item(2, "2020-01-01 00:00:00");
        textures.admit(&mut list, repost.clone(), [7; 32], Some(MaterialOrigin::Repost), now);
        textures.admit(&mut list, original.clone(), [7; 32], Some(MaterialOrigin::Original), now);
        assert_eq!(textures.replace(&mut list, 1..1, now).len(), 1);
        assert!(textures.invalidate(&original.asset));
        let later = now + METADATA_TTL;
        assert!(textures.replace(&mut list, 1..1, later).is_empty());
        assert_eq!(textures.rechecks(later).next().unwrap().asset, repost.asset);
        assert!(textures.checked(&repost.asset, [7; 32], later));
        assert!(textures.replace(&mut list, 0..1, later).is_empty());
        assert_eq!(textures.replace(&mut list, 1..1, later), vec![(original.asset, repost.asset.clone())]);
        assert_eq!(list[0].uploader, repost.uploader);
    }

    #[test]
    fn changed_alternative_cannot_substitute_for_an_old_fingerprint() {
        let now = Instant::now();
        let mut textures = Textures::default();
        let mut list = Vec::new();
        let original = item(2, "2020-01-01 00:00:00");
        let repost = item(1, "2020-01-02 00:00:00");
        textures.admit(&mut list, original.clone(), [7; 32], Some(MaterialOrigin::Original), now);
        textures.admit(&mut list, repost.clone(), [7; 32], Some(MaterialOrigin::Repost), now);
        assert!(textures.checked(&repost.asset, [8; 32], now));
        textures.invalidate(&original.asset);
        assert!(textures.replace(&mut list, 1..1, now).is_empty());
        assert_eq!(textures.retired(1..1), vec![0]);
    }

}
