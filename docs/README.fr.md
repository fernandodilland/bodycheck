# bodycheck

[English](../README.md) · [Español](README.es.md) · [Português](README.pt-BR.md) · **Français** · [Deutsch](README.de.md) · [日本語](README.ja.md) · [简体中文](README.zh-CN.md)

[![Software License](https://img.shields.io/badge/license-MIT-brightgreen.svg?style=social)](../LICENSE)
[![crates.io version](https://img.shields.io/crates/v/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![crates.io downloads](https://img.shields.io/crates/d/bodycheck?style=social&logo=rust)](https://crates.io/crates/bodycheck)
[![docs.rs](https://img.shields.io/docsrs/bodycheck?style=social&logo=docsdotrs)](https://docs.rs/bodycheck)
[![CI](https://img.shields.io/github/actions/workflow/status/fernandodilland/bodycheck/ci.yml?style=social&logo=githubactions&label=CI)](https://github.com/fernandodilland/bodycheck/actions/workflows/ci.yml)

Vérifie qu'un corps à vous, un [`http_body::Body`](https://docs.rs/http-body), respecte les
règles sur lesquelles hyper s'appuie, et dit ce qu'il coûte quand il est correct mais gaspille.

`Body` fournit des implémentations par défaut de `size_hint()` et `is_end_stream()` : un corps
qui les oublie compile donc et semble fonctionner. Mais hyper n'envoie alors pas de
`Content-Length` et, en HTTP/2, il envoie une trame de plus pour chaque réponse
([connect-rust#355](https://github.com/connectrpc/connect-rust/issues/355),
[http-kit#20](https://github.com/zen-rs/http-kit/issues/20)). Une indication fausse est pire :
hyper coupe la réponse, ou la termine trop tôt.

```text
advice:
- inner body "empty": the body is empty, but is_end_stream() was false before the first frame: in HTTP/2 hyper sends an empty DATA frame instead of ending on the headers (and with 5 more inner bodies)
- inner body "one chunk": the wrapper gives the same bytes as the inner body, which knows its size (12 bytes), but its own size_hint() is not exact: hyper sends no Content-Length, and HTTP/1.1 sends the body chunked
```

C'est le rapport sur un wrapper qui compte les octets d'un corps et oublie de transmettre les
indications ([`examples/counted.rs`](../examples/counted.rs)).

## Utilisation

```sh
cargo add --dev bodycheck
```

Dans un test :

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

`assert()` panique quand le corps enfreint une règle, et liste aussi les conseils. Un corps qui
doit être interrogé (poll) dans un runtime, comme celui qui lit un fichier avec tokio, a besoin
de `check_async` ou de `wrapper_async`, attendu (await) dans ce runtime.

## Ce qu'il vérifie

| Règle | Si elle est enfreinte, dans hyper 1 |
|---|---|
| Les octets qui arrivent concordent avec `size_hint()`, chaque fois qu'on l'appelle | Une indication exacte est le `Content-Length`. Avec moins d'octets, la connexion se ferme ; avec plus, le reste est coupé sans un mot |
| Une fois que `is_end_stream()` vaut `true`, `poll_frame()` donne `None` | hyper n'interroge plus le corps, et le reste est perdu |
| Rien ne vient après les trailers | hyper s'arrête aux trailers |
| Après `None`, seulement `None`, comme le demande la documentation de `poll_frame()` | Qui interroge à nouveau reçoit une trame, ou un panic |
| `Pending` conserve le waker, et le waker réveille la tâche | La réponse reste bloquée |
| Aucun panic dans `poll_frame()`, `size_hint()` ou `is_end_stream()` | |
| Un wrapper ne cache pas une erreur du corps intérieur | Le client prend un corps coupé pour un corps complet |
| Un wrapper n'interroge pas le corps intérieur après une erreur | Un corps en échec doit être abandonné |
| Un wrapper ne perd pas les trailers | gRPC, par exemple, y envoie son statut |

Et des conseils, pour ce qui est permis mais a un coût :

| Conseil | Coût, dans hyper 1 |
|---|---|
| `is_end_stream()` vaut `false` alors qu'il ne reste rien | En HTTP/2, une trame DATA de plus, vide |
| Une trame de données vide | En HTTP/2, une trame DATA vide |
| Un wrapper donne les mêmes octets que le corps intérieur, mais pas sa taille exacte | Pas de `Content-Length`, et en HTTP/1.1 le corps part en chunked |

## Comment il est testé

- **Face à hyper 1.13**, par un tube en mémoire, sans ouvrir de port (`tests/hyper.rs`). Pour
  chaque problème trouvé, les octets que le serveur écrit et ce que le client lit en montrent
  l'effet :
  - un wrapper qui perd la taille part en chunked, sans `content-length` ;
  - avec une fin tardive, `DATA(5)` puis un `DATA` vide avec `END_STREAM`, là où un corps
    correct envoie un seul `DATA(5)` avec `END_STREAM` ;
  - une trame vide part comme une trame `DATA` vide ;
  - avec une taille exacte de 10 pour 5 octets, le client reçoit une erreur, et avec une de 3,
    il lit `hel` ;
  - après une fin prématurée, ou après les trailers, le client ne lit jamais le reste ;
  - avec un waker perdu, la réponse reste bloquée.
- **Des corps cassés exprès**, une règle à la fois, avec le message exact (14 tests), et des
  **wrappers** (15).
- **Un wrapper qui lit le corps intérieur dans une autre tâche** et transmet les trames par un
  canal de tokio, comme le fait celui qui compresse dans une autre tâche : avec un thread
  50 fois, avec trois 200 fois, et avec `wrapper` 20 fois, aucun problème ne lui est jamais
  signalé, et mettre fin aux pauses du corps intérieur ne le fait pas interroger à nouveau sans
  réveil. Le même wrapper, s'il regarde dans le canal sans y laisser le waker, se voit signaler
  qu'il perd le waker. Un canal de tokio avec 500 trames en attente est lu en entier, y compris
  hors des threads du runtime, où tokio réveille la tâche aussitôt quand son budget est épuisé.
- **Face à une lecture directe des règles**, sur 2 000 corps aléatoires dont les indications
  sont justes ou fausses (proptest) : les erreurs et les conseils sont ceux que les règles
  exigent.
- **Sur les corps de http-body-util 0.1.5 et de tower-http 0.7.** `Full`, `Empty`, `String`,
  `Limited`, `BoxBody`, `Either`, `map_err` et les corps de compression et de tracing
  n'enfreignent aucune règle. Ce qu'il trouve est bien réel :
  - `StreamBody` et `Collected` ne peuvent pas dire où ils se terminent (conseil) ;
  - `StreamBody` sur `into_data_stream()` perd les trailers et la taille, comme dans
    [ai-dynamo/dynamo#18175](https://github.com/ai-dynamo/dynamo/issues/18175) ;
  - `Channel` et `with_trailers` paniquent quand on les interroge à nouveau après leur fin.
- **35 erreurs faites exprès** dans son propre code, comme oublier qu'un corps peut échouer, ou
  transmettre un réveil à la mauvaise tâche : les tests les attrapent toutes.

## Avant de l'utiliser

- **Il vérifie comment un corps donne son contenu, pas ce qu'est ce contenu.**
- **Les coûts sont ceux de hyper 1.** D'autres serveurs peuvent traiter les indications
  autrement ; les règles de `Body` sont les mêmes.
- **Un corps qui ne se termine jamais** est vérifié jusqu'à 1 000 000 d'appels à
  `poll_frame()`, et c'est une erreur : vérifiez-en un morceau.
- **`check` et `wrapper` interrogent le corps sur le thread appelant** et attendent jusqu'à
  5 secondes à chaque réveil. `check_async` et `wrapper_async` attendent aussi longtemps qu'il
  le faut : placez-les sous un timeout si le corps risque de rester bloqué.
- **Un wrapper qui lit le corps intérieur dans une autre tâche** a besoin que cette tâche
  tourne pendant que la vérification attend : avec `wrapper`, dans un runtime qui a ses propres
  threads (multi-thread). Dans un runtime à un seul thread, `wrapper` donne `NoWake` pour
  chaque corps intérieur, au bout de 5 secondes chacun : utilisez-y `wrapper_async`.
- **Un `StreamBody` sur un stream qu'on ne peut pas interroger après sa fin**, comme
  `futures_util::stream::unfold`, donne l'erreur `Panic` après la fin : le stream panique quand
  le corps est interrogé à nouveau après `None`, ce que les règles de `Body` permettent. Avec
  `.fuse()` sur le stream (de `StreamExt`), il redonne `None` à la place.
- **`wrapper` met ses propres corps à l'intérieur.** Un wrapper qui n'accepte qu'un seul type
  de corps, comme `hyper::body::Incoming`, ne peut pas être vérifié avec lui : vérifiez le corps
  entier avec `check`.
- **Il ne vérifie pas les corps après une erreur**, qui doivent être abandonnés.

## Version minimale de Rust prise en charge

Rust 1.88. Le crate ne dépend que de `bytes`, de `http` et de `http-body`.

## Contribuer

Les signalements de bugs, les idées et les pull requests sont les bienvenus.
Lisez d'abord [CONTRIBUTING.md](../CONTRIBUTING.md), et utilisez les
[Discussions](https://github.com/fernandodilland/bodycheck/discussions) pour
vos questions.

## Licence

[bodycheck](https://github.com/fernandodilland/bodycheck) est distribué
sous la [licence MIT](../LICENSE).
Copyright (c) 2026 [Fernando Dilland](https://github.com/fernandodilland).
