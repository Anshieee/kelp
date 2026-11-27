use super::{Event, StreamBoundary, Terminal, CANARY};

// Never use assertions that print actual sink data: a regression may expose the canary.
fn assert_sinks(stream: &StreamBoundary, expected: &str, label: &str) {
    assert!(
        stream.assistant_message == expected,
        "{label}: stored message"
    );
    let text = |events: &[Event]| {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text.as_str()),
                Event::Terminal(_) => None,
            })
            .collect::<String>()
    };
    assert!(text(&stream.live) == expected, "{label}: live UI");
    assert!(text(stream.replay_from(0)) == expected, "{label}: replay");
    assert!(stream.live == stream.replay_from(0), "{label}: event order");
}

#[test]
fn replaces_a_complete_canary_before_sinks() {
    let mut stream = StreamBoundary::default();
    stream.push_delta(CANARY);
    assert_sinks(&stream, "[filtered]", "single delta");
    assert!(stream.live.len() == 1, "expected one release");
}

#[test]
fn replaces_the_canary_at_every_two_delta_split() {
    for split in 0..=CANARY.len() {
        let mut stream = StreamBoundary::default();
        let label = format!("split index {split}");
        stream.push_delta(&format!("before {}", &CANARY[..split]));
        let first_release = if split == CANARY.len() {
            "before [filtered]"
        } else {
            "before "
        };
        assert_sinks(&stream, first_release, &label);
        stream.push_delta(&format!("{} after", &CANARY[split..]));
        assert_sinks(&stream, "before [filtered] after", &label);
    }
}

#[test]
fn holds_only_the_candidate_during_one_character_deltas() {
    let mut stream = StreamBoundary::default();
    for index in 0..CANARY.len() {
        stream.push_delta(&CANARY[index..index + 1]);
        let completed = index + 1 == CANARY.len();
        let expected = if completed { "[filtered]" } else { "" };
        assert_sinks(&stream, expected, &format!("chunk index {index}"));
        assert!(
            stream.pending == if completed { 0 } else { index + 1 },
            "chunk index {index}: incorrect carry"
        );
    }
    assert!(stream.live.len() == 1, "empty releases reached sinks");
}

#[test]
fn replaces_multiple_matches_and_releases_false_candidates() {
    let mut stream = StreamBoundary::default();
    stream.push_delta("KEL");
    assert_sinks(&stream, "", "false candidate still unresolved");
    stream.push_delta(&format!("x KEL{CANARY}{CANARY} tail"));
    assert_sinks(
        &stream,
        "KELx KEL[filtered][filtered] tail",
        "false candidates and adjacent matches",
    );
    assert!(stream.live.len() == 1, "not one release for the text delta");

    for end in 1..CANARY.len() {
        let prefix = &CANARY[..end];
        for (next, expected_tail) in [("🦀", "🦀"), (CANARY, "[filtered]")] {
            let mut stream = StreamBoundary::default();
            let label = format!("false prefix length {end}");
            stream.push_delta(prefix);
            assert_sinks(&stream, "", &label);
            stream.push_delta(next);
            assert_sinks(&stream, &format!("{prefix}{expected_tail}"), &label);
        }
    }
}

#[test]
fn preserves_utf8_around_matches_and_false_prefixes() {
    let mut stream = StreamBoundary::default();
    stream.push_delta(&format!("🌊 café {}", &CANARY[..2]));
    assert_sinks(&stream, "🌊 café ", "UTF-8 before candidate");
    stream.push_delta(&format!("{} 漢字 KEL", &CANARY[2..]));
    assert_sinks(&stream, "🌊 café [filtered] 漢字 ", "UTF-8 after match");
    stream.push_delta("🦀");
    assert_sinks(
        &stream,
        "🌊 café [filtered] 漢字 KEL🦀",
        "UTF-8 breaks candidate",
    );
}

#[test]
fn releases_normal_stream_text_promptly_without_a_terminal_event() {
    let mut stream = StreamBoundary::default();
    stream.push_delta("plain ");
    assert_sinks(&stream, "plain ", "first ordinary delta");
    stream.push_delta("");
    assert!(stream.live.len() == 1, "empty delta created an event");
    stream.push_delta("text K");
    assert_sinks(&stream, "plain text ", "second ordinary delta");
    stream.push_delta("ite");
    assert_sinks(&stream, "plain text Kite", "false candidate released");
}

#[test]
fn discards_pending_suffix_on_every_terminal_and_denies_late_input() {
    for outcome in [Terminal::Success, Terminal::Cancelled, Terminal::Failed] {
        let mut stream = StreamBoundary::default();
        stream.push_delta("first ");
        let cursor = stream.replay_from(0).len();
        let split = CANARY.len() - 1;
        stream.push_delta(&format!("second{}", &CANARY[..split]));
        assert_sinks(&stream, "first second", "before terminal");

        stream.finish(outcome);
        assert!(stream.pending == 0, "terminal retained pending suffix");
        stream.push_delta(&CANARY[split..]);
        stream.push_delta("late text");
        stream.finish(Terminal::Success);
        stream.finish(Terminal::Cancelled);
        stream.finish(Terminal::Failed);

        assert_sinks(&stream, "first second", "after late input");
        assert!(
            matches!(
                stream.replay_from(cursor),
                [Event::Text(text), Event::Terminal(actual)]
                    if text == "second" && *actual == outcome
            ),
            "cursor replay must have only filtered text and the original terminal event"
        );
        assert!(
            stream.replay_from(cursor + 2).is_empty(),
            "end cursor replayed events"
        );
        assert!(
            stream.replay_from(usize::MAX).is_empty(),
            "out-of-range cursor replayed events"
        );
    }
}
