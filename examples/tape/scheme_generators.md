# Switching between two Scheme generators

```sh
cargo run -p execution_tape_examples --bin scheme_generators
cargo test -p execution_tape_examples --bin scheme_generators
```

The [example](src/bin/scheme_generators.rs) searches two alternating streams
for the first value at or above a threshold. Left produces 2, 6, 10, 14, …
and right produces 3, 8, 13, 18, …. A visit limit bounds the search.

| Threshold | Limit | Outcome | Visits | Next left | Next right |
| --- | --- | --- | --- | --- | --- |
| 8 | 8 | Right yields 8 | 4 | 10 | 13 |
| 9 | 8 | Left yields 10 | 5 | 14 | 13 |
| 99 | 4 | Exhausted | 4 | 10 | 13 |

## Where the state lives

Each generator is a reusable guest closure. It captures its side, stride and
threshold. Its arguments carry the two continuations and the visit limit.
The compiler has lowered the two known resume points into tail calls.
The VM keeps at most three frames live, including the visitor or swap thunk.

The generators share a parameter. In the parent it counts visits. Inside
each generator it holds that stream's next value. Entering swaps the parent
value with the selected generator's parked cell. Leaving swaps them back.
Switching siblings leaves the parent binding in place between swaps.

The visitor advances the parameter **before** testing the old value. On a
match it throws the side and value to the search handler. The intervening
generator catches the exception by reference, restores the parent binding
and rethrows. The search reports the restored count and both parked values,
so the last mutation and the cleanup can be checked independently. On limit
exhaustion the same report is produced by ordinary return.

This is a hand-lowered example with two fixed extents and non-reentrant wind
thunks. Arbitrary chains and transfers from inside a thunk need a more general
lowering. The example never copies a VM continuation. A VM trap still ends
the computation without running guest exception handlers.
