# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and
this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [1.0.0] - 2026-12-29

First release.

### Added

- `check` and `check_async`, which poll an `http_body::Body` to its end and check its hints,
  frames, wakeups and end against the rules that hyper relies on.
- `wrapper` and `wrapper_async`, which check a body that wraps another, with eleven inner
  bodies: also that it does not hide an error, poll after one, lose the trailers, or lose
  an exact size that it could pass on.
- `Report`, `Problem` and `Kind`: errors apart from advice, with where each was found.

[Unreleased]: https://github.com/fernandodilland/bodycheck/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/fernandodilland/bodycheck/releases/tag/v1.0.0
