//! Bodies with a script, broken on purpose where a test asks, and two wrappers.

#![allow(dead_code, reason = "each test uses a part of this")]

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes};
use http::{HeaderMap, HeaderValue};
use http_body::{Body, Frame, SizeHint};

/// One step of a [`Scripted`] body.
#[derive(Clone, Debug)]
pub enum Out {
    Data(Bytes),
    Trailers,
    Error,
    /// `Ready(None)`, and then the steps that follow.
    End,
    /// Wakes the waker at once and returns `Pending`.
    PendingWake,
    /// Wakes the waker from another thread after some milliseconds.
    PendingLater(u64),
    /// Keeps the waker and never wakes it.
    PendingKeep,
    /// Returns `Pending` and drops the waker.
    PendingLose,
    /// Returns `Pending`, dropping the waker, until some milliseconds have passed.
    PendingLoseFor(u64),
    Panic,
}

pub fn data(text: &'static str) -> Out {
    Out::Data(Bytes::from_static(text.as_bytes()))
}

pub fn trailer_map() -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert("grpc-status", HeaderValue::from_static("0"));
    map
}

/// A body that gives its script, with right hints unless a test changes them.
pub struct Scripted {
    pub outs: Vec<Out>,
    pub at: usize,
    pub size: fn(&Scripted) -> SizeHint,
    pub end: fn(&Scripted) -> bool,
    kept: Option<Waker>,
    until: Option<Instant>,
}

impl Scripted {
    pub fn new(outs: Vec<Out>) -> Self {
        Self {
            outs,
            at: 0,
            size: right_size,
            end: right_end,
            kept: None,
            until: None,
        }
    }

    pub fn size(mut self, size: fn(&Scripted) -> SizeHint) -> Self {
        self.size = size;
        self
    }

    pub fn end(mut self, end: fn(&Scripted) -> bool) -> Self {
        self.end = end;
        self
    }

    /// The steps left before the next end.
    fn rest(&self) -> &[Out] {
        let rest = &self.outs[self.at.min(self.outs.len())..];
        let end = rest
            .iter()
            .position(|o| matches!(o, Out::End))
            .unwrap_or(rest.len());
        &rest[..end]
    }

    /// The data bytes left before the next end.
    pub fn left(&self) -> u64 {
        self.rest()
            .iter()
            .map(|o| match o {
                Out::Data(b) => b.len() as u64,
                _ => 0,
            })
            .sum()
    }
}

pub fn right_size(body: &Scripted) -> SizeHint {
    SizeHint::with_exact(body.left())
}

pub fn unknown_size(_: &Scripted) -> SizeHint {
    SizeHint::new()
}

pub fn right_end(body: &Scripted) -> bool {
    body.rest()
        .iter()
        .all(|o| matches!(o, Out::PendingWake | Out::PendingLater(_)))
}

pub fn never_end(_: &Scripted) -> bool {
    false
}

impl Body for Scripted {
    type Data = Bytes;
    type Error = String;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, String>>> {
        let Some(out) = self.outs.get(self.at).cloned() else {
            return Poll::Ready(None);
        };
        self.at += 1;
        match out {
            Out::Data(bytes) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Out::Trailers => Poll::Ready(Some(Ok(Frame::trailers(trailer_map())))),
            Out::Error => Poll::Ready(Some(Err("failed on purpose".to_owned()))),
            Out::End => Poll::Ready(None),
            Out::PendingWake => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Out::PendingLater(ms) => {
                let waker = cx.waker().clone();
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(ms));
                    waker.wake();
                });
                Poll::Pending
            }
            Out::PendingKeep => {
                self.kept = Some(cx.waker().clone());
                Poll::Pending
            }
            Out::PendingLose => Poll::Pending,
            Out::PendingLoseFor(ms) => {
                let until = *self
                    .until
                    .get_or_insert_with(|| Instant::now() + Duration::from_millis(ms));
                if Instant::now() < until {
                    self.at -= 1;
                    return Poll::Pending;
                }
                self.until = None;
                self.poll_frame(cx)
            }
            Out::Panic => panic!("panics on purpose"),
        }
    }

    fn is_end_stream(&self) -> bool {
        (self.end)(self)
    }

    fn size_hint(&self) -> SizeHint {
        (self.size)(self)
    }
}

/// Passes everything through, hints too.
pub struct Pass<B>(pub B);

impl<B: Body + Unpin> Body for Pass<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<B::Data>, B::Error>>> {
        Pin::new(&mut self.0).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.0.size_hint()
    }
}

/// Counts the bytes that pass, and forgets to pass the hints on.
pub struct Counted<B> {
    pub inner: B,
    pub bytes: Arc<Mutex<usize>>,
}

impl<B> Counted<B> {
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            bytes: Arc::default(),
        }
    }
}

impl<B: Body + Unpin> Body for Counted<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<B::Data>, B::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled
            && let Some(data) = frame.data_ref()
        {
            *self.bytes.lock().unwrap() += data.remaining();
        }
        polled
    }
}
