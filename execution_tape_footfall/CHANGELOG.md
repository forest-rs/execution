<!-- Instructions

This changelog follows <https://keepachangelog.com/en/>.
Categories: added, changed, deprecated, removed, fixed, security.

-->

# Changelog

Changes for Execution Tape Footfall [0.3.0](#030-2026-12-30), dated 2026-12-30, are documented below.

## [Unreleased][]

This release has an [MSRV][] of 1.88.

## [0.3.0][] (2026-12-30)

This release has an [MSRV][] of 1.88.

### Changed

- `FootfallSink` now implements the `execution_tape` 0.3 trace API. Use
  `Units::module` for code lookups. The adapter still uses Footfall 0.2
  with `no_std + alloc` support.

## [0.2.0][] (2026-12-24)

This release has an [MSRV][] of 1.88.

### Added

- Track a computation across turns. Cancellation closes scopes with a `cancelled`
  message. Saving emits `execution_tape.release` and closes scopes without a terminal
  outcome. A sink attached on resume reopens the active scopes.
  ([#205][] and [#305][] by [@waywardmonkeys][])

### Migrating from 0.1.0

- Decode `func`, `next_func` and `entry` as `(unit << 32) | func`. Use the high 32 bits
  to select the program and the low 32 bits as its function ID. Unit zero retains the
  previous numeric values. ([#264][] by [@waywardmonkeys][])

## [0.1.0][] (2026-10-27)

This release has an [MSRV][] of 1.88.

### Added

- Resolve captured function/PC locations offline through core source maps. The capture example
  exports an exact program/source pair and references its source sidecar in the manifest;
  event emission performs no source lookup or source-text copying. ([#199][] by [@waywardmonkeys][])

- Provide `FootfallSink` for VM run, guest-call, host-call and optional instruction observations.
  The adapter uses `no_std + alloc`; applications own runtime/export backends and program contexts.
  Capture-level admission and scope-token correlation preserve explicit incomplete-evidence semantics. ([#199][] by [@waywardmonkeys][])

[Unreleased]: https://github.com/forest-rs/execution/compare/execution_tape_footfall-v0.3.0...HEAD
[0.3.0]: https://github.com/forest-rs/execution/compare/execution_tape_footfall-v0.2.0...execution_tape_footfall-v0.3.0
[0.2.0]: https://github.com/forest-rs/execution/compare/execution_tape_footfall-v0.1.0...execution_tape_footfall-v0.2.0
[0.1.0]: https://github.com/forest-rs/execution/releases/tag/execution_tape_footfall-v0.1.0
[MSRV]: README.md
[#199]: https://github.com/forest-rs/execution/pull/199
[#205]: https://github.com/forest-rs/execution/pull/205
[@waywardmonkeys]: https://github.com/waywardmonkeys

[#264]: https://github.com/forest-rs/execution/pull/264
[#305]: https://github.com/forest-rs/execution/pull/305
