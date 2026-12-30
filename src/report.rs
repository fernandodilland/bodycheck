use std::fmt;

/// What a [`Problem`] is about.
///
/// The first group are errors: the body breaks a rule of [`http_body::Body`], and hyper or
/// another consumer loses data, hangs or fails. The second group is advice: the body is
/// correct, but costs something that it could avoid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Kind {
    /// `size_hint()` said that fewer or more bytes were left than came. hyper writes an exact
    /// hint as `Content-Length`: in HTTP/1 it cuts the bytes beyond it without a word, and
    /// closes the connection when fewer come.
    SizeHint,
    /// `is_end_stream()` was `true`, and then `poll_frame()` gave a frame or an error. hyper
    /// does not poll a body that says it has ended, so that frame is lost.
    EndStream,
    /// A frame came after the trailers. Trailers end a message (RFC 9110, section 6.5), and
    /// hyper stops there, so that frame is lost.
    AfterTrailers,
    /// After returning `None`, `poll_frame()` gave something else than `None` again.
    AfterEnd,
    /// `poll_frame()`, `size_hint()` or `is_end_stream()` panicked.
    Panic,
    /// `poll_frame()` returned `Pending` without keeping the waker or waking it. hyper polls
    /// a body a few times in a row, but if it is not ready by then, nothing polls it again,
    /// and the request hangs.
    LostWaker,
    /// `poll_frame()` returned `Pending`, kept the waker, and the task was not woken within
    /// 5 seconds, for [`check`](crate::check) and [`wrapper`](crate::wrapper). Or, in a
    /// wrapper, the inner body woke the waker that it got, that did not wake the task, and
    /// nothing else holds the waker of the task.
    NoWake,
    /// The body did not end within 1,000,000 calls to `poll_frame()`.
    Unfinished,
    /// The inner body failed, but the wrapper ended as if it were complete: the client takes
    /// a cut body for a whole one.
    HidesError,
    /// The wrapper polled the inner body again after it failed. A body that fails is to be
    /// dropped, as the documentation of `poll_frame()` says.
    PollsAfterError,
    /// The inner body sent trailers, and the wrapper did not. gRPC, for one, sends its status
    /// in them.
    DropsTrailers,
    /// Advice: `is_end_stream()` was `false` when nothing was left. In HTTP/2 hyper then
    /// sends one more DATA frame, empty, to end the stream, or for an empty body a DATA frame
    /// after the headers instead of ending on them.
    LateEnd,
    /// Advice: an empty data frame. In HTTP/2 hyper sends it as an empty DATA frame.
    EmptyFrame,
    /// Advice: the wrapper gives the same bytes as the inner body, which knows its size, but
    /// its own `size_hint()` is not exact. hyper then sends no `Content-Length`, and in
    /// HTTP/1.1 sends the body chunked.
    SizeLost,
}

impl Kind {
    /// Whether the body breaks a rule, rather than only costing something.
    #[must_use]
    pub const fn is_error(self) -> bool {
        !matches!(self, Self::LateEnd | Self::EmptyFrame | Self::SizeLost)
    }
}

/// One thing found wrong with a body, with where it was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    kind: Kind,
    message: String,
}

impl Problem {
    pub(crate) fn new(kind: Kind, message: String) -> Self {
        Self { kind, message }
    }

    /// What the problem is about.
    #[must_use]
    pub const fn kind(&self) -> Kind {
        self.kind
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// What [`check`](crate::check) or [`wrapper`](crate::wrapper) found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    errors: Vec<Problem>,
    advice: Vec<Problem>,
}

impl Report {
    pub(crate) fn push(&mut self, problem: Problem) {
        let list = if problem.kind.is_error() {
            &mut self.errors
        } else {
            &mut self.advice
        };
        list.push(problem);
    }

    /// The rules that the body breaks.
    #[must_use]
    pub fn errors(&self) -> &[Problem] {
        &self.errors
    }

    /// What the body does correctly but at a cost.
    #[must_use]
    pub fn advice(&self) -> &[Problem] {
        &self.advice
    }

    /// Whether the body breaks no rule. There may still be advice.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// Panics, listing every problem, if the body breaks a rule.
    ///
    /// # Panics
    ///
    /// When [`errors`](Self::errors) is not empty.
    #[track_caller]
    pub fn assert(&self) {
        assert!(self.is_ok(), "{self}");
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.errors.is_empty() && self.advice.is_empty() {
            return f.write_str("no problems found");
        }
        for (title, list) in [("errors", &self.errors), ("advice", &self.advice)] {
            if list.is_empty() {
                continue;
            }
            writeln!(f, "{title}:")?;
            for problem in list {
                writeln!(f, "- {problem}")?;
            }
        }
        Ok(())
    }
}
