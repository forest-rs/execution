# Dynamic binding and multiple values

```sh
cargo run -p execution_tape_examples --bin special_bindings
cargo test -p execution_tape_examples --bin special_bindings
```

The [example](src/bin/special_bindings.rs) lowers the following Common Lisp
pattern by hand. The embedding selects the special variable's slot at runtime.

```lisp
(defvar *x* 7)
(defun produce (escape)
  (if escape
      (throw 'done (values *x* (1+ *x*)))
      (values *x* (1+ *x*))))

(catch 'done
  (let ((*x* 10))
    (let ((*x* 42))
      (produce escape))))
```

The two runs both deliver 42 and 43. The slot starts at 7 and its writes are
10, 42, 10, 7. Observing the intermediate 10 catches a bug that checking the
final value would miss.

Each binding saves the previous slot in its own frame. A normal return restores
the slot before forwarding the results. A catch-all clause restores it before
rethrowing the same exception. An outer handler catches only the named exit.
Only the forwarding function can tail-call its link. Eliminating either binding
frame would eliminate its cleanup. A four-frame limit makes that distinction
observable in the example.

The values travel in an immutable tuple. This costs one aggregate per result
packet and lets the same signature carry zero, one or two values in the tests.
For a known result count, ordinary return registers avoid the allocation.

Guest exception handlers do not run on traps or cancellation. The example
discards the computation's private table with the VM on failure. An embedding
with concurrent or saved computations needs separate binding state for each,
even when they share the same heap. See [conditions](conditions.md) for handler
selection, restarts and cleanup that can itself suspend.
