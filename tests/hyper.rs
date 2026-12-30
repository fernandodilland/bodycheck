//! What hyper really does with a body, next to what the report says of it.
//!
//! Each test serves one response through hyper 1 over an in-memory pipe, records the bytes
//! that the server writes, and reads the response with hyper's client.

mod common;

use std::convert::Infallible;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bodycheck::Kind;
use bytes::Bytes;
use common::{Counted, Out, Scripted, data, never_end};
use http::{Request, Response};
use http_body::{Body, SizeHint};
use http_body_util::{BodyExt, Empty, Full};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};

/// The server's end of the pipe, keeping what it writes.
struct Tap {
    io: DuplexStream,
    written: Arc<Mutex<Vec<u8>>>,
}

impl AsyncRead for Tap {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Tap {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = ready!(Pin::new(&mut self.io).poll_write(cx, buf))?;
        self.written.lock().unwrap().extend_from_slice(&buf[..n]);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

type Error = Box<dyn std::error::Error + Send + Sync>;

/// What the client read: the data and whether trailers came, or the error.
type Read = Result<(Vec<u8>, bool), String>;

/// Serves `body` once and gives what the server wrote and what the client read, waiting at
/// most half a second for the response.
fn serve<B>(http2: bool, body: B) -> (Vec<u8>, Option<Read>)
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Error>,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let (client_io, server_io) = tokio::io::duplex(1 << 20);
        let written = Arc::new(Mutex::new(Vec::new()));
        let tap = TokioIo::new(Tap {
            io: server_io,
            written: Arc::clone(&written),
        });
        let body = Arc::new(Mutex::new(Some(body)));
        let service = service_fn(move |_: Request<hyper::body::Incoming>| {
            let body = body.lock().unwrap().take().unwrap();
            async move { Ok::<_, Infallible>(Response::new(body)) }
        });
        let client_io = TokioIo::new(client_io);
        let request = Request::new(Empty::<Bytes>::new());
        let read = if http2 {
            let server = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
            tokio::spawn(async move { server.serve_connection(tap, service).await });
            let (mut sender, conn) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), client_io)
                    .await
                    .unwrap();
            tokio::spawn(conn);
            read(sender.send_request(request)).await
        } else {
            tokio::spawn(async move {
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(tap, service)
                    .await
            });
            let (mut sender, conn) = hyper::client::conn::http1::handshake(client_io)
                .await
                .unwrap();
            tokio::spawn(conn);
            read(sender.send_request(request)).await
        };
        let written = written.lock().unwrap().clone();
        (written, read)
    })
}

async fn read(
    response: impl Future<Output = hyper::Result<Response<hyper::body::Incoming>>>,
) -> Option<Read> {
    let read = async {
        let body = response.await.map_err(|e| e.to_string())?.into_body();
        let collected = body.collect().await.map_err(|e| e.to_string())?;
        let trailers = collected.trailers().is_some();
        Ok((collected.to_bytes().to_vec(), trailers))
    };
    tokio::time::timeout(Duration::from_secs(3), read)
        .await
        .ok()
}

/// The head of an HTTP/1 response, in lower case.
fn head(written: &[u8]) -> String {
    let text = String::from_utf8_lossy(written).to_lowercase();
    text.split("\r\n\r\n").next().unwrap().to_owned()
}

/// The frames of stream 1 that an HTTP/2 server wrote: type, flags and length (RFC 9113,
/// section 4.1).
fn frames(written: &[u8]) -> Vec<(&'static str, bool, usize)> {
    let mut frames = Vec::new();
    let mut rest = written;
    while rest.len() >= 9 {
        let len = usize::from(rest[0]) << 16 | usize::from(rest[1]) << 8 | usize::from(rest[2]);
        let (kind, flags) = (rest[3], rest[4]);
        let stream = u32::from_be_bytes([rest[5], rest[6], rest[7], rest[8]]) & 0x7fff_ffff;
        if stream == 1 {
            let kind = match kind {
                0 => "DATA",
                1 => "HEADERS",
                _ => "OTHER",
            };
            frames.push((kind, flags & 1 == 1, len));
        }
        rest = &rest[(9 + len).min(rest.len())..];
    }
    frames
}

fn kinds(problems: &[bodycheck::Problem]) -> Vec<Kind> {
    problems.iter().map(bodycheck::Problem::kind).collect()
}

fn full(text: &'static str) -> Full<Bytes> {
    Full::new(Bytes::from_static(text.as_bytes()))
}

#[test]
fn a_wrapper_that_loses_the_size_loses_content_length() {
    let report = bodycheck::wrapper(Counted::new);
    assert!(kinds(report.advice()).contains(&Kind::SizeLost), "{report}");

    let (written, read) = serve(false, Counted::new(full("hello")));
    let chunked = head(&written);
    assert!(chunked.contains("transfer-encoding: chunked"), "{chunked}");
    assert!(!chunked.contains("content-length"), "{chunked}");
    assert_eq!(read, Some(Ok((b"hello".to_vec(), false))));

    let (written, _) = serve(false, full("hello"));
    assert!(head(&written).contains("content-length: 5"));
    let (written, _) = serve(true, Counted::new(full("hello")));
    assert!(!String::from_utf8_lossy(&written).contains("content-length"));
}

#[test]
fn a_late_end_is_one_more_data_frame_in_http2() {
    let late = || Scripted::new(vec![data("hello")]).end(never_end);
    let report = bodycheck::check(late());
    assert!(report.is_ok(), "{report}");
    assert_eq!(kinds(report.advice()), [Kind::LateEnd]);
    let (written, read) = serve(true, late());
    assert_eq!(
        frames(&written),
        [
            ("HEADERS", false, frames(&written)[0].2),
            ("DATA", false, 5),
            ("DATA", true, 0)
        ]
    );
    assert_eq!(read, Some(Ok((b"hello".to_vec(), false))));

    let right = Scripted::new(vec![data("hello")]);
    assert_eq!(
        bodycheck::check(Scripted::new(vec![data("hello")])).advice(),
        []
    );
    let (written, _) = serve(true, right);
    let frames = frames(&written);
    assert_eq!(frames[1..], [("DATA", true, 5)]);
}

#[test]
fn an_empty_body_that_does_not_say_so_sends_an_empty_data_frame() {
    let report = bodycheck::check(Scripted::new(vec![]).end(never_end));
    assert_eq!(kinds(report.advice()), [Kind::LateEnd]);
    let (written, _) = serve(true, Scripted::new(vec![]).end(never_end));
    let frames = frames(&written);
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!((frames[0].0, frames[0].1), ("HEADERS", false));
    assert_eq!(frames[1], ("DATA", true, 0));

    assert_eq!(bodycheck::check(Empty::<Bytes>::new()).advice(), []);
    let (written, _) = serve(true, Empty::<Bytes>::new());
    let frames = self::frames(&written);
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!((frames[0].0, frames[0].1), ("HEADERS", true));
}

#[test]
fn an_empty_frame_is_an_empty_data_frame_in_http2() {
    let body = || Scripted::new(vec![data("a"), data(""), data("b")]);
    let report = bodycheck::check(body());
    assert!(report.is_ok(), "{report}");
    assert_eq!(kinds(report.advice()), [Kind::EmptyFrame]);
    let (written, read) = serve(true, body());
    let frames = frames(&written);
    assert_eq!(
        frames[1..],
        [("DATA", false, 1), ("DATA", false, 0), ("DATA", true, 1)]
    );
    assert_eq!(read, Some(Ok((b"ab".to_vec(), false))));
}

fn exactly(n: u64) -> SizeHint {
    SizeHint::with_exact(n)
}

#[test]
fn a_size_hint_too_large_breaks_the_response() {
    let body = || Scripted::new(vec![data("hello")]).size(|b| exactly(b.left() + 5));
    let report = bodycheck::check(body());
    assert_eq!(kinds(report.errors()), [Kind::SizeHint], "{report}");
    // hyper writes nothing, and closes the connection.
    let (written, read) = serve(false, body());
    assert_eq!(written, b"");
    assert!(matches!(read, Some(Err(_))), "{read:?}");
}

#[test]
fn a_size_hint_too_small_cuts_the_response() {
    let body = || Scripted::new(vec![data("hello")]).size(|b| exactly(b.left().saturating_sub(2)));
    let report = bodycheck::check(body());
    assert_eq!(kinds(report.errors()), [Kind::SizeHint], "{report}");
    let (written, read) = serve(false, body());
    assert!(head(&written).contains("content-length: 3"));
    assert_eq!(read, Some(Ok((b"hel".to_vec(), false))));
}

#[test]
fn an_early_end_loses_the_rest() {
    let body = || {
        Scripted::new(vec![data("one"), data("two")])
            .size(common::unknown_size)
            .end(|b| b.at >= 1)
    };
    let report = bodycheck::check(body());
    assert_eq!(kinds(report.errors()), [Kind::EndStream], "{report}");
    for http2 in [false, true] {
        let (_, read) = serve(http2, body());
        assert_eq!(read, Some(Ok((b"one".to_vec(), false))), "HTTP/2: {http2}");
    }
}

#[test]
fn data_after_the_trailers_is_lost() {
    let body =
        || Scripted::new(vec![data("one"), Out::Trailers, data("two")]).size(common::unknown_size);
    let report = bodycheck::check(body());
    assert_eq!(kinds(report.errors()), [Kind::AfterTrailers], "{report}");
    let (_, read) = serve(true, body());
    assert_eq!(read, Some(Ok((b"one".to_vec(), true))));
}

#[test]
fn a_lost_waker_hangs_the_response() {
    // Waiting for a second without keeping the waker: hyper polls a few times in a row, and
    // then nothing wakes it.
    let body = || Scripted::new(vec![data("one"), Out::PendingLoseFor(1000), data("two")]);
    let report = bodycheck::check(body());
    assert_eq!(kinds(report.errors()), [Kind::LostWaker], "{report}");
    for http2 in [false, true] {
        let (_, read) = serve(http2, body());
        assert_eq!(read, None, "HTTP/2: {http2}");
    }
}

#[test]
fn a_right_body_is_read_whole() {
    let body = || {
        Scripted::new(vec![
            data("one"),
            Out::PendingWake,
            data("two"),
            Out::PendingLater(20),
            data("three"),
            Out::Trailers,
        ])
    };
    let report = bodycheck::check(body());
    assert_eq!(report, bodycheck::Report::default(), "{report}");
    let (_, read) = serve(true, body());
    assert_eq!(read, Some(Ok((b"onetwothree".to_vec(), true))));
}
