# bodycheck

**English** · [Español](docs/README.es.md) · [Português](docs/README.pt-BR.md) · [Français](docs/README.fr.md) · [Deutsch](docs/README.de.md) · [日本語](docs/README.ja.md) · [简体中文](docs/README.zh-CN.md)

[![Software License](https://img.shields.io/badge/license-MIT-brightgreen.svg?style=social)](LICENSE)
[![crates.io version](https://img.shields.io/crates/v/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![crates.io downloads](https://img.shields.io/crates/d/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![docs.rs](https://img.shields.io/docsrs/bodycheck?style=social&logo=docsdotrs)](https://docs.rs/bodycheck)
[![CI](https://img.shields.io/github/actions/workflow/status/fernandodilland/bodycheck/ci.yml?style=social&logo=githubactions&label=CI)](https://github.com/fernandodilland/bodycheck/actions/workflows/ci.yml)

Checks that a body of yours, an [`http_body::Body`](https://docs.rs/http-body), keeps the
rules that hyper relies on, and says what it costs when it is correct but wasteful.

`Body` has defaults for `size_hint()` and `is_end_stream()`, so a body that forgets them
compiles and seems to work. But then hyper sends no `Content-Length`, and in HTTP/2 one
more frame for each response
([connect-rust#355](https://github.com/connectrpc/connect-rust/issues/355),
[http-kit#20](https://github.com/zen-rs/http-kit/issues/20)). A hint that is wrong is worse:
hyper cuts the response, or ends it early.

```text
advice:
- inner body "empty": the body is empty, but is_end_stream() was false before the first frame: in HTTP/2 hyper sends an empty DATA frame instead of ending on the headers (and with 5 more inner bodies)
- inner body "one chunk": the wrapper gives the same bytes as the inner body, which knows its size (12 bytes), but its own size_hint() is not exact: hyper sends no Content-Length, and HTTP/1.1 sends the body chunked
```

That is the report on a wrapper that counts the bytes of a body and forgets to pass the
hints on ([`examples/counted.rs`](examples/counted.rs)).

## Usage

```sh
cargo add --dev bodycheck
```

In a test:

```rust
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};

// A body: polled to its end, and each hint checked against what came.
bodycheck::check(Full::new(Bytes::from("hello"))).assert();

// A wrapper: eleven inner bodies (empty, in chunks, with trailers, of unknown size, with
// pauses, large, failing), each one wrapped and checked.
bodycheck::wrapper(|inner| Limited::new(inner, 1 << 20)).assert();

// The report itself: errors break a rule, advice costs something.
let report = bodycheck::wrapper(|inner| inner.map_frame(|frame| frame));
assert!(report.is_ok());
for problem in report.advice() {
    println!("{:?}: {problem}", problem.kind());
}
```

`assert()` panics when the body breaks a rule, and lists the advice too. A body that needs
to be polled inside a runtime, such as one that reads a file with tokio, needs
`check_async` or `wrapper_async`, awaited inside it.

## What it checks

| Rule | Broken, in hyper 1 |
|---|---|
| The bytes that come fit `size_hint()`, each time it is asked | An exact hint is the `Content-Length`. With fewer bytes the connection closes, and with more the rest is cut without a word |
| After `is_end_stream()` is `true`, `poll_frame()` gives `None` | hyper does not poll again, and the rest is lost |
| Nothing comes after the trailers | hyper stops at the trailers |
| After `None`, only `None`, as the documentation of `poll_frame()` asks | Whoever polls again gets a frame, or a panic |
| `Pending` keeps the waker, and the waker wakes the task | The response hangs |
| No panics in `poll_frame()`, `size_hint()` or `is_end_stream()` | |
| A wrapper does not hide an error of the inner body | The client takes a cut body for a whole one |
| A wrapper does not poll the inner body after an error | A failed body is to be dropped |
| A wrapper does not lose the trailers | gRPC, for one, sends its status in them |

And advice, for what is allowed but costs:

| Advice | Cost, in hyper 1 |
|---|---|
| `is_end_stream()` is `false` when nothing is left | In HTTP/2, one more DATA frame, empty |
| An empty data frame | In HTTP/2, an empty DATA frame |
| A wrapper gives the same bytes as the inner body but not its exact size | No `Content-Length`, and in HTTP/1.1 the body goes chunked |

## How it is tested

- **Against hyper 1.13**, over a pipe in memory, with no port opened (`tests/hyper.rs`).
  For each finding, the bytes that the server writes and what the client reads show its
  effect:
  - a wrapper that loses the size goes out chunked, with no `content-length`;
  - with a late end, `DATA(5)` and then an empty `DATA` with `END_STREAM`, where a right
    body sends one `DATA(5)` with `END_STREAM`;
  - an empty frame goes out as an empty `DATA` frame;
  - with an exact size of 10 for 5 bytes, the client gets an error, and with one of 3, it
    reads `hel`;
  - after an early end, or after the trailers, the client never reads the rest;
  - with a lost waker, the response hangs.
- **Bodies broken on purpose**, one rule at a time, with the exact message (14 tests), and
  **wrappers** (15).
- **A wrapper that reads the inner body in another task** and passes the frames on through
  a channel of tokio, as one that compresses in another task does: with one thread 50
  times, with three 200 times, and with `wrapper` 20 times, it is never told of a problem,
  and ending the pauses of the inner body does not poll it again without a wake. The same
  wrapper looking into the channel without leaving the waker there is told that it loses
  the waker. A channel of tokio with 500 frames waiting is read whole, also outside the
  threads of the runtime, where tokio wakes the task at once when its budget is used up.
- **Against a plain reading of the rules**, on 2,000 random bodies whose hints are right or
  wrong (proptest): the errors and advice are those that the rules call for.
- **On the bodies of http-body-util 0.1.5 and tower-http 0.7.** `Full`, `Empty`, `String`,
  `Limited`, `BoxBody`, `Either`, `map_err`, and the bodies of compression and of tracing
  break no rule. What it does find is true:
  - `StreamBody` and `Collected` cannot say where they end (advice);
  - `StreamBody` over `into_data_stream()` loses the trailers and the size, as in
    [ai-dynamo/dynamo#18175](https://github.com/ai-dynamo/dynamo/issues/18175);
  - `Channel` and `with_trailers` panic when they are polled again after their end.
- **35 errors made on purpose** in its own code, such as forgetting that a body may
  fail, or passing a wake on to the wrong task: the tests catch every one of them.

## Before you use it

- **It checks how a body gives its content, not what the content is.**
- **The costs are those of hyper 1.** Other servers may do otherwise with the hints; the
  rules of `Body` are the same.
- **A body that never ends** is checked up to 1,000,000 calls to `poll_frame()`, and that
  is an error: check a piece of it.
- **`check` and `wrapper` poll on the calling thread** and wait up to 5 seconds for each
  wake. `check_async` and `wrapper_async` wait as long as it takes: put them under a
  timeout if the body may hang.
- **A wrapper that reads the inner body in another task** needs that task to run while the
  check waits: with `wrapper`, in a runtime with threads of its own (multi-thread). In a
  runtime of one thread, `wrapper` gives `NoWake` for each inner body, after 5 seconds
  each: use `wrapper_async` there.
- **A `StreamBody` over a stream that cannot be polled after its end**, such as
  `futures_util::stream::unfold`, gives the `Panic` error after the end: the stream panics
  when the body is polled again after `None`, which the rules of `Body` allow. `.fuse()` on
  the stream (from `StreamExt`) makes it give `None` again instead.
- **`wrapper` puts its own bodies inside.** A wrapper that takes one type of body only,
  such as `hyper::body::Incoming`, cannot be checked with it: check the whole body with
  `check`.
- **It does not check bodies after an error**, which are to be dropped.

## Minimum supported Rust version

Rust 1.88. It only depends on `bytes`, `http` and `http-body`, which hyper already uses.

## Contributing

Bug reports, ideas and pull requests are welcome. Read
[CONTRIBUTING.md](CONTRIBUTING.md) first, and use
[Discussions](https://github.com/fernandodilland/bodycheck/discussions) for questions.

## License

[bodycheck](https://github.com/fernandodilland/bodycheck) is released under the [MIT license](LICENSE).
Copyright (c) 2026 [Fernando Dilland](https://github.com/fernandodilland).
