<!-- Instructions

This changelog follows <https://keepachangelog.com/en/>.
Categories: added, changed, deprecated, removed, fixed, security.

-->

# Changelog

Changes for Execution Tape Tracy [0.3.0](#030-2026-12-30), dated 2026-12-30, are documented below.

## [Unreleased][]

This release has an [MSRV][] of 1.88.

## [0.3.0][] (2026-12-30)

This release has an [MSRV][] of 1.88.

### Changed

- Use `ModuleSymbolResolver` in place of `ProgramSymbolResolver` with
  `execution_tape` 0.3. The adapter still uses `tracy-client` 0.19.

## [0.2.0][] (2026-12-24)

This release has an [MSRV][] of 1.88.

### Added

- Keep spans open across scheduling quanta within a turn. Cancellation and saving a
  computation close the current spans. A sink attached on resume opens spans for
  scopes already in progress. ([#205][] and [#305][] by [@waywardmonkeys][])

### Migrating from 0.1.0

- Pass `CodeLocation { func, pc }` to `ProfilingTraceSink::source_location` for a
  program-local address. A live `TraceLocation` also works when paired with the
  program for its unit. ([#261][] by [@waywardmonkeys][])

## [0.1.0][] (2026-10-27)

This release has an [MSRV][] of 1.88.

### Added

- Attach a validated core source map with `ProfilingTraceSink::sources` and inspect attribution
  through `source_location`. Mapped boundaries use authored filenames/lines; unmapped or other
  program instances use explicit bytecode locations. Binding occurs once; snapshot text is not
  transferred to Tracy. Sink types now carry the source binding lifetime. ([#199][] by [@waywardmonkeys][])

- Close active guards inner-to-outer when dropping the sink, including host panic unwinding. ([#199][] by [@waywardmonkeys][])

- Provide `ProfilingTraceSink` and configurable program-symbol labels for Tracy call/host spans,
  keeping Tracy out of the core VM. The crate requires `std` and `tracy-client` 0.19.0. ([#199][] by [@waywardmonkeys][])

### Changed

- Rename the unpublished `execution_tape_profiling` crate to `execution_tape_tracy`.
  Update dependency/import paths; the development executable is now
  `cargo run -p execution_tape_wind_tunnel --bin tracy_capture`. ([#199][] by [@waywardmonkeys][])

[Unreleased]: https://github.com/forest-rs/execution/compare/execution_tape_tracy-v0.3.0...HEAD
[0.3.0]: https://github.com/forest-rs/execution/compare/execution_tape_tracy-v0.2.0...execution_tape_tracy-v0.3.0
[0.2.0]: https://github.com/forest-rs/execution/compare/execution_tape_tracy-v0.1.0...execution_tape_tracy-v0.2.0
[0.1.0]: https://github.com/forest-rs/execution/releases/tag/execution_tape_tracy-v0.1.0
[MSRV]: README.md
[#199]: https://github.com/forest-rs/execution/pull/199
[#205]: https://github.com/forest-rs/execution/pull/205
[@waywardmonkeys]: https://github.com/waywardmonkeys

[#261]: https://github.com/forest-rs/execution/pull/261
[#305]: https://github.com/forest-rs/execution/pull/305
