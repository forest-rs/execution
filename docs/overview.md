# `execution_tape` — execution design

This document describes the development API and wire format 0.7. See the
[bytecode and execution specification](v1_spec.md) for encoding details; its filename is historical.
Rust package versions and wire versions are independent. Decoding requires an exact wire-version
match, so compiled programs must be regenerated when the wire format changes.

## Loading and replacing code

A compiler can ship a library with named function exports and no entry, or select a
default entry with `ModuleBuilder::set_entry`. Export names, named byte data and debug
names are independent. Data names refer to immutable constants. A loader can borrow
the payload directly and decide how to initialize its own guest memory.

Decode with `Module::decode_with_limits` and verify with `verify_module_owned`.
Start with `DecodeLimits::bounded()` and `VerifyConfig::bounded()` for external input,
then tune both budgets for the workload. The limits count bytes, declarations,
instructions and expanded input. They provide no wall-clock or heap-size guarantee.
Inspect `VerifiedModule::interface()` before installation. A declared import remains a
requirement even when no instruction uses it. Host resolution reports reachable call
sites within each function separately from whether a call ever executed.

For a mixed host, call `HostFunctions::set_fallback(external, callback)` before
preflight. Native registrations own all overloads of their names. `resolve` reports
the effective routes, including missing signatures. Both `bind` and `bind_checked`
use that policy. A flat catalog alone cannot describe which host owns a name.

The embedding chooses a provider for each imported function. `Vm::install_with_imports`
checks its canonical contracts and creates a unit without executing the entry.
Install providers first. Required guest imports cannot form cycles at installation.
For recursive modules, start one side with a local link target and relink it once
both units exist. `Vm::check_guest_imports` previews compatibility without keeping
interned types. Each installed unit remains in the VM for its lifetime, so budget
for all replacements or rotate VMs at a suitable application boundary.

Linking by explicit function reference leaves naming, version
selection and access policy to the embedding. A relink redirects future calls, including
those from a resumed caller. Frames already in the old provider continue there.

Run `cargo run -p execution_tape_examples --bin modules` to see a saved computation
return 7 and 42 across replacement, followed by a fresh call returning 42 twice.

## Fence
`execution_tape` owns how an already-lowered program runs: IR/bytecode shape, verification, execution (including limits), tracing hooks, and a narrow host-call ABI.

It explicitly does **not** own node-graph authoring formats/UI, domain-specific node definitions, or host object semantics beyond an opaque handle contract.

## Goals
- Fast execution for mostly-static programs (hundreds of nodes/opcodes).
- Portable, versioned bytecode serialization.
- Verifiable programs (fail fast with good diagnostics).
- `no_std + alloc` core by default; optional `std` feature.
- Optional instruction and call/host scopes, owned boundary recording, checked replay, and
  source-aware inspection. Observatory provides live stepping and instruction breakpoints.

## VM non-goals
- Incremental scheduling and dirty propagation: `execution_graph` owns these above the VM.
- Multi-lane effects: calls currently use the single r0 convention described below.
- Recoverable in-VM errors (`Result`/`Option`): execution is trap-first.

## Glossary
- **`Module`**: serialized artifact containing constants, types, functions, and bytecode.
- **`VerifiedModule`**: a `Module` that has passed verifier checks and is safe to execute. In addition to the
  serialized `Module`, it includes verifier-produced, execution-ready function bodies (decoded/validated
  instruction stream + register layout) used by the VM.
- **`Frame`**: a call instance with bases into typed register banks and a program counter.
- **Register**: a virtual slot with a statically verified `ValueType`. Payload-bearing kinds use
  per-`RegClass` banks; Unit/effect registers have no runtime payload storage.
- **`SpanId`**: a nonzero frontend-supplied identifier. Its meaning and stability belong to the
  frontend; it is not itself a source range. Optional `source::SourceMap` metadata supplies ranges.
- **Host call**: effectful operation implemented by the embedder.
- Host-call arguments are passed as borrowed views (bytes/strings are exposed as `&[u8]`/`&str` to avoid cloning).
- Hosts receive program metadata, immutable aggregate readers, staged tuple/struct/array construction, and optional incremental access recording.
- **Effect token**: the initialized Unit register r0 (`Reg::EFFECT`) required by call/return instructions.

## Execution model
- Register-based VM with function frames and recursion.
- The VM executes `VerifiedModule` only (verification is a required pre-step).
- Synchronous host dispatch by default, with optional borrow-scoped requests for externally
  completed or asynchronous host operations. The embedding owns scheduling and async runtimes.
- Limits: instruction fuel, host calls, call depth, contract work, aggregate construction work,
  and logical byte/string work;
  host calls may contribute additional fuel cost. Running out of call depth can throw a
  configured tag, with headroom for its handlers, instead of trapping.
- Errors are traps:
  - Verification rejects malformed bytecode before execution. Runtime traps cover arithmetic,
    indexing, boundary validation, and exhausted execution limits.
  - A failed invocation discards its new aggregates and preserves the caller's existing output
    buffer. Host effects already performed are not rolled back; typed host errors remain available
    through the error source chain.

`Limits::max_payload_work` defaults to 64 MiB per run. Concatenation, slices, string-to-bytes,
and each owned payload materialization charge copied bytes before allocation/copying. Repeated
aggregate fields and root return slots charge each actual copy. Equal-length equality charges
one operand's byte length even on an early mismatch; unequal lengths cost zero. Bytes-to-string
charges twice the input length before copying and UTF-8 validation, so budget exhaustion can
precede an invalid-UTF-8 error. Slice bounds and character boundaries are checked first.

Successful direct host byte/string return slots charge their combined byte lengths after all
return-kind checks and before any result adoption. Raw host outcomes remain observable before
this rejection; host work and effects have already happened. Borrowed arguments, constants,
aggregate projections, and guest-call transfers cost zero. `PayloadWorkExceeded` reports the
limit, successfully used work, and the rejected request; rejection leaves used work unchanged.
Unrepresentable payload sizes/work calculations trap with `PayloadSizeOverflow`.

This deterministic work budget is separate from memory residency. Aggregate slots, frames,
storage of previously retained results, arbitrary host allocations/effects,
preparation, capture, and graph-adapter imports are outside it. Trusted workloads can explicitly
raise the limit or select `u64::MAX`. Usage resets on each invocation and context clearing.

`Limits::max_aggregate_work` separately bounds guest and `HostContext` tuple, struct, and array construction,
defaulting to 1,000,000 units per run. Each constructor charges one node plus its immediate
field count before allocating field storage or copying payloads. Repeated fields each cost one;
empty nodes cost one; nested handles cost one field without traversing their contents. Payload
materialization still charges the byte/string budget separately. `AggregateWorkExceeded`
reports the configured limit, charged work and rejected request without charging that request.
`AggregateSizeOverflow` rejects an unrepresentable work calculation. Guest calls share the
counter; each new invocation resets it. Failed invocations roll back their new aggregates as usual.
Inputs and previously retained results, host allocations, graph imports, frame storage,
preparation, and capture remain outside this construction-work budget. It is not a heap limit.

## Authoring register declarations

Unit/effect registers have no runtime payload bank. Their declarations and initialization
requirements remain part of verification; host/guest boundaries still check their kinds.
Unit-only constants, moves and selects prepare as no-ops that retain source PCs, fuel charges
and trace/register observations. Unit join bindings need no parallel copies or cycle scratch.
Inspection reports their logical declaration count, while `register_bytes` counts only
payload-bearing banks. No wire-format or calling-convention change is required.

Declare the function once with `ModuleBuilder::declare_function`, then create its
body with `ModuleBuilder::function_asm`. The body owns declarations for r0 and
arguments in signature order. `Asm::alloc_register(kind)` appends each temporary's
known kind and returns its register ID. The assembler does not borrow the program
builder, so emitters can continue registering constants, imports, and contracts.
Finish with `define_function` and `build_verified`. Reserve the IDs of forward targets
such as a shared dispatcher before lowering any bodies. Counting syntax nodes to
predict an ID is fragile because lowering a nested expression can emit more functions.

Emitters can replace an external kind vector and allocation callback with the
assembler's register allocator. For signatures discovered during emission, start
with `Asm::new`: its first register allocation lazily reserves r0 as `Unit` and
returns r1 for the first value register. Declare argument kinds in signature
order before temporaries, or transfer a known r0/argument prefix. Supply the
finished signature to `push_function_checked` afterward. Frontends that already number and type their
lowered registers should transfer that ledger with `set_register_types`, then
append any backend temporaries with `alloc_register`. No type inference pass is
introduced. Declarations determine register kinds and payload-bank requirements; they do not
initialize values or prove aggregate structure. Existing raw assembly and explicit ledgers remain
supported.

## Typed joins

Each function supplies a complete register-kind ledger through allocation or
`Asm::set_register_types`, including r0 (`Unit`),
arguments and compiler temporaries. Record kinds when allocating registers. Declarations determine
execution banks; the verifier checks definitions and operands against them without reconstructing
scalar types at control-flow joins. Declarations do not initialize registers or prove aggregate shapes.

Reserve destinations with `Asm::block`, place their declarations with `place`, and pass incoming
registers through the existing branch methods. Parameter kinds come from the function ledger:

```rust
asm.set_register_types(vec![ValueType::Unit, ValueType::Bool, ValueType::I64,
    ValueType::I64, ValueType::I64, ValueType::I64]);
let join = asm.block(&[Reg(4), Reg(5)]);
asm.br(Reg(1), join.with_args(&[Reg(2), Reg(3)]), join.with_args(&[Reg(3), Reg(2)]));
asm.place(join)?;
asm.ret(Reg::EFFECT, &[Reg(4), Reg(5)]);
```

Kinds, register bounds, and call/return arity are checked even in unreachable instructions.
Initialization and flow-sensitive structural contracts apply to reachable instructions. Both branch arms are
checked even when a condition is constant. Transfers read all arguments before
changing destinations, so loops, cycles, and repeated sources have ordinary simultaneous-copy
semantics. Bare labels still work. This is a typed block-parameter contract within the existing
register VM; it does not require global SSA or declare recursive aggregate/callable types.
`Agg` is a kind-only declaration: compatible incoming shape facts support projections, while
conflicting or opaque facts cannot establish a projection's result type.

Declarations take no fuel and emit no instruction events. Prepared inspection lists executable
operations with their original lexical ends; the end of an instruction preceding a declaration
can differ from the next executable PC. Source disassembly exposes ordered parameter/type
lists and borrowed per-arm `InstrView::edge` views. `FunctionDisassembly::executable_pc` maps a
header to its first executable operation without hiding the original edge target. Structured
`VerifyError::BlockDeclaration` and `BlockEdge` failures retain source locations and contract
fields. Structural checks cover all encoded edges; type/initialization checks follow the
verifier's reachable-code policy.

Run `cargo run -p execution_tape_examples --bin block_parameters` to execute equivalent
loops using explicit moves and block arguments, with prepared/frame statistics. Run
`cargo bench -p execution_tape_wind_tunnel --bench block_parameters` for cold owned preparation
(fixture cloning excluded) and reused execution. Each case checks results before timing;
reported buffer bytes are layout measurements, not allocator traffic or RSS.

## Values and types
### Builtins
- `Bool`, `I64`, `U64`, `F64`, `Unit`
- `I32`, `U32`, `F32` (distinct kinds sharing one 32-bit register bank; arithmetic and explicit
  conversions live under the `0xFD` opcode prefix)
- `Decimal::new(mantissa: i128, scale: u8)` (per-value scale; `dec.rescale`/`dec.div` round by an explicit `DecimalRounding` mode)
- `Bytes` and `Str` (owned public values; runtime registers use handles to owned or borrowed payloads)

Within a run, byte/string handles resolve to immutable program constants, entry arguments,
aggregate fields, or owned computed payloads. The execution context stores source indices rather
than borrowed pointers, and discards them before reuse with another program, input set, or VM.
Host arguments borrow these sources directly. Host-owned return payloads move into run storage.
Owned results copy at the return boundary; persistent aggregates own their fields independently
of the context. Clearing scratch therefore never invalidates a returned byte/string value or
an aggregate retained in the VM heap. Aggregate handles remain scoped to their VM heap.

### Compositional guest values

Guest signatures reference a shared program-owned contract DAG. `ValueType` still describes
storage/host ABI kinds, and the register ledger remains kind-only. A nested tuple and a flat tuple
both occupy an aggregate bank slot, while their contracts distinguish contents across function
boundaries. `FunctionSig` is the kind-only shorthand; `FunctionAbi` supplies `ContractRef` lists.
Use `ModuleBuilder::contract` to intern children before parents, then use their IDs in signatures.

Local construction infers nested facts without annotations. Projections preserve selected child
facts, including aliased destinations. Typed edges transfer those facts simultaneously; joins and
selects preserve common structure. Direct calls propagate declared result contracts. The verifier
rejects known contradictions, and the interpreter checks unresolved boundary data before callee
entry or result installation. Opaque host results cannot bypass a declared result contract.

Checks borrow immutable graphs, traverse iteratively and cache successful `(handle, contract)`
proofs for one run. `Limits::max_contract_work` bounds pair/value visits and member edges separately
from instruction fuel. Errors report the argument/result position and nested member path. Signature
inspection borrows contract IDs and projected kind views, without expanding a graph into a tree.
Nominal IDs remain significant and unknown tuple slots remain explicit. Function and closure
contracts expose exact argument/result signatures, preserved through projections and indirect calls.
Closures hide their environment layout while concrete bodies enforce it. Indirect target matching
uses full contract identity; opaque callable kinds establish no signature. Recursive type equations
and variance/subtyping are separate capabilities.

## Host objects
- `Obj { host_type: HostTypeId, handle: ObjHandle }` carries an embedder-owned opaque token.
- The VM provides no guest equality/hash operations or serialization of external object state.
  In-memory snapshots and recordings can retain tokens, but cannot reconstruct the objects.

### Aggregates (structural, immutable, acyclic)
- `Tuple` (heterogeneous, fixed arity)
- `Struct(TypeId)` (named fields with stable ordering defined by `TypeId`)
- `Array(ElemTypeId)` (homogeneous, ordered)
- Aggregates are immutable heap values; handles refer to acyclic graphs.
- Constructors and snapshot imports validate handles and preserve acyclicity. There is no runtime
  aggregate serialization opcode or portable value archive. `Module::encode` serializes executable
  metadata and constants, not a live VM heap.

### Functions and closures
- `Func`: a first-class reference to a function of an installed unit (`FuncRef { unit, func }`).
  Calling it runs that unit's program, so independently compiled units call each other directly.
- `Closure { func_id, env }`: a `Func` paired with a captured environment aggregate. When called via
  `call_indirect`, the VM injects `env` as the callee's first (`Agg`) argument; the call signature covers
  only the caller-visible arguments (see the [specification](v1_spec.md)).

### Links
A *link* is a relinkable call target. A program declares each link with a name, a call signature
and an initial target function; every install gives the unit its own link table, starting at its
own functions. `call.link` calls whatever the calling unit's link names when it executes, and
`Vm::relink` repoints a unit's link at a function of any installed unit whose canonical signature
is exactly the link's. Callers are verified against the link's signature, so relinking needs no
reverification, and activations that already entered the old target keep running it. A language
with live replacement can call a statically selected method directly, at roughly the cost of
`call`, and still repoint the call when new code replaces the method. `Units::links` reports
every unit's current targets. Relinking keeps no history, so it never grows the VM; a recording
snapshots the targets at entry and replay restores them.

Use `Asm::tail_call_link` in tail position when the result contracts match exactly.
`Asm::tail_call_link_guard` does the same for a guarded link. A hit or miss replaces
the current frame, so a loop through a generic function can run at constant call depth.
Keep an ordinary call when a handler or cleanup in the caller must remain active.

### Object keys
A host object stays opaque, but its host can give it a *key*: a `u64` such as its class, which
`obj.key` reads through `Host::object_key` with no host call, request or marshalling, for about
the cost of any other instruction. A dynamic language tests a receiver's class with `obj.key`,
`u64.eq` and `br`, and calls the method it guessed through a link, leaving the host only the
sends it guessed wrong. `obj.convert` likewise asks `Host::convert_object` for an object in
another representation, such as an untyped boxed receiver unboxed for the method that takes
it, for about 3 ns against about 44 ns as a host call. Keys and conversions must be pure and
fixed for their object's life; recordings keep each answer, so replay needs no host. `obj.eq`
compares two objects' host types and handles without asking the host at all, which is their
identity when a host gives each object one handle.

A host can likewise expose an object's bytes, such as a string's UTF-8, through
`Host::object_bytes`, which `obj.bytes_len` and `obj.bytes_get` read, so a guest scans text
without a host call per byte: about 4 ns per byte against about 50 ns through a host import.
The slice is borrowed for one instruction only, so guests keep offsets and the host may move
its buffers between instructions. `obj.utf8_next` and `obj.utf8_prev` decode one UTF-8 scalar
at a byte position and report a position with no scalar through a flag instead of a trap, so a
tokenizer's scan costs about 20 ns per scalar against about 80 ns with a host call per scalar.

### Host object fields
`obj.field` and `obj.set_field` read and store a host object's fields, numbered as the host
likes, through `Host::object_field` and `Host::set_object_field`, for about 8–10 ns against
about 47 ns through a host import in the `object_state` bench. A field holds a scalar, a host
object or a function reference. A store is the host's own, so a host that logs stores to undo
them does so here too. Recordings keep each read and store, so replay needs no host.
An attached access sink receives each lookup and successful store under the object's host
type, handle and field number. Host calls touching the same field should use the same key.
For a slot chosen at runtime, `obj.field_at` and `obj.set_field_at` read its number
from a `U32` register. Both forms use the same host hooks and access keys.

### Debugger motion

For instruction breakpoints, give `turn.drive_until(512, &StepMode::Continue, predicate)`
a predicate over `TraceLocation`. Each boundary is offered once before execution,
including entry, the last boundary of a slice and the instruction after a host call.
Use `drive_until_matching` for source stepping. Its fourth argument can resolve
locations through a bound source map and select a new source line independently
of the breakpoint predicate. Use `StepMode::Over(frame.activation)` or `StepMode::Out(frame.activation)`
with the innermost frame from `turn.inspect().frames().next()`. Retain the mode
across `DebugStop::Status(RunStatus::Suspended)` slices and pending requests.
If delivery unwinds the selected activation, a breakpoint at the handler takes
priority over the completed step. A tail call replaces the activation at the same
depth. A host-requested `Yielded` ends the current motion. Start the next step
at the instruction following the call.

### Computation globals

At a pause, use `turn.inspect().global(unit, index)` or
`vm.inspect(saved)?.global(unit, index)`. Match `GlobalValue::Set(value)` to read
the current value. An unset slot, out-of-range index, unknown unit and terminal
turn have distinct outcomes. Across a frame slice, subtract snapshots with
`turn.work().checked_sub(before)` and read `instructions` for the exact number of
admitted instructions. A host call can spend extra fuel and still count once.
Take fresh snapshots after resuming a saved computation in a new turn.

`global.set` keeps a scalar, host object or function reference in one of a unit's globals for the rest of a
computation, and `global.has` and `global.get` read it back, so a guest computes something once
per computation, such as a constant's value or an object the host made, and then reads it like
a register. Each computation starts with its globals unset. They hold nothing the VM's heaps
hold; an object a global keeps is a root the host's collector learns of from
`ComputationInspection::visit_objects`.

### Guarded links
A guarded link is an inline cache for a dynamic send. Its callers pass `u64` keys with each call,
such as the classes of the arguments a generic dispatches on (read with `obj.key`), and
`call.link.guard` calls the link's target when they match the calling unit's guard, and the
link's declared fallback otherwise. The fallback receives the link's index and the keys, so the
embedding learns which site missed with which keys; while that request waits it fills the guard
with `relink_guarded`, the same signature-checked, recorded operation as `relink`. A guard can
also be emptied, when new code replaces the methods it cached, or made megamorphic, sending every
call to a general dispatcher. The guard only chooses between two verified functions with the
link's contracts, so changing it needs no reverification and keeps proved arguments proved.
`Units::guarded_link` reports each site's keys, target and misses.

Function references name their installed unit, and struct/array type IDs are resolved to shapes
interned in the VM heap when a program is installed, so equal layouts are the same runtime type
across programs. Unit IDs and aggregate handles belong to one VM. The graph's `TapeValue` adapter
owns snapshots, rejects values scoped to a different program, and names the executor's unit for
its node program on import.

## Effects
Calls use a single reserved Unit register, r0, which `Asm` code names `Reg::EFFECT`. The
verifier requires call/host-call `eff_in` and `eff_out` operands, and the return effect operand,
to name r0. It is initialized on entry and has no runtime payload. Pure operations do not carry
effect operands.

Host effects execute synchronously in verified control-flow order. These operands express the
calling convention; they do not implement distinct SSA effect values, independent effect lanes,
or rollback of external effects.

## Prepared host bindings

`HostFunctions<State>` registers callbacks with complete signatures. `bind(&Arc<VerifiedModule>)`
validates every declared import, including unused imports, before any operation runs. A binding
failure reports all missing symbols and signature mismatches in import-ID order, with expected
and available signatures. No mutable host state is consumed on failure.

A `HostImport` constant declares an operation's symbol and complete signature once. The program
adds it with `ModuleBuilder::host_import`, the host registers it with `HostFunctions::implement`,
and a link check recognizes its calls with `HostCallSite::calls`, so the three cannot drift. The
constants are also patterns: a host that dispatches with `match` resolves a call with
`HostContext::import_in(&SURFACE)` and matches the result against them, so symbols are written
once. Each unit remembers where it found an import, so the lookup costs the same for any size of
surface after the import's first call.

`VerifiedModule::host_call_sites` lists every reachable host call with the arguments that are
constants on every path to it, borrowed as the host would receive them. `bind_checked` binds and
hands each call site to an embedder check, so a constant argument such as a name is validated
against the embedder's own schema at load. Rejected calls are reported with their function, pc,
span and the check's message, beside any rejected imports, in the verifier's location format;
`CallError::display_in` adds the names the program's debug metadata records.
`VerifiedModule::check_host_calls` runs the same checks against a list of `HostImport`s, for a
host without registered callbacks.

Bindings share the programs they bind and need no lifetime, so they can be stored beside an
`Arc<VerifiedModule>`. `HostBindings::with_state` creates per-VM host instances that share one
immutable callback table. Each instance owns independent state, available through `vm.host().state()` and
`vm.host_mut().state_mut()` between runs. The definition registry can be dropped after binding;
changing registrations does not alter existing bindings.

Bindings belong to the original verified program allocations. `HostBindings::bind` adds another
program's table, so one host instance serves every unit installed from a bound program, as calls
across units require. Calls from a program that was never bound, including an equal clone, fail
with `HostError::ProgramMismatch` before a callback runs. Callbacks still use
the ordinary borrowed argument ABI, access recording, runtime return checks, and fuel charging.

Host callbacks can return `HostError::custom(error)` for detailed operation failures. The payload
must implement `core::error::Error + Send + Sync + 'static` and owns its data independently of
the host. VM and graph results preserve its concrete type through the standard error source
chain. Downcast a source to recover domain fields; no host-side last-error slot is needed.
Cloned failures share the immutable payload. Errors containing arbitrary host payloads do not
implement value equality; match variants and compare their diagnostic fields instead.

Run the maintained example with:

```sh
cargo run -p execution_tape_examples --bin bound_host
```

## Control flow
- Loops + conditionals.
- Recursion via `call` and frames.
- Typed block parameters express joins directly; edge transfers are simultaneous preparation details.

Execution happens in turns. `Vm::start` and `Vm::resume` open a `Turn`, a lease on the VM that
drives one computation; `Turn::drive` runs bounded quanta and `Turn::finish` publishes how the
turn ended: returned values, a trap, or the computation saved in the VM for a later turn.
Dropping an unfinished turn discards what it allocated. A task owns its VM and keeps its
computation there between polls, so the task stores no self-references.
`Vm::spawn` saves one before it runs and `Vm::discard` ends one; `Limits::max_frames` and
`Limits::max_saved_computations` bound what saved computations keep.
Shared trace/access collectors can follow it across the turns they are lent to and remain
inspectable after retirement. Limits, capture import, cancellation, host completion and checked replay
are shared. Raw aggregate/function/closure IDs still need their original ownership domain;
retention or snapshots are explicit. Observatory borrows local sources separately from the
turn, then returns it to its scheduler after inspection.

With `TurnOptions::yield_host_calls()`, a synchronous import runs inline and
other host instructions stop at `AwaitingHost`.
The pending request exposes exact code/import/source identity and borrowed arguments, while
inspection shows the call awaiting a return and excludes uninitialized destinations. Request
completion uses the ordinary return ABI, fuel debit and payload checks, recording the raw outcome
before rejection. It finishes that one instruction. Waiting and repeated queries
neither execute effects nor refill budgets. Trace scopes include the external wait.

For a frame boundary, call `HostContext::request_yield()`. The request stays with
that call across callbacks and saves until it succeeds. Inline dispatch returns
`RunStatus::Yielded` immediately. After completing a pending call, the next
positive drive reports the pause without admitting guest work. A successful
save after completion also satisfies the request, so resume can advance.

An embedding may complete reusable return slots directly, dispatch through its existing host,
or use `complete_with` for an asynchronous producer borrowing the request. Abandoning a polled
producer or unwinding during delivery prevents retry: driving afterwards reports
`HostCallAbandoned`, and recording is cancelled/incomplete. Unpolled futures and unused request
views leave the call pending. Completed callbacks remain ordinary recorded host outcomes, so
checked replay reproduces rejected arities, kinds and budgets without calling a live host.
This boundary does not provide a language method dictionary. A host can answer with a function
value of any installed unit, including one installed while the request waits.

An admitted host request can explicitly reenter a guest function or closure of any unit with
`call_guest`. It retains the host instruction, original frames, heap, activation identities and
all hard budgets. The same turn driver handles nested host waits and further callbacks.
When a callback returns, `CallbackReturned` identifies the original request again; its callback
result slots are available separately from the host operation's eventual return. The callback
may have a different result signature. Arguments, closure environments and results undergo the
ordinary boundary checks. Bad admission or a guest trap terminates the whole computation.

Reentry first promotes all previous host staging with unchanged handles, avoiding collisions
with callback allocations. Previously spent work stays charged and future contexts use the
updated heap/budgets. Unused promoted nodes survive until root commit/rollback.

Handles read from any request of a computation (aggregate, closure and function values among its
arguments and callback results, and what they reach) stay valid until that computation commits its
root or rolls back, so the embedding can keep them and pass them to later `call_guest` or
`complete` calls. Guest work, callbacks, completions and caught exceptions only append to the
heap; only root commit compacts it, and a trap or cancellation truncates it. The embedding
owns scheduling and callback selection; no native Rust stack is captured. Cancellation executes
no guest code. Exact activation-scoped typed exits are available as described below. Dynamic
condition dispatch, restart policy and protected cleanup are language-runtime responsibilities;
this VM does not automatically install them or provide typed delimited-effect opcodes.

Callback entry/return are explicit value events and guest frames have their actual host call
sites as callers. The parent host instruction remains outstanding while child attempts execute.
Callback return goes to embedding code, with no next guest instruction; it does not complete the
parent host instruction. On failure/cancellation all outstanding attempts and scopes close.
The boundary recorder captures the embedding's command and the callback's actual return separately
from native host outcomes. Checked replay issues that command into the same invocation, executes
the guest body again and verifies its actual result.

## Module serialization
- Versioned header; canonical little-endian encoding; varint indices/immediates.
- Function table and constant pool indices are bounds-checked by the verifier.
- Span mapping is stored as a compact side table (e.g. `pc_delta -> SpanId`) to avoid per-instruction payload bloat.
- Host calls use a compact `HostSigId` in bytecode; `HostSigId` resolves via a program table to `(symbol, signature hash, arg types, ret types)`.

## Verifier (must-haves)
- Control-flow integrity: valid jump targets, well-formed block boundaries.
- Register discipline: init-before-use; bounded register count per function.
- Type discipline: builtins + aggregate handles; host call signatures match ABI kinds; guest boundaries enforce compositional value contracts.
- Preparation policy: `VerifyConfig::max_regs_per_function` bounds declarations (65,536 by
  default). There is no general preparation-byte or instruction-count budget.
- Runtime limits are supplied separately through `Limits`; verification does not impose a heap
  residency or total-frame-storage cap.
- Structural constraints: aggregate constructors and snapshot imports validate acyclic graphs.

## Prepared-program inspection

`VerifiedModule::function(FuncId)` borrows one prepared function; `functions()` visits all
functions in ID order. These views expose signatures, compositional argument/result contracts, instruction
locations/spans, register-bank requirements, and buffer sizes without decoding bytecode or
allocating inspection records. Unknown function IDs return `None`.

`FunctionStats` distinguishes used prepared-buffer bytes from reserved capacity. Its register
bytes cover bank elements for one frame, with bytes/strings represented by handles. Counts use
the current build's layout and exclude payloads, aggregate data, frame bookkeeping, source
program storage, shared signature caches, and allocator overhead. They are not total heap or RSS
measurements. Instructions include unreachable code; `next_pc` is the lexical end, not a branch's
runtime successor.

The wind-tunnel tool prints tab-separated per-function statistics. Supply an optional function ID
for its signature, aggregate contracts, and prepared instruction locations:

```sh
cargo run -p execution_tape_examples --bin inspect_prepared -- program.et 0
```

## Source connections

Frontend snapshots and instruction-to-source mappings live in `execution_tape::source`,
independently of the terminal explorer. `SourceMap::new` validates exact instruction PCs,
UTF-8 byte ranges and budgets; binding checks the full canonical program identity. A bound
lookup returns a validated borrowed `SourceRange` with exact `text()`, `document()`, `range()`,
and named `SourcePosition { line, byte_column }` endpoints. These queries allocate no preview
strings. `context()` explicitly requests bounded sanitized structured lines; Observatory adds
terminal-cell layout. Source maps and their sidecar encoding remain optional frontend metadata,
with no source lookup or storage added to ordinary verification/execution.

## Optional instruction facts

`ModuleAnalysis::new(&program, &config)` verifies a borrowed source once; `ModuleAnalysis::from(&prepared)`
reuses a prepared program's proof. Select a function with `function(FuncId)`, then query an exact
source boundary with `instruction(pc)`. `register(reg)` returns the fixed storage kind plus
before/after guarantees and local definition origins. `FunctionDisassembly::instruction(pc)`
provides an indexed source lookup for following those defining locations.

`ValueFact` distinguishes unreachable, not definitely initialized, and an initialized contract.
An initialized `Kind(Agg)` means its nested structure is unknown. Contract IDs belong to this
function analysis's table and remain stable across its queries; they are not source contract IDs.
Incoming edges keep same-target arms separate and expose predecessor values and simultaneous
parameter bindings. Header parameters are already admitted before the declaration itself.
Function entry additionally meets invocation argument/effect seeds, which are not CFG edges.

After facts describe local source transfer: a call assumes successful callee return, while a
branch precedes the successor edge bindings. They do not imply trace dispatch timing or observed
runtime values. Rejected programs yield no inferred facts. The optional artifact retains block
checkpoints and compact aggregate write effects; its cursor replays only the selected block prefix.
Each register's outgoing fact comes directly from its write effect. There are no full per-instruction
register-state snapshots, no `Module` clones, and no inspection storage in normal VM artifacts.

## Borrowed value observations

`TraceMask::VALUES` enables `TraceSink::values` on the ordinary execution path. `ValueEvent::Entry`
borrows arguments, limits and the initial aggregate heap before invocation validation. `HostCall`
borrows host arguments and the raw returned values/fuel or typed error before ABI validation and
fuel debit. A call denied by VM limits has no host outcome. `ReturnCandidate` borrows only newly
appended top-level outputs before aggregate validation and compaction; it includes the root return
location and does not report nested function returns.

Combine `VALUES` with `RUN` for the final outcome. A candidate can still fail, and pre-commit
aggregate handles can change at commit. Values and their heap are borrowed for the callback;
the sink chooses what to retain. Snapshotting an invalid graph returns an error independently
of the eventual VM trap. Missing completion, including panic unwinding, is incomplete evidence.

`execution_tape::recording` builds owned boundary evidence and checked guest replay on these
callbacks. Capture and replay are requested explicitly; ordinary runs do not retain recordings.
Recordings preserve identity and sharing, but do not restore external object state or host effects
and do not define a portable archive format. `Recording::activations` lists every entered guest
activation with its function, caller, parent, depth and how it exited, placed in the same
observation sequence as host calls and callback commands, without instruction history.

## Future possibilities

Typed banks, borrowed payload sources, immutable aggregate DAGs, and explicit frontend source
maps are current design choices. Extensions should preserve their small, predictable execution
contract. Candidates include independent effect lanes, richer host-produced aggregate results,
and limits for preparation, frame storage, and retained-value residency. None is promised by the
current wire format.

Incremental scheduling already belongs to `execution_graph`. Caching pure regions inside a tape
would be a separate capability. Durable recording archives and externally persistent source identity
also need explicit compatibility policies before they can be promised.

### Host-produced structures

`HostContext::{tuple_new,struct_new,array_new}` move owned fields into separate staging while
arguments borrow the VM heap. Context readers and `retain` cover both domains; `aggregates()`
continues to expose only the immutable base. Shape/child checks and aggregate/payload admission
precede node allocation. A denied constructor returns a typed `HostError` source and spends no
work, allowing a deliberate fallback. Successful construction remains charged even if unused
or followed by a host failure. Native allocation of the supplied vectors/payloads is outside
the VM budget. Borrowed inputs cannot be mutated.

At completion, only staged nodes reachable from successful raw return slots are adopted,
sharing preserved. The raw outcome is observed before ordinary ABI validation; an invalid
result can still fail and roll back the invocation's new heap suffix. Host errors and abandoned
producers discard staging. Explicit snapshots survive retirement. Recording retains the adopted
node sequence and construction debit, including discarded work, so checked replay reconstructs
values in the same identity domain and uses the same remaining guest budget. No live host or
external effects are replayed.

### Recorded embedding control

A yielded host request can enter a guest function or closure while its original
host instruction remains pending. The boundary recorder retains that embedding command,
all promoted staging, and the actual callback return separately from the eventual host outcome.
Their sequence numbers describe observation order; a callback return does not publish the root
result. Replay issues the recorded command, executes the guest again, and checks the values it
actually computes. It does not inject saved callback results. Optional instruction history orders
attempts by admission and links callback instructions to their outstanding parent host attempt.
Capture budgets and truncated histories remain independent of the live invocation's budgets.

### Exceptions

Nonlocal exits are typed exceptions. A guest raises one with `throw`, and a host raises one at
its `host_call` by returning `HostError::throw` (or completing a yielded request with
`PendingHostCall::throw`). Protected regions attach ordered catch clauses to instructions; the
innermost catching clause receives the payload in a typed block. Every activation, guest
callback and pending host request in between is abandoned and its frame released; their scopes
and instruction attempts close as `Caught` at the raising instruction. `catch_ref` and
`catch_all_ref` bind the exception as an `Exn` register, and `throw_ref` rethrows it with its
original tag, payload and throw site, so protected cleanup is ordinary guest code. An exception
that nothing catches ends the invocation as `Trap::Uncaught`. Recording retains each raise, its
catch and each rethrow's link to its original; checked replay re-executes the guest unwinding.
Condition/restart policy belongs above the VM; hard cancellation still executes no guest code.

### Stack switching

One-shot continuations follow WebAssembly stack switching. `cont.new` wraps a function or closure
as an unstarted continuation, `resume` runs one on top of the resuming activation, and `suspend`
raises a tag to the nearest `on` clause protecting a `resume` that runs it. The handler receives
the payload and the suspended activations as a new continuation; resuming it continues after the
`suspend` with the tag's results. `resume_throw` raises an exception at the suspension point, and
`cont.bind` binds leading inputs. Continuations are typed by call signatures, checked across
units, and consumed by use. They live in the invocation until resumed, released with
`cont.drop`, or the invocation ends, and their frames count against its call-depth budget
meanwhile. Suspended activations close their profiling
scopes as `Suspended` and re-enter them when resumed; recordings replay switching as ordinary
guest control. Generators, coroutines and resumable conditions are guest code on these
primitives.

A suspension that no `on` clause handles traps with `UnhandledSuspension` unless the invocation
opts into `TurnOptions::yield_suspensions()`. Then the embedding is the handler of last
resort: `resume` reports `AwaitingHandler`, and `pending_suspension()` borrows the tag, payload
and result kinds. The embedding answers once: `resume` writes values for the tag's results,
checked for count, kind and payload work like a host return (a wrong count traps
`ArityMismatch`) and against the tag's result contracts; `resume_throw` raises an exception at the `suspend`, where the
guest's regions may catch it; `discard` ends the invocation with `UnhandledSuspension`. The view
borrows its invocation, so a suspension can be answered only while it waits and only once.
While it waits, its frames stay on the stack, inspectable and charged to the call-depth budget,
and the embedding may install code or use its host; their profiling scopes close as
`Suspended` and re-enter when answered. A language REPL answers conditions this way, any number
of times per run. A suspension that reaches a guest callback's root still traps with
`SuspensionAcrossHost`. Recordings retain each yielded suspension's payload and the
embedding's answer (`Recording::suspensions`); replay checks the payload and answers again.
