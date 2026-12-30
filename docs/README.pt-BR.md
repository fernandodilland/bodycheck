# bodycheck

[English](../README.md) · [Español](README.es.md) · **Português** · [Français](README.fr.md) · [Deutsch](README.de.md) · [日本語](README.ja.md) · [简体中文](README.zh-CN.md)

[![Software License](https://img.shields.io/badge/license-MIT-brightgreen.svg?style=social)](../LICENSE)
[![crates.io version](https://img.shields.io/crates/v/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![crates.io downloads](https://img.shields.io/crates/d/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![docs.rs](https://img.shields.io/docsrs/bodycheck?style=social&logo=docsdotrs)](https://docs.rs/bodycheck)
[![CI](https://img.shields.io/github/actions/workflow/status/fernandodilland/bodycheck/ci.yml?style=social&logo=githubactions&label=CI)](https://github.com/fernandodilland/bodycheck/actions/workflows/ci.yml)

Verifica se um corpo seu, um [`http_body::Body`](https://docs.rs/http-body), cumpre as regras
das quais o hyper depende, e diz quanto ele custa quando está correto, mas desperdiça.

`Body` tem implementações padrão de `size_hint()` e `is_end_stream()`, então um corpo que se
esquece delas compila e parece funcionar. Só que aí o hyper não envia `Content-Length` e, em
HTTP/2, envia um frame a mais em cada resposta
([connect-rust#355](https://github.com/connectrpc/connect-rust/issues/355),
[http-kit#20](https://github.com/zen-rs/http-kit/issues/20)). Uma dica errada é pior: o hyper
corta a resposta ou a encerra antes da hora.

```text
advice:
- inner body "empty": the body is empty, but is_end_stream() was false before the first frame: in HTTP/2 hyper sends an empty DATA frame instead of ending on the headers (and with 5 more inner bodies)
- inner body "one chunk": the wrapper gives the same bytes as the inner body, which knows its size (12 bytes), but its own size_hint() is not exact: hyper sends no Content-Length, and HTTP/1.1 sends the body chunked
```

Esse é o relatório de um wrapper que conta os bytes de um corpo e se esquece de repassar as
dicas ([`examples/counted.rs`](../examples/counted.rs)).

## Como usar

```sh
cargo add --dev bodycheck
```

Em um teste:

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

`assert()` entra em panic quando o corpo viola uma regra e também lista os conselhos. Um corpo
que precisa receber poll dentro de um runtime, como um que lê um arquivo com tokio, precisa de
`check_async` ou `wrapper_async`, com await dentro desse runtime.

## O que verifica

| Regra | Se for violada, no hyper 1 |
|---|---|
| Os bytes que chegam batem com `size_hint()`, cada vez que ele é consultado | Uma dica exata é o `Content-Length`. Com menos bytes, a conexão se fecha; com mais, o resto é cortado sem nenhum aviso |
| Depois que `is_end_stream()` é `true`, `poll_frame()` dá `None` | O hyper não faz outro poll, e o resto se perde |
| Nada vem depois dos trailers | O hyper para nos trailers |
| Depois de `None`, só `None`, como pede a documentação de `poll_frame()` | Quem faz outro poll recebe um frame, ou um panic |
| `Pending` guarda o waker, e o waker acorda a tarefa | A resposta fica travada |
| Nenhum panic em `poll_frame()`, `size_hint()` ou `is_end_stream()` | |
| Um wrapper não esconde um erro do corpo interior | O cliente toma um corpo cortado por um completo |
| Um wrapper não faz poll do corpo interior depois de um erro | Um corpo que falhou deve ser descartado |
| Um wrapper não perde os trailers | O gRPC, por exemplo, envia neles o seu status |

E conselhos, para o que é permitido, mas custa:

| Conselho | Custo, no hyper 1 |
|---|---|
| `is_end_stream()` é `false` quando não resta nada | Em HTTP/2, um frame DATA a mais, vazio |
| Um frame de dados vazio | Em HTTP/2, um frame DATA vazio |
| Um wrapper dá os mesmos bytes que o corpo interior, mas não o seu tamanho exato | Sem `Content-Length`, e em HTTP/1.1 o corpo vai como chunked |

## Como é testado

- **Contra o hyper 1.13**, por um pipe em memória, sem abrir nenhuma porta (`tests/hyper.rs`).
  Para cada problema encontrado, os bytes que o servidor escreve e o que o cliente lê mostram o
  seu efeito:
  - um wrapper que perde o tamanho sai como chunked, sem `content-length`;
  - com um fim tardio, sai `DATA(5)` e depois um `DATA` vazio com `END_STREAM`, enquanto um
    corpo correto envia um único `DATA(5)` com `END_STREAM`;
  - um frame vazio sai como um frame `DATA` vazio;
  - com um tamanho exato de 10 para 5 bytes, o cliente recebe um erro, e com um de 3 ele lê
    `hel`;
  - depois de um fim antecipado, ou depois dos trailers, o cliente nunca lê o resto;
  - com um waker perdido, a resposta fica travada.
- **Corpos quebrados de propósito**, uma regra por vez, com a mensagem exata (14 testes), e
  **wrappers** (15).
- **Um wrapper que lê o corpo interior em outra tarefa** e repassa os frames por um canal do
  tokio, como faz um que comprime em outra tarefa: com uma thread 50 vezes, com três 200 vezes
  e com `wrapper` 20 vezes, nunca se aponta nenhum problema nele, e encerrar as pausas do corpo
  interior não provoca outro poll sem que alguém o acorde. O mesmo wrapper, quando olha o canal
  sem deixar o waker nele, recebe o aviso de que perde o waker. Um canal do tokio com 500
  frames à espera é lido por inteiro, inclusive fora das threads do runtime, onde o tokio
  acorda a tarefa na hora quando o orçamento dela se esgota.
- **Contra uma leitura direta das regras**, em 2.000 corpos aleatórios com dicas certas ou
  erradas (proptest): os erros e os conselhos são os que as regras pedem.
- **Nos corpos do http-body-util 0.1.5 e do tower-http 0.7.** `Full`, `Empty`, `String`,
  `Limited`, `BoxBody`, `Either`, `map_err` e os corpos de compressão e de tracing não violam
  nenhuma regra. O que ele de fato encontra é verdade:
  - `StreamBody` e `Collected` não conseguem dizer onde terminam (conselho);
  - `StreamBody` sobre `into_data_stream()` perde os trailers e o tamanho, como em
    [ai-dynamo/dynamo#18175](https://github.com/ai-dynamo/dynamo/issues/18175);
  - `Channel` e `with_trailers` entram em panic quando recebem outro poll depois do fim.
- **35 erros cometidos de propósito** no próprio código, como esquecer que um corpo pode
  falhar ou acordar a tarefa errada: os testes pegam todos eles.

## Antes de usar

- **Ele verifica como um corpo entrega o seu conteúdo, não qual é o conteúdo.**
- **Os custos são os do hyper 1.** Outros servidores podem usar as dicas de outro jeito; as
  regras de `Body` são as mesmas.
- **Um corpo que nunca termina** é verificado até 1.000.000 de chamadas a `poll_frame()`, e
  isso é um erro: verifique um pedaço dele.
- **`check` e `wrapper` fazem poll na thread que os chama** e esperam até 5 segundos para serem
  acordados a cada vez. `check_async` e `wrapper_async` esperam o tempo que for preciso:
  coloque-os sob um timeout se o corpo puder travar.
- **Um wrapper que lê o corpo interior em outra tarefa** precisa que essa tarefa rode enquanto
  a verificação espera: com `wrapper`, em um runtime com threads próprias (multi-thread). Em um
  runtime de uma só thread, `wrapper` dá `NoWake` para cada corpo interior, depois de 5
  segundos cada um: nesse caso, use `wrapper_async`.
- **Um `StreamBody` sobre um stream que não aceita poll depois do fim**, como
  `futures_util::stream::unfold`, dá o erro `Panic` depois do fim: o stream entra em panic
  quando o corpo recebe outro poll depois de `None`, o que as regras de `Body` permitem. Um
  `.fuse()` no stream (de `StreamExt`) faz com que ele volte a dar `None`.
- **`wrapper` coloca os seus próprios corpos dentro.** Um wrapper que aceita um único tipo de
  corpo, como `hyper::body::Incoming`, não pode ser verificado com ele: verifique o corpo
  inteiro com `check`.
- **Ele não verifica corpos depois de um erro**, que devem ser descartados.

## Versão mínima de Rust suportada

Rust 1.88. O crate depende apenas de `bytes`, `http` e `http-body`.

## Como contribuir

Relatos de bugs, ideias e pull requests são bem-vindos. Leia primeiro o
[CONTRIBUTING.md](../CONTRIBUTING.md) e use as
[Discussions](https://github.com/fernandodilland/bodycheck/discussions) para
perguntas.

## Licença

O [bodycheck](https://github.com/fernandodilland/bodycheck) é distribuído
sob a [licença MIT](../LICENSE).
Copyright (c) 2026 [Fernando Dilland](https://github.com/fernandodilland).
