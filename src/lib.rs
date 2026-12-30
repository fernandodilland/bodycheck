//! Checks that an [`http_body::Body`] keeps the rules that hyper and other consumers rely on,
//! and says what it costs when it is correct but wasteful.
//!
//! `Body` has defaults for `size_hint()` and `is_end_stream()`, so a body that forgets them
//! compiles and seems to work. But hyper then sends no `Content-Length`, and in HTTP/2 one
//! more frame for each response; and a hint that is wrong cuts the response or loses its
//! end. [`check`] polls a body to its end and checks every hint against what came;
//! [`wrapper`] does it for a body that wraps another, with eleven inner bodies.
//!
//! ```
//! use std::pin::Pin;
//! use std::task::{Context, Poll};
//!
//! use bodycheck::Kind;
//! use http_body::{Body, Frame};
//!
//! /// Counts the bytes that pass, and forgets to pass the hints on.
//! struct Counted<B> {
//!     inner: B,
//!     bytes: usize,
//! }
//!
//! impl<B: Body + Unpin> Body for Counted<B> {
//!     type Data = B::Data;
//!     type Error = B::Error;
//!
//!     fn poll_frame(
//!         mut self: Pin<&mut Self>,
//!         cx: &mut Context<'_>,
//!     ) -> Poll<Option<Result<Frame<B::Data>, B::Error>>> {
//!         let polled = Pin::new(&mut self.inner).poll_frame(cx);
//!         if let Poll::Ready(Some(Ok(frame))) = &polled
//!             && let Some(data) = frame.data_ref()
//!         {
//!             self.bytes += bytes::Buf::remaining(data);
//!         }
//!         polled
//!     }
//! }
//!
//! let report = bodycheck::wrapper(|inner| Counted { inner, bytes: 0 });
//! assert!(report.is_ok()); // It breaks no rule,
//! let advice: Vec<Kind> = report.advice().iter().map(|p| p.kind()).collect();
//! assert_eq!(advice, [Kind::LateEnd, Kind::SizeLost]); // but it costs.
//! ```
//!
//! # What is checked
//!
//! Errors, from the documentation of `Body` and RFC 9110, sections 6.4 and 6.5:
//!
//! - **The bytes left fit `size_hint()`**, every time it is asked, even after the end.
//! - **After `is_end_stream()` says `true`, `poll_frame()` gives `None`.**
//! - **Nothing comes after the trailers**, and **after `None`, only `None`**.
//! - **`Pending` keeps the waker**, and the waker wakes the task.
//! - **No panics**, in `poll_frame()`, `size_hint()` or `is_end_stream()`.
//! - For a wrapper: it does not hide an error of the inner body, does not poll it after one,
//!   and does not lose its trailers.
//!
//! Advice, from what hyper 1 does with the hints: `is_end_stream()` that is `false` when
//! nothing is left, empty data frames, and, for a wrapper that passes the bytes through, an
//! exact size that it does not pass on. The [`Kind`] of each says what it costs.
//!
//! # What it does not do
//!
//! - It does not check what the body says, only how: the bytes may be anything.
//! - Bodies that never end are checked up to 1,000,000 calls to `poll_frame()`, and that is
//!   an error: check a piece of them.
//! - [`check`] and [`wrapper`] poll on the calling thread. A body that needs an async runtime,
//!   such as one that reads a file with tokio, needs [`check_async`] or [`wrapper_async`],
//!   awaited inside that runtime.

#![cfg_attr(docsrs, feature(doc_cfg))]

mod drive;
mod inner;
mod report;

use http_body::Body;

pub use inner::{Inner, InnerError};
pub use report::{Kind, Problem, Report};

use drive::{Advice, Driver};

const ALL: Advice = Advice {
    late_end: true,
    empty_frame: true,
};

fn body_report(run: &drive::Run) -> Report {
    let mut report = Report::default();
    for problem in run.problems.iter().cloned().chain(drive::rules(run, ALL)) {
        report.push(problem);
    }
    report
}

/// Polls `body` to its end on this thread and checks it.
///
/// When the body returns `Pending`, this waits up to 5 seconds for it to wake the task.
///
/// ```
/// use bytes::Bytes;
/// use http_body_util::Full;
///
/// bodycheck::check(Full::new(Bytes::from("hello"))).assert();
/// ```
pub fn check<B: Body>(body: B) -> Report {
    body_report(&drive::block_on(Driver::new(body, None)))
}

/// [`check`] for a body that needs to be polled inside an async runtime.
///
/// It never gives up waiting for a wake: put it under a timeout if the body may hang.
pub async fn check_async<B: Body>(body: B) -> Report {
    body_report(&drive::drive(Driver::new(body, None)).await)
}

/// Checks a body that wraps another: `make` wraps each of the eleven inner bodies, and each
/// wrapper is polled to its end on this thread.
///
/// A wrapper that reads the inner body in another task needs that task to run meanwhile, in
/// a runtime with threads of its own. In a runtime of one thread, use [`wrapper_async`].
///
/// Besides the rules that [`check`] checks, a wrapper must not hide an error of the inner
/// body, poll it after one, or lose its trailers. A wrapper that gives the same bytes as the
/// inner body is also told when it loses its exact size.
///
/// ```
/// use http_body_util::BodyExt;
///
/// bodycheck::wrapper(|inner| inner.map_err(|error| error.to_string())).assert();
/// ```
pub fn wrapper<B: Body, F: FnMut(Inner) -> B>(mut make: F) -> Report {
    let mut runs = Vec::new();
    for scenario in inner::scenarios() {
        let (body, shared) = Inner::new(&scenario);
        let run = drive::block_on(Driver::new(make(body), Some(shared.clone())));
        runs.push((scenario, shared, run));
    }
    inner::report(&runs)
}

/// [`wrapper`] for a wrapper that needs to be polled inside an async runtime.
pub async fn wrapper_async<B: Body, F: FnMut(Inner) -> B>(mut make: F) -> Report {
    let mut runs = Vec::new();
    for scenario in inner::scenarios() {
        let (body, shared) = Inner::new(&scenario);
        let run = drive::drive(Driver::new(make(body), Some(shared.clone()))).await;
        runs.push((scenario, shared, run));
    }
    inner::report(&runs)
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
