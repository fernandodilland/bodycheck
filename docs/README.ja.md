# bodycheck

[English](../README.md) · [Español](README.es.md) · [Português](README.pt-BR.md) · [Français](README.fr.md) · [Deutsch](README.de.md) · **日本語** · [简体中文](README.zh-CN.md)

[![Software License](https://img.shields.io/badge/license-MIT-brightgreen.svg?style=social)](../LICENSE)
[![crates.io version](https://img.shields.io/crates/v/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![crates.io downloads](https://img.shields.io/crates/d/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![docs.rs](https://img.shields.io/docsrs/bodycheck?style=social&logo=docsdotrs)](https://docs.rs/bodycheck)
[![CI](https://img.shields.io/github/actions/workflow/status/fernandodilland/bodycheck/ci.yml?style=social&logo=githubactions&label=CI)](https://github.com/fernandodilland/bodycheck/actions/workflows/ci.yml)

自作のボディ、つまり[`http_body::Body`](https://docs.rs/http-body)が、hyperの前提とするルールを守っているかを検査します。正しくても無駄がある場合は、そのコストも示します。

`Body`には`size_hint()`と`is_end_stream()`のデフォルト実装があるため、実装し忘れたボディもコンパイルでき、動いているように見えます。しかしその場合、hyperは`Content-Length`を送らず、HTTP/2ではレスポンスごとにフレームがひとつ余分に増えます（[connect-rust#355](https://github.com/connectrpc/connect-rust/issues/355)、[http-kit#20](https://github.com/zen-rs/http-kit/issues/20)）。ヒントが間違っている場合はさらに深刻で、hyperはレスポンスを途中で切るか、早く終わらせてしまいます。

```text
advice:
- inner body "empty": the body is empty, but is_end_stream() was false before the first frame: in HTTP/2 hyper sends an empty DATA frame instead of ending on the headers (and with 5 more inner bodies)
- inner body "one chunk": the wrapper gives the same bytes as the inner body, which knows its size (12 bytes), but its own size_hint() is not exact: hyper sends no Content-Length, and HTTP/1.1 sends the body chunked
```

これは、ボディのバイト数を数えるラッパーがヒントの受け渡しを忘れている場合のレポートです（[`examples/counted.rs`](../examples/counted.rs)）。

## 使い方

```sh
cargo add --dev bodycheck
```

テストでは次のように書きます。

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

`assert()`は、ボディがルールを破るとパニックし、アドバイスも一覧で表示します。tokioでファイルを読むボディのように、ランタイムの中でポーリングする必要があるものには、`check_async`か`wrapper_async`を使い、そのランタイムの中でawaitしてください。

## 検査する内容

| ルール | 破った場合（hyper 1） |
|---|---|
| 届くバイト数が、問い合わせるたびに`size_hint()`の範囲に収まる | 正確なヒントは`Content-Length`になる。バイト数が足りなければ接続が閉じられ、多ければ残りが何の通知もなく切り捨てられる |
| `is_end_stream()`が`true`になった後、`poll_frame()`は`None`を返す | hyperはもうポーリングしないため、残りが失われる |
| トレーラーの後には何も来ない | hyperはトレーラーで止まる |
| `poll_frame()`のドキュメントが求めるとおり、`None`の後は`None`だけを返す | 再びポーリングした側が、フレームを受け取るかパニックに遭う |
| `Pending`を返すときはウェイカーを保持し、そのウェイカーがタスクを起こす | レスポンスがハングする |
| `poll_frame()`、`size_hint()`、`is_end_stream()`でパニックしない | |
| ラッパーは内側のボディのエラーを隠さない | クライアントが、途中で切れたボディを完全なものとみなす |
| ラッパーはエラーの後に内側のボディをポーリングしない | 失敗したボディは破棄すべきもの |
| ラッパーはトレーラーを失わない | たとえばgRPCは、ステータスをトレーラーで送る |

次は、許されてはいるもののコストがかかる点についてのアドバイスです。

| アドバイス | コスト（hyper 1） |
|---|---|
| 何も残っていないのに`is_end_stream()`が`false`を返す | HTTP/2で、空のDATAフレームがひとつ余分に増える |
| 空のデータフレーム | HTTP/2で、空のDATAフレームになる |
| ラッパーが内側のボディと同じバイト列を返すのに、正確なサイズを伝えない | `Content-Length`がなくなり、HTTP/1.1ではボディがchunkedになる |

## テスト方法

- **hyper 1.13との照合**。メモリ上のパイプを使い、ポートは開きません（`tests/hyper.rs`）。検出項目ごとに、サーバーが書き込むバイト列とクライアントが読み取る内容から、その影響を確かめています。
  - サイズを失うラッパーは、`content-length`なしのchunkedで送られます。
  - 終わりを知らせるのが遅いと、`DATA(5)`の後に`END_STREAM`付きの空の`DATA`が送られます。正しいボディなら、`END_STREAM`付きの`DATA(5)`ひとつで済みます。
  - 空のフレームは、空の`DATA`フレームとして送られます。
  - 5バイトに対して正確なサイズを10とすると、クライアントはエラーを受け取ります。3とすると、`hel`まで読みます。
  - 終わりを早く知らせすぎた場合や、トレーラーの後では、クライアントが残りを読むことはありません。
  - ウェイカーを失うと、レスポンスがハングします。
- **わざと壊したボディ**を、ルールひとつずつ、メッセージの完全一致で確かめます（14テスト）。**ラッパー**のテストもあります（15）。
- **内側のボディを別のタスクで読み**、tokioのチャネルでフレームを渡すラッパー。別のタスクで圧縮するラッパーと同じ構造です。シングルスレッドで50回、三スレッドで200回、`wrapper`で20回実行しても、問題を指摘されることは一度もありません。内側のボディの一時停止が終わっても、ウェイクなしに再びポーリングされることはありません。同じラッパーでも、ウェイカーを預けずにチャネルを覗くだけのものは、ウェイカーを失っていると指摘されます。500個のフレームが待機しているtokioのチャネルも、最後まで読み切ります。これはランタイムのスレッドの外でも同じで、そこではバジェットを使い切ると、tokioがすぐにタスクを起こします。
- **ルールをそのまま書き下した判定との照合**。ヒントが正しいものと間違ったものを含むランダムな2,000個のボディで（proptest）、エラーとアドバイスがルールの求めるとおりになることを確かめます。
- **http-body-util 0.1.5とtower-http 0.7のボディでの検査**。`Full`、`Empty`、`String`、`Limited`、`BoxBody`、`Either`、`map_err`と、圧縮用・トレース用のボディは、どのルールも破りません。検出されたものは、いずれも実際の問題です。
  - `StreamBody`と`Collected`は、どこで終わるかを伝えられません（アドバイス）。
  - `into_data_stream()`の上に作った`StreamBody`は、[ai-dynamo/dynamo#18175](https://github.com/ai-dynamo/dynamo/issues/18175)のように、トレーラーとサイズを失います。
  - `Channel`と`with_trailers`は、終わった後に再びポーリングされるとパニックします。
- **わざと入れた35個の誤り**。ボディが失敗しうることを忘れる、ウェイクを間違ったタスクに渡すといった誤りをこのクレート自身のコードに入れても、テストはそのすべてを検出します。

## 使う前に

- **検査するのはボディが内容をどう渡すかであり、内容そのものではありません。**
- **コストはhyper 1でのものです。** ほかのサーバーはヒントを別の形で扱うかもしれませんが、`Body`のルールは同じです。
- **終わらないボディ**は、`poll_frame()`の呼び出し1,000,000回まで検査し、そこでエラーになります。一部を切り出して検査してください。
- **`check`と`wrapper`は呼び出し元のスレッドでポーリングし**、ウェイクを一回につき最大5秒待ちます。`check_async`と`wrapper_async`は必要なだけ待つので、ボディがハングする可能性があるならタイムアウトを付けてください。
- **内側のボディを別のタスクで読むラッパー**では、検査が待っている間にそのタスクが動く必要があります。`wrapper`を使うなら、自前のスレッドを持つランタイム（multi-thread）で実行してください。シングルスレッドのランタイムでは、`wrapper`は内側のボディごとに5秒待ってから`NoWake`を返します。その場合は`wrapper_async`を使ってください。
- **終わった後にポーリングできないストリームの上に作った`StreamBody`**（`futures_util::stream::unfold`など）は、終わった後に`Panic`エラーになります。`None`の後にボディを再びポーリングするとストリームがパニックするためで、このポーリングは`Body`のルールで許されています。ストリームに`.fuse()`（`StreamExt`のメソッド）を付ければ、パニックせずに再び`None`を返します。
- **`wrapper`は独自のボディを内側に入れます。** `hyper::body::Incoming`のように特定の型のボディしか受け取らないラッパーは、これでは検査できません。`check`でボディ全体を検査してください。
- **エラーの後のボディは検査しません。** 破棄すべきものだからです。

## サポートする最小の Rust バージョン

Rust 1.88 です。依存クレートは `bytes`、`http` と `http-body` だけです。

## コントリビューション

バグ報告、アイデア、プルリクエストを歓迎します。まず [CONTRIBUTING.md](../CONTRIBUTING.md) をお読みください。質問には [Discussions](https://github.com/fernandodilland/bodycheck/discussions) をご利用ください。

## ライセンス

[bodycheck](https://github.com/fernandodilland/bodycheck) は [MIT ライセンス](../LICENSE)の下で公開されています。Copyright (c) 2026 [Fernando Dilland](https://github.com/fernandodilland).
