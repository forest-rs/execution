# Repeated re-entry into a Scheme parameter binding

```sh
cargo run -p execution_tape_examples --bin scheme_wind
cargo test -p execution_tape_examples --bin scheme_wind
```

The [example](src/bin/scheme_wind.rs) hand-compiles the following control
flow in continuation-passing style. Each transfer to the next piece of code
is a tail call. The only extra frame runs a before or after thunk.

```scheme
(define p (make-parameter 1))
(define (run limit)
  (let ((saved #f))
    (let ((n (parameterize ((p 2))
               (let ((n (call/cc (lambda (k) (set! saved k) 0))))
                 (p (+ (p) 1))
                 n))))
      (if (< n limit)
          (saved (+ n 1))
          (values n (p))))))
```

The tape also reports the value inside the binding before the increment
and counts how many times each wind thunk runs. With a limit of two, the
same closure supplies 1 and then 2 after the initial 0.

| Value from the capture site | Inner parameter before increment | Outer parameter after exit | Entries | Exits |
| --- | --- | --- | --- | --- |
| 0 | 2 | 1 | 1 | 1 |
| 1 | 3 | 1 | 2 | 2 |
| 2 | 4 | 1 | 3 | 3 |

The closure captures the lexical limit once. The compiler passes the saved
closure itself in a hidden argument so the next iteration can invoke it again.
Two computation globals hold the active and inactive parameter values.
Swapping them at each boundary keeps mutations alive and restores the outer
binding. Recreating the inner binding on every entry would give 2 in every row.

This lowering knows there is one wind extent and every invocation starts
outside it. A compiler supporting arbitrary jumps needs to compare the current
and target chains, leave scopes up to the shared ancestor, then enter the target
scopes from the outside in. A thunk that initiates another transfer can change
that path. The VM's native `Cont` remains one-shot. This example captures no VM
frames and crosses no host callback.
