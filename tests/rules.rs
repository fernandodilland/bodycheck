//! Bodies broken on purpose, one rule at a time, and right ones that must pass.

mod common;

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bodycheck::{Kind, Report, check};
use bytes::Bytes;
use common::{Out, Scripted, data, never_end, unknown_size};
use http_body::{Body, Frame, SizeHint};

fn errors(report: &Report) -> Vec<Kind> {
    report
        .errors()
        .iter()
        .map(bodycheck::Problem::kind)
        .collect()
}

fn advice(report: &Report) -> Vec<Kind> {
    report
        .advice()
        .iter()
        .map(bodycheck::Problem::kind)
        .collect()
}

/// The only error found, with its message.
fn only_error(body: Scripted) -> (Kind, String) {
    let report = check(body);
    assert_eq!(report.errors().len(), 1, "{report}");
    let problem = &report.errors()[0];
    (problem.kind(), problem.to_string())
}

#[test]
fn right_bodies_have_no_problems() {
    let scripts = [
        vec![],
        vec![data("hello")],
        vec![data("one"), data("two"), Out::Trailers],
        vec![Out::Trailers],
        vec![
            Out::PendingWake,
            data("a"),
            Out::PendingLater(10),
            data("b"),
            Out::PendingWake,
        ],
        vec![data("partial"), Out::Error],
        vec![Out::Error],
    ];
    for script in scripts {
        let report = check(Scripted::new(script.clone()));
        assert_eq!(report, Report::default(), "{script:?}: {report}");
        assert!(report.is_ok());
        report.assert();
        assert_eq!(report.to_string(), "no problems found");
    }
}

#[test]
fn a_size_hint_must_hold_the_bytes_left() {
    let (kind, message) = only_error(
        Scripted::new(vec![data("hello")])
            .size(|b| SizeHint::with_exact(b.left().saturating_sub(1))),
    );
    assert_eq!(kind, Kind::SizeHint);
    assert_eq!(
        message,
        "before the first frame, size_hint() said exactly 4 bytes to come, but 5 came"
    );
    let (_, message) = only_error(
        Scripted::new(vec![data("one"), data("two")])
            .size(|b| SizeHint::with_exact(b.left() + u64::from(b.at == 1))),
    );
    assert_eq!(
        message,
        "after frame 1, size_hint() said exactly 4 bytes to come, but 3 came"
    );
    let (_, message) = only_error(Scripted::new(vec![data("x")]).size(|b| {
        let mut hint = SizeHint::new();
        hint.set_lower(b.left() + 1);
        hint
    }));
    assert_eq!(
        message,
        "before the first frame, size_hint() said at least 2 bytes to come, but 1 came"
    );
    let (_, message) = only_error(Scripted::new(vec![data("abc")]).size(|b| {
        let mut hint = SizeHint::new();
        hint.set_upper(b.left().saturating_sub(1));
        hint
    }));
    assert_eq!(
        message,
        "before the first frame, size_hint() said 0 to 2 bytes to come, but 3 came"
    );
}

#[test]
fn a_size_hint_must_hold_after_the_end_too() {
    let (kind, message) = only_error(Scripted::new(vec![data("ab")]).size(|b| {
        let mut hint = SizeHint::new();
        hint.set_lower(b.left().max(1));
        hint
    }));
    assert_eq!(kind, Kind::SizeHint);
    assert_eq!(
        message,
        "after frame 1, size_hint() said at least 1 byte to come, but 0 came"
    );
}

#[test]
fn a_body_that_fails_is_only_held_to_the_bytes_it_gave() {
    // Exactly 10 bytes, and an error after 5: allowed.
    let body = Scripted::new(vec![data("hello"), Out::Error]).size(|_| SizeHint::with_exact(10));
    assert_eq!(errors(&check(body)), []);
    // At most 3 bytes, and 5 before the error: not allowed.
    let body = Scripted::new(vec![data("hello"), Out::Error]).size(|_| {
        let mut hint = SizeHint::new();
        hint.set_upper(3);
        hint
    });
    let report = check(body);
    assert_eq!(errors(&report), [Kind::SizeHint]);
    assert!(
        report.errors()[0]
            .to_string()
            .ends_with("but at least 5 came")
    );
}

#[test]
fn after_is_end_stream_comes_the_end() {
    let early = |script, at| {
        let mut body = Scripted::new(script).size(unknown_size);
        body.end = if at {
            |b: &Scripted| b.at >= 1
        } else {
            |_: &Scripted| true
        };
        only_error(body)
    };
    assert_eq!(
        early(vec![data("a"), data("b")], true),
        (
            Kind::EndStream,
            "after frame 1, is_end_stream() was true, but poll_frame() then gave a data frame, \
             which hyper would never poll for"
                .to_owned()
        )
    );
    assert!(
        early(vec![data("a"), Out::Trailers], true)
            .1
            .contains("then gave trailers")
    );
    assert!(
        early(vec![data("a"), Out::Error], true)
            .1
            .contains("then gave an error")
    );
    assert!(
        early(vec![Out::PendingWake, data("a")], false)
            .1
            .starts_with("before the first")
    );
    // True, a pause, and then the end: allowed.
    let body = Scripted::new(vec![data("a"), Out::PendingWake]);
    assert_eq!(check(body), Report::default());
}

#[test]
fn nothing_comes_after_the_trailers() {
    for (script, what) in [
        (vec![Out::Trailers, data("late")], "a data frame"),
        (vec![data("a"), Out::Trailers, Out::Trailers], "trailers"),
        (
            vec![Out::Trailers, Out::PendingWake, Out::Error],
            "an error",
        ),
    ] {
        let (kind, message) = only_error(Scripted::new(script).size(unknown_size).end(never_end));
        assert_eq!(kind, Kind::AfterTrailers);
        assert!(message.starts_with(&format!(
            "poll_frame() gave {what} after the trailers (frame"
        )));
    }
}

#[test]
fn after_the_end_only_the_end() {
    for (script, what) in [
        (vec![data("a"), Out::End, data("b")], "a data frame"),
        (vec![Out::End, Out::Error], "an error"),
        (vec![Out::End, Out::End, Out::Trailers], "trailers"),
        (vec![Out::End, Out::PendingWake], "Pending"),
    ] {
        let (kind, message) = only_error(Scripted::new(script).size(|_| SizeHint::new()));
        assert_eq!(kind, Kind::AfterEnd);
        assert_eq!(
            message,
            format!("after returning None, poll_frame() gave {what}")
        );
    }
}

#[test]
fn panics_are_caught_and_told() {
    let (kind, message) = only_error(Scripted::new(vec![data("a"), Out::Panic]));
    assert_eq!(kind, Kind::Panic);
    assert_eq!(
        message,
        "poll_frame() panicked after frame 1: panics on purpose"
    );
    let (_, message) = only_error(Scripted::new(vec![data("a"), Out::End, Out::Panic]));
    assert_eq!(
        message,
        "poll_frame() panicked after the end: panics on purpose"
    );
    let (_, message) = only_error(Scripted::new(vec![data("a")]).size(|b| {
        assert!(b.at == 0, "size_hint() asked late");
        SizeHint::new()
    }));
    assert_eq!(
        message,
        "size_hint() panicked after frame 1: size_hint() asked late"
    );
    let (_, message) = only_error(Scripted::new(vec![data("a"), Out::End]).end(|b| {
        assert!(b.at < 2, "{} calls", b.at);
        false
    }));
    assert_eq!(message, "is_end_stream() panicked after the end: 2 calls");
}

#[test]
fn pending_must_keep_the_waker() {
    let (kind, message) = only_error(Scripted::new(vec![data("a"), Out::PendingLose, data("b")]));
    assert_eq!(kind, Kind::LostWaker);
    assert_eq!(
        message,
        "poll_frame() returned Pending after frame 1 without keeping the waker or waking it, \
         so nothing is sure to poll the body again"
    );
    // A wake before does not count for a later Pending.
    let (kind, _) = only_error(Scripted::new(vec![
        Out::PendingWake,
        data("a"),
        Out::PendingLose,
        data("b"),
    ]));
    assert_eq!(kind, Kind::LostWaker);
}

#[test]
fn a_waker_that_is_kept_must_be_woken() {
    let started = Instant::now();
    let (kind, message) = only_error(Scripted::new(vec![Out::PendingKeep, data("a")]));
    assert_eq!(kind, Kind::NoWake);
    assert_eq!(
        message,
        "poll_frame() returned Pending before the first frame, and nothing woke the task \
         within 5 seconds"
    );
    assert!(started.elapsed() >= Duration::from_secs(5));
    // A wake before does not count for a later Pending.
    let (kind, _) = only_error(Scripted::new(vec![
        Out::PendingWake,
        data("a"),
        Out::PendingKeep,
    ]));
    assert_eq!(kind, Kind::NoWake);
    // Woken from another thread a little later: right.
    let body = Scripted::new(vec![Out::PendingLater(50), data("a"), Out::PendingLater(1)]);
    assert_eq!(check(body), Report::default());
}

/// Gives a byte forever.
struct Endless;

impl Body for Endless {
    type Data = Bytes;
    type Error = String;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, String>>> {
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"x")))))
    }
}

#[test]
fn a_body_that_never_ends_is_given_up() {
    let report = check(Endless);
    assert_eq!(errors(&report), [Kind::Unfinished]);
    assert_eq!(
        report.errors()[0].to_string(),
        "the body did not end within 1000000 calls to poll_frame()"
    );
}

#[test]
fn a_late_end_is_advice() {
    let report = check(Scripted::new(vec![data("one"), data("two")]).end(never_end));
    assert!(report.is_ok());
    assert_eq!(advice(&report), [Kind::LateEnd]);
    assert_eq!(
        report.advice()[0].to_string(),
        "is_end_stream() was false after the last data frame (frame 2): in HTTP/2 hyper sends \
         one more DATA frame, empty, to end the stream"
    );
    let report = check(Scripted::new(vec![Out::PendingWake]).end(never_end));
    assert_eq!(advice(&report), [Kind::LateEnd]);
    assert!(
        report.advice()[0]
            .to_string()
            .starts_with("the body is empty")
    );
    // Trailers end the stream themselves.
    let report = check(Scripted::new(vec![data("a"), Out::Trailers]).end(never_end));
    assert_eq!(report, Report::default());
    // A failed body is not advised.
    let report = check(Scripted::new(vec![data("a"), Out::Error]).end(never_end));
    assert_eq!(report, Report::default());
}

#[test]
fn empty_frames_are_advice() {
    let report = check(Scripted::new(vec![
        data("a"),
        data(""),
        data("b"),
        data(""),
        data(""),
    ]));
    assert!(report.is_ok());
    assert_eq!(advice(&report), [Kind::EmptyFrame]);
    assert_eq!(
        report.advice()[0].to_string(),
        "frame 2, and 2 more, is an empty data frame: in HTTP/2 hyper sends it as an empty DATA \
         frame"
    );
    // Trailers count as a frame.
    let body = Scripted::new(vec![data("a"), Out::Trailers, data("")])
        .size(unknown_size)
        .end(never_end);
    let report = check(body);
    assert_eq!(errors(&report), [Kind::AfterTrailers]);
    assert!(
        report.advice()[0]
            .to_string()
            .starts_with("frame 3 is an empty data frame")
    );
}

#[test]
fn the_report_lists_errors_then_advice() {
    let body = Scripted::new(vec![data(""), data("a"), Out::Trailers, data("b")])
        .size(unknown_size)
        .end(never_end);
    let report = check(body);
    assert_eq!(
        report.to_string(),
        "errors:\n\
         - poll_frame() gave a data frame after the trailers (frame 3), which hyper would never \
           poll for\n\
         advice:\n\
         - frame 1 is an empty data frame: in HTTP/2 hyper sends it as an empty DATA frame\n"
    );
    let panic = std::panic::catch_unwind(|| report.assert()).unwrap_err();
    assert_eq!(panic.downcast_ref::<String>(), Some(&report.to_string()));
    assert!(Kind::SizeHint.is_error() && !Kind::LateEnd.is_error());
}
