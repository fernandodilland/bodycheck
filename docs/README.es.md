# bodycheck

[English](../README.md) · **Español** · [Português](README.pt-BR.md) · [Français](README.fr.md) · [Deutsch](README.de.md) · [日本語](README.ja.md) · [简体中文](README.zh-CN.md)

[![Software License](https://img.shields.io/badge/license-MIT-brightgreen.svg?style=social)](../LICENSE)
[![crates.io version](https://img.shields.io/crates/v/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![crates.io downloads](https://img.shields.io/crates/d/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![docs.rs](https://img.shields.io/docsrs/bodycheck?style=social&logo=docsdotrs)](https://docs.rs/bodycheck)
[![CI](https://img.shields.io/github/actions/workflow/status/fernandodilland/bodycheck/ci.yml?style=social&logo=githubactions&label=CI)](https://github.com/fernandodilland/bodycheck/actions/workflows/ci.yml)

Revisa que un cuerpo tuyo, un [`http_body::Body`](https://docs.rs/http-body), cumpla las
reglas de las que depende hyper, y dice cuánto cuesta cuando es correcto pero desperdicia.

`Body` trae valores por omisión para `size_hint()` e `is_end_stream()`, así que un cuerpo
que los olvida compila y parece funcionar. Pero entonces hyper no manda `Content-Length`,
y en HTTP/2 manda un paquete de más en cada respuesta
([connect-rust#355](https://github.com/connectrpc/connect-rust/issues/355),
[http-kit#20](https://github.com/zen-rs/http-kit/issues/20)). Una pista equivocada es peor:
hyper corta la respuesta, o la termina antes de tiempo.

```text
advice:
- inner body "empty": the body is empty, but is_end_stream() was false before the first frame: in HTTP/2 hyper sends an empty DATA frame instead of ending on the headers (and with 5 more inner bodies)
- inner body "one chunk": the wrapper gives the same bytes as the inner body, which knows its size (12 bytes), but its own size_hint() is not exact: hyper sends no Content-Length, and HTTP/1.1 sends the body chunked
```

Ese es el informe de un envoltorio que cuenta los bytes de un cuerpo y olvida pasar las
pistas ([`examples/counted.rs`](../examples/counted.rs)).

## Cómo se usa

```sh
cargo add --dev bodycheck
```

En una prueba:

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

`assert()` entra en pánico cuando el cuerpo rompe una regla, y también lista los consejos.
Un cuerpo que hay que leer dentro de un runtime, como uno que lee un archivo con tokio,
necesita `check_async` o `wrapper_async`, esperados dentro de ese runtime.

## Qué revisa

| Regla | Si se rompe, en hyper 1 |
|---|---|
| Los bytes que llegan caben en `size_hint()`, cada vez que se pregunta | Una pista exacta es el `Content-Length`. Con menos bytes se cierra la conexión, y con más se corta el resto sin aviso |
| Después de que `is_end_stream()` dice `true`, `poll_frame()` da `None` | hyper ya no pregunta, y se pierde el resto |
| No llega nada después de los campos finales | hyper se detiene en los campos finales |
| Después de `None`, solo `None`, como pide la documentación de `poll_frame()` | Quien vuelve a preguntar recibe un trozo, o un pánico |
| `Pending` guarda el despertador, y el despertador despierta la tarea | La respuesta se queda colgada |
| Ningún pánico en `poll_frame()`, `size_hint()` ni `is_end_stream()` | |
| Un envoltorio no esconde un error del cuerpo de adentro | El cliente toma un cuerpo cortado por uno completo |
| Un envoltorio no vuelve a leer el cuerpo de adentro después de un error | Un cuerpo que falló se descarta |
| Un envoltorio no pierde los campos finales | gRPC, por ejemplo, manda en ellos su estado |

Y consejos, para lo que está permitido pero cuesta:

| Consejo | Costo, en hyper 1 |
|---|---|
| `is_end_stream()` es `false` cuando ya no queda nada | En HTTP/2, un paquete DATA más, vacío |
| Un trozo de datos vacío | En HTTP/2, un paquete DATA vacío |
| Un envoltorio da los mismos bytes que el cuerpo de adentro, pero no su tamaño exacto | Sin `Content-Length`, y en HTTP/1.1 el cuerpo va por trozos (chunked) |

## Cómo se prueba

- **Contra hyper 1.13**, por una tubería en memoria, sin abrir puertos (`tests/hyper.rs`).
  Para cada hallazgo, los bytes que escribe el servidor y lo que lee el cliente muestran su
  efecto:
  - un envoltorio que pierde el tamaño sale por trozos, sin `content-length`;
  - con un final tardío, sale `DATA(5)` y después un `DATA` vacío con `END_STREAM`, donde un
    cuerpo correcto manda un solo `DATA(5)` con `END_STREAM`;
  - un trozo vacío sale como un paquete `DATA` vacío;
  - con un tamaño exacto de 10 para 5 bytes, el cliente recibe un error, y con uno de 3 lee
    `hel`;
  - después de un final anticipado, o de los campos finales, el cliente nunca lee el resto;
  - con un despertador perdido, la respuesta se queda colgada.
- **Cuerpos rotos a propósito**, una regla a la vez, con el mensaje exacto (14 pruebas), y
  **envoltorios** (15).
- **Un envoltorio que lee el cuerpo interior en otra tarea** y pasa los trozos por un canal
  de tokio, como uno que comprime en otra tarea: con un hilo 50 veces, con tres 200 veces y
  con `wrapper` 20 veces, nunca se le acusa de nada, y terminar las pausas del cuerpo
  interior no lo vuelve a leer sin que lo hayan despertado. El mismo envoltorio, si mira
  el canal sin dejarle el despertador, recibe el aviso de que pierde el despertador. Un
  canal de tokio con 500 trozos esperando se lee completo, también fuera de los hilos del
  runtime, donde tokio despierta la tarea al instante cuando se le acaba el presupuesto.
- **Contra una lectura directa de las reglas**, en 2,000 cuerpos al azar con pistas
  correctas o equivocadas (proptest): los errores y consejos son los que piden las reglas.
- **Con los cuerpos de http-body-util 0.1.5 y tower-http 0.7.** `Full`, `Empty`, `String`,
  `Limited`, `BoxBody`, `Either`, `map_err` y los cuerpos de compresión y de trazas no rompen
  ninguna regla. Lo que sí encuentra es cierto:
  - `StreamBody` y `Collected` no pueden decir dónde terminan (consejo);
  - `StreamBody` sobre `into_data_stream()` pierde los campos finales y el tamaño, como en
    [ai-dynamo/dynamo#18175](https://github.com/ai-dynamo/dynamo/issues/18175);
  - `Channel` y `with_trailers` entran en pánico cuando se les vuelve a preguntar después
    de su final.
- **35 errores hechos a propósito** en su propio código, como olvidar que un cuerpo
  puede fallar o pasar un despertar a la tarea equivocada: las pruebas atrapan cada uno.

## Antes de usarla

- **Revisa cómo entrega un cuerpo su contenido, no qué contenido es.**
- **Los costos son los de hyper 1.** Otros servidores pueden hacer otra cosa con las
  pistas; las reglas de `Body` son las mismas.
- **Un cuerpo que nunca termina** se revisa hasta 1,000,000 de llamadas a `poll_frame()`, y
  eso es un error: revisa un pedazo de él.
- **`check` y `wrapper` leen en el hilo que las llama** y esperan hasta 5 segundos cada
  despertar. `check_async` y `wrapper_async` esperan lo que haga falta: ponlas bajo un
  límite de tiempo si el cuerpo puede colgarse.
- **Un envoltorio que lee el cuerpo interior en otra tarea** necesita que esa tarea corra
  mientras la revisión espera: con `wrapper`, en un runtime con hilos propios
  (multi-thread). En un runtime de un solo hilo, `wrapper` da `NoWake` con cada cuerpo
  interior, a los 5 segundos cada uno: ahí usa `wrapper_async`.
- **Un `StreamBody` sobre un stream que no se puede volver a leer después de su final**,
  como `futures_util::stream::unfold`, da el error `Panic` después del final: el stream entra
  en pánico cuando se le vuelve a preguntar después de `None`, y las reglas de `Body` lo
  permiten. Con `.fuse()` sobre el stream (de `StreamExt`) vuelve a dar `None`.
- **`wrapper` pone sus propios cuerpos adentro.** Un envoltorio que acepta un solo tipo de
  cuerpo, como `hyper::body::Incoming`, no se puede revisar con ella: revisa el cuerpo
  completo con `check`.
- **No revisa cuerpos después de un error**, que se descartan.

## Versión mínima de Rust

Rust 1.88. Solo depende de `bytes`, `http` y `http-body`, que hyper ya usa.

## Cómo contribuir

Los reportes de errores, las ideas y los pull requests son bienvenidos. Primero lee
[CONTRIBUTING.md](../CONTRIBUTING.md), y usa
[Discussions](https://github.com/fernandodilland/bodycheck/discussions) para las preguntas.

## Licencia

[bodycheck](https://github.com/fernandodilland/bodycheck) se publica bajo la [licencia MIT](../LICENSE).
Copyright (c) 2026 [Fernando Dilland](https://github.com/fernandodilland).
