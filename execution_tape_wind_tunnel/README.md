# Tape wind tunnel

Runnable teaching examples and inspection tools live in [`examples/`](../examples/README.md).
This package owns benchmarks and numeric/layout probes. The recording and block-parameter
benchmarks reuse the corresponding example workloads from `examples/tape/src/support/`.

The `vm` Criterion benchmark separates preparation, scalar arithmetic, calls,
aggregate operations, and byte/string boundaries. The `recording` benchmark
measures capture/replay work separately. Run them with `cargo bench -p
execution_tape_wind_tunnel`; use `--bench vm -- --list` to inspect individual cases.

## Linear memory

```sh
cargo bench -p execution_tape_wind_tunnel --bench linear_memory -- --sample-size 20 --warm-up-time 1 --measurement-time 2
```

Each `linear_memory` invocation copies 256 big-endian 32-bit words between disjoint regions of
one host buffer at byte offsets 0 and 1. The benchmark verifies the destination
against the original 1 KiB before timing. Throughput counts payload once.
`byte_imports` assembles a word from four imported loads and issues four stores.
`wide_imports` uses two range-checked imports. `indexed_fields` uses the same
checked word operations behind a RAM object, with the field number as byte address.
The latter two validate the whole word before writing. Byte stores can partially
succeed near a boundary. Only valid addresses are timed.

`masked_blit` reads foreground, background and selection mask words, then
writes a fourth plane. It measures 1 KiB of output and checks every byte
against an independent scalar implementation before timing. Run just this
group with

```sh
cargo bench -p execution_tape_wind_tunnel --bench linear_memory -- masked_blit --sample-size 30 --warm-up-time 2 --measurement-time 4
```

The 3:1 read/write mix comes from a [Wave profile](https://github.com/waywardmonkeys/tiny-languages/blob/d625be2/scripts/profile_wave.md).
The kernel isolates fixed-width memory access. It does not reproduce Wave's
address stream, mixed widths, graphics conversion or JavaScript host costs.
A faster kernel alone cannot establish how much frame time a new instruction
would save.

Use the wide imports when a host-call boundary, explicit host fuel or yielded
request matters. Indexed fields work well for a single access width per object.
Overlapping byte addresses alias, so an access sink needs host-side range tracking
before treating different field keys as independent. Multiple widths, read-only
regions, alignment rules and memory-mapped devices remain embedding decisions.
Measure a representative application before adding dedicated memory instructions.

## Borrowed hosts

`borrowed_host` compares three ways to run installed code for a host that borrows per-call
state: a VM that owns its host (the floor), a fresh VM and install per call, and one parked VM
whose host is swapped with `Vm::replace_host` around each call.

```sh
cargo bench -p execution_tape_wind_tunnel --bench borrowed_host
```

## Short runs

`short_runs` measures the fixed cost of one short pure run on a parked VM, shaped like an
embedder evaluating small scalar expressions: a function of three `f32` inputs that executes 14
instructions and returns three `f32`s, with reused argument and result buffers. `ret_only`
returns its inputs in one instruction, which isolates per-run overhead. `parked` reuses its
buffers through `Vm::run_into`; `run` calls `Vm::run`, which allocates a result vector. `native`
is the same arithmetic in Rust.

```sh
cargo bench -p execution_tape_wind_tunnel --bench short_runs
```

## Procedural textures

`procedural` evaluates one guest function for every texel of a 64×64 tile, the shape of a
texture generator's per-texel work. `stripes` is straight-line `f32` formula work (20 or 23
instructions, with `sin`, `pow`, `min_num`, `max_num` and `clamp`) around one branch with a
block argument; `noise` loops over four octaves of hashed value noise (126 instructions of
`u32` hashing, conversions and `f32` accumulation). `run_into` runs each texel on a parked VM
with reused buffers; `kernel` runs the whole tile through one `Kernel::run`, 64 texels per
instruction dispatch; `jit` runs the same kernel compiled to native code by
`execution_tape_jit` for coordinate columns and uniform parameters; `native` is the Rust
reference, which computes the same bits and which every case is checked against before timing.
`native_hardware_floor` is that reference rounding down with `f32::floor` instead of
`math::floor_f32`.

On macOS arm64, Rust 1.100 release builds, 2026-12-08, with 1 s warmup and 3 s measurement:

| Case | Tile | Per texel |
|---|---:|---:|
| `stripes/run_into` | 1.01 ms | 246 ns |
| `stripes/kernel` | 180 µs | 44 ns |
| `stripes/jit` | 169 µs | 41 ns |
| `stripes/native` | 168 µs | 41 ns |
| `noise/run_into` | 2.04 ms | 499 ns |
| `noise/kernel` | 234 µs | 57 ns |
| `noise/jit` | 22 µs | 5.3 ns |
| `noise/native` | 86 µs | 21 ns |
| `noise/native_hardware_floor` | 13 µs | 3.2 ns |

`stripes` is bounded by `libm`'s `sin` and `pow` in every form, so the kernel comes within 7% of
Rust and compiled code matches it. `noise` is not: the kernel runs 9× faster than a run per
texel and compiled code 11× faster again. The Rust reference rounds down with
`math::floor_f32`, which computes in software because `core` has no `f32` floor; compiled code
uses the hardware instruction, which IEEE 754 makes exact, so it beats that reference 4× but
stays 1.6× behind Rust that uses the hardware instruction too.

`procedural_compile` compiles each kernel and frees its code: 173 µs for `stripes` (536 bytes of
machine code) and 144 µs for `noise` (256 bytes), so compiling `noise` pays for itself within a
tile. Each compiled kernel holds at least one page of executable memory, 16 KiB here.

```sh
cargo bench -p execution_tape_wind_tunnel --bench procedural
```

## Linked calls

`linked_calls` runs a guest loop of 1,000 dependent calls to `step(x) = x + 1` through a direct
`call`, a `call.link` whose link names `step` in the calling unit or, after `Vm::relink`, in
another unit, and a `call.indirect` to a function value of either unit. `loop_only` is the same
loop with the add inline; subtract it and divide by 1,000 for a per-call cost.

```sh
cargo bench -p execution_tape_wind_tunnel --bench linked_calls
```

## Callable values

`callable_values` models a frontend whose callable values are tuples of a typed entry closure,
a boxed entry closure and a `u64` signature shape, under a tuple contract. Each case walks a
balanced call tree of depth 8 that passes the value to its 256 leaves and calls `n + 1` at each:
`direct` calls the function directly (the baseline), `typed` opens the value and calls its typed
entry, `untyped` compares shapes first, and `mismatch` takes the boxed path, with four host calls
to box and unbox that the turn yields and dispatches; `mismatch_synchronous` declares them
synchronous. `typed_entry_only` and `untyped_parts` pass the parts as separate values, a bound on
what a different callable representation could save. Subtract `direct` and divide by 256 for the
cost of one call through a value.

```sh
cargo bench -p execution_tape_wind_tunnel --bench callable_values
```

## Host import lookup

`host_imports` runs a guest loop of 1,000 dependent host calls to the last of 1, 8, 32 or 128
imports of one signature. `import_in` dispatches by matching `HostContext::import_in` against
the surface; `host_sig_id` dispatches by import ID and is the floor. Divide by 1,000 for a
per-call cost; the difference between the two is the lookup.

```sh
cargo bench -p execution_tape_wind_tunnel --bench host_imports
```

## Math intrinsics

`math_intrinsics` chains 128 dependent `pow`, `sin` and (for `f64`) `exp` calls three ways: as
the tape intrinsic, as a host call computing the same `execution_tape::math` function, and
natively. Divide each time by 128 for a per-call cost.

```sh
cargo bench -p execution_tape_wind_tunnel --bench math_intrinsics
```

## Retained executable callable costs

The `callables` suite includes `retained_callable` cases that separate capturing an environment,
cloning its retained owner, and importing/executing it in another VM. The fixture returns a scalar
and captures a tuple of 0, 8 or 1,024 sixteen-byte strings. Each completed invocation discards its
unused imported captures, so the timed loop does not grow retained storage. Program preparation
and source-heap construction are outside timing; capture/import timings include destruction.
Cloning shares the immutable snapshot instead of recopying its payloads.

```sh
cargo bench -p execution_tape_wind_tunnel --bench callables -- retained_callable
```

These are boundary/ownership costs, not interpreter dispatch speedups. Compare ordinary `vm`
cases independently against current main when evaluating the default execution path. Avoid
running measurements concurrently with workspace checks or other compilation jobs.

`code_publication` in that same suite measures retained lookup snapshots, explicit no-op updates,
and compatible updates between two functions in one prepared program. A compatible-update
iteration contains **two** publications and destruction of their reports; it ends at the original
target. It includes signature comparison and revision allocation, without executing a guest or
retaining a publication-history chain. Cross-program rich-contract preparation can cost more.

## Resumable execution and optional inspection

`stepping` separates ordinary execution, reusable contexts, scheduling quanta, frame metadata,
verifier-backed register queries and conservative host-object traversal. Its scalar fixture
executes 1,000 additions with an opaque receiver argument. Programs are prepared outside timing;
execution cases include return/destruction and reuse the VM. Scheduled runs own fresh scratch
and activation identities. Inspection starts at a fixed suspension; cached queries reuse one
inspection view. Root traversal includes an existing 1,024-field aggregate without growing it
between samples. No UI drawing, recording or application object-graph traversal is timed.

On macOS arm64, Rust 1.99 release builds, 2026-10-28, a repeat with 30 samples, 1 s warmup and
3 s measurement gave these point estimates:

| Case | Time |
|---|---:|
| Ordinary `run`, 1,000 additions | 4.750 µs |
| Ordinary reused context, 1,000 additions | 4.751 µs |
| Scheduled, quantum 1 | 11.504 µs |
| Scheduled, quantum 64 | 4.475 µs |
| Scheduled, one uninterrupted quantum | 4.239 µs |
| One frame's metadata | 5.34 ns |
| Fresh register query, including analysis and drop | 31.47 µs |
| Cached register query | 61.48 ns |
| Cached inventory, 1,026 object references | 1.056 µs |

This small scalar fixture does not establish that scheduling is generally faster than ordinary
execution. Different interpreter specializations and code layout can affect dispatch. Single
steps pay a resume call per instruction; optional analysis and object inventory remain explicit
inspection costs. Metadata alone does not build register facts. A short initial run was noisy,
especially for scheduled execution; the repeat above is the more stable observation.

The ordinary `vm` suite was also compared with main `48284bd`, using the same release toolchain
and fixtures. The initial main baseline used 10 samples with 1 s warmup/measurement; the initial
candidate used 30 samples with 1 s warmup and 3 s measurement. Both sides were then rebuilt and
repeated with the longer candidate settings:

| Ordinary workload | Main initial | Candidate initial | Main repeat | Candidate repeat |
|---|---:|---:|---:|---:|
| 10 additions | 161.2 ns | 159.4 ns | 176.9 ns | 163.5 ns |
| 1,000 additions | 6.159 µs | 4.940 µs | 5.960 µs | 5.281 µs |
| 1,000 guest-call iterations | 86.12 µs | 76.78 µs | 89.66 µs | 77.27 µs |
| 10,000 branch-loop iterations | 440.4 µs | 464.7 µs | 495.6 µs | 460.1 µs |
| 1,000 host-call iterations | 74.12 µs | 75.98 µs | 82.32 µs | 75.63 µs |

These are unpaired local observations, not a general speedup or zero-overhead claim. The initial
roughly 6% branch-loop and 3% host-loop regressions reversed in the repeat; baseline variation is
large enough that neither sign establishes a robust workload-wide conclusion. Ordinary execution
has no scheduling test or activation bookkeeping in its per-instruction specialization, and
prepared programs retain no debugger indexes; refactoring still changes generated code.
Forcing interpreter inlining traded better branch timing for worse host/call timing and was
reverted. These probes exclude preparation, retained-memory/RSS and real host work.

```sh
cargo bench -p execution_tape_wind_tunnel --bench stepping -- \
  --warm-up-time 1 --measurement-time 3 --sample-size 30 --noplot
```

Use the ordinary `vm` cases with `--save-baseline <name>` on main, then `--baseline <name>` on
the candidate. Keep benchmark output in a locally ignored directory; do not compare a candidate
only against an older optimization branch.

### Paused-frame snapshots

`frame_snapshot` pauses a chain of distinct functions at a yielded host call and reads every
frame's registers, as a debugger or condition chooser does: `frames()`, then `registers()` per
frame, keeping the available values. `fresh_view` takes a new `inspect()` view per iteration;
`reused_view` keeps one. Cases are named `<frames>x<registers per function>`.

Verification now retains, per function, the registers definitely initialized at each block
entry and call-like instruction, and a view resolves each frame once instead of once per
register. Before that, every fresh view re-ran the verifier's function analysis. On macOS
arm64, 2026-11-14, 30 samples with 1 s warmup and 3 s measurement, with a load average around
15 from other jobs, against main `5972010`:

| Case | Before | After |
|---|---:|---:|
| `fresh_view/1x9` | 3.03 µs | 0.42 µs |
| `fresh_view/10x9` | 29.27 µs | 3.60 µs |
| `fresh_view/10x41` | 67.21 µs | 11.64 µs |
| `reused_view/10x9` | 5.95 µs | 2.47 µs |
| `reused_view/10x41` | 28.19 µs | 9.60 µs |
| `live_inspection/fresh_register_query` | 40.69 µs | 1.96 µs |
| `live_inspection/cached_register_query` | 62.97 ns | 17.82 ns |

The table costs 4 bytes per checkpoint plus 8 bytes per 64 registers per checkpoint: 48 bytes
for the 13-instruction functions here (about 5% of their prepared bytes), 12 bytes for the
1,000-addition function. `FunctionStats::prepared_used_bytes` includes it. Verification does
no extra pass to build it and measured within 1–3% of main, about this machine's noise; the
interpreter and its prepared functions are unchanged. A fresh register query in a leaf paused
mid-block decodes the instructions since the preceding checkpoint, which is why it still costs
more than a cached one.

```sh
cargo bench -p execution_tape_wind_tunnel --bench stepping -- \
  'frame_snapshot|live_inspection' --warm-up-time 1 --measurement-time 3 --sample-size 30 --noplot
```

### Saving

`stepping` also includes `saving/{unsaved,saved_once}`. Both prepare a fresh VM, transfer an
owned argument vector and retain the callable's code on each iteration, then execute the same
1,000 additions and destroy the invocation/VM. Only `saved_once` saves the computation after
its first instruction and resumes it, which isolates that round trip. Compare reusable VM
execution separately through `live_execution` above.

An ownership-change check against main `6bbafb0` on macOS arm64, Rust 1.99, 2026-10-30 used
30 samples, 1 s warmup and 3 s measurement, without concurrent builds. Two candidate passes
gave ordinary reused-context estimates of 4.733/4.813 µs; the adjacent baseline was 4.727 µs.
Scheduled quantum-64 estimates were 6.363/4.752 µs versus baseline 4.696 µs, and uninterrupted
scheduled estimates were 4.771/4.459 µs versus baseline 4.414 µs. The repeat thus retains
roughly 1–2% regressions in these cases; single-step scheduling and the first ordinary-run
pass were too variable to support a useful comparison.

The ordinary `vm` probes were also repeated. The unchanged baseline's branch-loop estimate
moved from 481.8 to 389.4 µs, while candidate passes were 475.9/476.4 µs. Ten additions varied
from 154.4 to 162.5 ns on baseline and 167.3 to 242.5 ns on candidate. Those swings prevent
a reliable aggregate speed claim. Host-call estimates were 75.5/74.5 µs on baseline and
76.4/74.4 µs on candidate. The unbounded interpreter still has no ownership/scheduling test
per instruction; changed layouts and generated code can nevertheless affect performance.
These measurements exclude program preparation, inspection, recording, retained memory and
real asynchronous host work.

The fresh-VM ownership probe in the same session measured 4.446 µs borrowed and 4.450 µs
owned, with overlapping confidence intervals. That small fixture does not establish that
boxing is free or predict costs for large hosts, captures or owned observers.

## Yielded host-request costs

`host_requests` compares the same 100 dependent host calls through ordinary execution, a
scheduled invocation using the native host, yielded native dispatch, external return slots,
and an immediately ready async producer. Every call adds the length of a borrowed constant
string to the previous reply. Each iteration checks the final answer. Preparation is outside
timing; invocation setup, result handling and destruction are included, with a reused VM.
There is no tracing, UI, host I/O or thread scheduling in these measurements.

On macOS arm64, Rust 1.99 release builds, 2026-10-29, 30 samples with 1 s warmup and 3 s
measurement gave these point estimates for the **whole 100-call invocation**:

| Delivery | 16-byte input | 4,096-byte input |
|---|---:|---:|
| Ordinary native host | 4.13 µs | 4.11 µs |
| Scheduled native host | 4.26 µs | 4.23 µs |
| Yield then dispatch native host | 7.81 µs | 7.66 µs |
| Yield then complete stack slots | 9.06 µs | 9.09 µs |
| Yield then complete ready async producer | 9.75 µs | 9.93 µs |

The external cases query the symbol and iterate borrowed arguments; dispatch reconstructs the
normal host ABI internally. The ready producer also allocates its owned reply vector. These
are different delivery mechanisms, not interchangeable costs for a real async application.
Longer inputs here expose payload-copy regressions, not string-processing throughput: the host
only reads the length. Borrowed-input and moved-return pointer identity are separately checked
by conformance tests. Yielding has a measurable cost; it is explicitly opt-in.

Ordinary and scheduled probes were compared with main `9c2e006`, using frozen main executables
and the host-request implementation from `2c66b85` with its UI/example follow-ups. The later
cancellation-observer fix only changes terminal cancellation ordering. Initial and alternating
main/candidate passes were noisy: the scheduled quantum-64 candidate measured 8.58 µs initially
and 8.81 µs in the alternating repeat, versus main 4.45 µs and 6.28 µs. Other cases changed sign;
for example, the 1,000-addition repeat ranged from main 13.92 µs to candidate 7.55 µs. Concurrent
CPU activity was observed. These runs do not establish either a general speedup or no regression.

A further main/candidate/candidate/main pass used 30 samples, 1 s warmup and 4 s measurement:

| Workload | Main first | Candidate first | Candidate second | Main last |
|---|---:|---:|---:|---:|
| 1,000 host-loop iterations | 75.82 µs | 79.01 µs | 80.09 µs | 74.17 µs |
| 10,000 branch-loop iterations | 432.60 µs | 363.15 µs | 376.62 µs | 471.74 µs |
| Scheduled 1,000 additions, quantum 64 | 4.93 µs | 4.61 µs | 4.81 µs | 5.03 µs |
| Scheduled 1,000 additions, uninterrupted | 4.87 µs | 4.37 µs | 4.32 µs | 4.84 µs |

The large scheduling regression did not persist, while the ordinary host-loop regression
remained roughly 4–8% in this pass. Retain that as a limitation of this change, rather than
claiming free synchronous execution. Ordinary execution still compiles without a yielding test
in its instruction loop; shared admission and code layout can affect generated machine code.
These probes exclude preparation, allocation counts, retained memory, and real host work.

`turn_round_trip` measures one whole short turn on a parked VM, as an embedding that yields
host calls runs each guest call: `Vm::start`, drive to a host request, answer it, drive to the
end and `Turn::finish`. `complete` answers through `PendingHostCall::complete`, `dispatch`
through `PendingHostCall::dispatch`, and `no_call` is the same turn without a request; the
difference is the round trip of one yielded call. `resume` saves the computation at the request
and answers it in a second turn, which adds one save and `Vm::resume`. `synchronous` makes the
same call to an import its host declares synchronous (`Host::is_synchronous`), which the turn
answers inline.

```sh
cargo bench -p execution_tape_wind_tunnel --bench host_requests -- --noplot
cargo bench -p execution_tape_wind_tunnel --bench vm -- \
  '^(i64_add_chain/(10|1000)|call_loop/1000|branch_hot_loop/10000|host_call_loop/1000)$' \
  --warm-up-time 1 --measurement-time 3 --sample-size 30 --noplot
cargo bench -p execution_tape_wind_tunnel --bench stepping -- \
  '^live_execution/' --warm-up-time 1 --measurement-time 3 --sample-size 30 --noplot
```

## Payload-work accounting probe

The initial budget probe compares main `f9aaa54` with logical payload-work
accounting on macOS arm64, Rust 1.99 release builds, 2026-10-25. Both revisions use
Criterion 0.8.2 and the same fixtures. Programs and reusable contexts are prepared
outside the timed loop; each iteration runs the VM and destroys its returned
values. Payload fixtures contain 65,536 bytes. Limits are explicitly wide open;
the budget checks still execute at payload work sites.

A short first comparison used 20 samples, 0.2 s warmup, and 0.5 s measurement.
Scalar repeats used 30 samples, 0.3 s warmup, and 1 s measurement. Reported times
are Criterion point estimates, with the repeat shown separately:

| Workload | Main | Budget | Budget scalar repeat |
|---|---:|---:|---:|
| 10 integer additions | 191.6 ns | 183.7 ns | 186.5 ns |
| 1,000 integer additions | 5.234 µs | 5.682 µs | 5.275 µs |
| Borrowed bytes input → length | 56.3 ns | 55.6 ns | — |
| Bytes input → owned root result | 923 ns | 857 ns | — |
| Host bytes → owned root result | 1.727 µs | 1.621 µs | — |
| Host string → owned root result | 2.234 µs | 1.808 µs | — |

The 1,000-add probe initially regressed about 7%; its repeat was much closer to
baseline. The implementation adds no payload check to scalar instruction dispatch,
but code layout and per-run context changes can still affect those timings. These
short, unpaired runs support neither a general speedup nor a zero-overhead claim.
The boundary probes also do not measure every charged opcode, host application
work, retained heap, or process RSS.

Reproduce the selected cases on each revision, saving the first as a Criterion
baseline and comparing the second with `--baseline <name>`:

```sh
cargo bench -p execution_tape_wind_tunnel --bench vm -- \
  '^(i64_add_chain/(10|1000)|payload/(bytes|str)_(input|host)_(len|return)/65536)$' \
  --warm-up-time 0.2 --measurement-time 0.5 --sample-size 20 --noplot
```

Correctness tests separately exercise concatenation growth, exact/one-short
budgets, comparisons, slices, conversions, aggregate/root copies, borrowed
projections, host admission, reset/rollback, and checked replay of budget traps.
The work budget is not an allocation or resident-memory budget.

## Unit registers without payload storage

The `unit_registers` fixture compares main `84cbb9b` with removal of the Unit bank on
macOS arm64, Rust 1.99 release builds, 2026-10-27. Each run executes 16 move/select,
simultaneous join, guest-call and host-call groups, returning two Unit values. Most of
the wide fixture's declarations are unused: preparation must still validate/count them,
while execution should not allocate a payload for them. Preparation and result checking
are outside timing. Fresh-VM timing includes destruction; reused-context timing clears
the output vector while retaining its capacity.

Criterion uses 40 samples, 0.3 s warmup and 1 s measurement. Point estimates:

| Workload | Main | Without Unit bank |
|---|---:|---:|
| 8 Unit declarations, fresh VM | 2.061 µs | 1.763 µs |
| 8 Unit declarations, reused context | 1.892 µs | 1.674 µs |
| 65,535 Unit declarations, fresh VM | 3.439 µs | 1.753 µs |
| 65,535 Unit declarations, reused context | 3.151 µs | 1.665 µs |
| 1,024 integer additions (control) | 4.874 µs | 4.802 µs |

The integer-add control detects no statistically significant change. The Unit workloads
are targeted microbenchmarks, not a claim about application speedups. The execution context
shrinks from 464 to 440 bytes on this target. Reported frame register elements drop from
37 / 262,145 bytes to one byte in both fixtures (the Boolean condition). This removes the
Unit bank and its allocation, not payload-bearing registers, result buffers, or frame vectors.
Unit block cycles also stop creating prepared copy operands and scratch slots. Logical
declaration counts remain visible; source instructions still consume fuel and emit events.

```sh
cargo bench -p execution_tape_wind_tunnel --bench unit_registers -- \
  --save-baseline before --warm-up-time 0.3 --measurement-time 1 --sample-size 40 --noplot
# Repeat on the comparison revision with --baseline before.
```

Earlier numeric-storage measurements below describe their stated revisions, which still
had the Unit bank. Current numeric fixtures use four fewer frame-register bytes per effect
declaration; their decimal representation and wire encoding are unchanged by this removal.

## Aggregate construction work

The `aggregate_work` benchmark constructs 128 temporary tuples, structs, or arrays per run,
with either zero or 1,024 repeated integer fields per node. It returns the final length and
checks both that result and the absence of retained aggregates before timing. Preparation is
outside timing; the reused-context run includes construction, field materialization, and
temporary cleanup. The output vector is cleared each iteration, retaining its capacity.

A short macOS arm64 release probe compares `10c1748` with aggregate work accounting, using
30 samples, 0.2 s warmup and 0.5 s measurement on 2026-10-26. Both use default limits; the
wide fixture consumes 131,200 nodes/fields, below the new 1,000,000-unit default.

| 128 constructions | Before | With budget |
|---|---:|---:|
| Empty tuple | 1.325 µs | 1.264 µs |
| Empty struct | 1.278 µs | 1.281 µs |
| Empty array | 1.273 µs | 1.266 µs |
| Tuple, 1,024 fields | 790.5 µs | 780.0 µs |
| Struct, 1,024 fields | 777.3 µs | 775.3 µs |
| Array, 1,024 fields | 777.5 µs | 778.6 µs |

An existing 1,024-integer-add control measured 5.194 µs before and 4.806 µs after. There is
no aggregate debit on the scalar instruction path, but these short, unpaired runs include
code-layout and machine-state effects. The empty-tuple baseline also has a broad interval.
These observations support neither a general speedup nor a zero-overhead claim. They do
not measure real application workloads, preparation, host allocation, or retained heap/RSS.

```sh
cargo bench -p execution_tape_wind_tunnel --bench aggregate_work -- \
  --save-baseline before --warm-up-time 0.2 --measurement-time 0.5 --sample-size 30 --noplot
# Repeat on the comparison revision with --baseline before instead of --save-baseline before.
```

## Authoring and numeric baselines

```sh
cargo bench -p execution_tape_wind_tunnel --bench authoring -- --save-baseline before
cargo bench -p execution_tape_wind_tunnel --bench numeric_baselines -- --save-baseline before
cargo run -p execution_tape_wind_tunnel --bin value_layout
```

The authoring workloads cover two frontend styles equally: an emitter allocating
typed temporaries and joins as it goes, and a module of pre-numbered closure
bodies/callers with contracts, names, and spans. Construction-only and
construction-plus-verification both include destruction. They do not time guest
execution. Use the separate `verifier` benchmark for isolated preparation costs.
Round-trip execution tests check the generated programs and callable metadata.

The numeric probe times reused-context addition on bounded `I64`, `F64`, and
fixed-scale decimal inputs. Preparation, initial capacity growth, and output
checking are outside timing. Integer/decimal outputs are checked exactly; float
outputs use a tolerance. These are primitive instruction probes, not comparisons
of interchangeable numeric semantics or measurements of application workloads.

The numeric boundary group compares 128 inline loads, pooled loads, or echo-host
calls for `I64` and Decimal, with the same reuse and output-checking rules.
`numeric_storage` prints the wire version, actual prepared-buffer/frame sizes,
constant entry/blob lengths and capacities, and used recording value bytes.
Its recording figure excludes capacities, metadata, payloads, and the shared program.

The layout tool reports sizes and alignments on its current target. Its wider
decimal models show the effect of native `i128` alignment, two-word storage, and
borrowed host views. Those models implement no arithmetic and establish no
throughput, allocation, stable ABI, or cross-target guarantee. Run timing probes
sequentially, retaining the same target/toolchain and workload when comparing a
candidate; use `--baseline before` for the later run.

#### Wider decimal representation

On macOS arm64, Rust 1.99 release builds, compared with the pre-wide core `b9a6d45`, byte-aligned signed 128-bit Decimal uses
17 bytes rather than 16. `Value` stays 32 bytes, `ValueRef` 24, `Const` 32,
`ConstEntry` 16, `RecordedValue` 24, and `disasm::ConstValue` 24. Public operand
codec `DecodedOperand` grows from 24 to 32 bytes; this is a transient decoding
representation, separate from the interpreter's prepared instruction stream.

For the 1,026-instruction addition fixtures, prepared used/capacity bytes remain
73,888/73,912 for all three numeric kinds. Scalar frame elements stay 20 bytes;
the decimal fixture grows from 36 to 38 bytes. These totals include the four-byte
effect-register bank entry, which earlier inspection counts omitted. A 1,024-value scalar
or decimal recording retains 24,576 used value bytes in either revision, excluding
the costs listed above. The all-decimal 1,024-constant fixture additionally owns
17,408 blob bytes (also its measured capacity); constant entries remain 16,384
bytes. The scalar constant fixture acquires no blob storage. These are buffer
measurements, not allocator or RSS totals, and layouts may differ on other targets.

Sequential Criterion runs (same workloads, bounded values, reused context/output
buffers) gave these middle estimates. Preparation and destruction are outside timing:

| Work | Parent | Wider decimal |
| --- | ---: | ---: |
| 1,024 I64 additions | 4.907 µs | 4.916 µs |
| 1,024 F64 additions | 4.950 µs | 4.948 µs |
| 1,024 Decimal additions | 5.152 µs | 5.268 µs |
| 128 Decimal inline loads | 0.669 µs | 0.686 µs |
| 128 Decimal pooled loads | 0.688 µs | 0.690 µs |
| 128 Decimal echo-host calls | 3.775 µs | 3.929 µs |

These small probes retain the measured arithmetic/host costs of the wider range;
they establish neither an application speedup nor a universal overhead bound.
A version that unpacked each pooled decimal during every execution took about
0.839 µs for that load fixture. Preparation now resolves those immutable literals
once into the existing prepared literal instruction; it adds no instruction rows
or per-run pool traversal. A two-word layout also worked, but used 24 bytes per
Decimal and enlarged recording rows; the byte-aligned representation avoids both.
No unsafe code, packed references, or new production dependency is required.

For reproducibility, the parent storage probe and added boundary fixtures were
copied unchanged apart from decimal constructor syntax. An unused parent-only
`--cfg execution_decimal_parent_measurement` isolated Cargo's cached artifacts
in the shared build directory; optimization settings were identical. The storage
probe prints both wire version and Decimal size to identify the compared core.

## Register authoring helper probe

A short macOS arm64/Rust 1.99 release probe (2026-10-26) compared core main
`609483a` plus these fixtures with the same streaming fixture using declared
function bodies and assembler-owned temporary allocation:

| Steps | Explicit ledger, build | Allocated body, build | Explicit ledger, build + verify | Allocated body, build + verify |
| --- | ---: | ---: | ---: | ---: |
| 256 | 6.79 us | 7.27 us | 55.84 us | 55.88 us |
| 1,024 | 21.70 us | 21.80 us | 223.29 us | 223.63 us |

These are short construction probes including destruction, not application
execution results. The 256-step construction case remains slower. Smaller
cases and unchanged lowered controls varied across runs, so these observations
do not establish a general speedup or cost bound. An initial out-of-line
allocator was about 12% slower at 1,024 steps; making the small public allocator
inline reduced that repeat to the values above. Keep the primitive, host-heavy,
and decimal probes separate when changing runtime representations.

## Structured host results

`host_requests` includes `host_aggregate_result/{0,32,4096}`. A native host allocates a byte
payload, moves it and a length into a staged two-field tuple, and returns it to a guest that
reads the tuple length and returns a scalar. Each sample asserts an empty aggregate heap after
completion. Timing includes native allocation, staging, reachable adoption and retirement;
it excludes program preparation, recording, inspection and retained snapshots. On macOS arm64,
Rust 1.99, 2026-10-30, 30 samples with 1 s warmup and 3 s measurement gave 249.1, 253.1 and
305.6 ns respectively. These are fixture costs, not general host-boundary or geometry costs.

Ordinary execution was also compared with main `6382447`, whose source tree is identical to
that of the frozen pre-merge `2bb501b` benchmark executable. The final ABBA probe used the same frozen benchmark source and executable settings,
without concurrent compilation. Point estimates were:

| Ordinary workload | Parent A | Candidate B | Candidate B repeat | Parent A repeat |
|---|---:|---:|---:|---:|
| 1,000 additions | 4.235 µs | 6.845 µs | 4.373 µs | 4.677 µs |
| 1,000 host-call iterations | 79.23 µs | 147.20 µs | 88.94 µs | 82.92 µs |

The first candidate pass was visibly unstable (host 95% interval 121.83–176.09 µs); the repeated
host estimate also had a wide 83.85–95.59 µs interval. These results do not establish parity or
a general improvement; residual host-call overhead remains a limitation. Earlier runs also
showed code-layout-sensitive scalar regressions. The benchmark host itself allocates and hashes
a signature on each call; `sample` found that work as well as staging bookkeeping. Timing is
therefore not an isolated ABI cost. Empty staging now has a small inlined check and drops no
aggregate storage; actual merges remain separate. Native construction uses the existing staged
heap rather than modifying borrowed inputs. Prepared-program storage and ordinary scalar
instructions gained no new allocation or data-work debit. Host dispatch helper experiments
were removed after measurement; there is one direct synchronous interpreter path.

## Callback-free execution after guest reentry support

The `stepping` bench adds `callback_free_calls/{ordinary_1000,scheduled_1000}`: a prepared caller
makes 1,000 direct calls to an identity function. This stresses returns alongside the existing
1,000-addition scheduling cases. Neither fixture requests a guest callback or captures traces.
Turn setup/destruction is included; preparation is excluded. Ordinary execution reuses
its VM, and scheduled execution starts a new invocation on that same VM.

The callback implementation keeps its waiting-host stack behind an optional allocation and adds
no callback fields to each guest frame or prepared instruction. Non-yielding dispatch removes
the callback-return check at compile time. Resumable returns still check whether their frame
belongs to a callback. This structure does not establish zero total performance cost.

On arm64 macOS with Rust 1.99.0 (2026-10-31), a fresh `ff64768` baseline and the callback candidate used
identical `stepping.rs` source, including the new return-heavy fixture. Separate frozen binaries
ran in baseline/candidate/candidate/baseline order, without concurrent builds: 30 samples per
case, 300 ms warmup and 1.2 s measurement. The table preserves both point estimates per binary;
all numbers are microseconds for the complete 1,000-operation invocation.

| Fixture | Main, two passes | Callback candidate, two passes |
|---|---:|---:|
| Ordinary additions | 4.784 / 4.914 | 4.794 / 4.936 |
| Scheduled additions, quantum 1 | 12.111 / 12.136 | 12.806 / 12.906 |
| Scheduled additions, quantum 64 | 4.769 / 4.838 | 4.550 / 4.393 |
| Scheduled additions, unlimited quantum | 4.501 / 4.637 | 4.276 / 4.217 |
| Ordinary direct calls | 30.331 / 31.466 | 30.501 / 29.950 |
| Scheduled direct calls, unlimited quantum | 33.990 / 34.934 | 32.668 / 32.903 |

One-instruction scheduling regressed by approximately 6% in these runs. Ordinary scalar work
was approximately neutral; the other cases were mixed or faster. Separate runs also showed
machine variation, so these are not a general speedup or parity claim. The comparison measures
unused-feature cost, not guest callback throughput, allocation totals, recording or native host
work. Guest callbacks themselves additionally perform admission, result materialization and
optional host-staging promotion; their costs belong in separate measurements.
