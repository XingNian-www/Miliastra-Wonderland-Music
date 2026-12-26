use super::{CandidateEligibility, PickedCandidate, SearchCandidate};
use miliastra_playback::{ProviderId, TrackKey, keyword_match_score};

/// 保留平台明确拒绝的曲目键，避免补搜或本地旧记录把它们重新列为可选。
#[derive(Default)]
pub(crate) struct PlainSearch {
    pub(super) picked: Option<PickedCandidate>,
    pub(super) restricted: Vec<TrackKey>,
    pub(super) direct: bool,
}

impl PlainSearch {
    /// 只在交互点歌中允许低分推荐，仍须经过正常确认窗口。
    pub(super) fn recommend<E>(
        keyword: &str,
        source: &str,
        mut search: impl FnMut(&str) -> Result<Option<Vec<SearchCandidate>>, E>,
    ) -> Result<Self, E> {
        let mut first = search(keyword)?.unwrap_or_default();
        let mut result = Self::default();
        // 定位符只认同一平台的精确键；不能因标题相似、补搜或本地记录改播另一首。
        let keyword = keyword.trim();
        let bvid = miliastra_playback::bilibili_normalize_bvid(keyword);
        let exact_id = first.iter().any(|item| {
            item.track_ref.key.provider.as_str() == source && item.track_ref.key.id == keyword
        });
        if bvid.is_some() || looks_like_locator(keyword) || exact_id {
            result.direct = true;
            // 年份等短数字也可能是歌名；没有同键曲目时只保留完全同名的音乐，不放宽视频定位。
            let numeric_title = !exact_id
                && source != "bilibili"
                && (1..=4).contains(&keyword.len())
                && keyword.bytes().all(|ch| ch.is_ascii_digit());
            first.retain(|item| {
                let key = &item.track_ref.key;
                key.provider.as_str() == source
                    && (keyword == key.to_string()
                        || (numeric_title && keyword == item.metadata.title.trim())
                        || (key.provider == ProviderId::Bilibili
                            && bvid.as_deref() == Some(key.id.as_str()))
                        || (bvid.is_none() && keyword == key.id))
            });
        }
        result.filter(source, &mut first);
        if result.direct {
            result.picked = (!first.is_empty()).then(|| pick_at(first, 0));
            return Ok(result);
        }
        let mut best = best_strict_index(keyword, &first);
        if best.is_none()
            && matches!(source, "qqmusic" | "netease")
            && let Some(query) = retry_keyword(keyword)
        {
            let mut second = match search(&query) {
                Ok(items) => items.unwrap_or_default(),
                Err(error) if first.is_empty() && result.restricted.is_empty() => {
                    return Err(error);
                }
                Err(_) => Vec::new(),
            };
            result.filter(source, &mut second);
            first.retain(|item| !result.restricted.contains(&item.track_ref.key));
            // 仅补搜有明确匹配或原列表没有可选项时替换整份快照，绝不拼接序号。
            best = best_strict_index(keyword, &second);
            if best.is_some() || first.is_empty() {
                first = second;
            }
        }
        let best = best.or_else(|| {
            first
                .iter()
                .enumerate()
                .map(|(index, item)| (weak_score(keyword, item), std::cmp::Reverse(index)))
                .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
                .map(|(_, index)| index.0)
        });
        result.picked = best.map(|index| pick_at(first, index));
        Ok(result)
    }

    fn filter(&mut self, source: &str, items: &mut Vec<SearchCandidate>) {
        self.restricted.extend(
            items
                .iter()
                .filter(|item| {
                    item.track_ref.key.provider.as_str() != source || !is_playable_candidate(item)
                })
                .map(|item| item.track_ref.key.clone()),
        );
        items.retain(|item| !self.restricted.contains(&item.track_ref.key));
    }
}

fn looks_like_locator(keyword: &str) -> bool {
    let lower = keyword.to_ascii_lowercase();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|ch| ch.is_ascii_digit());
    lower.is_empty()
        || lower.contains("://")
        || lower.starts_with("www.")
        || [
            "b23.tv/",
            "bilibili.com/",
            "music.163.com/",
            "y.qq.com/",
            "kugou.com/",
        ]
        .iter()
        .any(|host| lower.contains(host))
        || lower.starts_with("bv")
        || lower.strip_prefix("av").is_some_and(digits)
        || digits(&lower)
        || lower.starts_with("id:")
        || lower.starts_with("id=")
        || (lower.len() == 32 && lower.bytes().all(|ch| ch.is_ascii_hexdigit()))
        || (lower.len() == 14
            && lower.starts_with("00")
            && lower.bytes().all(|ch| ch.is_ascii_alphanumeric()))
}

fn pick_at(items: Vec<SearchCandidate>, index: usize) -> PickedCandidate {
    let formatted = format_candidates(&items);
    PickedCandidate::with_snapshot(items[index].clone(), items, formatted)
}

pub(crate) fn pick_playable_candidate(
    keyword: &str,
    mut items: Vec<SearchCandidate>,
) -> Option<PickedCandidate> {
    items.retain(is_playable_candidate);
    let best = best_strict_index(keyword, &items)?;
    Some(pick_at(items, best))
}

fn best_strict_index(keyword: &str, items: &[SearchCandidate]) -> Option<usize> {
    let keyword = keyword.trim();
    let bvid = items
        .iter()
        .any(|item| item.track_ref.key.provider == ProviderId::Bilibili)
        .then(|| miliastra_playback::bilibili_normalize_bvid(keyword))
        .flatten();
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let key = &item.track_ref.key;
            let score = if keyword == key.id
                || keyword == key.to_string()
                || (key.provider == ProviderId::Bilibili
                    && bvid.as_deref() == Some(key.id.as_str()))
            {
                2.0
            } else {
                strict_score(keyword, item)
            };
            (score > 0.0).then_some((score, std::cmp::Reverse(index)))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, index)| index.0)
}

fn strict_score(keyword: &str, item: &SearchCandidate) -> f64 {
    let metadata = &item.metadata;
    if keyword_match_score(keyword, &metadata.title, &[]) == 0.0
        && keyword_match_score(keyword, &metadata.artists.join(" "), &[]) > 0.0
    {
        return 0.0;
    }
    keyword_match_score(keyword, &metadata.title, &metadata.artists)
}

pub(super) fn recommendation_score(keyword: &str, item: &SearchCandidate) -> f64 {
    let score = strict_score(keyword, item);
    if score > 0.0 {
        score
    } else {
        weak_score(keyword, item)
    }
}

/// 用有序相同字符占比比较拼写偏差和部分标题。限制长度，保证弱分低于最低强匹配分 0.5。
fn weak_score(keyword: &str, item: &SearchCandidate) -> f64 {
    fn chars(text: &str) -> Vec<char> {
        text.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .take(256)
            .collect()
    }
    let query = chars(keyword);
    let title = chars(&item.metadata.title);
    if query.is_empty() || title.is_empty() {
        return 0.0;
    }
    let mut lengths = vec![0; title.len() + 1];
    for ch in &query {
        let mut diagonal = 0;
        for (i, other) in title.iter().enumerate() {
            let old = lengths[i + 1];
            lengths[i + 1] = if ch == other {
                diagonal + 1
            } else {
                lengths[i].max(old)
            };
            diagonal = old;
        }
    }
    0.98 * lengths[title.len()] as f64 / (query.len() + title.len()) as f64
}

pub(super) fn is_playable_candidate(candidate: &SearchCandidate) -> bool {
    matches!(
        candidate.eligibility,
        CandidateEligibility::Eligible | CandidateEligibility::Unknown
    )
}

pub(crate) fn format_candidates(candidates: &[SearchCandidate]) -> String {
    candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| format!("{}. {}", index + 1, candidate.text))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn retry_keyword(keyword: &str) -> Option<String> {
    let (left, right) = keyword.split_once(['-', '－'])?;
    let (left, right) = (left.trim(), right.trim());
    if [left, right].iter().any(|part| {
        part.is_empty()
            || !part
                .chars()
                .all(|c| c.is_alphanumeric() || c.is_whitespace())
    }) || miliastra_playback::bilibili_normalize_bvid(keyword).is_some()
    {
        return None;
    }
    Some(format!("{left} {right}"))
}
