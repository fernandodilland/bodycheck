# bodycheck

[English](../README.md) · [Español](README.es.md) · [Português](README.pt-BR.md) · [Français](README.fr.md) · [Deutsch](README.de.md) · [日本語](README.ja.md) · **简体中文**

[![Software License](https://img.shields.io/badge/license-MIT-brightgreen.svg?style=social)](../LICENSE)
[![crates.io version](https://img.shields.io/crates/v/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![crates.io downloads](https://img.shields.io/crates/d/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![docs.rs](https://img.shields.io/docsrs/bodycheck?style=social&logo=docsdotrs)](https://docs.rs/bodycheck)
[![CI](https://img.shields.io/github/actions/workflow/status/fernandodilland/bodycheck/ci.yml?style=social&logo=githubactions&label=CI)](https://github.com/fernandodilland/bodycheck/actions/workflows/ci.yml)

检查你自己的 body（即 [`http_body::Body`](https://docs.rs/http-body)）是否遵守 hyper 所依赖的规则；如果它正确但有浪费，还会说明代价是什么。

`Body` 为 `size_hint()` 和 `is_end_stream()` 提供了默认实现，所以忘记实现它们的 body 也能编译，看起来也能正常工作。但这样一来，hyper 不会发送 `Content-Length`，在 HTTP/2 中每个响应还会多出一个帧（[connect-rust#355](https://github.com/connectrpc/connect-rust/issues/355)、[http-kit#20](https://github.com/zen-rs/http-kit/issues/20)）。提示出错则更糟：hyper 会截断响应，或提前结束响应。

```text
advice:
- inner body "empty": the body is empty, but is_end_stream() was false before the first frame: in HTTP/2 hyper sends an empty DATA frame instead of ending on the headers (and with 5 more inner bodies)
- inner body "one chunk": the wrapper gives the same bytes as the inner body, which knows its size (12 bytes), but its own size_hint() is not exact: hyper sends no Content-Length, and HTTP/1.1 sends the body chunked
```

这是针对一个包装器的报告：它统计 body 的字节数，却忘了把提示传递出去（[`examples/counted.rs`](../examples/counted.rs)）。

## 用法

```sh
cargo add --dev bodycheck
```

在测试中：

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

body 违反规则时，`assert()` 会 panic，并同时列出建议。有些 body 必须在运行时内轮询，例如用 tokio 读取文件的 body，这时要用 `check_async` 或 `wrapper_async`，并在该运行时内 await。

## 检查内容

| 规则 | 违反时的后果（hyper 1） |
|---|---|
| 每次查询 `size_hint()` 时，实际到来的字节数都与它相符 | 精确的提示就是 `Content-Length`。字节少了，连接会关闭；字节多了，多余部分会被悄悄截掉 |
| `is_end_stream()` 为 `true` 之后，`poll_frame()` 返回 `None` | hyper 不再轮询，剩余内容丢失 |
| trailer 之后不再有任何内容 | hyper 读到 trailer 就停止 |
| 按照 `poll_frame()` 文档的要求，`None` 之后只能是 `None` | 再次轮询的一方会得到一个帧，或者遇到 panic |
| 返回 `Pending` 时保留 waker，并由该 waker 唤醒任务 | 响应会挂起 |
| `poll_frame()`、`size_hint()` 和 `is_end_stream()` 都不会 panic | |
| 包装器不隐藏内层 body 的错误 | 客户端会把被截断的 body 当成完整的 |
| 包装器在出错后不再轮询内层 body | 失败的 body 应当被丢弃 |
| 包装器不丢失 trailer | 例如 gRPC 就在其中发送状态 |

以下是建议，针对允许但有代价的情况：

| 建议 | 代价（hyper 1） |
|---|---|
| 已经没有剩余内容，`is_end_stream()` 却为 `false` | 在 HTTP/2 中，多出一个空的 DATA 帧 |
| 空的数据帧 | 在 HTTP/2 中，产生一个空的 DATA 帧 |
| 包装器给出的字节与内层 body 相同，却没有给出它的精确大小 | 没有 `Content-Length`，在 HTTP/1.1 中 body 会以 chunked 方式发送 |

## 如何测试

- **与 hyper 1.13 对照**，通过内存中的管道进行，不打开任何端口（`tests/hyper.rs`）。对于每一种检查结果，都用服务器写出的字节和客户端读到的内容来展示其影响：
  - 丢失大小的包装器会以 chunked 方式发送，没有 `content-length`；
  - 结束信号来得太晚时，会先发送 `DATA(5)`，再发送一个带 `END_STREAM` 的空 `DATA`，而正确的 body 只发送一个带 `END_STREAM` 的 `DATA(5)`；
  - 空帧会作为空的 `DATA` 帧发送；
  - 实际为 5 字节时，如果精确大小写成 10，客户端会收到错误；如果写成 3，客户端会读到 `hel`；
  - 在过早的结束信号之后，或在 trailer 之后，客户端永远不会读到剩余内容；
  - 丢失 waker 时，响应会挂起。
- **故意写错的 body**，每次只违反一条规则，并核对确切的消息（14 个测试），另外还有**包装器**的测试（15 个）。
- **在另一个任务中读取内层 body 的包装器**，通过 tokio 的 channel 传递帧，就像在另一个任务中做压缩的包装器那样：单线程运行 50 次，三个线程运行 200 次，用 `wrapper` 运行 20 次，从未被误报有问题；内层 body 的暂停结束时，也不会在没有唤醒的情况下再次轮询。同样的包装器，如果只查看 channel 而不把 waker 留在那里，就会被指出丢失了 waker。一个有 500 个帧在等待的 tokio channel 能被完整读完，在运行时的线程之外也是如此；在那里，预算用完时 tokio 会立即唤醒任务。
- **与规则的直接实现对照**，使用 2,000 个随机 body，其提示有对有错（proptest）：得到的错误和建议正是规则所要求的。
- **检查 http-body-util 0.1.5 和 tower-http 0.7 的 body**。`Full`、`Empty`、`String`、`Limited`、`BoxBody`、`Either`、`map_err`，以及用于压缩和追踪的 body，都没有违反任何规则。它确实查出的问题都是真实存在的：
  - `StreamBody` 和 `Collected` 无法表明自己在哪里结束（建议）；
  - 基于 `into_data_stream()` 的 `StreamBody` 会丢失 trailer 和大小，正如 [ai-dynamo/dynamo#18175](https://github.com/ai-dynamo/dynamo/issues/18175) 中那样；
  - `Channel` 和 `with_trailers` 在结束后再次被轮询时会 panic。
- **在自身代码中故意制造的 35 个错误**，例如忘记 body 可能失败，或把唤醒传给了错误的任务：测试能把它们全部抓出来。

## 使用之前

- **它检查的是 body 如何给出内容，而不是内容本身。**
- **这些代价是针对 hyper 1 的。** 其他服务器对提示的处理可能不同，但 `Body` 的规则是一样的。
- **永不结束的 body** 最多检查到第 1,000,000 次 `poll_frame()` 调用，到那时会报错：请只检查其中一段。
- **`check` 和 `wrapper` 在调用它们的线程上轮询**，每次唤醒最多等待 5 秒。`check_async` 和 `wrapper_async` 则会一直等下去：如果 body 可能挂起，请给它们加上超时。
- **在另一个任务中读取内层 body 的包装器**，需要该任务在检查等待期间能够运行：使用 `wrapper` 时，要在自带线程的运行时（multi-thread）中进行。在单线程运行时中，`wrapper` 会对每个内层 body 都给出 `NoWake`，每次要等 5 秒：这种情况请使用 `wrapper_async`。
- **如果 `StreamBody` 所基于的流在结束后不能再被轮询**，例如 `futures_util::stream::unfold`，就会在结束后给出 `Panic` 错误：body 在 `None` 之后再次被轮询时，流会 panic，而 `Body` 的规则允许这样轮询。对流调用 `.fuse()`（来自 `StreamExt`），就能让它再次返回 `None`。
- **`wrapper` 会把自己的 body 放进包装器里。** 只接受某一种 body 类型（例如 `hyper::body::Incoming`）的包装器无法用它检查：请用 `check` 检查整个 body。
- **它不检查出错之后的 body**，因为这些 body 应当被丢弃。

## 最低支持的 Rust 版本

Rust 1.88。本 crate 只依赖 `bytes`、`http` 和 `http-body`。

## 参与贡献

欢迎提交 bug 报告、想法和 pull request。请先阅读 [CONTRIBUTING.md](../CONTRIBUTING.md)，有问题请到 [Discussions](https://github.com/fernandodilland/bodycheck/discussions) 提问。

## 许可证

[bodycheck](https://github.com/fernandodilland/bodycheck) 基于 [MIT 许可证](../LICENSE)发布。Copyright (c) 2026 [Fernando Dilland](https://github.com/fernandodilland)。
