//! The bodies of http-body-util 0.1 and tower-http 0.7, and what the report says of each.

mod common;

use std::convert::Infallible;
use std::time::Duration;

use bodycheck::{Inner, InnerError, Kind, Report, check, check_async, wrapper, wrapper_async};
use bytes::Bytes;
use futures_util::{FutureExt, StreamExt, stream};
use http::{HeaderMap, Request, Response};
use http_body::Frame;
use http_body_util::{BodyExt, Channel, Either, Empty, Full, Limited, StreamBody};
use tower::{Layer, Service, ServiceExt, service_fn};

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

fn full(text: &'static str) -> Full<Bytes> {
    Full::new(Bytes::from_static(text.as_bytes()))
}

#[test]
fn the_bodies_of_http_body_util_are_right() {
    assert_eq!(check(full("hello")), Report::default());
    assert_eq!(check(full("")), Report::default());
    assert_eq!(check(Empty::<Bytes>::new()), Report::default());
    assert_eq!(check(String::from("hello")), Report::default());
    assert_eq!(check(Limited::new(full("hello"), 100)), Report::default());
    // Over the limit it fails, which is no broken rule.
    assert_eq!(check(Limited::new(full("hello"), 3)), Report::default());
    assert_eq!(check(full("hello").boxed()), Report::default());
    assert_eq!(check(full("hello").boxed_unsync()), Report::default());
    assert_eq!(
        check(Either::<_, Empty<Bytes>>::Left(full("hello"))),
        Report::default()
    );
    let trailers = async { Some(Ok::<_, Infallible>(common::trailer_map())) };
    assert_eq!(
        check(full("hello").with_trailers(trailers)),
        Report::default()
    );
}

#[test]
fn a_stream_or_a_collected_body_cannot_say_where_it_ends() {
    let words = stream::iter(["a", "b"].map(|w| Ok::<_, Infallible>(Frame::data(Bytes::from(w)))));
    let report = check(StreamBody::new(words));
    assert!(report.is_ok());
    assert_eq!(advice(&report), [Kind::LateEnd]);
    let collected = full("hello").collect().now_or_never().unwrap().unwrap();
    assert_eq!(advice(&check(collected)), [Kind::LateEnd]);
}

#[test]
fn the_wrappers_of_http_body_util_pass_the_hints_on() {
    assert_eq!(wrapper(BodyExt::boxed), Report::default());
    assert_eq!(wrapper(BodyExt::boxed_unsync), Report::default());
    assert_eq!(
        wrapper(|inner| Limited::new(inner, 1 << 20)),
        Report::default()
    );
    assert_eq!(
        wrapper(|inner| inner.map_err(|e| e.to_string())),
        Report::default()
    );
    assert_eq!(wrapper(Either::<_, Empty<Bytes>>::Left), Report::default());
    // map_frame may change the size, so it does not pass it on, and the identity loses it.
    assert_eq!(
        advice(&wrapper(|inner| inner.map_frame(|f| f))),
        [Kind::SizeLost]
    );
}

#[test]
fn a_body_turned_into_a_stream_of_data_loses_the_trailers_and_the_size() {
    // What the frontend of ai-dynamo/dynamo#18175 did.
    let report = wrapper(|inner| {
        StreamBody::new(inner.into_data_stream().map(|data| data.map(Frame::data)))
    });
    assert_eq!(errors(&report), [Kind::DropsTrailers], "{report}");
    assert_eq!(advice(&report), [Kind::LateEnd, Kind::SizeLost]);
    // A stream of frames keeps the trailers.
    let report = wrapper(|inner| StreamBody::new(inner.into_stream()));
    assert_eq!(errors(&report), []);
    assert_eq!(advice(&report), [Kind::LateEnd, Kind::SizeLost]);
}

#[test]
fn with_trailers_panics_when_polled_after_its_end() {
    // With no trailers to add, it returns None but keeps polling the finished future.
    let none = || async { None::<Result<HeaderMap, InnerError>> };
    let report = wrapper(|inner| inner.with_trailers(none()));
    assert_eq!(errors(&report), [Kind::Panic], "{report}");
    assert_eq!(
        report.errors()[0].to_string(),
        "inner body \"empty\": poll_frame() panicked after the end: `async fn` resumed after \
         completion (and with 6 more inner bodies)"
    );
}

#[test]
fn a_channel_panics_when_polled_after_its_end() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let report = runtime.block_on(async {
        let (mut sender, body) = Channel::<Bytes, Infallible>::new(2);
        tokio::spawn(async move {
            for word in ["one", "two", "three"] {
                tokio::time::sleep(Duration::from_millis(10)).await;
                sender.send_data(Bytes::from(word)).await.unwrap();
            }
            sender.send_trailers(common::trailer_map()).await.unwrap();
        });
        tokio::time::timeout(Duration::from_secs(20), check_async(body))
            .await
            .expect("the check hung")
    });
    // Its frames and wakes are right; then it polls a finished oneshot of tokio.
    assert_eq!(errors(&report), [Kind::Panic], "{report}");
    assert_eq!(
        report.errors()[0].to_string(),
        "poll_frame() panicked after the end: called after complete"
    );
}

/// A service that answers once, with the inner body.
type Answer = tower::util::ServiceFn<
    Box<
        dyn FnMut(Request<Empty<Bytes>>) -> std::future::Ready<Result<Response<Inner>, Infallible>>,
    >,
>;

/// The body of the response that `layer` makes around a service that answers with `inner`.
fn through<L, B>(layer: &L, inner: Inner, request: Request<Empty<Bytes>>) -> B
where
    L: Layer<Answer>,
    L::Service: Service<Request<Empty<Bytes>>, Response = Response<B>, Error = Infallible>,
{
    let mut inner = Some(inner);
    let service = layer.layer(service_fn(Box::new(move |_| {
        std::future::ready(Ok(Response::new(inner.take().unwrap())))
    })));
    let response = service.oneshot(request).now_or_never().unwrap().unwrap();
    response.into_body()
}

fn gzip() -> Request<Empty<Bytes>> {
    Request::builder()
        .header("accept-encoding", "gzip")
        .body(Empty::new())
        .unwrap()
}

#[test]
fn the_bodies_of_tower_http_are_right() {
    let compression = tower_http::compression::CompressionLayer::new();
    let report = wrapper(|inner| through(&compression, inner, gzip()));
    assert!(report.is_ok(), "{report}");
    // It sees the end of the large body one frame late.
    assert_eq!(advice(&report), [Kind::LateEnd]);
    assert!(
        report.advice()[0]
            .to_string()
            .starts_with("inner body \"large\":")
    );
    let report = wrapper(|inner| through(&compression, inner, Request::new(Empty::new())));
    assert_eq!(report, Report::default());
    let trace = tower_http::trace::TraceLayer::new_for_http();
    let report = wrapper(|inner| through(&trace, inner, Request::new(Empty::new())));
    assert_eq!(report, Report::default());
}

#[test]
fn the_async_wrapper_gives_the_same_report() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for make in [
        |inner| common::Counted::new(inner).boxed_unsync(),
        BodyExt::boxed_unsync,
    ] {
        let blocking = wrapper(make);
        let awaited = runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(20), wrapper_async(make)).await
            })
            .expect("the check hung");
        assert_eq!(blocking, awaited);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_tokio_channel_with_many_frames_waiting_is_read_whole() {
    // A channel of tokio counts each frame against the budget of the task, and once it is
    // used up returns `Pending`. Outside the threads of the runtime, as here, it then wakes
    // the task at once: the budget comes back only in the next poll of the task.
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1_000);
    for i in 0..500_u32 {
        let frame = Frame::data(Bytes::from(i.to_be_bytes().to_vec()));
        sender.try_send(Ok::<_, Infallible>(frame)).unwrap();
    }
    drop(sender);
    let body = StreamBody::new(stream::poll_fn(move |cx| receiver.poll_recv(cx)));
    let report = tokio::time::timeout(Duration::from_secs(20), check_async(body))
        .await
        .expect("the check hung");
    assert_eq!(errors(&report), [], "{report}");
}
