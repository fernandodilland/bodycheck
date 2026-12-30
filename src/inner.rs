//! The inner bodies that [`wrapper`](crate::wrapper) puts inside the wrapper under test.

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue};
use http_body::{Body, Frame, SizeHint};

use crate::drive::{Advice, Door, Ending, Got, Run, rules};
use crate::report::{Kind, Problem, Report};

#[derive(Clone)]
enum Part {
    Data(Bytes),
    Trailers(HeaderMap),
    /// Wakes the waker at once and returns `Pending`.
    PauseNow,
    /// Keeps the waker and returns `Pending`, until the driver wakes it.
    PauseLater,
    Fail,
}

/// One inner body: what it gives, and whether its hints are exact.
pub(crate) struct Scenario {
    name: &'static str,
    parts: Vec<Part>,
    exact: bool,
}

impl Scenario {
    fn data(&self) -> Vec<u8> {
        let mut data = Vec::new();
        for part in &self.parts {
            if let Part::Data(bytes) = part {
                data.extend_from_slice(bytes);
            }
        }
        data
    }

    fn has(&self, f: impl Fn(&Part) -> bool) -> bool {
        self.parts.iter().any(f)
    }
}

fn data(bytes: impl Into<Bytes>) -> Part {
    Part::Data(bytes.into())
}

fn trailers() -> Part {
    let mut map = HeaderMap::new();
    map.insert("grpc-status", HeaderValue::from_static("0"));
    Part::Trailers(map)
}

fn scenario(name: &'static str, parts: Vec<Part>, exact: bool) -> Scenario {
    Scenario { name, parts, exact }
}

/// The inner bodies, in the order they are tried.
pub(crate) fn scenarios() -> Vec<Scenario> {
    let large: Vec<u8> = (0..150_000_u32).map(|i| (i % 251) as u8).collect();
    let large = Bytes::from(large);
    vec![
        scenario("empty", vec![], true),
        scenario("one chunk", vec![data("hello, world")], true),
        scenario(
            "three chunks",
            vec![data("one, "), data("two, "), data("three")],
            true,
        ),
        scenario(
            "an empty chunk",
            vec![data("before"), data(""), data("after")],
            true,
        ),
        scenario("trailers", vec![data("with trailers"), trailers()], true),
        scenario("only trailers", vec![trailers()], true),
        scenario("unknown size", vec![data("size "), data("unknown")], false),
        scenario(
            "pauses",
            vec![
                Part::PauseLater,
                data("slow"),
                Part::PauseNow,
                data("ly"),
                Part::PauseLater,
                data("!"),
            ],
            true,
        ),
        scenario(
            "large",
            vec![
                Part::Data(large.slice(..100_000)),
                Part::Data(large.slice(100_000..)),
            ],
            true,
        ),
        scenario("fails", vec![data("partial"), Part::Fail], false),
        scenario("fails at once", vec![Part::Fail], true),
    ]
}

#[derive(Default)]
struct State {
    at: usize,
    failed: bool,
    polled_after_error: bool,
    gave_trailers: bool,
    pause: Option<Waker>,
}

/// What the driver and the inner body share.
pub(crate) struct Shared {
    parts: Vec<Part>,
    exact: bool,
    state: Mutex<State>,
    /// The door of the driver, to tell it that a pause began.
    door: OnceLock<Arc<Door>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set_door(&self, door: Arc<Door>) {
        let _ = self.door.set(door);
    }

    /// The waker of a pause that has not ended yet.
    pub(crate) fn take_pause(&self) -> Option<Waker> {
        self.lock().pause.take()
    }

    /// Whether the wrapper has polled the inner body after it failed.
    pub(crate) fn polled_after_error(&self) -> bool {
        self.lock().polled_after_error
    }
}

/// The inner body that [`wrapper`](crate::wrapper) gives to the wrapper under test.
///
/// It gives data, trailers, pauses and errors as each test asks, with exact hints in most
/// tests and unknown ones in some.
pub struct Inner {
    shared: Arc<Shared>,
}

impl Inner {
    pub(crate) fn new(scenario: &Scenario) -> (Self, Arc<Shared>) {
        let shared = Arc::new(Shared {
            parts: scenario.parts.clone(),
            exact: scenario.exact,
            state: Mutex::default(),
            door: OnceLock::new(),
        });
        (
            Self {
                shared: Arc::clone(&shared),
            },
            shared,
        )
    }
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inner").finish_non_exhaustive()
    }
}

impl Body for Inner {
    type Data = Bytes;
    type Error = InnerError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, InnerError>>> {
        let shared = &self.shared;
        let mut state = shared.lock();
        if state.failed {
            state.polled_after_error = true;
            return Poll::Ready(None);
        }
        let Some(part) = shared.parts.get(state.at) else {
            return Poll::Ready(None);
        };
        state.at += 1;
        match part {
            Part::Data(bytes) => Poll::Ready(Some(Ok(Frame::data(bytes.clone())))),
            Part::Trailers(map) => {
                state.gave_trailers = true;
                Poll::Ready(Some(Ok(Frame::trailers(map.clone()))))
            }
            Part::PauseNow => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Part::PauseLater => {
                state.pause = Some(cx.waker().clone());
                drop(state);
                // A wrapper that polls this body in another task may do it while the driver
                // waits, and the driver has to end the pause.
                if let Some(door) = shared.door.get() {
                    door.knock();
                }
                Poll::Pending
            }
            Part::Fail => {
                state.failed = true;
                Poll::Ready(Some(Err(InnerError)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        let state = self.shared.lock();
        self.shared.exact
            && !state.failed
            && self.shared.parts[state.at..]
                .iter()
                .all(|part| matches!(part, Part::PauseNow | Part::PauseLater))
    }

    fn size_hint(&self) -> SizeHint {
        let state = self.shared.lock();
        if !self.shared.exact || state.failed {
            return SizeHint::new();
        }
        let left: usize = self.shared.parts[state.at..]
            .iter()
            .map(|part| match part {
                Part::Data(bytes) => bytes.len(),
                _ => 0,
            })
            .sum();
        SizeHint::with_exact(u64::try_from(left).unwrap_or(u64::MAX))
    }
}

/// The error of an [`Inner`] body that fails on purpose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct InnerError;

impl fmt::Display for InnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the inner body failed on purpose")
    }
}

impl std::error::Error for InnerError {}

/// Checks the runs of a wrapper, one for each inner body, and puts the same problem found
/// with several of them together.
pub(crate) fn report(runs: &[(Scenario, Arc<Shared>, Run)]) -> Report {
    let mut found: Vec<(Kind, &'static str, String, usize)> = Vec::new();
    let mut note = |kind: Kind, name: &'static str, message: String| match found
        .iter_mut()
        .find(|(k, ..)| *k == kind)
    {
        Some((.., count)) => *count += 1,
        None => found.push((kind, name, message, 0)),
    };
    let mut same_bytes = true;
    let mut size_lost = None;
    for (scenario, shared, run) in runs {
        let name = scenario.name;
        let advice = Advice {
            late_end: scenario.exact,
            empty_frame: !scenario
                .has(|part| matches!(part, Part::Data(bytes) if bytes.is_empty())),
        };
        for problem in run.problems.iter().cloned().chain(rules(run, advice)) {
            note(problem.kind(), name, problem.to_string());
        }
        let state = shared.lock();
        let complete = run.ending == Ending::Complete;
        let failed_inside = scenario.has(|part| matches!(part, Part::Fail)) && state.failed;
        if failed_inside && complete {
            note(
                Kind::HidesError,
                name,
                "the inner body failed, but the wrapper then ended as if the body were complete"
                    .to_owned(),
            );
        }
        if run.polled_after_error {
            note(
                Kind::PollsAfterError,
                name,
                "the wrapper polled the inner body again after it failed".to_owned(),
            );
        }
        if state.gave_trailers && complete && !run.steps.iter().any(|s| s.got == Got::Trailers) {
            note(
                Kind::DropsTrailers,
                name,
                "the inner body gave trailers, but the wrapper ended without them".to_owned(),
            );
        }
        if !scenario.has(|part| matches!(part, Part::Fail)) {
            same_bytes &= complete && run.bytes.as_deref() == Some(scenario.data().as_slice());
            // Name a body with data, if there is one.
            if scenario.exact
                && size_lost.is_none_or(|(_, size)| size == 0)
                && run.steps.first().is_some_and(|s| s.upper != Some(s.lower))
            {
                size_lost = Some((name, scenario.data().len()));
            }
        }
    }
    if same_bytes && let Some((name, size)) = size_lost {
        note(
            Kind::SizeLost,
            name,
            format!(
                "the wrapper gives the same bytes as the inner body, which knows its size \
                 ({size} bytes), but its own size_hint() is not exact: hyper sends no \
                 Content-Length, and HTTP/1.1 sends the body chunked"
            ),
        );
    }
    let mut report = Report::default();
    for (kind, name, message, more) in found {
        let more = match more {
            0 => String::new(),
            1 => " (and with 1 more inner body)".to_owned(),
            n => format!(" (and with {n} more inner bodies)"),
        };
        report.push(Problem::new(
            kind,
            format!("inner body \"{name}\": {message}{more}"),
        ));
    }
    report
}
