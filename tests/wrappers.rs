//! Wrappers broken on purpose, one rule at a time, and right ones that must pass.

mod common;

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::Wake;
use std::task::{Context, Poll, Waker, ready};
use std::time::Duration;

use bodycheck::{Inner, InnerError, Kind, Report, wrapper, wrapper_async};
use bytes::Bytes;
use common::{Counted, Pass};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use tokio::sync::mpsc;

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

type Polled = Poll<Option<Result<Frame<Bytes>, InnerError>>>;

/// A wrapper made of a function from the inner body to the next frame, passing the hints on
/// unless told otherwise.
struct With {
    inner: Inner,
    poll: fn(&mut Inner, &mut Context<'_>) -> Polled,
    end: fn(&Inner) -> bool,
    size: fn(&Inner) -> SizeHint,
}

impl With {
    fn new(inner: Inner, poll: fn(&mut Inner, &mut Context<'_>) -> Polled) -> Self {
        Self {
            inner,
            poll,
            end: Inner::is_end_stream,
            size: Inner::size_hint,
        }
    }
}

impl Body for With {
    type Data = Bytes;
    type Error = InnerError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Polled {
        let this = &mut *self;
        (this.poll)(&mut this.inner, cx)
    }

    fn is_end_stream(&self) -> bool {
        (self.end)(&self.inner)
    }

    fn size_hint(&self) -> SizeHint {
        (self.size)(&self.inner)
    }
}

fn next(inner: &mut Inner, cx: &mut Context<'_>) -> Polled {
    Pin::new(inner).poll_frame(cx)
}

#[test]
fn a_wrapper_that_passes_everything_on_has_no_problems() {
    assert_eq!(wrapper(Pass), Report::default());
    assert_eq!(wrapper(|inner| With::new(inner, next)), Report::default());
}

#[test]
fn a_wrapper_that_forgets_the_hints_is_advised() {
    let report = wrapper(Counted::new);
    assert!(report.is_ok(), "{report}");
    assert_eq!(advice(&report), [Kind::LateEnd, Kind::SizeLost]);
    assert_eq!(
        report.advice()[0].to_string(),
        "inner body \"empty\": the body is empty, but is_end_stream() was false before the \
         first frame: in HTTP/2 hyper sends an empty DATA frame instead of ending on the \
         headers (and with 5 more inner bodies)"
    );
    assert_eq!(
        report.advice()[1].to_string(),
        "inner body \"one chunk\": the wrapper gives the same bytes as the inner body, which \
         knows its size (12 bytes), but its own size_hint() is not exact: hyper sends no \
         Content-Length, and HTTP/1.1 sends the body chunked"
    );
}

#[test]
fn a_wrapper_that_changes_the_bytes_is_not_told_to_keep_the_size() {
    let upper = |inner: &mut Inner, cx: &mut Context<'_>| -> Polled {
        Poll::Ready(ready!(next(inner, cx)).map(|frame| {
            frame.map(|frame| frame.map_data(|data| Bytes::from(data.to_ascii_uppercase())))
        }))
    };
    let mut changed = |inner| With::new(inner, upper);
    // The same hints, as the size does not change: nothing to say.
    assert_eq!(wrapper(&mut changed), Report::default());
    let report = wrapper(|inner| Counted::new(With::new(inner, upper)));
    assert_eq!(advice(&report), [Kind::LateEnd]);
}

#[test]
fn a_wrapper_must_not_hide_an_error() {
    let report = wrapper(|inner| {
        With::new(inner, |inner, cx| match ready!(next(inner, cx)) {
            Some(Err(_)) => Poll::Ready(None),
            other => Poll::Ready(other),
        })
    });
    assert_eq!(errors(&report), [Kind::HidesError], "{report}");
    assert_eq!(
        report.errors()[0].to_string(),
        "inner body \"fails\": the inner body failed, but the wrapper then ended as if the body \
         were complete (and with 1 more inner body)"
    );
}

#[test]
fn a_wrapper_must_not_poll_after_an_error() {
    let report = wrapper(|inner| {
        With::new(inner, |inner, cx| {
            loop {
                match ready!(next(inner, cx)) {
                    Some(Err(_)) => {}
                    other => return Poll::Ready(other),
                }
            }
        })
    });
    assert_eq!(
        errors(&report),
        [Kind::HidesError, Kind::PollsAfterError],
        "{report}"
    );
}

#[test]
fn a_wrapper_must_not_lose_the_trailers() {
    let report = wrapper(|inner| {
        With::new(inner, |inner, cx| {
            loop {
                match ready!(next(inner, cx)) {
                    Some(Ok(frame)) if frame.is_trailers() => {}
                    other => return Poll::Ready(other),
                }
            }
        })
    });
    assert_eq!(errors(&report), [Kind::DropsTrailers], "{report}");
    assert_eq!(
        report.errors()[0].to_string(),
        "inner body \"trailers\": the inner body gave trailers, but the wrapper ended without \
         them (and with 1 more inner body)"
    );
}

#[test]
fn a_wrapper_must_wake_its_task_when_the_inner_body_wakes() {
    // Polls the inner body with a waker of its own, which wakes nothing.
    let report = wrapper(|inner| {
        With::new(inner, |inner, _| {
            next(inner, &mut Context::from_waker(Waker::noop()))
        })
    });
    assert_eq!(errors(&report), [Kind::NoWake], "{report}");
    assert_eq!(
        report.errors()[0].to_string(),
        "inner body \"pauses\": poll_frame() returned Pending before the first frame; the inner \
         body then woke the waker that it got, but that did not wake the task, so the wrapper \
         would hang"
    );
}

/// Holds each frame back for one call, returning `Pending` without waking anyone.
struct Holding {
    inner: Inner,
    held: Option<Frame<Bytes>>,
}

impl Body for Holding {
    type Data = Bytes;
    type Error = InnerError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Polled {
        if let Some(frame) = self.held.take() {
            return Poll::Ready(Some(Ok(frame)));
        }
        match ready!(Pin::new(&mut self.inner).poll_frame(cx)) {
            Some(Ok(frame)) => {
                self.held = Some(frame);
                Poll::Pending
            }
            other => Poll::Ready(other),
        }
    }
}

#[test]
fn a_wrapper_must_not_lose_the_waker() {
    let report = wrapper(|inner| Holding { inner, held: None });
    assert_eq!(errors(&report), [Kind::LostWaker], "{report}");
}

#[test]
fn a_wrapper_must_keep_the_rules_of_a_body() {
    let mut wrong_size = |inner| With {
        size: |inner| SizeHint::with_exact(inner.size_hint().lower() + 1),
        ..With::new(inner, next)
    };
    assert_eq!(errors(&wrapper(&mut wrong_size)), [Kind::SizeHint]);
    let mut ended = |inner| With {
        end: |_| true,
        ..With::new(inner, next)
    };
    let report = wrapper(&mut ended);
    assert_eq!(errors(&report), [Kind::EndStream]);
    assert!(
        report.errors()[0]
            .to_string()
            .starts_with("inner body \"one chunk\": before")
    );
}

#[test]
fn the_inner_body_is_a_body_that_says_what_it_is() {
    let mut seen = Vec::new();
    let _ = wrapper(|inner| {
        seen.push(format!(
            "{inner:?} {:?} {}",
            inner.size_hint().exact(),
            inner.is_end_stream()
        ));
        Pass(inner)
    });
    assert_eq!(seen.len(), 11);
    assert_eq!(seen[0], "Inner { .. } Some(0) true");
    assert_eq!(seen[1], "Inner { .. } Some(12) false");
    assert_eq!(InnerError.to_string(), "the inner body failed on purpose");
}

/// Reads the inner body in a task of its own and passes the frames on through a channel, as
/// a wrapper that compresses in another task does. Or, if it loses the waker, looks into the
/// channel without leaving the waker there.
struct FromTask {
    frames: mpsc::Receiver<Result<Frame<Bytes>, InnerError>>,
    keeps_waker: bool,
}

fn from_task(mut inner: Inner, keeps_waker: bool) -> FromTask {
    let (sender, frames) = mpsc::channel(4);
    tokio::spawn(async move {
        while let Some(frame) = inner.frame().await {
            let failed = frame.is_err();
            if sender.send(frame).await.is_err() || failed {
                break;
            }
        }
    });
    FromTask {
        frames,
        keeps_waker,
    }
}

impl Body for FromTask {
    type Data = Bytes;
    type Error = InnerError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Polled {
        if self.keeps_waker {
            return self.frames.poll_recv(cx);
        }
        match self.frames.try_recv() {
            Ok(frame) => Poll::Ready(Some(frame)),
            Err(mpsc::error::TryRecvError::Disconnected) => Poll::Ready(None),
            Err(mpsc::error::TryRecvError::Empty) => Poll::Pending,
        }
    }
}

async fn from_task_report(keeps_waker: bool) -> Report {
    tokio::time::timeout(
        Duration::from_secs(20),
        wrapper_async(|inner| from_task(inner, keeps_waker)),
    )
    .await
    .expect("the check hung")
}

#[tokio::test]
async fn a_wrapper_that_reads_in_another_task_on_one_thread_passes() {
    for _ in 0..50 {
        let report = from_task_report(true).await;
        assert!(report.errors().is_empty(), "{report}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_wrapper_that_reads_in_another_task_on_several_threads_passes() {
    for _ in 0..200 {
        let report = from_task_report(true).await;
        assert!(report.errors().is_empty(), "{report}");
    }
}

#[test]
fn a_wrapper_that_reads_in_another_task_passes_the_check_that_blocks() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .unwrap();
    let _inside = runtime.enter();
    for _ in 0..20 {
        let report = wrapper(|inner| from_task(inner, true));
        assert!(report.errors().is_empty(), "{report}");
    }
}

#[tokio::test]
async fn a_wrapper_that_reads_in_another_task_must_not_lose_the_waker() {
    let report = from_task_report(false).await;
    assert_eq!(errors(&report), [Kind::LostWaker], "{report}");
}

/// Counts the calls to `poll_frame` that come after `Pending` with no wake in between.
struct Watched<B> {
    body: B,
    slept: bool,
    woke: Arc<AtomicBool>,
    unasked: Arc<AtomicUsize>,
}

/// Notes the wake, and passes it on.
struct Flag {
    woke: Arc<AtomicBool>,
    task: Waker,
}

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woke.store(true, Ordering::SeqCst);
        self.task.wake_by_ref();
    }
}

impl<B: Body<Data = Bytes, Error = InnerError> + Unpin> Body for Watched<B> {
    type Data = Bytes;
    type Error = InnerError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Polled {
        if self.slept && !self.woke.load(Ordering::SeqCst) {
            self.unasked.fetch_add(1, Ordering::SeqCst);
        }
        self.woke.store(false, Ordering::SeqCst);
        let waker = Waker::from(Arc::new(Flag {
            woke: Arc::clone(&self.woke),
            task: cx.waker().clone(),
        }));
        let polled = Pin::new(&mut self.body).poll_frame(&mut Context::from_waker(&waker));
        self.slept = polled.is_pending();
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[tokio::test]
async fn ending_a_pause_of_the_inner_body_does_not_poll_the_wrapper_again() {
    let unasked = Arc::new(AtomicUsize::new(0));
    let watched = wrapper_async(|inner| Watched {
        body: from_task(inner, true),
        slept: false,
        woke: Arc::default(),
        unasked: Arc::clone(&unasked),
    });
    let report = tokio::time::timeout(Duration::from_secs(20), watched)
        .await
        .expect("the check hung");
    assert!(report.errors().is_empty(), "{report}");
    assert_eq!(unasked.load(Ordering::SeqCst), 0);
}
