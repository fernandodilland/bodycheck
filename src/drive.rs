//! Polls a body to its end, reading its hints before every call, and keeps what it saw.

use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use bytes::Buf;
use http_body::Body;

use crate::inner::Shared;
use crate::report::{Kind, Problem};

/// The calls to `poll_frame` after which a body that has not ended is given up.
pub(crate) const LIMIT: usize = 1_000_000;
/// How long [`block_on`] waits for a body that returned `Pending` to wake the task.
const WAIT: Duration = Duration::from_secs(5);
/// The most bytes kept to compare a wrapper's output with its input.
const KEEP: usize = 16 << 20;

/// What a call to `poll_frame` gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Got {
    Data(u64),
    Trailers,
    Other,
    Error,
    End,
    Pending,
}

impl Got {
    fn describe(self) -> &'static str {
        match self {
            Self::Data(0) => "an empty data frame",
            Self::Data(_) => "a data frame",
            Self::Trailers => "trailers",
            Self::Other => "a frame",
            Self::Error => "an error",
            Self::End => "None",
            Self::Pending => "Pending",
        }
    }

    fn is_frame(self) -> bool {
        matches!(self, Self::Data(_) | Self::Trailers | Self::Other)
    }
}

/// The hints read just before a call to `poll_frame`, and what that call gave.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Step {
    pub lower: u64,
    pub upper: Option<u64>,
    pub end_stream: bool,
    pub got: Got,
}

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ending {
    /// `poll_frame` returned `None`.
    Complete,
    /// It returned an error.
    Failed,
    /// It panicked, hung or went on too long: what is known is only what came before.
    Stopped,
}

pub(crate) struct Run {
    pub steps: Vec<Step>,
    pub ending: Ending,
    /// The data, when it was asked for and not too long.
    pub bytes: Option<Vec<u8>>,
    /// What was found while polling.
    pub problems: Vec<Problem>,
    /// For a wrapper: whether it polled the inner body after it failed, before its own end
    /// (afterwards, the calls that check the end would count too).
    pub polled_after_error: bool,
}

/// The way to wake the task that polls the driver: for the body, through the [`Tracker`],
/// and for the inner body of a wrapper when it begins a pause that the driver has to end.
/// The task may then be polled for nothing, but the driver polls the body again only once
/// the body woke it.
#[derive(Default)]
pub(crate) struct Door {
    task: Mutex<Option<Waker>>,
}

impl Door {
    fn set(&self, task: &Waker) {
        *self.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(task.clone());
    }

    /// Wakes the task.
    pub(crate) fn knock(&self) {
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(task) = task {
            task.wake();
        }
    }
}

/// The waker given to the body: it notes that it was woken, and knocks.
#[derive(Default)]
struct Tracker {
    woken: AtomicBool,
    door: Arc<Door>,
}

impl Wake for Tracker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::SeqCst);
        self.door.knock();
    }
}

pub(crate) struct Driver<B> {
    body: Pin<Box<B>>,
    tracker: Arc<Tracker>,
    /// For a wrapper: the inner body, whose pauses the driver ends.
    inner: Option<Arc<Shared>>,
    run: Run,
    frames: usize,
    ended: bool,
    done: bool,
}

impl<B: Body> Driver<B> {
    pub(crate) fn new(body: B, inner: Option<Arc<Shared>>) -> Self {
        let keep = inner.is_some();
        let tracker = Arc::<Tracker>::default();
        if let Some(inner) = &inner {
            inner.set_door(Arc::clone(&tracker.door));
        }
        Self {
            body: Box::pin(body),
            tracker,
            inner,
            run: Run {
                steps: Vec::new(),
                ending: Ending::Stopped,
                bytes: keep.then(Vec::new),
                problems: Vec::new(),
                polled_after_error: false,
            },
            frames: 0,
            ended: false,
            done: false,
        }
    }

    pub(crate) fn finish(self) -> Run {
        self.run
    }

    /// Where the body is, for messages.
    fn when(&self) -> String {
        when(self.frames, self.ended)
    }

    /// Notes, at the end of the wrapper, whether it polled the inner body after it failed.
    fn note_inner(&mut self) {
        if let Some(inner) = &self.inner {
            self.run.polled_after_error = inner.polled_after_error();
        }
    }

    fn stop(&mut self, ending: Ending, problem: Option<(Kind, String)>) -> Poll<()> {
        if !self.ended {
            self.note_inner();
        }
        self.run.ending = ending;
        if let Some((kind, message)) = problem {
            self.run.problems.push(Problem::new(kind, message));
        }
        self.done = true;
        Poll::Ready(())
    }

    /// Called when nothing woke the task in time.
    pub(crate) fn no_wake(&mut self) {
        let message = format!(
            "poll_frame() returned Pending {}, and nothing woke the task within {} seconds",
            self.when(),
            WAIT.as_secs()
        );
        let _ = self.stop(Ending::Stopped, Some((Kind::NoWake, message)));
    }

    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.tracker.door.set(cx.waker());
        // Polled again after `Pending`: for a wake, for a pause of the inner body, or for
        // nothing.
        if self.run.steps.last().is_some_and(|s| s.got == Got::Pending) && !self.awake() {
            return self.waiting();
        }
        loop {
            if self.run.steps.len() >= LIMIT {
                let message = format!("the body did not end within {LIMIT} calls to poll_frame()");
                return self.stop(Ending::Stopped, Some((Kind::Unfinished, message)));
            }
            let body = self.body.as_ref().get_ref();
            let hints = catch(|| {
                let hint = body.size_hint();
                (hint.lower(), hint.upper())
            })
            .map_err(|panic| ("size_hint()", panic))
            .and_then(|(lower, upper)| {
                catch(|| body.is_end_stream())
                    .map(|end_stream| (lower, upper, end_stream))
                    .map_err(|panic| ("is_end_stream()", panic))
            });
            let (lower, upper, end_stream) = match hints {
                Ok(hints) => hints,
                Err((method, panic)) => return self.panicked(method, &*panic),
            };
            self.tracker.woken.store(false, Ordering::SeqCst);
            let waker = Waker::from(Arc::clone(&self.tracker));
            let mut context = Context::from_waker(&waker);
            let polled = catch(|| self.body.as_mut().poll_frame(&mut context));
            drop(waker);
            let got = match polled {
                Ok(Poll::Ready(Some(Ok(frame)))) => match frame.into_data() {
                    Ok(data) => Got::Data(self.keep(data)),
                    Err(frame) if frame.is_trailers() => Got::Trailers,
                    Err(_) => Got::Other,
                },
                Ok(Poll::Ready(Some(Err(_)))) => Got::Error,
                Ok(Poll::Ready(None)) => Got::End,
                Ok(Poll::Pending) => Got::Pending,
                Err(panic) => return self.panicked("poll_frame()", &*panic),
            };
            self.run.steps.push(Step {
                lower,
                upper,
                end_stream,
                got,
            });
            if self.ended {
                if got != Got::End {
                    let message =
                        format!("after returning None, poll_frame() gave {}", got.describe());
                    return self.stop(Ending::Complete, Some((Kind::AfterEnd, message)));
                }
                // Two calls after the end, and their hints, are enough.
                if self.run.steps.iter().filter(|s| s.got == Got::End).count() == 3 {
                    return self.stop(Ending::Complete, None);
                }
                continue;
            }
            match got {
                Got::End => {
                    self.note_inner();
                    self.ended = true;
                }
                Got::Error => return self.stop(Ending::Failed, None),
                Got::Pending => {
                    // A body that woke the task already, through the tracker, is polled again
                    // in the next poll of the task, as `Pending` asks: a body of tokio that has
                    // used up the budget of the task may wake it at once, and the budget only
                    // comes back then.
                    let _ = self.awake();
                    return self.waiting();
                }
                _ => self.frames += 1,
            }
        }
    }

    /// After `Pending`: whether the body has woken the task, so that it is polled again.
    /// Until then this ends the pauses of the inner body, and stops a body that cannot be
    /// woken.
    fn awake(&mut self) -> bool {
        let ended_pause = match self.inner.as_ref().and_then(|inner| inner.take_pause()) {
            Some(waker) => {
                waker.wake();
                true
            }
            None => false,
        };
        // The count first: a waker dropped by another thread was woken before. While
        // something else holds it, as a channel from another task does, it may still wake.
        let lost = Arc::strong_count(&self.tracker) == 1;
        // The count is read without any order: this makes sure that what the other thread did
        // before the drop is seen below.
        fence(Ordering::Acquire);
        if self.tracker.woken.load(Ordering::SeqCst) {
            return true;
        }
        if lost {
            let (kind, message) = if ended_pause {
                (
                    Kind::NoWake,
                    format!(
                        "poll_frame() returned Pending {}; the inner body then woke the waker \
                         that it got, but that did not wake the task, so the wrapper would hang",
                        self.when()
                    ),
                )
            } else {
                (
                    Kind::LostWaker,
                    format!(
                        "poll_frame() returned Pending {} without keeping the waker or waking \
                         it, so nothing is sure to poll the body again",
                        self.when()
                    ),
                )
            };
            let _ = self.stop(Ending::Stopped, Some((kind, message)));
        }
        false
    }

    /// What `poll` gives when it stops polling the body: `Pending` while it waits.
    fn waiting(&self) -> Poll<()> {
        if self.done {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    fn panicked(&mut self, method: &str, panic: &(dyn Any + Send)) -> Poll<()> {
        let text = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("a value that is not text");
        let message = format!("{method} panicked {}: {text}", self.when());
        self.stop(Ending::Stopped, Some((Kind::Panic, message)))
    }

    /// Keeps the bytes of a data frame, if asked to, and gives their number.
    fn keep(&mut self, mut data: B::Data) -> u64 {
        let len = data.remaining();
        if let Some(bytes) = &mut self.run.bytes {
            if bytes.len() + len > KEEP {
                self.run.bytes = None;
            } else {
                while data.has_remaining() {
                    let chunk = data.chunk();
                    if chunk.is_empty() {
                        break;
                    }
                    bytes.extend_from_slice(chunk);
                    let n = chunk.len();
                    data.advance(n);
                }
            }
        }
        u64::try_from(len).unwrap_or(u64::MAX)
    }
}

fn catch<T>(f: impl FnOnce() -> T) -> Result<T, Box<dyn Any + Send>> {
    panic::catch_unwind(AssertUnwindSafe(f))
}

pub(crate) fn when(frames: usize, ended: bool) -> String {
    if ended {
        "after the end".to_owned()
    } else if frames == 0 {
        "before the first frame".to_owned()
    } else {
        format!("after frame {frames}")
    }
}

/// The waker of [`block_on`]: it wakes the thread that waits.
struct Parked {
    thread: Thread,
    woken: AtomicBool,
}

impl Wake for Parked {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::SeqCst);
        self.thread.unpark();
    }
}

/// Polls the driver on this thread, waiting up to [`WAIT`] for each wake.
pub(crate) fn block_on<B: Body>(mut driver: Driver<B>) -> Run {
    let parked = Arc::new(Parked {
        thread: thread::current(),
        woken: AtomicBool::new(false),
    });
    let waker = Waker::from(Arc::clone(&parked));
    let mut cx = Context::from_waker(&waker);
    while {
        parked.woken.store(false, Ordering::SeqCst);
        driver.poll(&mut cx).is_pending()
    } {
        let deadline = Instant::now() + WAIT;
        while !parked.woken.swap(false, Ordering::SeqCst) {
            let now = Instant::now();
            if now >= deadline {
                driver.no_wake();
                return driver.finish();
            }
            thread::park_timeout(deadline - now);
        }
    }
    driver.finish()
}

/// Polls the driver in the task that awaits it.
pub(crate) async fn drive<B: Body>(mut driver: Driver<B>) -> Run {
    std::future::poll_fn(|cx| driver.poll(cx)).await;
    driver.finish()
}

/// Which pieces of advice apply.
#[derive(Clone, Copy)]
pub(crate) struct Advice {
    pub late_end: bool,
    pub empty_frame: bool,
}

/// What a run saw, with where each step is.
struct Seen<'a> {
    steps: &'a [Step],
    /// The step that gave the first `None`.
    end: Option<usize>,
    /// The steps before the end.
    main: usize,
    /// The frames before each step.
    before: Vec<usize>,
    complete: bool,
}

impl<'a> Seen<'a> {
    fn new(run: &'a Run) -> Self {
        let steps = &run.steps[..];
        let end = steps.iter().position(|s| s.got == Got::End);
        let mut before = Vec::with_capacity(steps.len());
        let mut frames = 0;
        for step in steps {
            before.push(frames);
            if step.got.is_frame() {
                frames += 1;
            }
        }
        Self {
            steps,
            end,
            main: end.unwrap_or(steps.len()),
            before,
            complete: run.ending == Ending::Complete,
        }
    }

    fn place(&self, i: usize) -> String {
        when(self.before[i], self.end.is_some_and(|e| i > e))
    }

    /// The first step from `from` that is not `Pending`, before the end.
    fn next_ready(&self, from: usize) -> Option<usize> {
        (from..self.main).find(|&j| self.steps[j].got != Got::Pending)
    }

    /// The bytes left at each step against `size_hint()`.
    fn size_hint(&self) -> Option<Problem> {
        let steps = self.steps;
        let mut left = vec![0_u64; steps.len() + 1];
        for (i, step) in steps.iter().enumerate().rev() {
            let data = if let Got::Data(n) = step.got { n } else { 0 };
            left[i] = left[i + 1].saturating_add(data);
        }
        let i = (0..steps.len()).find(|&i| {
            let step = &steps[i];
            (self.complete && step.lower > left[i])
                || step.upper.is_some_and(|upper| upper < left[i])
        })?;
        let step = &steps[i];
        let bytes = |n: u64| {
            if n == 1 {
                "1 byte".to_owned()
            } else {
                format!("{n} bytes")
            }
        };
        let said = match step.upper {
            Some(upper) if upper == step.lower => format!("exactly {}", bytes(upper)),
            Some(upper) => format!("{} to {}", step.lower, bytes(upper)),
            None => format!("at least {}", bytes(step.lower)),
        };
        let came = if self.complete { "" } else { "at least " };
        Some(Problem::new(
            Kind::SizeHint,
            format!(
                "{}, size_hint() said {said} to come, but {came}{} came",
                self.place(i),
                left[i]
            ),
        ))
    }

    /// `is_end_stream()` true, and then something else than the end.
    fn end_stream(&self) -> Option<Problem> {
        let (i, j) = (0..self.main)
            .filter(|&i| self.steps[i].end_stream)
            .find_map(|i| Some((i, self.next_ready(i)?)))?;
        Some(Problem::new(
            Kind::EndStream,
            format!(
                "{}, is_end_stream() was true, but poll_frame() then gave {}, which hyper \
                 would never poll for",
                self.place(i),
                self.steps[j].got.describe()
            ),
        ))
    }

    /// Anything after the trailers.
    fn after_trailers(&self) -> Option<Problem> {
        let t = (0..self.main).find(|&t| self.steps[t].got == Got::Trailers)?;
        let j = self.next_ready(t + 1)?;
        Some(Problem::new(
            Kind::AfterTrailers,
            format!(
                "poll_frame() gave {} after the trailers (frame {}), which hyper would never \
                 poll for",
                self.steps[j].got.describe(),
                self.before[t] + 1
            ),
        ))
    }

    /// `is_end_stream()` false when nothing was left.
    fn late_end(&self) -> Option<Problem> {
        let end = self.end?;
        // Trailers end the stream themselves.
        if self.steps[..end].iter().any(|s| s.got == Got::Trailers) {
            return None;
        }
        let message = match (0..end).rev().find(|&i| self.steps[i].got != Got::Pending) {
            None if !self.steps[0].end_stream => "the body is empty, but is_end_stream() was \
                false before the first frame: in HTTP/2 hyper sends an empty DATA frame instead \
                of ending on the headers"
                .to_owned(),
            Some(d)
                if matches!(self.steps[d].got, Got::Data(_)) && !self.steps[d + 1].end_stream =>
            {
                format!(
                    "is_end_stream() was false after the last data frame (frame {}): in HTTP/2 \
                     hyper sends one more DATA frame, empty, to end the stream",
                    self.before[d] + 1
                )
            }
            _ => return None,
        };
        Some(Problem::new(Kind::LateEnd, message))
    }

    fn empty_frames(&self) -> Option<Problem> {
        let empty: Vec<usize> = (0..self.main)
            .filter(|&i| self.steps[i].got == Got::Data(0))
            .collect();
        let first = *empty.first()?;
        let more = match empty.len() {
            1 => String::new(),
            n => format!(", and {} more,", n - 1),
        };
        Some(Problem::new(
            Kind::EmptyFrame,
            format!(
                "frame {}{more} is an empty data frame: in HTTP/2 hyper sends it as an empty \
                 DATA frame",
                self.before[first] + 1
            ),
        ))
    }
}

/// The rules on hints and frames, checked on what a run saw.
pub(crate) fn rules(run: &Run, advice: Advice) -> Vec<Problem> {
    let seen = Seen::new(run);
    [
        seen.size_hint(),
        seen.end_stream(),
        seen.after_trailers(),
        advice.late_end.then(|| seen.late_end()).flatten(),
        advice.empty_frame.then(|| seen.empty_frames()).flatten(),
    ]
    .into_iter()
    .flatten()
    .collect()
}
