# bodycheck

[English](../README.md) · [Español](README.es.md) · [Português](README.pt-BR.md) · [Français](README.fr.md) · **Deutsch** · [日本語](README.ja.md) · [简体中文](README.zh-CN.md)

[![Software License](https://img.shields.io/badge/license-MIT-brightgreen.svg?style=social)](../LICENSE)
[![crates.io version](https://img.shields.io/crates/v/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![crates.io downloads](https://img.shields.io/crates/d/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![docs.rs](https://img.shields.io/docsrs/bodycheck?style=social&logo=docsdotrs)](https://docs.rs/bodycheck)
[![CI](https://img.shields.io/github/actions/workflow/status/fernandodilland/bodycheck/ci.yml?style=social&logo=githubactions&label=CI)](https://github.com/fernandodilland/bodycheck/actions/workflows/ci.yml)

Prüft, ob dein eigener Body, ein [`http_body::Body`](https://docs.rs/http-body), die Regeln
einhält, auf die sich hyper verlässt, und sagt, was es kostet, wenn er korrekt, aber
verschwenderisch ist.

`Body` bringt Standardimplementierungen für `size_hint()` und `is_end_stream()` mit. Ein Body,
der sie vergisst, kompiliert also und scheint zu funktionieren. Nur schickt hyper dann kein
`Content-Length` und in HTTP/2 einen zusätzlichen Frame pro Antwort
([connect-rust#355](https://github.com/connectrpc/connect-rust/issues/355),
[http-kit#20](https://github.com/zen-rs/http-kit/issues/20)). Ein falscher Hint ist schlimmer:
hyper schneidet die Antwort ab oder beendet sie zu früh.

```text
advice:
- inner body "empty": the body is empty, but is_end_stream() was false before the first frame: in HTTP/2 hyper sends an empty DATA frame instead of ending on the headers (and with 5 more inner bodies)
- inner body "one chunk": the wrapper gives the same bytes as the inner body, which knows its size (12 bytes), but its own size_hint() is not exact: hyper sends no Content-Length, and HTTP/1.1 sends the body chunked
```

Das ist der Bericht zu einem Wrapper, der die Bytes eines Bodys zählt und vergisst, die Hints
weiterzugeben ([`examples/counted.rs`](../examples/counted.rs)).

## Verwendung

```sh
cargo add --dev bodycheck
```

In einem Test:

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

`assert()` löst eine Panic aus, wenn der Body eine Regel verletzt, und listet auch die Hinweise
auf. Ein Body, der innerhalb einer Runtime gepollt werden muss, etwa weil er mit tokio eine Datei
liest, braucht `check_async` oder `wrapper_async`, jeweils mit await in dieser Runtime.

## Was geprüft wird

| Regel | Folge eines Verstoßes in hyper 1 |
|---|---|
| Die gelieferten Bytes passen zu `size_hint()`, und zwar bei jeder Abfrage | Ein exakter Hint wird zum `Content-Length`. Bei weniger Bytes wird die Verbindung geschlossen, bei mehr wird der Rest stillschweigend abgeschnitten |
| Sobald `is_end_stream()` den Wert `true` liefert, gibt `poll_frame()` nur noch `None` zurück | hyper pollt nicht noch einmal, und der Rest geht verloren |
| Nach den Trailern kommt nichts mehr | hyper hört bei den Trailern auf |
| Nach `None` kommt nur noch `None`, wie es die Dokumentation von `poll_frame()` verlangt | Wer noch einmal pollt, bekommt einen Frame oder eine Panic |
| Bei `Pending` wird der Waker aufbewahrt, und der Waker weckt den Task | Die Antwort bleibt hängen |
| Keine Panic in `poll_frame()`, `size_hint()` oder `is_end_stream()` | |
| Ein Wrapper verschweigt keinen Fehler des inneren Bodys | Der Client hält einen abgeschnittenen Body für vollständig |
| Ein Wrapper pollt den inneren Body nach einem Fehler nicht mehr | Ein fehlgeschlagener Body ist zu verwerfen |
| Ein Wrapper verliert die Trailer nicht | gRPC zum Beispiel überträgt darin seinen Status |

Dazu kommen Hinweise auf das, was erlaubt ist, aber etwas kostet:

| Hinweis | Kosten in hyper 1 |
|---|---|
| `is_end_stream()` ist `false`, obwohl nichts mehr übrig ist | In HTTP/2 ein zusätzlicher, leerer DATA-Frame |
| Ein leerer Daten-Frame | In HTTP/2 ein leerer DATA-Frame |
| Ein Wrapper liefert dieselben Bytes wie der innere Body, aber nicht dessen exakte Größe | Kein `Content-Length`, und in HTTP/1.1 wird der Body chunked übertragen |

## Wie es getestet wird

- **Gegen hyper 1.13**, über eine Pipe im Speicher und ohne einen Port zu öffnen
  (`tests/hyper.rs`). Bei jedem Befund zeigen die Bytes, die der Server schreibt, und das, was der
  Client liest, die Auswirkung:
  - ein Wrapper, der die Größe verliert, wird chunked übertragen, ohne `content-length`;
  - bei einem verspäteten Ende kommt `DATA(5)` und danach ein leerer `DATA`-Frame mit
    `END_STREAM`, während ein korrekter Body einen einzigen Frame `DATA(5)` mit `END_STREAM` schickt;
  - ein leerer Frame geht als leerer `DATA`-Frame hinaus;
  - bei einer exakten Größe von 10 für 5 Bytes bekommt der Client einen Fehler, bei einer von 3
    liest er `hel`;
  - nach einem verfrühten Ende oder nach den Trailern liest der Client den Rest nie;
  - bei einem verlorenen Waker bleibt die Antwort hängen.
- **Absichtlich fehlerhafte Bodys**, immer nur eine Regel auf einmal, mit der genauen Meldung
  (14 Tests), und **Wrapper** (15).
- **Ein Wrapper, der den inneren Body in einem anderen Task liest** und die Frames über einen
  tokio-Channel weiterreicht, wie einer, der in einem anderen Task komprimiert: Mit einem Thread
  50-mal, mit drei 200-mal und mit `wrapper` 20-mal wird ihm nie ein Problem gemeldet, und das Ende
  der Pausen des inneren Bodys führt nicht dazu, dass dieser ohne Wecken erneut gepollt wird.
  Schaut derselbe Wrapper in den Channel, ohne den Waker dort zu hinterlegen, wird ihm gemeldet,
  dass er den Waker verliert. Ein tokio-Channel mit 500 wartenden Frames wird vollständig gelesen,
  auch außerhalb der Threads der Runtime, wo tokio den Task sofort weckt, wenn sein Budget
  aufgebraucht ist.
- **Gegen eine direkte Umsetzung der Regeln**, mit 2.000 zufälligen Bodys, deren Hints richtig oder
  falsch sind (proptest): Fehler und Hinweise sind genau die, die sich aus den Regeln ergeben.
- **Mit den Bodys von http-body-util 0.1.5 und tower-http 0.7.** `Full`, `Empty`, `String`,
  `Limited`, `BoxBody`, `Either`, `map_err` und die Bodys für Komprimierung und Tracing verletzen
  keine Regel. Was gefunden wird, trifft zu:
  - `StreamBody` und `Collected` können nicht sagen, wo sie enden (Hinweis);
  - `StreamBody` über `into_data_stream()` verliert die Trailer und die Größe, wie in
    [ai-dynamo/dynamo#18175](https://github.com/ai-dynamo/dynamo/issues/18175);
  - `Channel` und `with_trailers` lösen eine Panic aus, wenn sie nach ihrem Ende noch einmal
    gepollt werden.
- **35 absichtlich eingebaute Fehler** im eigenen Code, etwa zu vergessen, dass ein Body
  fehlschlagen kann, oder den falschen Task zu wecken: Die Tests finden jeden einzelnen.

## Bevor du es einsetzt

- **Geprüft wird, wie ein Body seinen Inhalt liefert, nicht, was der Inhalt ist.**
- **Die Kosten gelten für hyper 1.** Andere Server können mit den Hints anders umgehen; die Regeln
  von `Body` sind dieselben.
- **Ein Body, der nie endet**, wird bis zu 1.000.000 Aufrufe von `poll_frame()` lang geprüft, und
  das gilt dann als Fehler: Prüfe nur einen Teil davon.
- **`check` und `wrapper` pollen im aufrufenden Thread** und warten bis zu 5 Sekunden auf jedes
  Wecken. `check_async` und `wrapper_async` warten so lange wie nötig: Setze ein Timeout darum,
  wenn der Body hängen bleiben kann.
- **Bei einem Wrapper, der den inneren Body in einem anderen Task liest**, muss dieser Task laufen
  können, während die Prüfung wartet: mit `wrapper` also in einer Runtime mit eigenen Threads
  (multi-thread). In einer Runtime mit nur einem Thread meldet `wrapper` für jeden inneren Body
  `NoWake`, jeweils nach 5 Sekunden: Nimm dort `wrapper_async`.
- **Ein `StreamBody` über einem Stream, der nach seinem Ende nicht mehr gepollt werden darf**, etwa
  `futures_util::stream::unfold`, ergibt nach dem Ende den Fehler `Panic`: Der Stream löst eine
  Panic aus, wenn der Body nach `None` noch einmal gepollt wird, was die Regeln von `Body` erlauben.
  Mit `.fuse()` auf dem Stream (aus `StreamExt`) liefert er stattdessen wieder `None`.
- **`wrapper` setzt eigene Bodys ein.** Ein Wrapper, der nur einen bestimmten Body-Typ annimmt, etwa
  `hyper::body::Incoming`, lässt sich damit nicht prüfen: Prüfe den gesamten Body mit `check`.
- **Nach einem Fehler werden Bodys nicht weiter geprüft**, denn sie sind zu verwerfen.

## Minimal unterstützte Rust-Version

Rust 1.88. Das Crate hängt nur von `bytes`, `http` und `http-body` ab.

## Mitwirken

Fehlerberichte, Ideen und Pull Requests sind willkommen. Lies zuerst
[CONTRIBUTING.md](../CONTRIBUTING.md) und nutze die
[Discussions](https://github.com/fernandodilland/bodycheck/discussions) für
Fragen.

## Lizenz

[bodycheck](https://github.com/fernandodilland/bodycheck) wird unter der
[MIT-Lizenz](../LICENSE) veröffentlicht.
Copyright (c) 2026 [Fernando Dilland](https://github.com/fernandodilland).
