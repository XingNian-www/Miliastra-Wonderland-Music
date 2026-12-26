use super::{PickedCandidate, PlayerSearchError, SearchCandidate, pick_playable_candidate};

pub(super) fn search_and_pick(
    keyword: &str,
    source: &str,
    mut search: impl FnMut(&str) -> Result<Vec<SearchCandidate>, PlayerSearchError>,
) -> Result<Option<PickedCandidate>, PlayerSearchError> {
    let picked = pick_playable_candidate(keyword, search(keyword)?);
    if picked.is_some() || !matches!(source, "netease" | "qqmusic") {
        return Ok(picked);
    }
    let Some(query) = crate::features::song_request::plain::retry_keyword(keyword) else {
        return Ok(None);
    };
    // 平台查询放宽，推荐仍用原词校验，避免把内部连字符当成空格。
    let candidates = search(&query)?;
    Ok(pick_playable_candidate(keyword, candidates))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::playback::test_candidate;

    fn candidate(title: &str, id: &str) -> SearchCandidate {
        let mut item = test_candidate(title, &format!("miliastra://track/netease/{id}"));
        item.metadata.artists = vec!["XX Example".into(), "OtherArtist".into()];
        item
    }

    #[test]
    fn collaboration_matches_original_query_without_retry_or_renumbering() {
        let picked = search_and_pick("DummyTitle-XX Example", "netease", |query| {
            assert_eq!(query, "DummyTitle-XX Example");
            Ok(vec![candidate("Other", "1"), candidate("DummyTitle", "2")])
        })
        .unwrap()
        .unwrap();
        assert_eq!(picked.candidate.track_ref.key.id, "2");
        assert_eq!(picked.candidate_snapshot[0].track_ref.key.id, "1");
    }

    #[test]
    fn retries_once_only_after_no_match_and_scores_original_query() {
        for source in ["netease", "qqmusic"] {
            let mut queries = Vec::new();
            let picked = search_and_pick("DummyTitle-XX Example", source, |query| {
                queries.push(query.to_owned());
                Ok(vec![candidate(
                    if queries.len() == 1 {
                        "Other"
                    } else {
                        "DummyTitle"
                    },
                    "1",
                )])
            })
            .unwrap();
            assert!(picked.is_some());
            assert_eq!(queries, ["DummyTitle-XX Example", "DummyTitle XX Example"]);
        }
        for keyword in [
            "XX-Example",
            "Dummy-Title",
            "XX Example",
            "XX Example/OtherArtist",
        ] {
            let result = search_and_pick(keyword, "netease", |_| {
                Ok(vec![candidate("Dummy Title", "1")])
            })
            .unwrap();
            assert!(result.is_none(), "{keyword}");
        }
    }

    #[test]
    fn other_sources_and_ambiguous_queries_do_not_retry() {
        for (keyword, source) in [
            ("Dummy-Title", "bilibili"),
            ("Dummy-Title", ""),
            ("Dummy-Title-XX", "netease"),
            ("https://example.invalid/a-b", "qqmusic"),
            ("-Title", "netease"),
        ] {
            let mut calls = 0;
            search_and_pick(keyword, source, |_| {
                calls += 1;
                Ok(vec![])
            })
            .unwrap();
            assert_eq!(calls, 1);
        }
    }
}
