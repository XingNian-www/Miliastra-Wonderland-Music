use super::*;
use SongRequestDecision::*;

fn fixture(id: &str) -> SearchCandidate {
    test_candidate(
        &format!("DummyTitle{id} - DummyPerformer"),
        &format!("miliastra://track/qqmusic/{id}"),
    )
}

fn batch(items: Vec<SearchCandidate>) -> Option<PickedCandidate> {
    Some(PickedCandidate::with_snapshot(items[0].clone(), items, ""))
}

fn run(keyword: &str, source: SongSource, port: &mut FakePort) {
    port.rank_plain = true;
    application()
        .execute(
            &context(),
            &SongCommand {
                keyword: keyword.into(),
                source,
                ..command()
            },
            port,
        )
        .unwrap();
}

#[test]
fn qq_recommendation_filters_restricted_and_denied_tracks_and_keeps_one_snapshot() {
    let mut blocked = fixture("blocked");
    blocked.eligibility = CandidateEligibility::VipRequired;
    let denied = test_candidate("DummyDenied", "miliastra://track/bilibili/denied");
    let mut first = fixture("One");
    first.eligibility = CandidateEligibility::Eligible;
    let second = fixture("Two");
    let mut port = FakePort::idle([batch(vec![blocked, first.clone(), denied, second.clone()])]);
    port.decisions = VecDeque::from([Select, SelectIndex(5), SelectIndex(2)]);
    run("DummyMissing", SongSource::All, &mut port);
    assert_eq!(*port.search_sources.borrow(), ["qqmusic"]);
    let played = port.played.borrow();
    assert_eq!(played[0].track, Some(second.playable_track()));
    assert_eq!(
        played[0].candidate_snapshot,
        [first.clone(), second.clone()]
    );
    let replies = port.replies.borrow();
    assert!(replies[0].contains("@确认") && replies[0].contains("@选择"));
    assert!(SongRequestDecision::is_feedback_text(&replies[0]));
    assert_eq!(replies[1], candidate_choice_line(1, &first));
    assert_eq!(replies[2], candidate_choice_line(2, &second));
    assert!(replies[3].contains("@1至@2"));
    assert!(
        !replies
            .iter()
            .any(|s| s.contains("无对应") || s.contains("blocked") || s.contains("Denied"))
    );
}

#[test]
fn qq_weak_match_prefers_closer_title_without_changing_queue_picker() {
    let first = fixture("One");
    let second = fixture("Two");
    let keyword = "DummyTitleTwoo";
    assert!(
        crate::features::song_request::plain::pick_playable_candidate(
            keyword,
            vec![first.clone(), second.clone()]
        )
        .is_none()
    );
    for decision in [Timeout, Confirm, Skip, Cancelled, Stopped] {
        let mut port = FakePort::idle([batch(vec![first.clone(), second.clone()])]);
        port.decisions = VecDeque::from([decision]);
        run(keyword, SongSource::QqMusic, &mut port);
        assert_eq!(
            *port.decision_options.borrow(),
            [(true, false, true, false)]
        );
        assert!(port.replies.borrow()[0].contains("DummyTitleTwo"));
        if matches!(decision, Timeout | Confirm) {
            assert_eq!(port.played.borrow()[0].track, Some(second.playable_track()));
            assert_eq!(
                port.played.borrow()[0].candidate_snapshot,
                [first.clone(), second.clone()]
            );
        } else {
            assert!(port.played.borrow().is_empty() && port.queue.borrow().is_empty());
        }
    }
}

#[test]
fn qq_weak_score_ties_use_provider_order() {
    let first = fixture("One");
    let second = fixture("Two");
    for items in [[first.clone(), second.clone()], [second, first]] {
        let mut port = FakePort::idle([batch(items.to_vec())]);
        run("虚构样例", SongSource::QqMusic, &mut port);
        assert_eq!(
            port.played.borrow()[0].track,
            Some(items[0].playable_track())
        );
    }
}

#[test]
fn qq_switch_and_retry_failure_preserve_original_list() {
    let one = fixture("One");
    // 网易与 QQ 均保留一次单连字符补搜。
    let mut port = FakePort::idle([None, None, batch(vec![one.clone()])]);
    port.fail_search_call.set(4);
    port.decisions = VecDeque::from([SwitchSource, Confirm]);
    run("DummyTitle-DummyMissing", SongSource::Netease, &mut port);
    assert_eq!(
        *port.search_sources.borrow(),
        ["netease", "netease", "qqmusic", "qqmusic"]
    );
    let played = port.played.borrow();
    assert_eq!(played[0].source, "qqmusic");
    assert_eq!(played[0].candidate_snapshot, [one]);
    assert!(
        !port
            .replies
            .borrow()
            .iter()
            .any(|r| r.contains("换源后仍无音源"))
    );
}

#[test]
fn qq_restricted_is_not_empty_and_local_copy_is_not_selectable() {
    for eligibility in [
        CandidateEligibility::PaidRequired,
        CandidateEligibility::VipRequired,
        CandidateEligibility::NoCopyright,
        CandidateEligibility::Ineligible,
    ] {
        let mut blocked = fixture("Blocked");
        blocked.eligibility = eligibility;
        let mut port = FakePort::idle([batch(vec![blocked])]);
        port.library_candidates
            .borrow_mut()
            .push(fixture("Blocked"));
        port.decisions = VecDeque::from([LocalLibrary, SelectIndex(1)]);
        run("DummyTitleBlocked", SongSource::QqMusic, &mut port);
        let replies = port.replies.borrow();
        assert!(replies[0].contains("当前无可用项"));
        assert!(SongRequestDecision::is_feedback_text(&replies[0]));
        assert!(!replies[0].contains("@1"));
        assert_eq!(
            *port.decision_options.borrow(),
            [(true, false, false, false)]
        );
        assert!(port.played.borrow().is_empty());
    }
}

#[test]
fn qq_recommendation_preserves_local_and_source_switch_exits() {
    let local = fixture("Local");
    let mut port = FakePort::idle([batch(vec![fixture("One")])]);
    port.library_candidates.borrow_mut().push(local.clone());
    port.decisions = VecDeque::from([LocalLibrary]);
    run("DummyTitleLocal", SongSource::QqMusic, &mut port);
    assert_eq!(port.played.borrow()[0].track, Some(local.playable_track()));
    let mut port = FakePort::idle([
        batch(vec![fixture("One")]),
        Some(picked("DummyOther", "miliastra://track/netease/other")),
    ]);
    port.decisions = VecDeque::from([SwitchSource, Confirm]);
    run("DummyOther", SongSource::QqMusic, &mut port);
    assert_eq!(port.played.borrow()[0].source, "netease");
}

#[test]
fn qq_after_switch_recommends_only_better_local_match() {
    for (local_id, better) in [("Twoo", true), ("Two", false), ("One", false)] {
        let mut port = FakePort::idle([None, batch(vec![fixture("One"), fixture("Two")])]);
        let local = fixture(local_id);
        port.library_candidates.borrow_mut().push(local.clone());
        port.decisions =
            VecDeque::from([SwitchSource, if better { LocalLibrary } else { Confirm }]);
        run("DummyTitleTwoo", SongSource::Netease, &mut port);
        assert_eq!(
            port.decision_options.borrow()[1],
            (true, false, !better, better)
        );
        assert!(port.decision_prompts.borrow()[1].contains("DummyTitleTwo"));
        let expected = if better { local } else { fixture("Two") };
        assert_eq!(
            port.played.borrow()[0].track,
            Some(expected.playable_track())
        );
    }
}

#[test]
fn qq_positive_pick_retains_default_and_original_numbering() {
    let first = fixture("One");
    let second = fixture("Two");
    let mut port = FakePort::idle([batch(vec![first.clone(), second.clone()])]);
    port.decisions = VecDeque::from([Timeout]);
    run("DummyTitleTwo", SongSource::QqMusic, &mut port);
    assert_eq!(*port.search_sources.borrow(), ["qqmusic"]);
    assert!(port.decision_options.borrow()[0].2);
    assert_eq!(port.played.borrow()[0].track, Some(second.playable_track()));
    assert_eq!(port.played.borrow()[0].candidate_snapshot, [first, second]);
}

const PLATFORMS: [SongSource; 4] = [
    SongSource::QqMusic,
    SongSource::Netease,
    SongSource::Kugou,
    SongSource::Bilibili,
];

fn platform_fixture(source: SongSource, id: &str) -> SearchCandidate {
    test_candidate(
        &format!("DummyTitle{id} - DummyPerformer"),
        &format!("miliastra://track/{}/{id}", source.as_str()),
    )
}

#[test]
fn all_platforms_rank_weak_titles_and_keep_ties_and_choices_in_provider_order() {
    for source in PLATFORMS {
        let first = platform_fixture(source, "One");
        let second = platform_fixture(source, "Two");
        let mut blocked = platform_fixture(source, "Twoo");
        blocked.eligibility = CandidateEligibility::PaidRequired;
        for (keyword, decisions, expected) in [
            ("DummyTitleTwoo", vec![Confirm], &second),
            ("DummyTitleTwoo", vec![Select, SelectIndex(1)], &first),
            ("虚构样例", vec![Timeout], &first),
            ("DummyTitleTwo", vec![Confirm], &second),
        ] {
            let mut port =
                FakePort::idle([batch(vec![blocked.clone(), first.clone(), second.clone()])]);
            port.denied_sources.borrow_mut().clear();
            port.decisions = decisions.into();
            run(keyword, source, &mut port);
            assert_eq!(*port.search_sources.borrow(), [source.as_str()]);
            assert!(port.replies.borrow()[0].contains("@确认"));
            let played = port.played.borrow();
            assert_eq!(played[0].track, Some(expected.playable_track()));
            assert_eq!(
                played[0].candidate_snapshot,
                [first.clone(), second.clone()]
            );
        }
    }
}

#[test]
fn all_platforms_offer_only_better_permitted_local_tracks_and_distinguish_empty() {
    for source in PLATFORMS {
        let online = platform_fixture(source, "Two");
        for (local_id, better) in [("Twoo", true), ("Two", false), ("One", false)] {
            let mut port = FakePort::idle([batch(vec![online.clone()])]);
            port.denied_sources.borrow_mut().clear();
            let local = fixture(local_id);
            port.library_candidates.borrow_mut().push(local.clone());
            port.decisions = VecDeque::from([if better { LocalLibrary } else { Confirm }]);
            run("DummyTitleTwoo", source, &mut port);
            assert_eq!(
                port.decision_options.borrow()[0],
                (true, false, !better, better)
            );
            assert_eq!(
                port.played.borrow()[0].track,
                Some(if better { &local } else { &online }.playable_track())
            );
        }
        let mut blocked = online.clone();
        blocked.eligibility = CandidateEligibility::NoCopyright;
        for (items, text) in [
            (None, "平台无对应歌曲音源"),
            (batch(vec![blocked]), "当前无可用项"),
        ] {
            let mut port = FakePort::idle([items]);
            port.denied_sources.borrow_mut().clear();
            run("DummyTitleTwoo", source, &mut port);
            assert!(port.replies.borrow()[0].contains(text));
            assert!(port.played.borrow().is_empty());
        }
        let mut denied = FakePort::idle([batch(vec![online])]);
        denied
            .denied_sources
            .borrow_mut()
            .push(source.as_str().into());
        run("DummyTitleTwoo", source, &mut denied);
        assert!(denied.search_sources.borrow().is_empty() && denied.played.borrow().is_empty());
    }
}

#[test]
fn switching_to_netease_uses_same_recommendation_and_local_rules() {
    for source in [SongSource::QqMusic, SongSource::Bilibili, SongSource::Kugou] {
        let mut port = FakePort::idle([
            batch(vec![platform_fixture(source, "One")]),
            batch(vec![
                platform_fixture(SongSource::Netease, "One"),
                platform_fixture(SongSource::Netease, "Two"),
            ]),
        ]);
        port.denied_sources.borrow_mut().clear();
        let local = fixture("Twoo");
        port.library_candidates.borrow_mut().push(local.clone());
        port.decisions = VecDeque::from([SwitchSource, LocalLibrary]);
        run("DummyTitleTwoo", source, &mut port);
        assert_eq!(*port.search_sources.borrow(), [source.as_str(), "netease"]);
        assert!(port.decision_prompts.borrow()[1].contains("DummyTitleTwo -"));
        assert_eq!(
            port.decision_options.borrow()[1],
            (true, false, false, true)
        );
        assert_eq!(port.played.borrow()[0].track, Some(local.playable_track()));
    }
}

#[test]
fn explicit_locators_never_fall_back_to_other_ids_titles_or_local_copies() {
    for (source, keyword) in [
        (SongSource::Bilibili, "BV1AAAAAAAAA"),
        (
            SongSource::Bilibili,
            "https://www.bilibili.com/video/BV1AAAAAAAAA",
        ),
        (SongSource::Bilibili, "b23.tv/example"),
        (SongSource::Bilibili, "BV1Short"),
        (SongSource::Bilibili, "av123456"),
        (SongSource::Netease, "123456789"),
        (SongSource::Netease, "miliastra://track/netease/123456789"),
        (SongSource::Kugou, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        (SongSource::QqMusic, "00TestDummy123"),
        (SongSource::QqMusic, "https://example.invalid/track/123"),
    ] {
        let decoy = test_candidate(
            keyword,
            &format!("miliastra://track/{}/wrong", source.as_str()),
        );
        let mut port = FakePort::idle([batch(vec![decoy.clone()])]);
        port.denied_sources.borrow_mut().clear();
        port.library_candidates.borrow_mut().push(decoy);
        port.decisions = VecDeque::from([Confirm]);
        run(keyword, source, &mut port);
        assert!(port.played.borrow().is_empty(), "{keyword}");
        assert!(port.library_searches.borrow().is_empty());
    }
}

#[test]
fn short_numeric_music_title_is_exact_only_and_never_overrides_an_id() {
    let same_title = test_candidate("2099", "miliastra://track/netease/example");
    let near = test_candidate("2099Example", "miliastra://track/netease/near");
    let exact_id = platform_fixture(SongSource::Netease, "2099");
    let mut port = FakePort::idle([batch(vec![near, same_title.clone()])]);
    run("2099", SongSource::Netease, &mut port);
    assert_eq!(
        port.played.borrow()[0].candidate_snapshot,
        [same_title.clone()]
    );
    let mut port = FakePort::idle([batch(vec![same_title, exact_id.clone()])]);
    run("2099", SongSource::Netease, &mut port);
    assert_eq!(port.played.borrow()[0].candidate_snapshot, [exact_id]);
}

#[test]
fn direct_bv_links_resolve_only_exact_video_and_never_switch_to_unrelated_song() {
    let exact = platform_fixture(SongSource::Bilibili, "BV1AAAAAAAAA");
    let wrong = platform_fixture(SongSource::Bilibili, "BV1AAAAAAAAB");
    let query = "https://www.bilibili.com/video/BV1AAAAAAAAA?p=1";
    let mut port = FakePort::idle([batch(vec![wrong.clone(), exact.clone()])]);
    port.denied_sources.borrow_mut().clear();
    run(query, SongSource::Bilibili, &mut port);
    assert_eq!(port.played.borrow()[0].candidate_snapshot, [exact.clone()]);
    let mut switched = FakePort::idle([
        batch(vec![wrong, exact]),
        batch(vec![platform_fixture(SongSource::Netease, "One")]),
    ]);
    switched.denied_sources.borrow_mut().clear();
    switched.decisions = VecDeque::from([SwitchSource, Confirm]);
    run(query, SongSource::Bilibili, &mut switched);
    assert!(switched.played.borrow().is_empty());
}
